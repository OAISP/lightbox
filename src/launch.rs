//! Opening the pane next to the agent, and handing files to the OS viewer.

use std::env::var_os;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, SystemTime};

use crate::queue::{self, Scope, pane_alive};

pub enum PaneState {
    Running,
    Opened(&'static str),
    /// Opens as soon as the agent's tab is in front.
    AtTab,
    Deferred,
    Manual,
}

impl PaneState {
    pub fn describe(&self) -> String {
        match self {
            PaneState::Running => "pane".into(),
            PaneState::Opened(how) => format!("new pane ({how})"),
            PaneState::AtTab => "the pane opens in this tab once the user is at it".into(),
            PaneState::Deferred => "the pane opens with the user's next prompt".into(),
            PaneState::Manual => "no pane open; the user can run `lightbox pane` in another tab".into(),
        }
    }
}

/// What asks for a pane, which decides whether splitting is safe in terminals that cannot target a tab.
#[derive(Clone, Copy, PartialEq)]
pub enum Trigger {
    /// Media arrived: the user may be looking at another tab by now.
    Media,
    /// The user just submitted a prompt, so the agent's tab is focused.
    Prompt,
    /// A turn ended, in an agent that has no hook for prompts.
    TurnEnd,
    /// The user ran `lightbox open`.
    User,
}

#[derive(Clone, Copy, PartialEq, Debug)]
pub enum Terminal {
    Tmux,
    Zellij,
    WezTerm,
    Kitty,
    ITerm2,
    Windows,
}

impl Terminal {
    pub fn detect() -> Option<Self> {
        let set = |k: &str| var_os(k).is_some_and(|v| !v.is_empty());
        [
            (set("TMUX"), Terminal::Tmux),
            (set("ZELLIJ"), Terminal::Zellij),
            (set("WEZTERM_PANE"), Terminal::WezTerm),
            (set("KITTY_WINDOW_ID"), Terminal::Kitty),
            (var_os("TERM_PROGRAM").is_some_and(|v| v == "iTerm.app"), Terminal::ITerm2),
            (set("WT_SESSION"), Terminal::Windows),
        ]
        .into_iter()
        .find_map(|(on, t)| on.then_some(t))
    }

    pub fn name(self) -> &'static str {
        match self {
            Terminal::Tmux => "tmux",
            Terminal::Zellij => "zellij",
            Terminal::WezTerm => "wezterm",
            Terminal::Kitty => "kitty",
            Terminal::ITerm2 => "iTerm2",
            Terminal::Windows => "windows terminal",
        }
    }

    /// Whether a split can name the agent's own pane; otherwise it lands in the focused tab.
    pub fn targets_agent_pane(self) -> bool {
        !matches!(self, Terminal::Zellij | Terminal::Windows)
    }

    /// Whether the agent's tab can be found and waited for.
    pub fn finds_agent_tab(self) -> bool {
        self == Terminal::Windows && crate::wt::can_find_tabs()
    }
}

/// `LIGHTBOX_AUTOSPLIT=always`: split when media arrives, even if that means the focused tab.
pub fn split_always() -> bool {
    var_os("LIGHTBOX_AUTOSPLIT").is_some_and(|v| v == "always")
}

/// Makes sure a pane is showing `project`'s items, splitting the current terminal when that is safe.
pub fn ensure_pane(project: &Path, trigger: Trigger) -> PaneState {
    if pane_alive(project) {
        return PaneState::Running;
    }
    if var_os("LIGHTBOX_AUTOSPLIT").is_some_and(|v| v == "0") {
        return PaneState::Manual;
    }
    let Some(term) = Terminal::detect() else { return PaneState::Manual };
    let session = agent_session();
    if term.finds_agent_tab() {
        if matches!(trigger, Trigger::Prompt | Trigger::TurnEnd) && !unseen_media(project) {
            return PaneState::Manual;
        }
        let user_is_here = matches!(trigger, Trigger::Prompt | Trigger::User);
        match &session {
            Some(session) => {
                let waiting = crate::wt::split_in_background(project, session, user_is_here);
                return waiting.map_or(PaneState::Manual, |()| PaneState::AtTab);
            }
            None if !user_is_here => return PaneState::Deferred,
            None => {}
        }
    }
    match (trigger, term.targets_agent_pane()) {
        (Trigger::Prompt | Trigger::TurnEnd, true) => return PaneState::Manual,
        (Trigger::Prompt | Trigger::TurnEnd, false) if !wants_pane_on_prompt(project) => return PaneState::Manual,
        // In a project that has used lightbox, wait for the prompt rather than split whichever tab is focused.
        (Trigger::Media, false) if used_before(project) && !split_always() => return PaneState::Deferred,
        _ => {}
    }
    if recently_attempted(project) {
        return PaneState::Manual;
    }
    split(term, project, session.as_ref()).map_or(PaneState::Manual, |()| PaneState::Opened(term.name()))
}

fn used_before(project: &Path) -> bool {
    Scope::Project(project.to_path_buf()).file("json").exists()
}

/// Used here before, and not closed by the user after the newest media.
fn wants_pane_on_prompt(project: &Path) -> bool {
    used_before(project) && unseen_media(project)
}

/// Whether media has arrived since the user last closed the pane.
fn unseen_media(project: &Path) -> bool {
    let closed_at: u64 = std::fs::read_to_string(Scope::Project(project.to_path_buf()).file("closed"))
        .ok()
        .and_then(|s| s.trim().parse().ok())
        .unwrap_or(0);
    queue::newest_batch(project).is_some_and(|b| b > closed_at)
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

fn pane_command(project: &Path, session: Option<&Session>) -> Vec<String> {
    let exe = std::env::current_exe().unwrap_or_else(|_| "lightbox".into()).to_string_lossy().into_owned();
    let mut pane = vec![exe, "pane".into(), "--project".into(), project.to_string_lossy().into_owned()];
    if let Some(session) = session {
        pane.extend(["--watch".into(), session.leader.to_string()]);
    }
    pane
}

/// Splits whichever Windows Terminal tab is in front.
pub fn split_front_tab(project: &Path, session: &Session) -> bool {
    run_quiet(&wt_args(project, session))
}

/// `wt.exe` arguments for a pane beside the active one, for an agent in `session`.
pub fn wt_args(project: &Path, session: &Session) -> Vec<String> {
    wt_split(&pane_command(project, Some(session)), project)
}

fn split(term: Terminal, project: &Path, session: Option<&Session>) -> Option<()> {
    let pane = pane_command(project, session);
    let env = |k: &str| std::env::var(k).unwrap_or_default();
    // Multiplexers and terminals keep a pane whose command exits non-zero ("press Enter to restart"),
    // so the pane always runs behind a wrapper that reports success.
    let wrapped = |prefix: &[String]| -> Vec<String> {
        let sh = ["sh", "-c", "\"$0\" \"$@\" || :"].map(String::from);
        prefix.iter().cloned().chain(sh).chain(pane.iter().cloned()).collect()
    };
    let args: Vec<String> = match term {
        Terminal::Tmux => {
            let mut a = strings(&["tmux", "split-window", "-h", "-d", "-l", "45%"]);
            if var_os("TMUX_PANE").is_some() {
                a.extend(["-t".into(), env("TMUX_PANE")]);
            }
            wrapped(&a)
        }
        Terminal::Zellij => wrapped(&strings(&["zellij", "run", "--close-on-exit", "--direction", "right", "--"])),
        Terminal::WezTerm => {
            let pane_id = env("WEZTERM_PANE");
            wrapped(&strings(&[
                "wezterm",
                "cli",
                "split-pane",
                "--right",
                "--percent",
                "45",
                "--pane-id",
                &pane_id,
                "--",
            ]))
        }
        Terminal::Kitty => {
            let next_to = format!("--next-to=id:{}", env("KITTY_WINDOW_ID"));
            wrapped(&strings(&["kitten", "@", "launch", "--location=vsplit", "--keep-focus", &next_to]))
        }
        Terminal::Windows => wt_split(&pane, project),
        Terminal::ITerm2 => vec!["osascript".into(), "-e".into(), iterm_script(&pane)],
    };
    run_quiet(&args).then_some(())
}

fn strings(s: &[&str]) -> Vec<String> {
    s.iter().map(|s| s.to_string()).collect()
}

fn wt_split(pane: &[String], project: &Path) -> Vec<String> {
    let mut args = strings(&["wt.exe", "-w", "0", "sp", "-V", "-s", "0.45"]);
    if is_wsl() {
        // wsl.exe hands everything after `--` to the login shell, so `|| true` keeps the exit code 0.
        // (A `;` would be taken by wt.exe as its own command separator.)
        let distro = std::env::var("WSL_DISTRO_NAME").unwrap_or_default();
        args.extend(["wsl.exe".into(), "-d".into(), distro, "--cd".into(), project.to_string_lossy().into_owned()]);
        args.push("--".into());
        args.extend(pane.iter().cloned());
        args.extend(["||".into(), "true".into()]);
    } else {
        args.extend(pane.iter().cloned());
    }
    // Hand focus back to the agent's pane.
    args.extend(strings(&[";", "mf", "left"]));
    args
}

/// Splits the agent's own session, found by the id iTerm2 exports to it, rather than the focused one.
fn iterm_script(pane: &[String]) -> String {
    let command: Vec<String> = pane.iter().map(|a| format!("'{}'", a.replace('\'', "'\\''"))).collect();
    let command = command.join(" ").replace('\\', "\\\\").replace('"', "\\\"");
    let session = std::env::var("ITERM_SESSION_ID").unwrap_or_default();
    let uuid = session.rsplit(':').next().unwrap_or_default();
    format!(
        r#"tell application "iTerm2"
  repeat with w in windows
    repeat with t in tabs of w
      repeat with s in sessions of t
        if id of s is "{uuid}" then
          tell s to split vertically with default profile command "{command}"
          return
        end if
      end repeat
    end repeat
  end repeat
  tell current session of current window to split vertically with default profile command "{command}"
end tell"#
    )
}

/// The agent's terminal, and its session leader: the shell in its tab or pane.
pub struct Session {
    pub tty: PathBuf,
    pub leader: u32,
}

/// Tells detached helpers the agent's session, which they can't find once their parent is gone.
const SESSION_VAR: &str = "LIGHTBOX_SESSION";

pub fn pass_session(cmd: &mut Command) {
    if let Some(s) = agent_session() {
        cmd.env(SESSION_VAR, format!("{} {}", s.leader, s.tty.display()));
    }
}

/// Claude Code runs hooks and commands without a terminal, so this looks for the nearest ancestor that has one.
#[cfg(unix)]
fn agent_session() -> Option<Session> {
    if let Ok(told) = std::env::var(SESSION_VAR) {
        let (leader, tty) = told.split_once(' ')?;
        return Some(Session { tty: tty.into(), leader: leader.parse().ok()? });
    }
    let mut pid = std::process::id();
    while pid > 1 {
        let out = Command::new("ps").args(["-o", "ppid=,tty=", "-p", &pid.to_string()]).output().ok()?;
        let out = String::from_utf8_lossy(&out.stdout).into_owned();
        let (parent, tty) = out.trim().split_once(char::is_whitespace)?;
        if !tty.trim().starts_with(['?', '-']) {
            // SAFETY: getsid only looks the process up.
            let sid = unsafe { libc::getsid(pid as libc::pid_t) };
            let leader = u32::try_from(sid).ok().filter(|&s| s > 1)?;
            return Some(Session { tty: Path::new("/dev").join(tty.trim()), leader });
        }
        pid = parent.parse().ok()?;
    }
    None
}

#[cfg(not(unix))]
fn agent_session() -> Option<Session> {
    None
}

#[cfg(unix)]
pub fn process_alive(pid: u32) -> bool {
    // SAFETY: signal 0 checks existence without delivering anything.
    let ok = unsafe { libc::kill(pid as libc::pid_t, 0) } == 0;
    ok || std::io::Error::last_os_error().raw_os_error() == Some(libc::EPERM)
}

#[cfg(not(unix))]
pub fn process_alive(_pid: u32) -> bool {
    true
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
