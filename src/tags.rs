//! Reply tags: `<name attr="…">text</name>` in an agent's reply runs a program the user configured,
//! once the turn has ended. Media files the program prints appear in the review pane.

use std::fs;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::LazyLock;
use std::sync::mpsc::{Receiver, channel};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
use regex::Regex;
use serde::Deserialize;

use crate::config::{self, Config};
use crate::item::{Item, kind_for_path, mask_code, resolve};
use crate::queue::{self, now_millis, state_dir};
use crate::{launch, speak};

const DEFAULT_TIMEOUT: u64 = 120;
const DEFAULT_MAX_PER_REPLY: usize = 3;
/// Output folders are kept this long, so the pane can still show what they hold.
const KEEP_OUTPUT: Duration = Duration::from_secs(7 * 24 * 3600);

static OPEN: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r#"<([a-z][a-z0-9-]*)((?:\s+[\w-]+\s*=\s*(?:"[^"]*"|'[^']*'))*)\s*>"#).unwrap());
static ATTR: LazyLock<Regex> = LazyLock::new(|| Regex::new(r#"([\w-]+)\s*=\s*(?:"([^"]*)"|'([^']*)')"#).unwrap());

#[derive(Deserialize, Debug)]
#[serde(deny_unknown_fields)]
pub struct Tag {
    /// Program and arguments; never run through a shell.
    run: Vec<String>,
    /// When agents should use the tag; setup writes it into their instructions.
    pub description: String,
    timeout: Option<u64>,
    max_per_reply: Option<usize>,
}

impl Tag {
    pub fn program(&self) -> &str {
        self.run.first().map_or("", String::as_str)
    }

    pub fn found(&self) -> bool {
        let p = Path::new(self.program());
        if p.components().count() > 1 { p.is_file() } else { launch::which(self.program()).is_some() }
    }
}

#[derive(Debug, PartialEq)]
pub struct Call {
    pub name: String,
    pub attrs: Vec<(String, String)>,
    pub text: String,
}

impl Call {
    pub fn attr(&self, key: &str) -> Option<&str> {
        self.attrs.iter().find(|(k, _)| k == key).map(|(_, v)| v.as_str())
    }
}

pub fn valid_name(name: &str) -> bool {
    name.starts_with(|c: char| c.is_ascii_lowercase())
        && name.chars().all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-')
}

/// The tags named in `names`, in reply order, outside code. Unclosed and empty tags don't count.
pub fn find(reply: &str, names: &[&str]) -> Vec<Call> {
    let (prose, _) = mask_code(reply);
    let mut calls = Vec::new();
    let mut at = 0;
    while let Some(open) = OPEN.captures_at(&prose, at) {
        let name = &open[1];
        at = open.get(0).unwrap().end();
        if !names.contains(&name) {
            continue;
        }
        let close = format!("</{name}>");
        let Some(len) = prose[at..].find(&close) else { continue };
        // From the reply itself, so code inside the tag reaches the program.
        let text = reply[at..at + len].trim();
        if !text.is_empty() {
            let attrs = ATTR
                .captures_iter(&open[2])
                .map(|a| (a[1].to_string(), a.get(2).or(a.get(3)).unwrap().as_str().to_string()))
                .collect();
            calls.push(Call { name: name.to_string(), attrs, text: text.to_string() });
        }
        at += len + close.len();
    }
    calls
}

fn names(config: &Config) -> Vec<&str> {
    let mut names: Vec<&str> = config.tags.keys().map(String::as_str).collect();
    if config.tts.is_some() && !speak::muted() {
        names.push("speak");
    }
    names
}

/// Acts on a reply's tags and speech from a detached process, so the agent's turn never waits.
/// Returns whether there was anything to do.
pub fn in_background(reply: &str, project: &Path) -> bool {
    if !reply.contains('<') {
        return false;
    }
    let config = match config::load() {
        Ok(c) => c,
        Err(e) => {
            record("config", &Err(e));
            return false;
        }
    };
    if find(reply, &names(&config)).is_empty() {
        return false;
    }
    let spawned = (|| -> Result<()> {
        let mut cmd = Command::new(std::env::current_exe()?);
        cmd.arg("act").arg(project).stdin(Stdio::piped()).stdout(Stdio::null()).stderr(Stdio::null());
        launch::pass_session(&mut cmd);
        // Out of the hook's process group, so the host ending the hook doesn't end this too.
        #[cfg(unix)]
        std::os::unix::process::CommandExt::process_group(&mut cmd, 0);
        #[cfg(windows)]
        std::os::windows::process::CommandExt::creation_flags(&mut cmd, 0x0800_0000 | 0x0000_0200);
        let mut child = cmd.spawn()?;
        child.stdin.take().context("no stdin")?.write_all(reply.as_bytes())?;
        Ok(())
    })();
    record("act", &spawned);
    spawned.is_ok()
}

/// Runs every tag in the reply at once and speaks its `<speak>` blocks; returns when all are done.
pub fn act(reply: &str, project: &Path) {
    let config = match config::load() {
        Ok(c) => c,
        Err(e) => return record("config", &Err(e)),
    };
    prune_output();
    let tag_names: Vec<&str> = config.tags.keys().map(String::as_str).collect();
    let mut calls = find(reply, &tag_names);
    std::thread::scope(|scope| {
        for (name, tag) in &config.tags {
            let (mine, rest): (Vec<Call>, Vec<Call>) = calls.into_iter().partition(|c| &c.name == name);
            calls = rest;
            let calls = mine;
            let max = tag.max_per_reply.unwrap_or(DEFAULT_MAX_PER_REPLY);
            if calls.is_empty() {
                continue;
            }
            scope.spawn(move || {
                let one = |i, call| run(tag, call, i, project).and_then(|paths| show(paths, call, project));
                let mut result = std::thread::scope(|s| {
                    let runs: Vec<_> =
                        calls.iter().take(max).enumerate().map(|(i, call)| s.spawn(move || one(i, call))).collect();
                    runs.into_iter().map(|r| r.join().expect("tag thread panicked")).collect::<Result<Vec<_>>>()
                });
                if result.is_ok() && calls.len() > max {
                    result = Err(anyhow::anyhow!("skipped {} beyond max_per_reply = {max}", calls.len() - max));
                }
                record(name, &result.map(|_| ()));
            });
        }
        if let Some(tts) = config.tts.as_ref().filter(|_| !speak::muted()) {
            record("speak", &speak::reply(tts, reply));
        }
    });
}

/// Runs the tag's program with the text on stdin; returns the existing files it printed.
fn run(tag: &Tag, call: &Call, index: usize, project: &Path) -> Result<Vec<PathBuf>> {
    let (program, args) = tag.run.split_first().context("`run` is empty")?;
    let out = state_dir().join("out").join(format!("{}-{}-{index}", call.name, now_millis()));
    fs::create_dir_all(&out)?;
    let mut cmd = Command::new(program);
    cmd.args(args)
        .current_dir(project)
        .env("LIGHTBOX_TAG", &call.name)
        .env("LIGHTBOX_PROJECT", project)
        .env("LIGHTBOX_OUT", &out);
    for (key, value) in &call.attrs {
        cmd.env(format!("LIGHTBOX_ATTR_{}", key.to_ascii_uppercase().replace('-', "_")), value);
    }
    let timeout = Duration::from_secs(tag.timeout.unwrap_or(DEFAULT_TIMEOUT));
    let printed = output(cmd, &call.text, timeout).with_context(|| program.clone())?;
    Ok(printed.lines().filter(|l| !l.trim().is_empty()).map(|l| resolve(project, l)).filter(|p| p.is_file()).collect())
}

/// Runs `cmd` with `input` on stdin and returns what it printed by the time it exited.
fn output(mut cmd: Command, input: &str, timeout: Duration) -> Result<String> {
    cmd.stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::piped());
    // Its own process group, so a timeout ends the helpers it started too.
    #[cfg(unix)]
    std::os::unix::process::CommandExt::process_group(&mut cmd, 0);
    let mut child = cmd.spawn()?;
    let (mut stdin, stdout, stderr) =
        (child.stdin.take().unwrap(), child.stdout.take().unwrap(), child.stderr.take().unwrap());
    let text = input.to_string();
    std::thread::spawn(move || stdin.write_all(text.as_bytes()));
    let (stdout, stderr) = (chunks_of(stdout), chunks_of(stderr));
    let deadline = Instant::now() + timeout;
    let status = loop {
        if let Some(status) = child.try_wait()? {
            break status;
        }
        if Instant::now() > deadline {
            kill_group(&mut child);
            bail!("timed out after {}s", timeout.as_secs());
        }
        std::thread::sleep(Duration::from_millis(100));
    };
    if !status.success() {
        let err = received(&stderr);
        let tail: Vec<&str> = err.trim().lines().rev().take(3).collect();
        let code = status.code().map_or_else(|| status.to_string(), |c| format!("code {c}"));
        bail!("exited with {code}: {}", tail.into_iter().rev().collect::<Vec<_>>().join(" / "));
    }
    Ok(received(&stdout))
}

fn kill_group(child: &mut Child) {
    // SAFETY: signals the process group `child` was started to lead.
    #[cfg(unix)]
    unsafe {
        libc::kill(-(child.id() as libc::pid_t), libc::SIGKILL);
    }
    let _ = child.kill();
    let _ = child.wait();
}

fn chunks_of(mut pipe: impl Read + Send + 'static) -> Receiver<Vec<u8>> {
    let (tx, rx) = channel();
    std::thread::spawn(move || {
        let mut buf = [0; 8192];
        while let Ok(n @ 1..) = pipe.read(&mut buf) {
            if tx.send(buf[..n].to_vec()).is_err() {
                break;
            }
        }
    });
    rx
}

/// Everything an exited program wrote. A helper left in the background can hold the pipe open, so the
/// end of the pipe is waited for only briefly.
fn received(pipe: &Receiver<Vec<u8>>) -> String {
    let until = Instant::now() + Duration::from_millis(500);
    let mut bytes = Vec::new();
    while let Ok(chunk) = pipe.recv_timeout(until.saturating_duration_since(Instant::now())) {
        bytes.extend(chunk);
    }
    String::from_utf8_lossy(&bytes).into_owned()
}

/// Queues the media among `paths` as one set, noted with the tag's text.
fn show(paths: Vec<PathBuf>, call: &Call, project: &Path) -> Result<()> {
    let source = format!("tag:{}", call.name);
    let items: Vec<Item> = paths
        .into_iter()
        .filter_map(|p| {
            let mut it = Item::new(kind_for_path(&p)?, vec![p], &source);
            it.note = Some(call.text.clone());
            Some(it)
        })
        .collect();
    if !items.is_empty() {
        queue::push(&items, project)?;
        launch::ensure_pane(project, launch::Trigger::Media);
    }
    Ok(())
}

fn prune_output() {
    let Ok(dirs) = fs::read_dir(state_dir().join("out")) else { return };
    for dir in dirs.flatten() {
        if dir.metadata().and_then(|m| m.modified()).is_ok_and(|t| t.elapsed().unwrap_or_default() > KEEP_OUTPUT) {
            let _ = fs::remove_dir_all(dir.path());
        }
    }
}

fn errors_dir() -> PathBuf {
    state_dir().join("errors")
}

/// Keeps the last background failure of `what` for `doctor`; a success clears it.
pub fn record(what: &str, result: &Result<()>) {
    let path = errors_dir().join(what);
    match result {
        Ok(()) => {
            let _ = fs::remove_file(path);
        }
        Err(e) => {
            let _ = fs::create_dir_all(errors_dir());
            let _ = fs::write(path, format!("{e:#}"));
        }
    }
}

/// Last background failures, by what failed.
pub fn errors() -> Vec<(String, String)> {
    let Ok(entries) = fs::read_dir(errors_dir()) else { return Vec::new() };
    let mut errors: Vec<(String, String)> = entries
        .flatten()
        .filter_map(|e| Some((e.file_name().into_string().ok()?, fs::read_to_string(e.path()).ok()?)))
        .collect();
    errors.sort();
    errors
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn finds_configured_tags_outside_code() {
        let reply = "Here. <imagine size=\"1024x768\" style='ink'>a cat\nreviewing code</imagine>\n\
                     `<imagine>quoted</imagine>` <other>x</other> <imagine></imagine> <imagine>run `ls`</imagine>\n\
                     <imagine>unclosed\n1. ```\n<imagine>example</imagine>\n```";
        let calls = find(reply, &["imagine"]);
        assert_eq!(calls.len(), 2);
        assert_eq!(calls[1].text, "run `ls`");
        assert_eq!(calls[0].text, "a cat\nreviewing code");
        assert_eq!((calls[0].attr("size"), calls[0].attr("style")), (Some("1024x768"), Some("ink")));
    }

    #[cfg(unix)]
    #[test]
    fn background_helpers_hold_nothing_up() {
        let sh = |script: &str, timeout| {
            let mut cmd = Command::new("sh");
            cmd.args(["-c", script]);
            output(cmd, "in", timeout)
        };
        let started = Instant::now();
        assert_eq!(sh("sleep 5 & cat; echo /a.png", Duration::from_secs(4)).unwrap(), "in/a.png\n");
        assert!(sh("sleep 5; echo late", Duration::from_millis(200)).unwrap_err().to_string().contains("timed out"));
        assert!(started.elapsed() < Duration::from_secs(3));
    }

    #[test]
    fn tag_names() {
        assert!(valid_name("imagine") && valid_name("gen-2"));
        assert!(!valid_name("Imagine") && !valid_name("2gen") && !valid_name("a_b") && !valid_name(""));
    }
}
