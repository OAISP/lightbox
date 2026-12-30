//! `lightbox doctor`: is each agent wired, are the media tools there, can panes open here.

use std::io::IsTerminal;
use std::path::Path;

use crate::launch::{Terminal, split_always, which};
use crate::queue::{Scope, pane_alive};
use crate::setup::{self, Agent};

enum Mark {
    Good,
    Bad,
    Off,
}

fn row(mark: Mark, what: &str, detail: &str) {
    let tty = std::io::stdout().is_terminal();
    let mark = match (mark, tty) {
        (Mark::Good, true) => "\x1b[32m✓\x1b[0m",
        (Mark::Bad, true) => "\x1b[33m✗\x1b[0m",
        (Mark::Off, true) => "\x1b[2m-\x1b[0m",
        (Mark::Good, false) => "✓",
        (Mark::Bad, false) => "✗",
        (Mark::Off, false) => "-",
    };
    println!("  {mark} {what:<12} {detail}");
}

pub fn run(project: &Path) {
    let exe = std::env::current_exe().map(|p| p.display().to_string()).unwrap_or_default();
    println!("lightbox {}  {exe}\n\nAgents", env!("CARGO_PKG_VERSION"));
    for agent in Agent::ALL {
        if !agent.installed() {
            row(Mark::Off, agent.name(), "not installed");
            continue;
        }
        let (edits, problems) = setup::plan(agent, &exe, true);
        match (problems.first(), edits.is_empty()) {
            (Some(p), _) => row(Mark::Bad, agent.name(), p),
            (None, true) => row(Mark::Good, agent.name(), "set up"),
            (None, false) => row(Mark::Bad, agent.name(), "not set up: run `lightbox setup`"),
        }
    }

    println!("\nMedia");
    if which("ffmpeg").is_some() && which("ffprobe").is_some() {
        row(Mark::Good, "ffmpeg", "video and every audio format");
    } else {
        row(Mark::Bad, "ffmpeg", "missing: video won't load, nor audio formats beyond wav/mp3/flac/ogg/aac");
    }
    #[cfg(target_os = "linux")]
    match (crate::pane::linux_player(), sound_server_answers()) {
        (None, _) => row(Mark::Bad, "audio", "no player: install pipewire, pulseaudio-utils, alsa-utils or ffmpeg"),
        (Some(p), Some(false)) => {
            row(Mark::Bad, "audio", &format!("{p}, but the sound server isn't answering `pactl info`"))
        }
        (Some(p), _) => row(Mark::Good, "audio", p),
    }

    match crate::speak::config() {
        Ok(Some(tts)) if tts.key_exposed() => row(
            Mark::Bad,
            "speech",
            &format!("{}; others can read the key: chmod 600 {}", tts.describe(), crate::config::path().display()),
        ),
        Ok(Some(tts)) => row(Mark::Good, "speech", &tts.describe()),
        Ok(None) if std::env::var_os("LIGHTBOX_TTS").is_some() => row(Mark::Off, "speech", "muted (LIGHTBOX_TTS)"),
        Ok(None) => row(Mark::Off, "speech", "not configured: add [tts] to config.toml (see README)"),
        Err(e) => row(Mark::Bad, "speech", &format!("{e:#}")),
    }

    println!("\nReply tags");
    match crate::config::load() {
        Ok(c) if c.tags.is_empty() => row(Mark::Off, "none", "define [tags.<name>] in config.toml (see README)"),
        Ok(c) => {
            for (name, tag) in &c.tags {
                let (mark, detail) = match tag.found() {
                    true => (Mark::Good, tag.program().to_string()),
                    false => (Mark::Bad, format!("{} not found", tag.program())),
                };
                row(mark, &format!("<{name}>"), &detail);
            }
        }
        Err(_) => {}
    }
    for (what, e) in crate::tags::errors() {
        row(Mark::Bad, &what, &format!("last background run failed: {}", e.trim()));
    }

    println!("\nTerminal");
    match Terminal::detect() {
        _ if std::env::var_os("LIGHTBOX_AUTOSPLIT").is_some_and(|v| v == "0") => {
            row(Mark::Off, "panes", "auto-split off (LIGHTBOX_AUTOSPLIT=0): run `lightbox pane`")
        }
        Some(t) if t.finds_agent_tab() => {
            row(Mark::Good, t.name(), "panes open in the agent's tab, once you are at it")
        }
        Some(t) if t.targets_agent_pane() => row(Mark::Good, t.name(), "panes open beside the agent"),
        Some(t) if split_always() => row(Mark::Good, t.name(), "panes open at once, in whichever tab is focused"),
        Some(t) => row(
            Mark::Good,
            t.name(),
            "panes open with your next prompt (it cannot target a tab); LIGHTBOX_AUTOSPLIT=always opens them at once",
        ),
        None => row(Mark::Bad, "panes", "this terminal can't split: run `lightbox pane` in a second tab"),
    }

    println!("\nPane for {}", project.display());
    let detected = std::fs::read_to_string(Scope::Project(project.to_path_buf()).file("json"))
        .ok()
        .and_then(|s| serde_json::from_str::<serde_json::Value>(&s).ok());
    let graphics = detected.map(|d| {
        format!("{} graphics, {}×{} px cells", d["protocol"].as_str().unwrap_or("?"), d["font_px"][0], d["font_px"][1])
    });
    match (pane_alive(project), graphics) {
        (true, g) => row(Mark::Good, "running", g.as_deref().unwrap_or("")),
        (false, Some(g)) => row(Mark::Off, "not running", &format!("last time: {g}")),
        (false, None) => row(Mark::Off, "not running", "never opened in this project"),
    }
}

/// Whether the PulseAudio-compatible sound server answers; `None` without `pactl` to ask.
#[cfg(target_os = "linux")]
fn sound_server_answers() -> Option<bool> {
    use std::process::{Command, Stdio};
    which("pactl")?;
    let mut child = Command::new("pactl").arg("info").stdout(Stdio::null()).stderr(Stdio::null()).spawn().ok()?;
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
    loop {
        match child.try_wait() {
            Ok(Some(status)) => return Some(status.success()),
            Ok(None) if std::time::Instant::now() < deadline => {
                std::thread::sleep(std::time::Duration::from_millis(20))
            }
            _ => {
                let _ = child.kill();
                return Some(false);
            }
        }
    }
}
