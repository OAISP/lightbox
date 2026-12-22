use std::path::{Path, PathBuf};
use std::sync::LazyLock;

use regex::Regex;
use serde::{Deserialize, Serialize};

#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq, clap::ValueEnum)]
#[serde(rename_all = "lowercase")]
pub enum Kind {
    Image,
    Audio,
    Video,
    Compare,
    Gallery,
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct Item {
    pub kind: Kind,
    pub paths: Vec<PathBuf>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    /// What the agent wants the user to notice.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub note: Option<String>,
    /// Start position in seconds (audio/video).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub at: Option<f64>,
    #[serde(default)]
    pub source: String,
    /// Items queued together share a batch (unix millis), so the pane can present them as a set.
    #[serde(default)]
    pub batch: u64,
    /// Project root the item was queued from; each project gets its own pane.
    #[serde(default, skip_serializing_if = "is_empty_path")]
    pub project: PathBuf,
}

fn is_empty_path(p: &Path) -> bool {
    p.as_os_str().is_empty()
}

/// The enclosing git repository, or `dir` itself, so an agent's `cd` into a subfolder stays in one project.
pub fn project_root(dir: &Path) -> PathBuf {
    dir.ancestors().find(|d| d.join(".git").exists()).unwrap_or(dir).to_path_buf()
}

impl Item {
    pub fn new(kind: Kind, paths: Vec<PathBuf>, source: &str) -> Self {
        Item {
            kind,
            paths,
            title: None,
            note: None,
            at: None,
            source: source.into(),
            batch: 0,
            project: PathBuf::new(),
        }
    }

    pub fn label(&self) -> String {
        if let Some(t) = &self.title {
            return t.clone();
        }
        let names: Vec<_> = self.paths.iter().map(|p| file_name(p)).collect();
        match self.kind {
            Kind::Compare => names.join(" ↔ "),
            Kind::Gallery => format!("{} files", names.len()),
            _ => names.join(", "),
        }
    }
}

pub fn file_name(p: &Path) -> String {
    p.file_name().map_or_else(|| p.display().to_string(), |n| n.to_string_lossy().into_owned())
}

pub fn kind_for_path(p: &Path) -> Option<Kind> {
    let ext = p.extension()?.to_str()?.to_ascii_lowercase();
    match ext.as_str() {
        "png" | "jpg" | "jpeg" | "gif" | "webp" | "bmp" => Some(Kind::Image),
        "wav" | "mp3" | "flac" | "ogg" | "oga" | "m4a" | "aac" | "opus" => Some(Kind::Audio),
        "mp4" | "m4v" | "mov" | "webm" | "mkv" | "avi" => Some(Kind::Video),
        _ => None,
    }
}

pub fn resolve(base: &Path, raw: &str) -> PathBuf {
    let raw = raw.trim();
    let p = match raw.strip_prefix("~/") {
        Some(rest) => home_dir().map_or_else(|| PathBuf::from(raw), |h| h.join(rest)),
        None => PathBuf::from(raw.strip_prefix("file://").unwrap_or(raw)),
    };
    if p.is_absolute() { p } else { base.join(p) }
}

pub fn home_dir() -> Option<PathBuf> {
    std::env::var_os(if cfg!(windows) { "USERPROFILE" } else { "HOME" }).map(PathBuf::from)
}

/// Resolves paths against `base`, expanding globs. Whatever exists as written is taken literally,
/// since folders can be named `[slug]`.
pub fn expand(raw: &[String], base: &Path) -> Vec<PathBuf> {
    let mut paths = Vec::new();
    for r in raw {
        let p = resolve(base, r);
        if r.contains(['*', '?', '[']) && !p.exists() {
            let root = p.ancestors().find(|a| a.is_dir()).unwrap_or(base);
            let pattern =
                Path::new(&glob::Pattern::escape(&root.to_string_lossy())).join(p.strip_prefix(root).unwrap_or(&p));
            let mut hits: Vec<_> = glob::glob(&pattern.to_string_lossy()).into_iter().flatten().flatten().collect();
            hits.sort();
            paths.extend(hits);
        } else {
            paths.push(p);
        }
    }
    paths
}

/// Builds one item from paths, inferring the kind when not given (several files become a gallery).
pub fn from_paths(kind: Option<Kind>, raw: &[String], base: &Path, source: &str) -> Option<Item> {
    let paths = expand(raw, base);
    let kind = kind.or_else(|| match paths.as_slice() {
        [one] => kind_for_path(one),
        [] => None,
        _ => Some(Kind::Gallery),
    })?;
    if paths.is_empty() || (kind == Kind::Compare && paths.len() != 2) {
        return None;
    }
    Some(Item::new(kind, paths, source))
}

static BACKTICKS: LazyLock<Regex> = LazyLock::new(|| Regex::new("`+").unwrap());
static MD_IMAGE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r#"!\[([^\]]*)\]\(\s*(?:<([^>]+)>|([^)\s]+))(?:\s+"([^"]*)")?\s*\)"#).unwrap());
static DIRECTIVE: LazyLock<Regex> =
    // A kind has at least two letters: `C:` starts a Windows path.
    LazyLock::new(|| {
        Regex::new(r#"^\s*(?:(\w{2,})\s*:\s*)?(.*?)\s*(?:@\s*([\d:.]+)s?)?\s*(?:"([^"]*)")?\s*$"#).unwrap()
    });

/// The reply without fenced or inline code, where markup is quoted rather than meant.
pub fn prose(text: &str) -> String {
    strip_code_spans(&split_fences(text).0)
}

/// Splits a reply into the text outside its code fences and the bodies of its ```review blocks.
/// As in CommonMark, only a fence at least as long closes one, so a longer fence can quote a shorter one.
fn split_fences(text: &str) -> (String, Vec<String>) {
    let (mut outside, mut reviews) = (String::new(), Vec::new());
    let mut lines = text.lines();
    while let Some(line) = lines.next() {
        if let Some((open, info)) = fence(line) {
            let closes = |l: &str| fence(l).is_some_and(|(run, rest)| rest.is_empty() && run.starts_with(open));
            let body: Vec<&str> = lines.by_ref().take_while(|l| !closes(l)).collect();
            if info == "review" {
                reviews.push(body.join("\n"));
            }
        } else {
            outside.push_str(line);
        }
        outside.push('\n');
    }
    (outside, reviews)
}

/// The run of backticks or tildes that makes `line` a code fence, and the text after it.
fn fence(line: &str) -> Option<(&str, &str)> {
    let line = line.trim_start_matches([' ', '\t', '>']);
    let mark = line.chars().next().filter(|c| matches!(c, '`' | '~'))?;
    let (run, info) = line.split_at(line.len() - line.trim_start_matches(mark).len());
    let inline = mark == '`' && info.contains('`');
    (run.len() >= 3 && !inline).then(|| (run, info.trim()))
}

/// Drops inline code: a run of backticks up to the next run of the same length in its paragraph.
fn strip_code_spans(text: &str) -> String {
    let (mut out, mut rest) = (String::new(), text);
    while let Some(open) = BACKTICKS.find(rest) {
        out.push_str(&rest[..open.start()]);
        let body = &rest[open.end()..];
        let paragraph = body.split("\n\n").next().unwrap_or_default();
        match BACKTICKS.find_iter(paragraph).find(|m| m.len() == open.len()) {
            Some(close) => rest = &body[close.end()..],
            None => {
                out.push_str(open.as_str());
                rest = body;
            }
        }
    }
    out + rest
}

/// Extracts media items from agent output: ```review blocks and markdown images of local files.
/// In a block, any line that isn't media becomes the note of the media line above it.
pub fn parse_markup(text: &str, base: &Path, source: &str) -> Vec<Item> {
    let mut items: Vec<Item> = Vec::new();
    let (outside, reviews) = split_fences(text);
    for block in &reviews {
        let start = items.len();
        for line in block.lines() {
            if let Some(it) = parse_directive(line, base, source) {
                items.push(it);
            } else if let (Some(last), text) = (items[start..].last_mut(), line.trim())
                && !text.is_empty()
            {
                let note = last.note.get_or_insert_with(String::new);
                if !note.is_empty() {
                    note.push('\n');
                }
                note.push_str(text);
            }
        }
    }
    for m in MD_IMAGE.captures_iter(&strip_code_spans(&outside)) {
        let raw = m.get(2).or(m.get(3)).unwrap().as_str();
        if raw.contains("://") && !raw.starts_with("file://") || raw.starts_with("data:") {
            continue;
        }
        let path = resolve(base, raw);
        let Some(kind) = kind_for_path(&path) else { continue };
        if !path.is_file() {
            continue;
        }
        let mut it = Item::new(kind, vec![path], source);
        it.title = Some(m[1].trim().to_string()).filter(|t| !t.is_empty());
        it.note = m.get(4).map(|n| n.as_str().to_string());
        items.push(it);
    }
    items
}

fn parse_directive(line: &str, base: &Path, source: &str) -> Option<Item> {
    if line.trim().is_empty() {
        return None;
    }
    let c = DIRECTIVE.captures(line)?;
    let kind = match c.get(1).map(|m| m.as_str().to_ascii_lowercase()).as_deref() {
        None => None,
        Some("image" | "img" | "gif") => Some(Kind::Image),
        Some("audio" | "sound") => Some(Kind::Audio),
        Some("video") => Some(Kind::Video),
        Some("compare" | "diff") => Some(Kind::Compare),
        Some("gallery" | "grid") => Some(Kind::Gallery),
        Some(_) => return None,
    };
    let raw: Vec<String> = c[2].split('|').map(|s| s.trim().to_string()).filter(|s| !s.is_empty()).collect();
    let mut item = from_paths(kind, &raw, base, source)?;
    // Without a `kind:` prefix only existing files count, so prose mentioning a file stays a note.
    if kind.is_none() && !item.paths.iter().all(|p| p.is_file()) {
        return None;
    }
    item.at = c.get(3).and_then(|m| parse_time(m.as_str()));
    item.title = c.get(4).map(|m| m.as_str().to_string());
    Some(item)
}

/// Parses `83`, `1:23`, `1:02:03` or `4.5` into seconds.
pub fn parse_time(s: &str) -> Option<f64> {
    s.split(':').try_fold(0.0, |acc, part| part.parse::<f64>().ok().map(|v| acc * 60.0 + v))
}

pub fn fmt_time(secs: f64) -> String {
    let s = secs.max(0.0) as u64;
    if s >= 3600 {
        format!("{}:{:02}:{:02}", s / 3600, s / 60 % 60, s % 60)
    } else {
        format!("{}:{:02}", s / 60, s % 60)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fixture() -> tempdir::Dir {
        let d = tempdir::Dir::new();
        for f in ["a.png", "b.png", "out.wav", "demo.mp4", "icons/x.png", "icons/y.png"] {
            d.touch(f);
        }
        d
    }

    #[test]
    fn review_block_directives() {
        let d = fixture();
        let text = "Done.\n```review\ncompare: a.png | b.png\n  Logo centred.\n  Links wrap at 768px.\nvideo: demo.mp4 @ 1:04\naudio: out.wav \"TTS v2\"\ngallery: icons/*.png\n```\n";
        let items = parse_markup(text, &d.0, "t");
        let kinds: Vec<_> = items.iter().map(|i| i.kind).collect();
        assert_eq!(kinds, [Kind::Compare, Kind::Video, Kind::Audio, Kind::Gallery]);
        assert_eq!(items[0].paths, [d.0.join("a.png"), d.0.join("b.png")]);
        assert_eq!(items[0].note.as_deref(), Some("Logo centred.\nLinks wrap at 768px."));
        assert_eq!(items[1].note, None);
        assert_eq!(items[1].at, Some(64.0));
        assert_eq!(items[2].title.as_deref(), Some("TTS v2"));
        assert_eq!(items[3].paths.len(), 2);
    }

    #[test]
    fn markdown_images_skip_code_remote_and_missing() {
        let d = fixture();
        let text = "![shot](a.png \"after the fix\") ![](https://x.io/b.png) ![gone](nope.png)\n```md\n![ex](b.png)\n```\n![voice](<out.wav>)";
        let items = parse_markup(text, &d.0, "t");
        assert_eq!(items.len(), 2);
        assert_eq!((items[0].kind, items[0].title.as_deref()), (Kind::Image, Some("shot")));
        assert_eq!(items[0].note.as_deref(), Some("after the fix"));
        assert_eq!(items[1].kind, Kind::Audio);
    }

    #[test]
    fn quoted_markup_is_not_meant() {
        let quoted = [
            "````md\n```review\nimage: a.png\n```\n![x](a.png)\n````",
            "````\n```\n![x](a.png)\n```\n````",
            "~~~\n![x](a.png)\n~~~",
            "> ```\n> ![x](a.png)\n> ```",
            "```\nunclosed ![x](a.png)",
            "``![x](a.png)`` and `` `![x](a.png)` ``",
        ];
        let d = fixture();
        for text in quoted {
            assert!(parse_markup(text, &d.0, "t").is_empty(), "{text}");
        }
        let meant = "```sh\nls\n```\nit`s ![x](a.png)\n\n~~~\ncode\n~~~\n```inline``` ![y](b.png)";
        assert_eq!(parse_markup(meant, &d.0, "t").len(), 2);
    }

    #[test]
    fn existing_paths_are_not_patterns() {
        let d = fixture();
        d.touch("app/[slug]/x.png");
        d.touch("app/[slug]/y.png");
        let count = |raw: &str| expand(&[raw.to_string()], &d.0).len();
        assert_eq!((count("app/[slug]/x.png"), count("app/[slug]/*.png"), count("[ab].png")), (1, 2, 2));
        assert_eq!(expand(&["*.png".to_string()], &d.0.join("app/[slug]")).len(), 2);
        let absolute = format!("```review\n{}\n```", d.0.join("a.png").display());
        assert_eq!(parse_markup(&absolute, &d.0, "t").len(), 1);
    }

    #[test]
    fn compare_needs_two_paths() {
        let d = fixture();
        assert!(parse_markup("```review\ncompare: a.png\n```", &d.0, "t").is_empty());
    }

    #[test]
    fn times() {
        assert_eq!(parse_time("1:02:03"), Some(3723.0));
        assert_eq!(parse_time("4.5"), Some(4.5));
        assert_eq!(fmt_time(65.9), "1:05");
    }

    mod tempdir {
        use std::path::PathBuf;
        pub struct Dir(pub PathBuf);
        impl Dir {
            pub fn new() -> Self {
                let p = std::env::temp_dir().join(format!(
                    "lightbox-test-{}-{:?}",
                    std::process::id(),
                    std::thread::current().id()
                ));
                let _ = std::fs::remove_dir_all(&p);
                std::fs::create_dir_all(&p).unwrap();
                Self(p)
            }
            pub fn touch(&self, rel: &str) {
                let p = self.0.join(rel);
                std::fs::create_dir_all(p.parent().unwrap()).unwrap();
                std::fs::write(p, b"").unwrap();
            }
        }
        impl Drop for Dir {
            fn drop(&mut self) {
                let _ = std::fs::remove_dir_all(&self.0);
            }
        }
    }
}
