//! Splitting the agent's own tab in Windows Terminal from WSL. `wt.exe` only splits the tab in front, so
//! this marks the agent's tab through its title, finds it with UI Automation, and waits until it is in front.

use std::fs::{File, OpenOptions};
use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::mpsc::{RecvTimeoutError, channel};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
use base64::Engine;

use crate::launch::{Session, is_wsl, process_alive, split_front_tab, which, wt_args};
use crate::queue::{Scope, now_millis, pane_alive};

const SCRIPT: &str = include_str!("wt.ps1");
/// Later than this, the pane opens with the next prompt instead.
const PATIENCE: Duration = Duration::from_secs(30 * 60);
const TICK: Duration = Duration::from_millis(250);

pub fn can_find_tabs() -> bool {
    is_wsl() && powershell().is_some()
}

fn powershell() -> Option<PathBuf> {
    let usual = PathBuf::from("/mnt/c/Windows/System32/WindowsPowerShell/v1.0/powershell.exe");
    which("powershell.exe").or_else(|| Some(usual).filter(|p| p.is_file()))
}

/// Opens the pane from a detached process, as finding the tab takes a second and waiting for it any time.
pub fn split_in_background(project: &Path, session: &Session, front_if_lost: bool) -> Result<()> {
    let mut cmd = Command::new(std::env::current_exe()?);
    cmd.arg("split-tab").arg(project).arg(&session.tty).arg(session.leader.to_string());
    if front_if_lost {
        cmd.arg("--front-if-lost");
    }
    #[cfg(unix)]
    std::os::unix::process::CommandExt::process_group(&mut cmd, 0);
    cmd.stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null()).spawn()?;
    Ok(())
}

/// Ends PowerShell however waiting ends.
struct Killed(Child);

impl Drop for Killed {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

/// Splits the tab of `session` as soon as it is in front. With `front_if_lost`, a tab that can't be found
/// is taken to be the one in front: the user just typed there.
pub fn split_tab(project: &Path, session: &Session, front_if_lost: bool) -> Result<()> {
    // Per session, so that waiting for one tab doesn't hold up another that the user is at.
    let path = Scope::Project(project.to_path_buf()).file(&format!("waiting-{}", session.leader));
    path.parent().map_or(Ok(()), std::fs::create_dir_all)?;
    let lock = File::create(&path)?;
    if lock.try_lock().is_err() {
        return Ok(());
    }
    let split = wait_and_split(project, session);
    if matches!(split, Ok(true)) || matches!(split, Ok(false)) && front_if_lost && split_front_tab(project, session) {
        // Keeps the lock until the pane shows up, so that nothing opens a second one.
        let started = Instant::now();
        while !pane_alive(project) && started.elapsed() < Duration::from_secs(8) {
            std::thread::sleep(TICK);
        }
    }
    let _ = std::fs::remove_file(path);
    split.map(|_| ())
}

/// Returns once the pane is opened or no longer needed. False when the tab can't be told apart, such as
/// one the user renamed.
fn wait_and_split(project: &Path, session: &Session) -> Result<bool> {
    let mut tty = OpenOptions::new().write(true).open(&session.tty)?;
    let mut set_title = |title: &str| {
        let title: String = title.chars().filter(|c| !c.is_control()).collect();
        tty.write_all(format!("\x1b]2;{title}\x07").as_bytes())
    };
    let mark = format!("lightbox-{}-{}", std::process::id(), now_millis());
    let mut child = Command::new(powershell().context("powershell.exe not found")?)
        .args(["-NoProfile", "-NonInteractive", "-EncodedCommand", &encoded(&script(&mark, project, session))])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()?;
    let out = child.stdout.take().context("no stdout")?;
    let _child = Killed(child);
    let (tx, rx) = channel();
    std::thread::spawn(move || BufReader::new(out).lines().map_while(Result::ok).try_for_each(|l| tx.send(l)));

    let started = Instant::now();
    let mut marking = false;
    let result = loop {
        match rx.recv_timeout(TICK) {
            Ok(line) => match line.trim_end().split_once(' ').unwrap_or((line.trim_end(), "")) {
                ("ready", _) => {
                    marking = true;
                    set_title(&mark)?;
                }
                ("found", title) => {
                    marking = false;
                    set_title(title)?;
                }
                ("none", _) => break Ok(false),
                ("split", _) => break Ok(true),
                _ => {}
            },
            // The agent may have set its own title meanwhile.
            Err(RecvTimeoutError::Timeout) if marking => set_title(&mark)?,
            Err(RecvTimeoutError::Timeout) => {}
            Err(RecvTimeoutError::Disconnected) => break Err("the tab closed, or PowerShell failed"),
        }
        if pane_alive(project) || !process_alive(session.leader) || started.elapsed() > PATIENCE {
            break Ok(true);
        }
    };
    if marking {
        // Its old title is unknown; the agent sets it again as it works.
        set_title(&crate::item::file_name(project))?;
    }
    result.or_else(|why| bail!(why))
}

fn script(mark: &str, project: &Path, session: &Session) -> String {
    let args: Vec<String> =
        wt_args(project, session)[1..].iter().map(|a| format!("'{}'", a.replace('\'', "''"))).collect();
    SCRIPT.replace("__MARK__", mark).replace("__ARGS__", &args.join(", "))
}

/// As `-EncodedCommand` wants it: UTF-16 in base64.
fn encoded(script: &str) -> String {
    let bytes: Vec<u8> = script.encode_utf16().flat_map(u16::to_le_bytes).collect();
    base64::engine::general_purpose::STANDARD.encode(bytes)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn script_quotes_what_it_is_given() {
        let session = Session { tty: "/dev/pts/1".into(), leader: 7 };
        let script = script("lightbox-1", Path::new("/it's here"), &session);
        assert!(script.contains("Contains('lightbox-1')") && !script.contains("__"));
        assert!(script.contains("& wt.exe @('-w', '0', 'sp',") && script.contains("'/it''s here'"));
        assert!(script.contains("'--watch', '7'"));
    }
}
