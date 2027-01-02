mod config;
mod doctor;
mod feedback;
mod hook;
mod item;
mod launch;
mod pane;
mod queue;
mod setup;
mod speak;
mod tags;
mod wt;

use std::io::{IsTerminal, Read};
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};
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
        /// Exit when this process (the agent's terminal session) ends.
        #[arg(long, hide = true)]
        watch: Option<u32>,
    },
    /// Show files as a set, one item each; kinds are inferred from extensions.
    Show(ShowArgs),
    /// Show one image or animated GIF.
    Image(ShowArgs),
    /// Show audio with waveform and playback.
    Audio(ShowArgs),
    /// Show video with filmstrip and playback (needs ffmpeg).
    Video(ShowArgs),
    /// Compare two images or videos: side-by-side, one at a time and pixel diff.
    Compare(ShowArgs),
    /// Show many images or videos as a grid; globs allowed.
    Gallery(ShowArgs),
    /// Extract ```review blocks and ![](media) links from text (a file, or stdin), and say its <speak> blocks.
    Parse {
        file: Option<String>,
        /// Print the parsed items as JSON instead of queueing them.
        #[arg(long)]
        print: bool,
    },
    /// Agent hooks: `claude` (Stop) and `pi` read a reply on stdin, `codex` (notify) takes it as an argument,
    /// `prompt` runs as the user submits a prompt and prints their pending feedback.
    #[command(hide = true)]
    Hook { host: String, payload: Option<String> },
    /// Open this project's pane next to the current terminal.
    Open,
    /// Connect Claude Code, Codex and pi: hooks, the pi extension, and agent instructions.
    Setup {
        /// Remove everything setup added.
        #[arg(long)]
        uninstall: bool,
        /// Apply without asking.
        #[arg(short, long)]
        yes: bool,
        /// Print the manual steps instead of changing anything.
        #[arg(long, conflicts_with_all = ["uninstall", "yes"])]
        print: bool,
    },
    /// Check agents, media tools, terminal support and this project's pane.
    Doctor,
    /// Print the user's review feedback the agent hasn't seen yet.
    Feedback,
    /// Say text aloud through the speech endpoint in config.toml (text from stdin when omitted).
    Speak {
        text: Option<String>,
        /// Voice for this text instead of the configured one.
        #[arg(long)]
        voice: Option<String>,
        /// Say only the <speak> blocks of an agent reply.
        #[arg(long)]
        reply: bool,
        /// Stop speaking.
        #[arg(long, conflicts_with_all = ["text", "voice", "reply"])]
        stop: bool,
    },
    /// Background work for a reply: its tags and speech, read from stdin.
    #[command(hide = true)]
    Act { project: PathBuf },
    /// Opens the pane in an agent's Windows Terminal tab once that is in front.
    #[command(hide = true)]
    SplitTab {
        project: PathBuf,
        tty: PathBuf,
        leader: u32,
        #[arg(long)]
        front_if_lost: bool,
    },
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
    let cli = Cli::parse();
    // Output piped into `head` or `grep -q` ends quietly instead of panicking. Not where lightbox
    // feeds other programs (audio players, tag scripts): one exiting early must be an error, not fatal.
    #[cfg(unix)]
    if !matches!(cli.cmd, Cmd::Pane { .. } | Cmd::Speak { .. } | Cmd::Act { .. }) {
        // SAFETY: restoring the default disposition before any other thread exists.
        unsafe { libc::signal(libc::SIGPIPE, libc::SIG_DFL) };
    }
    let cwd = std::env::current_dir()?;
    let project = item::project_root(&cwd);
    match cli.cmd {
        Cmd::Pane { project: chosen, all, watch } => {
            let project = match chosen {
                // Spelled the way other commands spell it, so the pane finds their items.
                Some(p) if p.is_relative() => {
                    std::env::set_current_dir(&p).with_context(|| format!("open {}", p.display()))?;
                    item::project_root(&std::env::current_dir()?)
                }
                Some(p) => item::project_root(&p.components().collect::<PathBuf>()),
                None => project,
            };
            let scope = if all { queue::Scope::All } else { queue::Scope::Project(project) };
            // A pane that dies with an error leaves the terminal asking to restart it; say why, then exit cleanly.
            if let Err(e) = pane::run(scope, watch) {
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
                return Ok(());
            }
            let acted = tags::in_background(&text, &project);
            if items.is_empty() && acted {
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
            let reply = match host.as_str() {
                "prompt" => {
                    if let Ok(cwd) = hook::prompt() {
                        let project = item::project_root(&cwd);
                        launch::ensure_pane(&project, launch::Trigger::Prompt);
                        print_feedback(&project, false);
                    }
                    return Ok(());
                }
                "claude" | "pi" => hook::stdin(),
                "codex" => hook::codex(payload.as_deref().unwrap_or("{}")),
                other => bail!("unknown host {other}; expected claude, codex, pi or prompt"),
            };
            let done = reply.and_then(|(text, cwd)| {
                let project = item::project_root(&cwd);
                tags::in_background(&text, &project);
                // Replies can quote examples or mention files that don't exist; only real media is shown.
                let mut items = item::parse_markup(&text, &cwd, &host);
                for it in items.iter_mut().filter(|it| it.kind == Kind::Gallery) {
                    it.paths.retain(|p| p.is_file());
                }
                items.retain(|it| !it.paths.is_empty() && it.paths.iter().all(|p| p.is_file()));
                deliver(&items, &project, false)?;
                // Codex has no hook for the next prompt, where panes wait to open in some terminals.
                if host == "codex" {
                    launch::ensure_pane(&project, launch::Trigger::TurnEnd);
                }
                Ok(())
            });
            if let Err(e) = done {
                eprintln!("lightbox: {e:#}");
            }
            Ok(())
        }
        Cmd::Open => {
            println!("{}", launch::ensure_pane(&project, launch::Trigger::User).describe());
            Ok(())
        }
        Cmd::Setup { print: true, .. } => {
            print!("{}", setup::print_text());
            Ok(())
        }
        Cmd::Setup { uninstall, yes, .. } => setup::run(uninstall, yes),
        Cmd::Doctor => {
            doctor::run(&project);
            Ok(())
        }
        Cmd::Feedback => {
            print_feedback(&project, true);
            Ok(())
        }
        Cmd::Speak { stop: true, .. } => {
            speak::stop();
            Ok(())
        }
        Cmd::Speak { text, voice, reply, .. } => {
            let text = match text {
                Some(t) => t,
                None => {
                    let mut s = String::new();
                    std::io::stdin().read_to_string(&mut s)?;
                    s
                }
            };
            speak::run(&text, voice, reply)
        }
        Cmd::Act { project } => {
            let mut reply = String::new();
            std::io::stdin().read_to_string(&mut reply)?;
            tags::act(&reply, &project);
            Ok(())
        }
        Cmd::Clear => queue::clear(),
        Cmd::SplitTab { project, tty, leader, front_if_lost } => {
            tags::record("pane", &wt::split_tab(&project, &launch::Session { tty, leader }, front_if_lost));
            Ok(())
        }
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
    let state = launch::ensure_pane(project, launch::Trigger::Media);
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

fn print_feedback(project: &Path, say_none: bool) {
    let pending = feedback::take_pending(project);
    if !pending.is_empty() {
        print!("{}", feedback::format(&pending, project));
    } else if say_none {
        println!("No new feedback.");
    }
}
