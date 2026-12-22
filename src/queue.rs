//! Append-only JSONL spool shared by producers (CLI and hooks) and the pane.
//! A file instead of a socket: identical on every OS, and items survive until a pane opens.

use std::fs::{self, File, OpenOptions};
use std::io::{BufRead, BufReader, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

use anyhow::Result;

use crate::item::{Item, home_dir};

const ALIVE_WINDOW: Duration = Duration::from_secs(3);

pub fn state_dir() -> PathBuf {
    if let Some(d) = std::env::var_os("LIGHTBOX_HOME") {
        return PathBuf::from(d);
    }
    let base = if cfg!(windows) {
        std::env::var_os("LOCALAPPDATA").map(PathBuf::from)
    } else if cfg!(target_os = "macos") {
        home_dir().map(|h| h.join("Library/Application Support"))
    } else {
        std::env::var_os("XDG_STATE_HOME").map(PathBuf::from).or_else(|| home_dir().map(|h| h.join(".local/state")))
    };
    base.unwrap_or_else(std::env::temp_dir).join("lightbox")
}

fn queue_path() -> PathBuf {
    state_dir().join("queue.jsonl")
}

const KEEP: usize = 300;

/// Which pane a file belongs to: one per project, or the `--all` pane.
#[derive(Clone)]
pub enum Scope {
    Project(PathBuf),
    All,
}

impl Scope {
    pub fn includes(&self, it: &Item) -> bool {
        match self {
            Scope::Project(p) => &it.project == p,
            Scope::All => true,
        }
    }

    /// Stable file-name key (FNV-1a of the project path).
    fn key(&self) -> String {
        match self {
            Scope::All => "all".into(),
            Scope::Project(p) => {
                let hash = p
                    .to_string_lossy()
                    .bytes()
                    .fold(0xcbf29ce484222325u64, |h, b| (h ^ b as u64).wrapping_mul(0x100000001b3));
                format!("{hash:016x}")
            }
        }
    }

    pub fn file(&self, ext: &str) -> PathBuf {
        state_dir().join("panes").join(format!("{}.{ext}", self.key()))
    }
}

/// Queues items from `project` as one batch.
pub fn push(items: &[Item], project: &Path) -> Result<()> {
    fs::create_dir_all(state_dir())?;
    let batch = now_millis();
    let mut buf = String::new();
    for it in items {
        buf.push_str(&serde_json::to_string(&Item { batch, project: project.to_path_buf(), ..it.clone() })?);
        buf.push('\n');
    }
    // One write call per batch keeps concurrent producers from interleaving lines.
    OpenOptions::new().create(true).append(true).open(queue_path())?.write_all(buf.as_bytes())?;
    Ok(())
}

/// The batch of `project`'s newest item, if it has any.
pub fn newest_batch(project: &Path) -> Option<u64> {
    let text = fs::read_to_string(queue_path()).ok()?;
    text.lines()
        .filter_map(|l| serde_json::from_str::<Item>(l).ok())
        .filter(|it| it.project == project)
        .map(|it| it.batch)
        .max()
}

pub fn now_millis() -> u64 {
    SystemTime::now().duration_since(SystemTime::UNIX_EPOCH).map_or(0, |d| d.as_millis() as u64)
}

pub fn clear() -> Result<()> {
    match fs::remove_file(queue_path()) {
        Err(e) if e.kind() != std::io::ErrorKind::NotFound => Err(e.into()),
        _ => Ok(()),
    }
}

/// Keeps the spool bounded: past twice `KEEP` lines, rewrites it with the newest `KEEP` items whose files
/// still exist. An item appended during the rewrite can be lost; that window is milliseconds, once in hundreds of items.
pub fn compact() {
    let Ok(text) = fs::read_to_string(queue_path()) else { return };
    let lines: Vec<&str> = text.lines().collect();
    if lines.len() <= 2 * KEEP {
        return;
    }
    let mut kept: Vec<&str> = lines
        .iter()
        .rev()
        .filter(|l| serde_json::from_str::<Item>(l).is_ok_and(|it| it.paths.iter().all(|p| p.exists())))
        .take(KEEP)
        .copied()
        .collect();
    kept.reverse();
    let tmp = queue_path().with_extension("tmp");
    if fs::write(&tmp, kept.join("\n") + "\n").is_ok() {
        let _ = fs::rename(tmp, queue_path());
    }
}

pub fn touch_heartbeat(scope: &Scope) {
    let _ = fs::create_dir_all(state_dir().join("panes"));
    let _ = fs::write(scope.file("alive"), b"");
}

pub fn clear_heartbeat(scope: &Scope) {
    let _ = fs::remove_file(scope.file("alive"));
}

/// True when a pane would show items from `project`: its own pane or an `--all` pane.
pub fn pane_alive(project: &Path) -> bool {
    [Scope::Project(project.to_path_buf()), Scope::All].iter().any(|s| {
        fs::metadata(s.file("alive"))
            .and_then(|m| m.modified())
            .is_ok_and(|t| SystemTime::now().duration_since(t).unwrap_or_default() < ALIVE_WINDOW)
    })
}

/// Tails the spool from a byte offset; tolerant of partial trailing lines and of `clear` and `compact`.
pub struct Reader {
    path: PathBuf,
    offset: u64,
    /// The line that ends at `offset`. When it is no longer there, the spool was rewritten.
    last: String,
    newest: u64,
}

impl Reader {
    /// Reads the whole spool, then tails it.
    pub fn open() -> (Self, Vec<Item>) {
        Self::at(queue_path())
    }

    pub fn at(path: PathBuf) -> (Self, Vec<Item>) {
        let mut r = Reader { path, offset: 0, last: String::new(), newest: 0 };
        let items = r.poll();
        (r, items)
    }

    /// Whether the last line read is still in place; leaves `f` positioned after it.
    fn in_place(&self, f: &mut File) -> bool {
        let mut there = vec![0; self.last.len()];
        f.seek(SeekFrom::Start(self.offset - self.last.len() as u64)).is_ok()
            && f.read_exact(&mut there).is_ok()
            && there == self.last.as_bytes()
    }

    pub fn poll(&mut self) -> Vec<Item> {
        let Ok(mut f) = File::open(&self.path) else { return Vec::new() };
        // After a rewrite, everything is read again but only what is newer counts.
        let mut seen = None;
        if !self.in_place(&mut f) {
            if f.rewind().is_err() {
                return Vec::new();
            }
            (self.offset, self.last) = (0, String::new());
            seen = Some(self.newest);
        }
        let mut items: Vec<Item> = Vec::new();
        let mut reader = BufReader::new(f);
        let mut line = String::new();
        while reader.read_line(&mut line).unwrap_or(0) > 0 {
            if !line.ends_with('\n') {
                break;
            }
            self.offset += line.len() as u64;
            if let Ok(it) = serde_json::from_str::<Item>(line.trim_end())
                && seen.is_none_or(|s| it.batch > s)
            {
                self.newest = self.newest.max(it.batch);
                items.push(it);
            }
            self.last = std::mem::take(&mut line);
        }
        items
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::item::Kind;

    #[test]
    fn reader_follows_a_rewritten_spool() {
        let path = std::env::temp_dir().join(format!("lightbox-queue-{}.jsonl", std::process::id()));
        let line = |batch: u64| {
            let it = Item { batch, ..Item::new(Kind::Image, vec!["/p/a.png".into()], "t") };
            serde_json::to_string(&it).unwrap() + "\n"
        };
        let write = |batches: &[u64]| fs::write(&path, batches.iter().map(|b| line(*b)).collect::<String>()).unwrap();
        let batches = |items: Vec<Item>| items.iter().map(|it| it.batch).collect::<Vec<_>>();

        write(&[11, 12, 13]);
        let (mut r, items) = Reader::at(path.clone());
        assert_eq!(batches(items), [11, 12, 13]);
        // Compacted, with one more: nothing comes twice.
        write(&[12, 13, 14]);
        assert_eq!(batches(r.poll()), [14]);
        // Cleared, then refilled to the same length or past it: nothing is missed.
        write(&[21, 22, 23]);
        assert_eq!(batches(r.poll()), [21, 22, 23]);
        write(&[31, 32, 33, 34, 35]);
        assert_eq!(batches(r.poll()), [31, 32, 33, 34, 35]);
        assert!(r.poll().is_empty());
        fs::remove_file(&path).unwrap();
    }
}
