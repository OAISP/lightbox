mod hook;
mod item;
mod launch;
mod pane;
mod queue;

use std::io::{IsTerminal, Read};
use std::path::{Path, PathBuf};

use anyhow::{Result, bail};
use clap::{Parser, Subcommand};

use item::{Item, Kind};

/// Native terminal review pane for media produced by coding agents.
#[derive(Parser)]
#[command(version, about)]
struct Cli {
    #[command(subcommand)]
    cmd: Cmd,
}

#[derive(Subcommand)]
enum Cmd {
    /// Run the review pane for this project (every other command feeds it).
    Pane {
        /// Project root to show; defaults to the enclosing git repo of the current directory.
        #[arg(long)]
        project: Option<PathBuf>,
        /// Show items from every project.
        #[arg(long, conflicts_with = "project")]
        all: bool,
    },
    /// Show files as a set, one item each; kinds are inferred from extensions.
    Show(ShowArgs),
    /// Show one image or animated GIF.
    Image(ShowArgs),
    /// Show audio with waveform and playback.
    Audio(ShowArgs),
    /// Show video with filmstrip and playback (needs ffmpeg).
    Video(ShowArgs),
    /// Compare two images: side-by-side, swipe and pixel diff.
    Compare(ShowArgs),
    /// Show many images as a grid; globs allowed.
    Gallery(ShowArgs),
    /// Extract ```review blocks and ![](media) links from text (a file, or stdin).
    Parse {
        file: Option<String>,
        /// Print the parsed items as JSON instead of queueing them.
        #[arg(long)]
        print: bool,
    },
    /// Host hook adapters: `claude` (Stop hook, stdin) or `codex` (notify, JSON argument).
    Hook { host: String, payload: Option<String> },
    /// Open a pane next to this terminal, if the terminal can split.
    Open,
    /// Print setup snippets for Claude Code and Codex.
    Setup,
    /// Show whether this project's pane is running and what it detected.
    Status,
    /// Empty the queue.
    Clear,
}

#[derive(clap::Args)]
struct ShowArgs {
    #[arg(required = true)]
    paths: Vec<String>,
    #[arg(short, long)]
    title: Option<String>,
    /// What the user should notice.
    #[arg(short, long)]
    note: Option<String>,
    /// Start position for audio/video, e.g. 1:23.
    #[arg(long)]
    at: Option<String>,
}

fn main() -> Result<()> {
    let cwd = std::env::current_dir()?;
    let project = item::project_root(&cwd);
    match Cli::parse().cmd {
        Cmd::Pane { project: chosen, all } => {
            let scope = if all { queue::Scope::All } else { queue::Scope::Project(chosen.unwrap_or(project)) };
            // A pane that dies with an error leaves the terminal asking to restart it; say why, then exit cleanly.
            if let Err(e) = pane::run(scope) {
                eprintln!("lightbox pane stopped: {e:#}\npress Enter to close");
                let _ = std::io::stdin().read_line(&mut String::new());
            }
            Ok(())
        }
        Cmd::Show(a) => show(None, a, &cwd, &project),
        Cmd::Image(a) => show(Some(Kind::Image), a, &cwd, &project),
        Cmd::Audio(a) => show(Some(Kind::Audio), a, &cwd, &project),
        Cmd::Video(a) => show(Some(Kind::Video), a, &cwd, &project),
        Cmd::Compare(a) => show(Some(Kind::Compare), a, &cwd, &project),
        Cmd::Gallery(a) => show(Some(Kind::Gallery), a, &cwd, &project),
        Cmd::Parse { file, print } => {
            let text = match file.as_deref() {
                None | Some("-") => {
                    let mut s = String::new();
                    std::io::stdin().read_to_string(&mut s)?;
                    s
                }
                Some(f) => std::fs::read_to_string(f)?,
            };
            let items = item::parse_markup(&text, &cwd, "parse");
            if print {
                println!("{}", serde_json::to_string_pretty(&items)?);
                Ok(())
            } else if items.is_empty() {
                bail!("no media found: expected a ```review block or ![label](path) to an existing file")
            } else {
                ensure_exist(&items)?;
                deliver(&items, &project, true)
            }
        }
        Cmd::Hook { host, payload } => {
            // Hooks must never fail the host's turn, so errors are reported and swallowed.
            let items = match host.as_str() {
                "claude" => hook::claude(),
                "codex" => hook::codex(payload.as_deref().unwrap_or("{}")),
                other => bail!("unknown host {other}; expected claude or codex"),
            };
            match items {
                // Replies can quote examples or mention files that don't exist; only real media is shown.
                Ok((mut items, cwd)) => {
                    items.retain(|it| it.paths.iter().all(|p| p.is_file()));
                    deliver(&items, &item::project_root(&cwd), false)
                }
                Err(e) => {
                    eprintln!("lightbox: {e:#}");
                    Ok(())
                }
            }
        }
        Cmd::Open => {
            println!("{}", launch::ensure_pane(&project).describe());
            Ok(())
        }
        Cmd::Setup => {
            print!("{}", setup_text());
            Ok(())
        }
        Cmd::Status => {
            let scope = queue::Scope::Project(project.clone());
            let detected = std::fs::read_to_string(scope.file("json")).unwrap_or_else(|_| "{}".into());
            println!(
                "project: {}\npane running: {}\ndetected: {detected}\nstate: {}",
                project.display(),
                queue::pane_alive(&project),
                queue::state_dir().display()
            );
            Ok(())
        }
        Cmd::Clear => queue::clear(),
    }
}

fn show(kind: Option<Kind>, a: ShowArgs, cwd: &Path, project: &Path) -> Result<()> {
    let mut items = match kind {
        Some(Kind::Compare | Kind::Gallery) => item::from_paths(kind, &a.paths, cwd, "cli").into_iter().collect(),
        _ => item::expand(&a.paths, cwd)
            .into_iter()
            .map(|p| kind.or_else(|| item::kind_for_path(&p)).map(|k| Item::new(k, vec![p.clone()], "cli")).ok_or(p))
            .collect::<Result<Vec<_>, _>>()
            .map_err(|p| anyhow::anyhow!("not a media file: {}", p.display()))?,
    };
    if items.is_empty() {
        bail!("nothing to show: empty glob, or compare without exactly two paths");
    }
    ensure_exist(&items)?;
    for it in &mut items {
        it.title.clone_from(&a.title);
        it.note.clone_from(&a.note);
        it.at = a.at.as_deref().and_then(item::parse_time);
    }
    deliver(&items, project, true)
}

fn ensure_exist(items: &[Item]) -> Result<()> {
    let missing: Vec<_> =
        items.iter().flat_map(|i| &i.paths).filter(|p| !p.is_file()).map(|p| p.display().to_string()).collect();
    if !missing.is_empty() {
        bail!("not found: {}", missing.join(", "));
    }
    Ok(())
}

/// Queues a set and reports in one line: agents read this output as tokens.
/// People at a terminal also get clickable links, the last rung of the rendering ladder.
fn deliver(items: &[Item], project: &Path, verbose: bool) -> Result<()> {
    if items.is_empty() {
        return Ok(());
    }
    queue::push(items, project)?;
    let state = launch::ensure_pane(project);
    if verbose {
        let n = items.len();
        println!("queued {n} item{} → {}", if n == 1 { "" } else { "s" }, state.describe());
        if std::io::stdout().is_terminal() {
            let links: Vec<_> = items.iter().flat_map(|it| &it.paths).map(|p| hyperlink(p)).collect();
            println!("{}", links.join("  "));
        }
    }
    Ok(())
}

/// OSC 8 link, clickable in most terminals.
fn hyperlink(p: &Path) -> String {
    let name = item::file_name(p);
    let url = p.to_string_lossy().replace('\\', "/").replace(' ', "%20");
    let url = if url.starts_with('/') { format!("file://{url}") } else { format!("file:///{url}") };
    format!("\x1b]8;;{url}\x1b\\{name}\x1b]8;;\x1b\\")
}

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
"#;

fn setup_text() -> String {
    let exe = std::env::current_exe().map(|p| p.display().to_string()).unwrap_or_else(|_| "lightbox".into());
    format!(
        r#"# Claude Code: ~/.claude/settings.json
{{ "hooks": {{ "Stop": [ {{ "hooks": [ {{ "type": "command", "command": "{exe} hook claude" }} ] }} ] }} }}

# Codex: ~/.codex/config.toml
notify = ["{exe}", "hook", "codex"]

# Add to CLAUDE.md / AGENTS.md
{AGENT_GUIDE}"#
    )
}
