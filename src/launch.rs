//! Opening the pane next to the agent, and handing files to the OS viewer.

use std::env::var_os;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, SystemTime};

use crate::queue::{Scope, pane_alive};

pub enum PaneState {
    Running,
    Opened(&'static str),
    Manual,
}

impl PaneState {
    pub fn describe(&self) -> String {
        match self {
            PaneState::Running => "pane".into(),
            PaneState::Opened(how) => format!("new pane ({how})"),
            PaneState::Manual => "no pane open; the user can run `lightbox pane` in another tab".into(),
        }
    }
}

/// Makes sure a pane is showing `project`'s items, splitting the current terminal when it can.
pub fn ensure_pane(project: &Path) -> PaneState {
    if pane_alive(project) {
        return PaneState::Running;
    }
    if var_os("LIGHTBOX_AUTOSPLIT").is_some_and(|v| v == "0") || recently_attempted(project) {
        return PaneState::Manual;
    }
    split(project).map_or(PaneState::Manual, PaneState::Opened)
}

/// Debounces auto-split so back-to-back producers don't open several panes before the first heartbeat.
fn recently_attempted(project: &Path) -> bool {
    let marker = Scope::Project(project.to_path_buf()).file("opening");
    let recent = std::fs::metadata(&marker)
        .and_then(|m| m.modified())
        .is_ok_and(|t| SystemTime::now().duration_since(t).unwrap_or_default() < Duration::from_secs(5));
    if !recent {
        let _ = marker.parent().map(std::fs::create_dir_all);
        let _ = std::fs::write(marker, b"");
    }
    recent
}

fn split(project: &Path) -> Option<&'static str> {
    let exe = std::env::current_exe().ok()?.to_string_lossy().into_owned();
    let project = project.to_string_lossy().into_owned();
    // Multiplexers and terminals keep a pane whose command exits non-zero ("press Enter to restart"),
    // so the pane always runs behind a wrapper that reports success.
    let with_pane = |prefix: &[&str]| -> Vec<String> {
        let wrapped = ["sh", "-c", "\"$0\" pane --project \"$1\" || :", &exe, &project];
        prefix.iter().chain(&wrapped).map(|s| s.to_string()).collect()
    };
    let attempts = [
        ("tmux", var_os("TMUX").is_some(), with_pane(&["tmux", "split-window", "-h", "-d", "-l", "45%"])),
        (
            "zellij",
            var_os("ZELLIJ").is_some(),
            with_pane(&["zellij", "run", "--close-on-exit", "--direction", "right", "--"]),
        ),
        (
            "wezterm",
            var_os("WEZTERM_PANE").is_some(),
            with_pane(&["wezterm", "cli", "split-pane", "--right", "--percent", "45", "--"]),
        ),
        (
            "kitty",
            var_os("KITTY_WINDOW_ID").is_some(),
            with_pane(&["kitten", "@", "launch", "--location=vsplit", "--keep-focus"]),
        ),
        ("windows terminal", var_os("WT_SESSION").is_some(), wt_args(&exe, &project)),
    ];
    for (name, applies, args) in attempts {
        if applies && run_quiet(&args) {
            return Some(name);
        }
    }
    if var_os("TERM_PROGRAM").is_some_and(|v| v == "iTerm.app") {
        let script = format!(
            "tell application \"iTerm2\" to tell current session of current window to split vertically with default profile command \"{exe} pane --project '{project}'\""
        );
        if run_quiet(&["osascript".into(), "-e".into(), script]) {
            return Some("iTerm2");
        }
    }
    None
}

fn wt_args(exe: &str, project: &str) -> Vec<String> {
    let mut args: Vec<String> = ["wt.exe", "-w", "0", "sp", "-V", "-s", "0.45"].map(String::from).into();
    if is_wsl() {
        // wsl.exe hands everything after `--` to the login shell, so `|| true` keeps the exit code 0.
        // (A `;` would be taken by wt.exe as its own command separator.)
        let distro = std::env::var("WSL_DISTRO_NAME").unwrap_or_default();
        args.extend(["wsl.exe".into(), "-d".into(), distro, "--cd".into(), project.into(), "--".into()]);
        args.extend([exe.to_string(), "pane".into(), "--project".into(), project.into(), "||".into(), "true".into()]);
    } else {
        args.extend([exe.to_string(), "pane".into(), "--project".into(), project.into()]);
    }
    // Hand focus back to the agent's pane.
    args.extend([";", "mf", "left"].map(String::from));
    args
}

fn run_quiet(args: &[String]) -> bool {
    Command::new(&args[0])
        .args(&args[1..])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .is_ok_and(|s| s.success())
}

pub fn is_wsl() -> bool {
    cfg!(target_os = "linux") && var_os("WSL_DISTRO_NAME").is_some()
}

pub fn which(cmd: &str) -> Option<PathBuf> {
    let exts: &[&str] = if cfg!(windows) { &[".exe", ".cmd", ""] } else { &[""] };
    std::env::split_paths(&var_os("PATH")?)
        .flat_map(|dir| exts.iter().map(move |e| dir.join(format!("{cmd}{e}"))))
        .find(|p| p.is_file())
}

/// Opens a file in the OS default application.
pub fn open_external(path: &Path) {
    let p = path.to_string_lossy();
    let spawn = |args: &[&str]| {
        Command::new(args[0]).args(&args[1..]).stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null()).spawn()
    };
    let _ = if cfg!(windows) {
        spawn(&["cmd", "/C", "start", "", &p])
    } else if cfg!(target_os = "macos") {
        spawn(&["open", &p])
    } else if is_wsl() {
        let win = Command::new("wslpath").args(["-w", &p]).output().ok();
        let win = win.map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string()).unwrap_or_default();
        if which("wslview").is_some() { spawn(&["wslview", &p]) } else { spawn(&["explorer.exe", &win]) }
    } else {
        spawn(&["xdg-open", &p])
    };
}
