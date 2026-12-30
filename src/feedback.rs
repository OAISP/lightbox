//! Verdicts and comments the user leaves in the pane, handed to the agent on its next turn.
//! An append-only log per project plus the byte offset already delivered.

use std::fs::{self, OpenOptions};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};

use anyhow::Result;
use serde::{Deserialize, Serialize};

use crate::item::Item;
use crate::queue::Scope;

#[derive(Serialize, Deserialize, Clone, Copy, PartialEq, Eq, Debug)]
#[serde(rename_all = "lowercase")]
pub enum Verdict {
    Approved,
    Rejected,
    Comment,
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct Feedback {
    pub batch: u64,
    pub paths: Vec<PathBuf>,
    pub label: String,
    pub verdict: Verdict,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub comment: Option<String>,
}

impl Feedback {
    pub fn new(it: &Item, verdict: Verdict, comment: Option<String>) -> Self {
        Feedback { batch: it.batch, paths: it.paths.clone(), label: it.label(), verdict, comment }
    }

    /// The label, and the files where it doesn't name them.
    fn subject(&self, project: &Path) -> String {
        const SHOWN: usize = 6;
        let name = |p: &PathBuf| p.strip_prefix(project).unwrap_or(p).display().to_string();
        let names: Vec<String> = self.paths.iter().take(SHOWN).map(name).collect();
        if names.iter().all(|n| self.label.contains(n)) {
            return self.label.clone();
        }
        let more = match self.paths.len().saturating_sub(SHOWN) {
            0 => String::new(),
            n => format!(" and {n} more"),
        };
        format!("{} ({}{more})", self.label, names.join(", "))
    }

    pub fn is_for(&self, it: &Item) -> bool {
        self.batch == it.batch && self.paths == it.paths
    }
}

fn log(project: &Path) -> PathBuf {
    Scope::Project(project.to_path_buf()).file("feedback")
}

fn offset_file(project: &Path) -> PathBuf {
    Scope::Project(project.to_path_buf()).file("delivered")
}

pub fn record(project: &Path, fb: &Feedback) -> Result<()> {
    let path = log(project);
    if let Some(dir) = path.parent() {
        fs::create_dir_all(dir)?;
    }
    let line = serde_json::to_string(fb)? + "\n";
    OpenOptions::new().create(true).append(true).open(path)?.write_all(line.as_bytes())?;
    Ok(())
}

fn parse(text: &str) -> Vec<Feedback> {
    text.lines().filter_map(|l| serde_json::from_str(l).ok()).collect()
}

pub fn all(project: &Path) -> Vec<Feedback> {
    fs::read_to_string(log(project)).map(|t| parse(&t)).unwrap_or_default()
}

/// Feedback not yet handed to the agent; marks it delivered.
pub fn take_pending(project: &Path) -> Vec<Feedback> {
    let Ok(mut file) = fs::File::open(log(project)) else { return Vec::new() };
    // Agents' hooks can run at the same moment; each entry goes to one of them.
    let _ = file.lock();
    let mut text = String::new();
    if file.read_to_string(&mut text).is_err() {
        return Vec::new();
    }
    let from: usize = fs::read_to_string(offset_file(project)).ok().and_then(|s| s.trim().parse().ok()).unwrap_or(0);
    let from = if from > text.len() { 0 } else { from };
    let _ = fs::write(offset_file(project), text.len().to_string());
    parse(&text[from..])
}

/// Context for the agent's next turn.
pub fn format(items: &[Feedback], project: &Path) -> String {
    let mut out = String::from("The user reviewed media in lightbox since your last turn:\n");
    for fb in items {
        let what = match fb.verdict {
            Verdict::Approved => "approved",
            Verdict::Rejected => "rejected",
            Verdict::Comment => "commented on",
        };
        out.push_str(&format!("- {what} {}", fb.subject(project)));
        if let Some(c) = &fb.comment {
            out.push_str(&format!(": \"{c}\""));
        }
        out.push('\n');
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pending_is_delivered_once() {
        let home = std::env::temp_dir().join(format!("lightbox-fb-{}", std::process::id()));
        // SAFETY: the only test that reads LIGHTBOX_HOME.
        unsafe { std::env::set_var("LIGHTBOX_HOME", &home) };
        let project = Path::new("/p");
        let mut it = Item::new(crate::item::Kind::Image, vec!["/p/a.png".into()], "t");
        it.batch = 7;
        record(project, &Feedback::new(&it, Verdict::Rejected, Some("too dark".into()))).unwrap();
        let first = take_pending(project);
        assert_eq!(
            format(&first, project),
            "The user reviewed media in lightbox since your last turn:\n- rejected a.png: \"too dark\"\n"
        );
        assert!(take_pending(project).is_empty());
        record(project, &Feedback::new(&it, Verdict::Approved, None)).unwrap();
        assert_eq!(take_pending(project).len(), 1);
        assert!(all(project).iter().all(|f| f.is_for(&it)));
        fs::remove_dir_all(home).unwrap();
    }

    #[test]
    fn feedback_names_the_files() {
        let paths = (1..=8).map(|i| format!("/p/shots/{i}.png").into()).collect();
        let fb = Feedback::new(&Item::new(crate::item::Kind::Gallery, paths, "t"), Verdict::Approved, None);
        let files = "shots/1.png, shots/2.png, shots/3.png, shots/4.png, shots/5.png, shots/6.png and 2 more";
        assert_eq!(fb.subject(Path::new("/p")), format!("8 files ({files})"));
    }
}
