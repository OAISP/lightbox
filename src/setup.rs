//! Wiring lightbox into Claude Code, Codex and pi. Every integration is a pure edit of one file's
//! text, so install, uninstall and status share one code path and re-running changes nothing.

use std::io::{ErrorKind, IsTerminal, Write};
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use serde_json::{Value, json};

use crate::item::home_dir;

/// Instructions for agents, for CLAUDE.md / AGENTS.md.
const AGENT_GUIDE: &str = r#"## Showing media (lightbox)
To show the user images, GIFs, audio or video, put it in your reply; a review pane picks it up when the turn ends.
- One file: `![label](path "what to notice")`
- Several, presented as a set in this order: a fenced `review` block, one media line each, notes indented below it:
  ```review
  compare: before.png | after.png "Navbar fix"
    Logo centred; check the right edge at 768px.
  audio: out/tts.wav
  video: demo.mp4 @ 0:04
  gallery: shots/*.png
  ```
To show something mid-task, run `lightbox show <paths> --note "..."` or pipe a review block to `lightbox parse`.
The user can approve, reject or comment on each item; that feedback is added to your next turn, or read it with `lightbox feedback`.
"#;

/// Added to the guide once speech is configured, so agents don't talk where nothing would play.
const SPEECH_GUIDE: &str = r#"To say something aloud, wrap it in `<speak>…</speak>` in your reply; it is read out when the turn ends. Keep it to a short spoken summary, without code or paths. `<speak voice="name">` uses another voice.
"#;

/// The guide for this machine: speech and tags only as configured, so agents don't use tags
/// that would do nothing.
pub fn agent_guide() -> String {
    let config = crate::config::load().unwrap_or_default();
    let mut guide = AGENT_GUIDE.to_string();
    if config.tts.is_some() {
        guide.push_str(SPEECH_GUIDE);
    }
    if !config.tags.is_empty() {
        guide.push_str(
            "These tags in your reply run programs on the user's machine once your turn ends, without blocking you; \
             media they produce appears in the review pane:\n",
        );
        for (name, tag) in &config.tags {
            guide.push_str(&format!("- `<{name}>…</{name}>`: {}\n", tag.description.trim()));
        }
    }
    guide
}

const START: &str = "<!-- lightbox:start -->";
const END: &str = "<!-- lightbox:end -->";
const LEGACY_HEADING: &str = "## Showing media (lightbox)";
const LEGACY_LAST_LINE: &str = "pipe a review block to `lightbox parse`.";
const PI_EXTENSION: &str = include_str!("../integrations/pi/lightbox.ts");
const PI_BIN_DEFAULT: &str = r#"process.env.LIGHTBOX_BIN ?? "lightbox""#;

#[derive(Clone, Copy, PartialEq, Debug)]
pub enum Agent {
    Claude,
    Codex,
    Pi,
}

impl Agent {
    pub const ALL: [Agent; 3] = [Agent::Claude, Agent::Codex, Agent::Pi];

    pub fn name(self) -> &'static str {
        match self {
            Agent::Claude => "Claude Code",
            Agent::Codex => "Codex",
            Agent::Pi => "pi",
        }
    }

    /// The agent's config directory, honouring the agents' own overrides.
    pub fn dir(self) -> Option<PathBuf> {
        let (var, default) = match self {
            Agent::Claude => ("CLAUDE_CONFIG_DIR", ".claude"),
            Agent::Codex => ("CODEX_HOME", ".codex"),
            Agent::Pi => ("PI_CODING_AGENT_DIR", ".pi/agent"),
        };
        std::env::var_os(var).map(PathBuf::from).or_else(|| home_dir().map(|h| h.join(default)))
    }

    pub fn installed(self) -> bool {
        self.dir().is_some_and(|d| d.is_dir())
    }
}

/// One file to rewrite (`new: None` deletes it).
pub struct Edit {
    pub path: PathBuf,
    pub new: Option<String>,
}

/// What it takes to install (or remove) lightbox for `agent`, and anything that blocks it.
pub fn plan(agent: Agent, exe: &str, install: bool) -> (Vec<Edit>, Vec<String>) {
    let Some(dir) = agent.dir() else { return (Vec::new(), Vec::new()) };
    let mut edits = Vec::new();
    let mut problems = Vec::new();
    let mut extension = None;
    let mut edit = |path: PathBuf, change: Result<Option<String>, String>| match change {
        Ok(Some(new)) => edits.push(Edit { path, new: Some(new) }),
        Ok(None) => {}
        Err(e) => problems.push(e),
    };
    let guide = match agent {
        Agent::Claude => {
            let path = dir.join("settings.json");
            let change = read(&path)
                .and_then(|text| claude_settings(&text, exe, install).map_err(|e| format!("settings.json: {e:#}")));
            edit(path, change);
            dir.join("CLAUDE.md")
        }
        Agent::Codex => {
            let path = dir.join("config.toml");
            let change = read(&path).and_then(|text| codex_config(&text, exe, install));
            edit(path, change);
            dir.join("AGENTS.md")
        }
        Agent::Pi => {
            let path = dir.join("extensions").join("lightbox.ts");
            let want = install.then(|| pi_extension(exe));
            if path.exists() != want.is_some() || want.as_ref().is_some_and(|w| read(&path).as_ref() != Ok(w)) {
                extension = Some(Edit { path, new: want });
            }
            dir.join("AGENTS.md")
        }
    };
    match read(&guide) {
        // Removing the guide from a file that held nothing else removes the file.
        Ok(text) => {
            edits.extend(guide_block(&text, install).map(|t| Edit { path: guide, new: (!t.is_empty()).then_some(t) }))
        }
        Err(e) => problems.push(e),
    }
    edits.extend(extension);
    (edits, problems)
}

/// The text of a file to edit, empty if there is none. One that can't be read must be left alone, not
/// taken for empty and replaced.
fn read(path: &Path) -> Result<String, String> {
    match std::fs::read_to_string(path) {
        Err(e) if e.kind() == ErrorKind::NotFound => Ok(String::new()),
        r => r.map_err(|e| format!("{} can't be edited: {e}", crate::item::file_name(path))),
    }
}

/// Writes each edit; with `backup`, keeps the first version of every file as `<name>.lightbox-backup`.
pub fn apply(edits: &[Edit], backup: bool) -> Result<()> {
    for e in edits {
        if backup && e.path.exists() {
            let backup = PathBuf::from(format!("{}.lightbox-backup", e.path.display()));
            if !backup.exists() {
                std::fs::copy(&e.path, &backup).with_context(|| format!("back up {}", e.path.display()))?;
            }
        }
        match &e.new {
            Some(text) => {
                if let Some(dir) = e.path.parent() {
                    std::fs::create_dir_all(dir)?;
                }
                std::fs::write(&e.path, text).with_context(|| format!("write {}", e.path.display()))?;
            }
            None => std::fs::remove_file(&e.path).with_context(|| format!("remove {}", e.path.display()))?,
        }
    }
    Ok(())
}

pub fn run(uninstall: bool, yes: bool) -> Result<()> {
    // The config decides which speech and tag instructions agents get; guessing would drop them.
    if !uninstall {
        crate::config::load()?;
    }
    let exe = std::env::current_exe()?.to_string_lossy().into_owned();
    let agents: Vec<Agent> = Agent::ALL.into_iter().filter(|a| a.installed()).collect();
    if agents.is_empty() {
        println!("No Claude Code, Codex or pi config found. `lightbox setup --print` shows the manual steps.");
        return Ok(());
    }
    let mut edits = Vec::new();
    for agent in agents {
        let (e, problems) = plan(agent, &exe, !uninstall);
        let files: Vec<String> = e.iter().map(|e| crate::item::file_name(&e.path)).collect();
        let status = match (files.is_empty(), uninstall) {
            (true, false) => "already set up".to_string(),
            (true, true) => "nothing to remove".to_string(),
            (false, false) => format!("will update {}", files.join(", ")),
            (false, true) => format!("will remove lightbox from {}", files.join(", ")),
        };
        println!("  {:<12} {status}", agent.name());
        for p in problems {
            println!("  {:<12} ! {p}", "");
        }
        edits.extend(e);
    }
    if edits.is_empty() {
        return Ok(());
    }
    if !yes {
        if !std::io::stdin().is_terminal() {
            println!("Run `lightbox setup --yes` to apply.");
            return Ok(());
        }
        print!("Apply? [Y/n] ");
        std::io::stdout().flush()?;
        let mut answer = String::new();
        std::io::stdin().read_line(&mut answer)?;
        if answer.trim().to_ascii_lowercase().starts_with('n') {
            return Ok(());
        }
    }
    apply(&edits, !uninstall)?;
    if uninstall {
        println!("Done.");
    } else {
        println!("Done; originals kept as *.lightbox-backup. Start a new agent session to load the hooks.");
    }
    Ok(())
}

/// Manual steps, for configs `setup` does not find or should not touch.
pub fn print_text() -> String {
    let exe = std::env::current_exe().map(|p| p.display().to_string()).unwrap_or_else(|_| "lightbox".into());
    let claude = serde_json::to_string_pretty(&claude_hooks(&exe)).unwrap_or_default();
    format!(
        r#"# Claude Code: ~/.claude/settings.json
{{ "hooks": {claude} }}

# Codex: ~/.codex/config.toml
notify = [{exe:?}, "hook", "codex"]

# pi: save the extension to ~/.pi/agent/extensions/
curl -sSLo ~/.pi/agent/extensions/lightbox.ts https://raw.githubusercontent.com/OAISP/lightbox/main/integrations/pi/lightbox.ts

# Add to CLAUDE.md / AGENTS.md (pi: ~/.pi/agent/AGENTS.md)
{}"#,
        agent_guide()
    )
}

/// A program path for a hook command, which Claude Code runs through sh, or on Windows through
/// Git Bash or PowerShell: forward slashes need no quoting in either.
fn shell_word(path: &str) -> String {
    let path = if cfg!(windows) { path.replace('\\', "/") } else { path.to_string() };
    if path.chars().all(|c| c.is_alphanumeric() || "/._-+:~".contains(c)) {
        return path;
    }
    let escaped: String =
        path.chars().flat_map(|c| "\\\"$`".contains(c).then_some('\\').into_iter().chain([c])).collect();
    format!("\"{escaped}\"")
}

/// Claude Code events lightbox hooks, and the `lightbox` arguments each runs.
const CLAUDE_HOOKS: [(&str, &str); 2] = [("Stop", "hook claude"), ("UserPromptSubmit", "hook prompt")];

fn claude_hook(exe: &str, args: &str) -> Value {
    json!({ "type": "command", "command": format!("{} {args}", shell_word(exe)) })
}

fn claude_hooks(exe: &str) -> Value {
    CLAUDE_HOOKS
        .iter()
        .map(|(event, args)| (event.to_string(), json!([{ "hooks": [claude_hook(exe, args)] }])))
        .collect()
}

/// Adds, updates or removes lightbox's Stop and UserPromptSubmit hooks, leaving every other hook alone.
fn claude_settings(text: &str, exe: &str, install: bool) -> Result<Option<String>> {
    let before: Value = if text.trim().is_empty() { json!({}) } else { serde_json::from_str(text)? };
    let mut v = before.clone();
    let root = v.as_object_mut().context("not a JSON object")?;
    let hooks = root.entry("hooks").or_insert_with(|| json!({})).as_object_mut().context("`hooks` is not an object")?;
    for (event, args) in CLAUDE_HOOKS {
        let suffix = format!(" {args}");
        let is_ours = |h: &Value| h["command"].as_str().is_some_and(|c| c.contains("lightbox") && c.ends_with(&suffix));
        let wanted = claude_hook(exe, args);
        let groups = hooks.entry(event).or_insert_with(|| json!([])).as_array_mut().context("hook list")?;
        let existing =
            groups.iter_mut().flat_map(|g| g["hooks"].as_array_mut().into_iter().flatten()).find(|h| is_ours(h));
        match (existing, install) {
            // Only the command: people add their own `timeout`.
            (Some(h), true) => h["command"] = wanted["command"].clone(),
            (None, true) => groups.push(json!({ "hooks": [wanted] })),
            (_, false) => {
                for g in groups.iter_mut() {
                    if let Some(list) = g["hooks"].as_array_mut() {
                        list.retain(|h| !is_ours(h));
                    }
                }
                groups.retain(|g| g["hooks"].as_array().is_none_or(|l| !l.is_empty()));
            }
        }
        if groups.is_empty() {
            hooks.remove(event);
        }
    }
    if hooks.is_empty() {
        root.remove("hooks");
    }
    Ok((v != before).then(|| serde_json::to_string_pretty(&v).unwrap_or_default() + "\n"))
}

/// Sets Codex's top-level `notify`. Codex runs only one notify command, so another program's is left alone.
fn codex_config(text: &str, exe: &str, install: bool) -> Result<Option<String>, String> {
    let want = format!("notify = [{exe:?}, \"hook\", \"codex\"]");
    let (bom, text) = text.strip_prefix('\u{feff}').map_or(("", text), |t| ("\u{feff}", t));
    let parse = |text: &str| toml::from_str::<toml::Table>(text).map_err(|e| format!("config.toml: {}", e.message()));
    let before = parse(text)?;
    let ours = |v: &toml::Value| {
        let args: Vec<&str> = v.as_array().into_iter().flatten().filter_map(|a| a.as_str()).collect();
        args.first().is_some_and(|exe| exe.contains("lightbox")) && args[1..] == ["hook", "codex"]
    };
    match before.get("notify") {
        Some(v) if !ours(v) && install => {
            return Err(format!(
                "config.toml: notify already runs another program; Codex allows one. To use lightbox: {want}"
            ));
        }
        Some(v) if !ours(v) => return Ok(None),
        None if !install => return Ok(None),
        _ => {}
    }
    let lines: Vec<&str> = text.lines().collect();
    let top_end = lines.iter().position(|l| l.trim_start().starts_with('[')).unwrap_or(lines.len());
    let start = lines[..top_end].iter().position(|l| l.split('=').next().is_some_and(|k| k.trim() == "notify"));
    let found = start.map(|s| {
        let mut depth = 0i32;
        let mut end = s;
        for (i, l) in lines.iter().enumerate().skip(s) {
            depth += l.matches('[').count() as i32 - l.matches(']').count() as i32;
            end = i;
            if depth <= 0 {
                break;
            }
        }
        (s, end)
    });
    let rebuild = |lines: Vec<&str>| {
        let mut out = lines.join("\n");
        if !out.is_empty() {
            out.push('\n');
        }
        out
    };
    let new = match (found, install) {
        (Some((s, e)), true) if lines[s..=e].join("\n").trim() == want => return Ok(None),
        (Some((s, e)), true) => rebuild([&lines[..s], &[want.as_str()], &lines[e + 1..]].concat()),
        (Some((s, e)), false) => rebuild([&lines[..s], &lines[e + 1..]].concat()),
        (None, _) => rebuild([&[want.as_str()], &lines[..]].concat()),
    };
    // The lines were found by eye, so to speak: change nothing but `notify`, or nothing at all.
    let mut wanted = before;
    wanted.remove("notify");
    if install {
        wanted.extend(parse(&want)?);
    }
    if parse(&new).as_ref() != Ok(&wanted) {
        return Err(format!("config.toml: can't be edited safely; by hand, set or remove {want}"));
    }
    Ok(Some(format!("{bom}{new}")))
}

/// Puts the agent guide between markers (adopting an unmarked copy from earlier versions), or removes it.
fn guide_block(text: &str, install: bool) -> Option<String> {
    let marked = text.find(START).and_then(|s| text[s..].find(END).map(|e| (s, s + e + END.len())));
    let legacy = || {
        let s = text.find(LEGACY_HEADING)?;
        let last = text[s..].find(LEGACY_LAST_LINE)? + s;
        Some((s, text[last..].find('\n').map_or(text.len(), |n| last + n)))
    };
    let span = marked.or_else(legacy);
    let block = format!("{START}\n{}{END}", agent_guide());
    let new = match (span, install) {
        (Some((s, e)), true) => format!("{}{block}{}", &text[..s], &text[e..]),
        (Some((s, e)), false) => {
            let after = text[e..].trim_start_matches('\n');
            let before = text[..s].trim_end_matches('\n');
            match (before.is_empty(), after.is_empty()) {
                (true, _) => after.to_string(),
                (false, true) => format!("{before}\n"),
                (false, false) => format!("{before}\n\n{after}"),
            }
        }
        (None, true) if text.trim().is_empty() => format!("{block}\n"),
        (None, true) => format!("{}\n\n{block}\n", text.trim_end_matches('\n')),
        (None, false) => return None,
    };
    (new != text).then_some(new)
}

fn pi_extension(exe: &str) -> String {
    PI_EXTENSION.replace(PI_BIN_DEFAULT, &format!("process.env.LIGHTBOX_BIN ?? {exe:?}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    const EXE: &str = "/bin/lightbox";

    #[test]
    fn claude_hooks_merge_and_remove_cleanly() {
        let original =
            r#"{"model":"opus","hooks":{"Stop":[{"hooks":[{"type":"command","command":"notify-send done"}]}]}}"#;
        let installed = claude_settings(original, EXE, true).unwrap().unwrap();
        let v: Value = serde_json::from_str(&installed).unwrap();
        assert_eq!(v["hooks"]["Stop"].as_array().unwrap().len(), 2);
        assert_eq!(v["hooks"]["UserPromptSubmit"][0]["hooks"][0]["command"], "/bin/lightbox hook prompt");
        assert_eq!(v.as_object().unwrap().keys().next().unwrap(), "model");
        assert!(claude_settings(&installed, EXE, true).unwrap().is_none());
        let moved = claude_settings(&installed, "/new/lightbox", true).unwrap().unwrap();
        assert!(moved.contains("/new/lightbox hook claude") && !moved.contains("/bin/lightbox"));
        let removed: Value = serde_json::from_str(&claude_settings(&installed, EXE, false).unwrap().unwrap()).unwrap();
        assert_eq!(removed, serde_json::from_str::<Value>(original).unwrap());
    }

    #[test]
    fn unreadable_files_are_left_alone() {
        let path = std::env::temp_dir().join(format!("lightbox-utf16-{}.md", std::process::id()));
        assert_eq!(read(&path), Ok(String::new()));
        std::fs::write(&path, b"\xff\xfe#\0 \0").unwrap();
        assert!(read(&path).is_err());
        std::fs::remove_file(&path).unwrap();
    }

    #[test]
    fn hook_commands_survive_the_shell() {
        assert_eq!(shell_word("/opt/bin/lightbox"), "/opt/bin/lightbox");
        assert_eq!(shell_word("/my $dir/lightbox"), r#""/my \$dir/lightbox""#);
        #[cfg(windows)]
        assert_eq!(shell_word(r"C:\Users\me\lightbox.exe"), "C:/Users/me/lightbox.exe");
    }

    #[test]
    fn codex_notify_respects_other_programs() {
        let fresh = codex_config("model = \"o5\"\n\n[tui]\nx = 1\n", EXE, true).unwrap().unwrap();
        assert!(fresh.starts_with("notify = [\"/bin/lightbox\", \"hook\", \"codex\"]\nmodel"));
        assert!(codex_config(&fresh, EXE, true).unwrap().is_none());
        assert_eq!(codex_config(&fresh, EXE, false).unwrap().unwrap(), "model = \"o5\"\n\n[tui]\nx = 1\n");
        let other = "notify = [\n  \"notify-send\",\n]\n";
        for text in [
            "notify = [\"/bin/notify-and-lightbox.sh\"]\n",
            "\"notify\" = [\"notify-send\"]\n",
            "p = \"\"\"\n[x\n\"\"\"\nnotify = [\"notify-send\"]\n",
        ] {
            assert!(codex_config(text, EXE, true).is_err());
            assert_eq!(codex_config(text, EXE, false), Ok(None));
        }
        let bom = codex_config("\u{feff}model = \"o5\"\n", EXE, true).unwrap().unwrap();
        assert!(bom.starts_with("\u{feff}notify = "));
        assert!(codex_config(other, EXE, true).is_err());
        assert!(codex_config(other, EXE, false).unwrap().is_none());
    }

    #[test]
    fn pi_extension_points_at_this_binary() {
        assert!(pi_extension(EXE).contains(r#"process.env.LIGHTBOX_BIN ?? "/bin/lightbox""#));
    }

    #[test]
    fn guide_is_idempotent_and_adopts_legacy_copy() {
        let installed = guide_block("# Rules\n- be terse\n", true).unwrap();
        assert!(installed.starts_with("# Rules\n- be terse\n\n<!-- lightbox:start -->"));
        assert!(guide_block(&installed, true).is_none());
        assert_eq!(guide_block(&installed, false).unwrap(), "# Rules\n- be terse\n");
        let legacy = format!("# Rules\n\n{LEGACY_HEADING}\nold\n{LEGACY_LAST_LINE}\n# More\n");
        let adopted = guide_block(&legacy, true).unwrap();
        assert!(!adopted.contains("old\n") && adopted.ends_with(&format!("{END}\n# More\n")));
    }
}
