//! Adapters that pull the agent's final reply out of host hook payloads.

use std::io::{BufRead, BufReader, Read};
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use serde_json::Value;

use crate::item::{Item, parse_markup};

/// Claude Code `Stop` hook, or the pi extension: JSON on stdin with `cwd` and either
/// `last_assistant_message` or a transcript path. Returns the items and the session's working directory.
pub fn stdin(source: &str) -> Result<(Vec<Item>, PathBuf)> {
    let (v, cwd) = payload()?;
    let text = match v["last_assistant_message"].as_str() {
        Some(t) => t.to_string(),
        None => last_turn_from_transcript(Path::new(v["transcript_path"].as_str().context("no transcript_path")?))?,
    };
    Ok((parse_markup(&text, &cwd, source), cwd))
}

/// A prompt is being submitted (Claude Code `UserPromptSubmit`, or the pi extension): JSON on stdin with `cwd`.
pub fn prompt() -> Result<PathBuf> {
    Ok(payload()?.1)
}

/// The JSON on stdin and the session's working directory from it.
fn payload() -> Result<(Value, PathBuf)> {
    let mut raw = String::new();
    std::io::stdin().read_to_string(&mut raw)?;
    let v: Value = serde_json::from_str(&raw).context("hook payload is not JSON")?;
    let cwd = v["cwd"].as_str().map(PathBuf::from).unwrap_or_else(|| std::env::current_dir().unwrap_or_default());
    Ok((v, cwd))
}

/// Codex `notify`: JSON passed as the last argument.
pub fn codex(arg: &str) -> Result<(Vec<Item>, PathBuf)> {
    let v: Value = serde_json::from_str(arg).context("notify payload is not JSON")?;
    let cwd = v["cwd"].as_str().map(PathBuf::from).unwrap_or_else(|| std::env::current_dir().unwrap_or_default());
    if v["type"] != "agent-turn-complete" {
        return Ok((Vec::new(), cwd));
    }
    Ok((parse_markup(v["last-assistant-message"].as_str().unwrap_or_default(), &cwd, "codex"), cwd))
}

/// Joins the assistant text written since the user's last prompt (tool results don't count as prompts).
fn last_turn_from_transcript(path: &Path) -> Result<String> {
    let file = std::fs::File::open(path).with_context(|| format!("open {}", path.display()))?;
    let mut turn: Vec<String> = Vec::new();
    for line in BufReader::new(file).lines() {
        let Ok(v) = serde_json::from_str::<Value>(&line?) else { continue };
        if v["isSidechain"] == true || v["isMeta"] == true {
            continue;
        }
        let content = &v["message"]["content"];
        match v["type"].as_str() {
            Some("user") if is_prompt(content) => turn.clear(),
            Some("assistant") => turn.extend(
                content
                    .as_array()
                    .into_iter()
                    .flatten()
                    .filter(|b| b["type"] == "text")
                    .filter_map(|b| b["text"].as_str().map(String::from)),
            ),
            _ => {}
        }
    }
    Ok(turn.join("\n"))
}

fn is_prompt(content: &Value) -> bool {
    match content {
        Value::String(_) => true,
        Value::Array(blocks) => !blocks.iter().any(|b| b["type"] == "tool_result"),
        _ => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn transcript_keeps_only_last_turn() {
        let lines = [
            r#"{"type":"user","message":{"content":"first"}}"#,
            r#"{"type":"assistant","message":{"content":[{"type":"text","text":"old"}]}}"#,
            r#"{"type":"user","message":{"content":"second"}}"#,
            r#"{"type":"assistant","message":{"content":[{"type":"text","text":"a"},{"type":"tool_use"}]}}"#,
            r#"{"type":"user","message":{"content":[{"type":"tool_result"}]}}"#,
            r#"{"type":"assistant","isSidechain":true,"message":{"content":[{"type":"text","text":"sub"}]}}"#,
            r#"{"type":"assistant","message":{"content":[{"type":"text","text":"b"}]}}"#,
        ];
        let p = std::env::temp_dir().join(format!("lightbox-transcript-{}.jsonl", std::process::id()));
        std::fs::write(&p, lines.join("\n")).unwrap();
        let text = last_turn_from_transcript(&p).unwrap();
        std::fs::remove_file(&p).unwrap();
        assert_eq!(text, "a\nb");
    }
}
