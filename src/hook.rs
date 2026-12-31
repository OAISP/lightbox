//! Adapters that pull the agent's final reply out of host hook payloads.

use std::io::Read;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};
use serde_json::Value;

/// Claude Code `Stop` hook, or the pi extension: JSON on stdin with `cwd` and either
/// `last_assistant_message` or a transcript path. Returns the reply and the session's working directory.
pub fn stdin() -> Result<(String, PathBuf)> {
    let (v, cwd) = payload()?;
    let last = v["last_assistant_message"].as_str();
    let transcript = v["transcript_path"].as_str().map(Path::new);
    let text = match (last, transcript) {
        (None, None) => bail!("no reply in the hook payload"),
        (None, Some(path)) => last_turn_from_transcript(path, None)?,
        // Another Stop hook made the agent go on: everything before was handled at the first stop.
        (Some(last), _) if v["stop_hook_active"] == true => last.to_string(),
        (Some(last), None) => last.to_string(),
        // The last message leaves out what was said between tool calls, and the transcript may not have it yet.
        (Some(last), Some(path)) => match last_turn_from_transcript(path, v["prompt_id"].as_str()) {
            Ok(turn) if turn.trim_end().ends_with(last.trim()) => turn,
            Ok(turn) => format!("{turn}\n\n{last}"),
            Err(_) => last.to_string(),
        },
    };
    Ok((text, cwd))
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
pub fn codex(arg: &str) -> Result<(String, PathBuf)> {
    let v: Value = serde_json::from_str(arg).context("notify payload is not JSON")?;
    let cwd = v["cwd"].as_str().map(PathBuf::from).unwrap_or_else(|| std::env::current_dir().unwrap_or_default());
    if v["type"] != "agent-turn-complete" {
        return Ok((String::new(), cwd));
    }
    Ok((v["last-assistant-message"].as_str().unwrap_or_default().to_string(), cwd))
}

/// Joins the assistant text written since the user's last prompt (tool results don't count as prompts).
/// Empty when that isn't the prompt `id`, as in a transcript that hasn't caught up.
fn last_turn_from_transcript(path: &Path, id: Option<&str>) -> Result<String> {
    let bytes = std::fs::read(path).with_context(|| format!("open {}", path.display()))?;
    let mut turn: Vec<String> = Vec::new();
    // From the end, since transcripts grow to many megabytes.
    for line in bytes.rsplit(|&b| b == b'\n') {
        let Ok(v) = serde_json::from_slice::<Value>(line) else { continue };
        if v["isSidechain"] == true || v["isMeta"] == true {
            continue;
        }
        let content = &v["message"]["content"];
        match v["type"].as_str() {
            Some("user") if is_prompt(content) => {
                if id.is_some() && v["promptId"].as_str().is_some_and(|p| Some(p) != id) {
                    turn.clear();
                }
                break;
            }
            Some("assistant") => turn.extend(
                content
                    .as_array()
                    .into_iter()
                    .flatten()
                    .rev()
                    .filter(|b| b["type"] == "text")
                    .filter_map(|b| b["text"].as_str().map(String::from)),
            ),
            _ => {}
        }
    }
    turn.reverse();
    // Blank lines keep an unclosed code span in one message from reaching the next.
    Ok(turn.join("\n\n"))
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
            r#"{"type":"user","promptId":"p2","message":{"content":"second"}}"#,
            r#"{"type":"assistant","message":{"content":[{"type":"text","text":"a"},{"type":"tool_use"}]}}"#,
            r#"{"type":"user","message":{"content":[{"type":"tool_result"}]}}"#,
            r#"{"type":"assistant","isSidechain":true,"message":{"content":[{"type":"text","text":"sub"}]}}"#,
            r#"{"type":"assistant","message":{"content":[{"type":"text","text":"b"}]}}"#,
        ];
        let p = std::env::temp_dir().join(format!("lightbox-transcript-{}.jsonl", std::process::id()));
        std::fs::write(&p, lines.join("\n")).unwrap();
        let turn = |id| last_turn_from_transcript(&p, id).unwrap();
        let (text, same, stale) = (turn(None), turn(Some("p2")), turn(Some("p3")));
        std::fs::remove_file(&p).unwrap();
        assert_eq!((text.as_str(), same.as_str(), stale.as_str()), ("a\n\nb", "a\n\nb", ""));
    }
}
