use std::path::{Path, PathBuf};
use std::sync::LazyLock;

use percent_encoding::percent_decode_str;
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

/// The enclosing git repository, else the folder Claude Code started in, else `dir` itself, so an agent's
/// `cd` into a subfolder stays in one project.
pub fn project_root(dir: &Path) -> PathBuf {
    let repo = dir.ancestors().find(|d| d.join(".git").exists()).map(Path::to_path_buf);
    repo.or_else(|| started_in().filter(|s| dir.starts_with(s))).unwrap_or_else(|| dir.to_path_buf())
}

/// Where the Claude Code session began, which it tells its hooks.
fn started_in() -> Option<PathBuf> {
    std::env::var_os("CLAUDE_PROJECT_DIR").map(PathBuf::from).filter(|p| p.is_absolute())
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
        "wav" | "mp3" | "flac" | "ogg" | "oga" | "m4a" | "aac" | "opus" | "weba" => Some(Kind::Audio),
        "mp4" | "m4v" | "mov" | "webm" | "mkv" | "avi" => Some(Kind::Video),
        _ => None,
    }
}

/// The file `raw` names, as a path or a `file://` URL, percent-encoded or not.
pub fn resolve(base: &Path, raw: &str) -> PathBuf {
    let raw = raw.trim();
    let plain = match raw.strip_prefix("file://") {
        // `file:///C:/x.png`
        Some(p) if cfg!(windows) => p.trim_start_matches('/'),
        Some(p) => p,
        None => raw,
    };
    let find = |raw: &str| bases(base).iter().map(|b| b.join(expand_home(raw))).find(|p| p.exists());
    find(plain)
        .or_else(|| find(&percent_decode_str(plain).decode_utf8_lossy()))
        .unwrap_or_else(|| base.join(expand_home(plain)))
}

fn expand_home(raw: &str) -> PathBuf {
    raw.strip_prefix("~/").and_then(|rest| Some(home_dir()?.join(rest))).unwrap_or_else(|| raw.into())
}

/// Folders a relative path may start from: `base`, then each one above it up to the project's, since
/// agents `cd` into subfolders and go on naming files from where they started.
fn bases(base: &Path) -> Vec<PathBuf> {
    let root = project_root(base);
    let up = base.ancestors().take_while(|d| d.starts_with(&root)).map(Path::to_path_buf);
    up.chain(started_in()).collect()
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
            let hits = bases(base).iter().map(|b| glob_files(&b.join(expand_home(r.trim())))).find(|h| !h.is_empty());
            paths.extend(hits.unwrap_or_default());
        } else {
            paths.push(p);
        }
    }
    paths
}

/// The files matching `pattern`, sorted. Its existing folders are taken literally.
fn glob_files(pattern: &Path) -> Vec<PathBuf> {
    let root = pattern.ancestors().find(|a| a.is_dir()).unwrap_or(Path::new(""));
    let rest = pattern.strip_prefix(root).unwrap_or(pattern);
    let pattern = Path::new(&glob::Pattern::escape(&root.to_string_lossy())).join(rest);
    let found = glob::glob(&pattern.to_string_lossy()).into_iter().flatten().flatten();
    let mut files: Vec<_> = found.filter(|p| p.is_file()).collect();
    files.sort();
    files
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
/// Looser than CommonMark, as agents are: paths may hold spaces and one level of parentheses, and titles
/// may hold unescaped quotes.
static MD_IMAGE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r#"(?x)
        !\[ (?<alt> (?: \\. | \[[^\[\]]*\] | [^\[\]\\] )* ) \]
        \( \s*
        (?: <(?<quoted>[^<>\n]+)> | (?<bare> (?: \([^()\n]*\) | [^()<>"\n] )+? ) )
        (?: \s+ (?: "(?<double> (?: [^\n] | \n[^\n] )*? )" | '(?<single> (?: [^\n] | \n[^\n] )*? )' ) )?
        \s* \)"#,
    )
    .unwrap()
});
// A kind has at least two letters: `C:` starts a Windows path.
static KIND: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^(\w{2,})\s*:").unwrap());
static DIRECTIVE: LazyLock<Regex> = LazyLock::new(|| {
    const TIME: &str = r"(?:\s*@\s*([\d:.]+)s?)?";
    Regex::new(&format!(r#"^(.*?[^|\s]){TIME}(?:\s+"(.*)")?{TIME}$"#)).unwrap()
});
static LIST_MARKER: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^(?:[\s>]*(?:[-*+]|\d{1,9}[.)])[ \t]+)+").unwrap());

/// The reply with its code blanked out, since markup there is quoted rather than meant, and the bodies of
/// its ```review blocks. Blanks are as long as the code, so a match sits at the same place in the reply.
pub fn mask_code(text: &str) -> (String, Vec<String>) {
    let (mut masked, mut reviews) = (String::with_capacity(text.len()), Vec::new());
    let mut lines = text.split_inclusive('\n');
    while let Some(line) = lines.next() {
        let content = LIST_MARKER.find(line).map_or(line, |m| &line[m.end()..]);
        let Some((open, info)) = fence(content) else {
            masked.push_str(line);
            continue;
        };
        masked.push_str(&blank(line));
        let mut body = String::new();
        for line in lines.by_ref() {
            masked.push_str(&blank(line));
            // As in CommonMark, only a fence at least as long closes one, so a longer one can quote a shorter.
            if fence(line).is_some_and(|(run, rest)| rest.is_empty() && run.starts_with(open)) {
                break;
            }
            body.push_str(line);
        }
        if info == "review" {
            reviews.push(body);
        }
    }
    (mask_code_spans(&masked), reviews)
}

/// As many bytes of spaces, keeping line breaks.
fn blank(text: &str) -> String {
    text.bytes().map(|b| if b == b'\n' { '\n' } else { ' ' }).collect()
}

/// The run of backticks or tildes that makes `line` a code fence, and the text after it.
fn fence(line: &str) -> Option<(&str, &str)> {
    let line = line.trim_start_matches([' ', '\t', '>']);
    let mark = line.chars().next().filter(|c| matches!(c, '`' | '~'))?;
    let (run, info) = line.split_at(line.len() - line.trim_start_matches(mark).len());
    let inline = mark == '`' && info.contains('`');
    (run.len() >= 3 && !inline).then(|| (run, info.trim()))
}

/// Blanks inline code: a run of backticks up to the next run of the same length in its paragraph.
fn mask_code_spans(text: &str) -> String {
    let (mut out, mut rest) = (String::with_capacity(text.len()), text);
    while let Some(open) = BACKTICKS.find(rest) {
        out.push_str(&rest[..open.start()]);
        let paragraph = rest[open.end()..].split("\n\n").next().unwrap_or_default();
        let close = BACKTICKS.find_iter(paragraph).find(|m| m.len() == open.len());
        let end = open.end() + close.map_or(0, |m| m.end());
        match close {
            Some(_) => out.push_str(&blank(&rest[open.start()..end])),
            None => out.push_str(open.as_str()),
        }
        rest = &rest[end..];
    }
    out + rest
}

/// Extracts media items from agent output: ```review blocks and markdown images of local files.
/// In a block, any line that isn't media becomes the note of the media line above it.
pub fn parse_markup(text: &str, base: &Path, source: &str) -> Vec<Item> {
    let mut items: Vec<Item> = Vec::new();
    let (masked, reviews) = mask_code(text);
    for block in &reviews {
        let start = items.len();
        for line in block.lines() {
            // `  Image: the header is aligned` under an item is prose about it.
            let is_note = |it: &Item| {
                items.len() > start && line.starts_with([' ', '\t']) && !it.paths.iter().any(|p| p.exists())
            };
            if let Some(it) = parse_directive(line, base, source).filter(|it| !is_note(it)) {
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
    for m in MD_IMAGE.captures_iter(&masked) {
        let raw = m.name("quoted").or(m.name("bare")).unwrap().as_str();
        if raw.contains("://") && !raw.starts_with("file://") || raw.starts_with("data:") {
            continue;
        }
        let path = resolve(base, raw);
        let Some(kind) = kind_for_path(&path) else { continue };
        if !path.is_file() {
            continue;
        }
        let mut it = Item::new(kind, vec![path], source);
        // From the reply itself, so code in them survives.
        let words = |m: regex::Match| text[m.range()].trim().replace("\\\"", "\"");
        it.title = m.name("alt").map(words).filter(|t| !t.is_empty());
        it.note = m.name("double").or(m.name("single")).map(words);
        items.push(it);
    }
    items
}

fn parse_directive(line: &str, base: &Path, source: &str) -> Option<Item> {
    let line = line.trim();
    let line = LIST_MARKER.find(line).map_or(line, |m| &line[m.end()..]);
    let prefix = KIND.captures(line).filter(|_| !line.starts_with("file://"));
    let rest = line[prefix.as_ref().map_or(0, |c| c[0].len())..].trim();
    let kind = match prefix.map(|c| c[1].to_ascii_lowercase()).as_deref() {
        None => None,
        Some("image" | "img" | "gif") => Some(Kind::Image),
        Some("audio" | "sound") => Some(Kind::Audio),
        Some("video") => Some(Kind::Video),
        Some("compare" | "diff") => Some(Kind::Compare),
        Some("gallery" | "grid") => Some(Kind::Gallery),
        Some(_) => return None,
    };
    let c = DIRECTIVE.captures(rest)?;
    let paths = c[1].split('|').map(|s| s.trim().trim_matches(['"', '`']).to_string());
    let raw: Vec<String> = paths.filter(|s| !s.is_empty()).collect();
    let mut item = from_paths(kind, &raw, base, source)?;
    // Without a `kind:` prefix only existing files count, so prose mentioning a file stays a note.
    if kind.is_none() && !item.paths.iter().all(|p| p.is_file()) {
        return None;
    }
    item.at = c.get(2).or(c.get(4)).and_then(|m| parse_time(m.as_str()));
    item.title = c.get(3).map(|m| m.as_str().to_string());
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
            "1. ```md\n   ![x](a.png)\n   ```",
        ];
        let d = fixture();
        for text in quoted {
            assert!(parse_markup(text, &d.0, "t").is_empty(), "{text}");
        }
        let meant = "```sh\nls\n```\nit`s ![x](a.png)\n\n~~~\ncode\n~~~\n```inline``` ![y](b.png)";
        assert_eq!(parse_markup(meant, &d.0, "t").len(), 2);
    }

    #[test]
    fn loosely_written_markup_is_understood() {
        let d = fixture();
        for f in ["my shot.png", "shot(1).png", "截图.png"] {
            d.touch(f);
        }
        let one = |text: &str| {
            let mut items = parse_markup(text, &d.0, "t");
            assert_eq!(items.len(), 1, "{text}");
            let it = items.remove(0);
            (file_name(&it.paths[0]), it.title, it.note, it.at)
        };
        let file = |f: &str| format!("file://{}/{f}", d.0.display());
        for (text, name) in [
            ("![](my%20shot.png)", "my shot.png"),
            ("![](my shot.png)", "my shot.png"),
            ("![](shot(1).png)", "shot(1).png"),
            ("![](%E6%88%AA%E5%9B%BE.png)", "截图.png"),
            (&format!("![]({})", file("my%20shot.png")), "my shot.png"),
            (&format!("```review\n{}\n```", file("a.png")), "a.png"),
            ("```review\nimage: \"my shot.png\"\n```", "my shot.png"),
            ("1. ```sh\n   ls\n   ```\n![](a.png)", "a.png"),
            ("- ```review\n  image: a.png\n  ```", "a.png"),
            ("```review\n- image: `a.png`\n```", "a.png"),
        ] {
            assert_eq!(one(text).0, name, "{text}");
        }
        let s = |t: &str| Some(t.to_string());
        let (_, title, note, _) = one(r#"![app/[slug] page](a.png "the "Save" button, run `make`")"#);
        assert_eq!((title, note), (s("app/[slug] page"), s(r#"the "Save" button, run `make`"#)));
        assert_eq!(one("![x](a.png 'it moved')").2, s("it moved"));
        assert_eq!(one("```review\nvideo: demo.mp4 \"The \"new\" one\" @ 0:04\n```").1, s("The \"new\" one"));
        assert_eq!(one("```review\nvideo: demo.mp4 \"T\" @ 0:04\n```").3, Some(4.0));
        assert_eq!(
            one("```review\nimage: a.png\n  Image: aligned now.\n  Done.\n```").2,
            s("Image: aligned now.\nDone.")
        );
        let pair = parse_markup("```review\ncompare: \"my shot.png\" | \"a.png\" \"T\"\n```", &d.0, "t");
        assert_eq!((pair[0].paths.len(), pair[0].title.as_deref()), (2, Some("T")));
    }

    #[test]
    fn paths_may_start_from_the_project() {
        let d = fixture();
        d.touch(".git/HEAD");
        d.touch("web/src/z.png");
        let from = d.0.join("web/src");
        let text = "![](icons/x.png) ![](z.png)\n```review\ngallery: icons/*\n```";
        let items = parse_markup(text, &from, "t");
        assert_eq!(items.iter().map(|i| i.paths.len()).collect::<Vec<_>>(), [2, 1, 1]);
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
