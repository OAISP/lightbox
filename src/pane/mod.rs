//! The review pane: tails the queue and shows one item at a time.

mod audio;
mod video;
mod visual;

#[cfg(target_os = "linux")]
pub use audio::linux_player;
pub use audio::{Pcm, Stream, decode_bytes};

use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering::Relaxed};
use std::sync::mpsc::{Receiver, TryRecvError, channel};
use std::time::{Duration, Instant};

use anyhow::{Result, anyhow};
use base64::Engine;
use crossterm::event::{self, Event, KeyCode, KeyEventKind, KeyModifiers};
use image::DynamicImage;
use ratatui::backend::Backend;
use ratatui::buffer::Buffer;
use ratatui::layout::{Constraint, Layout, Position, Rect, Size};
use ratatui::style::{Color, Style, Stylize};
use ratatui::text::{Line, Span, Text};
use ratatui::widgets::{Paragraph, Widget};
use ratatui::{DefaultTerminal, Frame};
use ratatui_image::picker::{Picker, ProtocolType};
use ratatui_image::protocol::StatefulProtocol;
use ratatui_image::{FilterType, Resize, ResizeEncodeRender, StatefulImage};

use crate::feedback::{self, Feedback, Verdict};
use crate::item::{Item, Kind, kind_for_path};
use crate::launch::open_external;
use crate::queue;

pub const ACCENT: Color = Color::Rgb(94, 200, 229);
pub const DIM: Color = Color::Gray;
const BACKLOG: usize = 50;
const POLL_EVERY: Duration = Duration::from_millis(250);
const FRAME: Duration = Duration::from_millis(33);
/// How long after an item replaces another a verdict was probably meant for the old one.
const JUST_SWITCHED: Duration = Duration::from_millis(500);

pub type Keys = Vec<(&'static str, &'static str)>;

pub trait ItemView {
    fn render(&mut self, f: &mut Frame, area: Rect);
    /// Returns true when the key was handled.
    fn key(&mut self, _key: KeyCode) -> bool {
        false
    }
    /// Advances animation or playback; returns true when a redraw is needed.
    fn tick(&mut self) -> bool {
        false
    }
    fn info(&self) -> String;
    fn keys(&self) -> Keys;
    /// The file `o` and `y` act on.
    fn path(&self) -> &Path;
    /// Terminal graphics need a full clear on layout changes or stale pixels linger.
    fn has_graphics(&self) -> bool {
        true
    }
    /// Called when the user moves to another item.
    fn leave(&mut self) {}
}

enum Loaded {
    View(Box<dyn ItemView + Send>),
    Audio(audio::Clip, Vec<f32>),
    Video(video::Loaded),
}

/// Does everything slow about showing `item`, up to encoding images for `area`.
fn load(item: &Item, picker: &Picker, area: Size) -> Result<Loaded> {
    let first = item.paths.first().ok_or_else(|| anyhow!("no paths"))?;
    Ok(match item.kind {
        Kind::Image => Loaded::View(visual::view(first.clone(), picker, area)?),
        Kind::Compare => {
            let second = item.paths.get(1).ok_or_else(|| anyhow!("nothing to compare with"))?;
            if item.paths.iter().any(|p| kind_for_path(p) == Some(Kind::Video)) {
                Loaded::Video(video::load_pair([first, second], item.at.unwrap_or(0.0), picker, area)?)
            } else {
                Loaded::View(Box::new(visual::CompareView::open([first.clone(), second.clone()], picker, area)?))
            }
        }
        Kind::Gallery => Loaded::View(Box::new(visual::GalleryView::open(&item.paths, picker, area)?)),
        Kind::Audio => load_audio(first)?,
        Kind::Video => match video::load(first, item.at.unwrap_or(0.0))? {
            Some(v) => Loaded::Video(v),
            None => load_audio(first)?,
        },
    })
}

fn load_audio(path: &Path) -> Result<Loaded> {
    let (clip, peaks) = audio::Clip::scan(path)?;
    Ok(Loaded::Audio(clip, peaks))
}

fn build(item: &Item, loaded: Loaded, picker: &Picker) -> Box<dyn ItemView> {
    let first = item.paths[0].clone();
    match loaded {
        Loaded::View(view) => view,
        Loaded::Audio(clip, peaks) => Box::new(audio::AudioView::new(first, clip, peaks, item.at)),
        Loaded::Video(v) => Box::new(video::VideoView::new(v, item.at.unwrap_or(0.0), picker)),
    }
}

enum Slot {
    Empty,
    Loading(Receiver<Result<Loaded>>),
    Ready(Box<dyn ItemView>),
    Failed(String),
}

struct App {
    picker: Picker,
    scope: queue::Scope,
    help: bool,
    reader: queue::Reader,
    items: Vec<Item>,
    sel: usize,
    follow: bool,
    unseen: usize,
    slot: Slot,
    flash: Option<(String, Instant)>,
    needs_clear: bool,
    /// Cursor while the list is open.
    list: Option<usize>,
    /// Comment being typed.
    input: Option<String>,
    reviews: Vec<Feedback>,
    /// The agent's terminal session; the pane closes when it ends.
    watch: Option<u32>,
    quit_by_user: bool,
    /// When new media last replaced the item on screen.
    switched: Option<Instant>,
    /// The terminal's size.
    screen: Size,
}

pub fn run(scope: queue::Scope, watch: Option<u32>) -> Result<()> {
    // Left to adapt, glibc keeps hundreds of MB of freed image buffers instead of returning them.
    #[cfg(all(target_os = "linux", target_env = "gnu"))]
    unsafe {
        libc::mallopt(libc::M_MMAP_THRESHOLD, 256 << 10);
    }
    let mut terminal = ratatui::init();
    // A crash in a background thread is reported in the pane, so it must not restore the terminal under it.
    let (restore, ui) = (std::panic::take_hook(), std::thread::current().id());
    std::panic::set_hook(Box::new(move |info| {
        if std::thread::current().id() == ui {
            restore(info);
        }
    }));
    // Without it, a pasted line break would submit the comment and the rest would run as keys.
    let _ = crossterm::execute!(std::io::stdout(), event::EnableBracketedPaste);
    // Claim and draw the pane before detection, which waits up to 2 s where the terminal doesn't answer.
    queue::touch_heartbeat(&scope);
    queue::compact();
    let (reader, mut items) = queue::Reader::open();
    items.retain(|it| scope.includes(it));
    items.drain(..items.len().saturating_sub(BACKLOG));
    let reviews = match &scope {
        queue::Scope::Project(p) => feedback::all(p),
        queue::Scope::All => Vec::new(),
    };
    let mut app = App::new(scope, reader, items, reviews, watch);
    if let Some(last) = app.items.len().checked_sub(1) {
        app.sel = app.set_range(last).start;
    }
    terminal.draw(|f| app.draw(f))?;
    app.picker = detect_graphics();
    write_status(&app.picker, &app.scope);
    app.select(app.sel);
    let result = app.run(&mut terminal);
    queue::clear_heartbeat(&app.scope);
    // Remembered so the next prompt doesn't reopen a pane the user closed, until new media arrives.
    if app.quit_by_user && matches!(app.scope, queue::Scope::Project(_)) {
        let _ = std::fs::write(app.scope.file("closed"), queue::now_millis().to_string());
    }
    let _ = crossterm::execute!(std::io::stdout(), event::DisableBracketedPaste);
    ratatui::restore();
    result
}

fn detect_graphics() -> Picker {
    let mut picker = Picker::from_query_stdio().unwrap_or_else(|_| Picker::halfblocks());
    if let Some(p) = std::env::var("LIGHTBOX_PROTOCOL").ok().and_then(|p| parse_protocol(&p)) {
        picker.set_protocol_type(p);
    }
    picker
}

/// Set by SIGTERM so a killed pane restores the screen and exits 0;
/// terminals keep panes whose process dies abnormally.
fn stop_flag() -> std::sync::Arc<std::sync::atomic::AtomicBool> {
    let flag = std::sync::Arc::default();
    #[cfg(unix)]
    {
        use signal_hook::{consts, flag as sig};
        let _ = sig::register(consts::SIGTERM, std::sync::Arc::clone(&flag));
        // SIGHUP means the terminal is gone: nothing to restore, and crossterm busy-loops on a
        // hung-up tty without returning to check the flag, so exit at once.
        let always = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(true));
        let _ = sig::register_conditional_shutdown(consts::SIGHUP, 0, always);
    }
    flag
}

/// Records what detection found, for `lightbox status` and bug reports.
fn write_status(picker: &Picker, scope: &queue::Scope) {
    let font = picker.font_size();
    let status = serde_json::json!({
        "protocol": format!("{:?}", picker.protocol_type()).to_lowercase(),
        "font_px": [font.width, font.height],
        "tmux": picker.tmux_detected(),
        "term": std::env::var("TERM").unwrap_or_default(),
        "pid": std::process::id(),
    });
    let file = scope.file("json");
    let _ = file.parent().map(std::fs::create_dir_all);
    let _ = std::fs::write(file, status.to_string());
}

fn parse_protocol(s: &str) -> Option<ProtocolType> {
    Some(match s.to_ascii_lowercase().as_str() {
        "halfblocks" | "blocks" => ProtocolType::Halfblocks,
        "sixel" => ProtocolType::Sixel,
        "kitty" => ProtocolType::Kitty,
        "iterm2" | "iterm" => ProtocolType::Iterm2,
        _ => return None,
    })
}

impl App {
    fn new(
        scope: queue::Scope,
        reader: queue::Reader,
        items: Vec<Item>,
        reviews: Vec<Feedback>,
        watch: Option<u32>,
    ) -> Self {
        App {
            picker: Picker::halfblocks(),
            scope,
            input: None,
            reviews,
            watch,
            quit_by_user: false,
            switched: None,
            help: false,
            reader,
            sel: 0,
            items,
            follow: true,
            unseen: 0,
            slot: Slot::Empty,
            flash: None,
            needs_clear: false,
            list: None,
            screen: Size::default(),
        }
    }

    fn run(&mut self, terminal: &mut DefaultTerminal) -> Result<()> {
        let (mut last_poll, mut last_beat) = (Instant::now() - POLL_EVERY, Instant::now() - Duration::from_secs(1));
        let mut dirty = true;
        let stop = stop_flag();
        loop {
            if stop.load(std::sync::atomic::Ordering::Relaxed) {
                return Ok(());
            }
            if last_beat.elapsed() >= Duration::from_secs(1) {
                if self.watch.is_some_and(|pid| !crate::launch::process_alive(pid)) {
                    return Ok(());
                }
                queue::touch_heartbeat(&self.scope);
                last_beat = Instant::now();
            }
            if last_poll.elapsed() >= POLL_EVERY {
                dirty |= self.ingest();
                last_poll = Instant::now();
            }
            dirty |= self.poll_loading();
            if let Slot::Ready(v) = &mut self.slot {
                dirty |= v.tick();
            }
            if self.flash.as_ref().is_some_and(|(_, t)| t.elapsed() > Duration::from_secs(2)) {
                self.flash = None;
                dirty = true;
            }
            if dirty {
                // Synchronized output: the terminal shows the frame only once it is complete,
                // so image redraws don't flash. Terminals without mode 2026 ignore it.
                crossterm::queue!(terminal.backend_mut(), crossterm::terminal::BeginSynchronizedUpdate)?;
                if std::mem::take(&mut self.needs_clear) {
                    // Not `terminal.clear()`, which asks where the cursor is and fails if the terminal answers late.
                    terminal.backend_mut().clear()?;
                    terminal.swap_buffers();
                }
                terminal.draw(|f| self.draw(f))?;
                crossterm::execute!(terminal.backend_mut(), crossterm::terminal::EndSynchronizedUpdate)?;
                dirty = false;
            }
            // Everything waiting is handled before the next draw, so held keys can't fall behind.
            let mut wait = FRAME;
            while event::poll(wait)? {
                wait = Duration::ZERO;
                match event::read()? {
                    Event::Key(k) if k.kind == KeyEventKind::Press => {
                        if !self.on_key(k.code, k.modifiers) {
                            self.quit_by_user = true;
                            return Ok(());
                        }
                        dirty = true;
                    }
                    Event::Paste(text) => {
                        self.paste(&text);
                        dirty = true;
                    }
                    Event::Resize(..) => {
                        self.needs_clear = true;
                        dirty = true;
                    }
                    _ => {}
                }
            }
        }
    }

    fn ingest(&mut self) -> bool {
        let mut new = self.reader.poll();
        new.retain(|it| self.scope.includes(it));
        if new.is_empty() {
            return false;
        }
        let added = new.len();
        self.items.extend(new);
        // The item on screen stays, so a verdict can't land on another one.
        let overflow = self.items.len().saturating_sub(BACKLOG * 4).min(self.sel);
        self.items.drain(..overflow);
        self.sel = self.sel.saturating_sub(overflow);
        self.list = self.list.map(|c| c.saturating_sub(overflow));
        // A comment being typed belongs to the item on screen.
        if self.input.is_none() && (self.follow || matches!(self.slot, Slot::Empty)) {
            // Open a new set at its first item so the user steps forward through it.
            let last = self.items.len() - 1;
            self.select(self.set_range(last).start);
            self.switched = Some(Instant::now());
        } else {
            self.unseen += added;
        }
        true
    }

    fn select(&mut self, i: usize) {
        if let Slot::Ready(v) = &mut self.slot {
            v.leave();
        }
        self.needs_clear = true;
        let Some(item) = self.items.get(i).cloned() else {
            self.slot = Slot::Empty;
            return;
        };
        self.sel = i;
        if self.set_range(i).end == self.items.len() {
            self.unseen = 0;
        }
        let (tx, rx) = channel();
        let picker = self.picker.clone();
        let area = rows(note(&item).as_ref(), Rect::from((Position::ORIGIN, self.screen)))[3].as_size();
        std::thread::spawn(move || {
            let _ = tx.send(load(&item, &picker, area));
        });
        self.slot = Slot::Loading(rx);
    }

    fn poll_loading(&mut self) -> bool {
        let Slot::Loading(rx) = &self.slot else { return false };
        let loaded = match rx.try_recv() {
            Ok(r) => r,
            Err(TryRecvError::Empty) => return false,
            Err(TryRecvError::Disconnected) => Err(anyhow!("loader crashed")),
        };
        self.slot = match loaded {
            Ok(l) => Slot::Ready(build(&self.items[self.sel], l, &self.picker)),
            Err(e) => Slot::Failed(format!("{e:#}")),
        };
        self.needs_clear = true;
        true
    }

    /// Indices of the items queued together with item `i`.
    fn set_range(&self, i: usize) -> std::ops::Range<usize> {
        let batch = self.items[i].batch;
        if batch == 0 {
            return i..i + 1;
        }
        let start = self.items[..i].iter().rposition(|it| it.batch != batch).map_or(0, |p| p + 1);
        let end = self.items[i..].iter().position(|it| it.batch != batch).map_or(self.items.len(), |p| i + p);
        start..end
    }

    /// Returns false to quit.
    fn on_key(&mut self, code: KeyCode, mods: KeyModifiers) -> bool {
        // Windows reports AltGr as Ctrl+Alt.
        let ctrl = mods.contains(KeyModifiers::CONTROL) && !mods.contains(KeyModifiers::ALT);
        if let Some(text) = &mut self.input {
            match code {
                KeyCode::Enter => {
                    let text = std::mem::take(text);
                    self.input = None;
                    if !text.trim().is_empty() {
                        self.review(Verdict::Comment, Some(text.trim().to_string()));
                    }
                }
                KeyCode::Esc => self.input = None,
                KeyCode::Char('c') if ctrl => self.input = None,
                KeyCode::Backspace => {
                    text.pop();
                }
                KeyCode::Char('u') if ctrl => text.clear(),
                KeyCode::Char('w') if ctrl => {
                    let kept = text.trim_end().trim_end_matches(|c: char| !c.is_whitespace()).len();
                    text.truncate(kept);
                }
                KeyCode::Char(ch) if !ctrl => text.push(ch),
                _ => {}
            }
            return true;
        }
        if ctrl && code == KeyCode::Char('c') {
            return false;
        }
        // Not the plain key it is held with: Ctrl+X must not reject.
        if ctrl {
            return true;
        }
        if std::mem::take(&mut self.help) {
            self.needs_clear = true;
            return code != KeyCode::Char('q');
        }
        if let Some(cursor) = self.list {
            return self.list_key(code, cursor);
        }
        if let Slot::Ready(v) = &mut self.slot
            && v.key(code)
        {
            self.needs_clear |= v.has_graphics();
            return true;
        }
        let last = self.items.len().saturating_sub(1);
        match code {
            KeyCode::Char('q') => return false,
            KeyCode::Char('?') => {
                self.help = true;
                self.needs_clear = true;
            }
            KeyCode::Char('a' | 'x') if self.switched.is_some_and(|t| t.elapsed() < JUST_SWITCHED) => {
                self.flash("new item just arrived · press again to review it".into());
            }
            KeyCode::Char('a') => self.review(Verdict::Approved, None),
            KeyCode::Char('x') => self.review(Verdict::Rejected, None),
            KeyCode::Char('c') if !self.items.is_empty() => self.input = Some(String::new()),
            KeyCode::Char('n') | KeyCode::PageDown | KeyCode::Char('J') => self.goto((self.sel + 1).min(last)),
            KeyCode::Char('p') | KeyCode::PageUp | KeyCode::Char('K') => self.goto(self.sel.saturating_sub(1)),
            KeyCode::Char('g') => self.goto(0),
            KeyCode::Char('G') | KeyCode::End if !self.items.is_empty() => {
                self.follow = true;
                self.goto(self.set_range(last).start);
            }
            KeyCode::Tab | KeyCode::Char('L') if !self.items.is_empty() => {
                self.list = Some(self.sel);
                self.needs_clear = true;
            }
            KeyCode::Char('f') => self.follow = !self.follow,
            KeyCode::Char('r') => self.select(self.sel),
            KeyCode::Char('o') => {
                if let Some(p) = self.current_path() {
                    open_external(&p);
                    self.flash(format!("opened {}", crate::item::file_name(&p)));
                }
            }
            KeyCode::Char('y') => {
                if let Some(p) = self.current_path() {
                    copy_osc52(&p.to_string_lossy());
                    self.flash("path copied".into());
                }
            }
            _ => {}
        }
        true
    }

    /// Pasted text goes into the comment being typed, on one line; elsewhere it means nothing.
    fn paste(&mut self, text: &str) {
        if let Some(input) = &mut self.input {
            let lines: Vec<&str> = text.split(['\r', '\n']).filter(|l| !l.trim().is_empty()).collect();
            input.push_str(&lines.join(" "));
        }
    }

    fn list_key(&mut self, code: KeyCode, cursor: usize) -> bool {
        let last = self.items.len().saturating_sub(1);
        let cursor = match code {
            KeyCode::Char('q') => return false,
            KeyCode::Up | KeyCode::Char('k') => cursor.saturating_sub(1),
            KeyCode::Down | KeyCode::Char('j') => (cursor + 1).min(last),
            KeyCode::PageUp => cursor.saturating_sub(10),
            KeyCode::PageDown => (cursor + 10).min(last),
            KeyCode::Home | KeyCode::Char('g') => 0,
            KeyCode::End | KeyCode::Char('G') => last,
            KeyCode::Enter => {
                self.list = None;
                self.needs_clear = true;
                self.goto(cursor);
                return true;
            }
            KeyCode::Esc | KeyCode::Tab | KeyCode::Char('L') => {
                self.list = None;
                self.needs_clear = true;
                return true;
            }
            _ => cursor,
        };
        self.list = Some(cursor);
        true
    }

    fn goto(&mut self, i: usize) {
        if i != self.sel || matches!(self.slot, Slot::Empty | Slot::Failed(_)) {
            self.follow &= self.set_range(i).end == self.items.len();
            self.select(i);
        }
    }

    fn current_path(&self) -> Option<PathBuf> {
        match &self.slot {
            Slot::Ready(v) => Some(v.path().to_path_buf()),
            _ => self.items.get(self.sel).and_then(|i| i.paths.first().cloned()),
        }
    }

    fn review(&mut self, verdict: Verdict, comment: Option<String>) {
        let Some(it) = self.items.get(self.sel) else { return };
        let fb = Feedback::new(it, verdict, comment);
        match feedback::record(&it.project, &fb) {
            Ok(()) => {
                let what = match verdict {
                    Verdict::Approved => "approved",
                    Verdict::Rejected => "rejected",
                    Verdict::Comment => "comment saved",
                };
                self.reviews.push(fb);
                self.flash(format!("{what} · the agent sees it on its next turn"));
            }
            Err(e) => self.flash(format!("couldn't save feedback: {e}")),
        }
    }

    /// The latest verdict on an item, then a pencil if it has comments.
    fn marks(&self, it: &Item) -> String {
        let mine = || self.reviews.iter().filter(|r| r.is_for(it));
        let verdict = mine().rfind(|r| r.verdict != Verdict::Comment).map(|r| r.verdict);
        let mut out = String::new();
        match verdict {
            Some(Verdict::Approved) => out.push('✓'),
            Some(Verdict::Rejected) => out.push('✗'),
            _ => {}
        }
        if mine().any(|r| r.comment.is_some()) {
            out.push('✎');
        }
        out
    }

    fn flash(&mut self, msg: String) {
        self.flash = Some((msg, Instant::now()));
    }

    fn draw(&mut self, f: &mut Frame) {
        self.screen = f.area().as_size();
        let note = self.items.get(self.sel).filter(|_| self.list.is_none()).and_then(note);
        let [head, info, note_area, body, foot] = rows(note.as_ref(), f.area());
        f.render_widget(self.header(head.width), head);
        if self.help {
            f.render_widget(Paragraph::new(self.help_text()).wrap(ratatui::widgets::Wrap { trim: false }), body);
            f.render_widget(Line::from(" any key closes help").fg(DIM), foot);
            return;
        }
        if let Some(cursor) = self.list {
            f.render_widget(
                Paragraph::new(format!(" {} · {}", plural(self.items.len(), "item"), plural(self.set_count(), "set")))
                    .fg(DIM),
                info,
            );
            self.draw_list(f, body, cursor);
            f.render_widget(self.footer(foot.width), foot);
            return;
        }
        if let Some(n) = note {
            f.render_widget(n, note_area);
        }
        let pos = match self.items.get(self.sel).map(|_| self.set_range(self.sel)) {
            Some(set) if set.len() > 1 => format!("set {}/{} · ", self.sel - set.start + 1, set.len()),
            _ => String::new(),
        };
        match &mut self.slot {
            Slot::Empty if self.items.is_empty() => {
                f.render_widget(
                    Paragraph::new(empty_text()).fg(DIM).wrap(ratatui::widgets::Wrap { trim: false }),
                    body,
                );
            }
            Slot::Empty | Slot::Loading(_) => f.render_widget(Paragraph::new(" loading…").fg(DIM), body),
            Slot::Failed(e) => {
                let msg = format!(" ⚠ {e}\n\n o  open externally");
                f.render_widget(
                    Paragraph::new(msg).fg(Color::Yellow).wrap(ratatui::widgets::Wrap { trim: false }),
                    body,
                );
            }
            Slot::Ready(v) => {
                f.render_widget(Paragraph::new(format!(" {pos}{}", v.info())).fg(DIM), info);
                v.render(f, body);
            }
        }
        f.render_widget(self.footer(foot.width), foot);
    }

    fn help_text(&self) -> Text<'static> {
        let section = |title: &str, keys: &[(&str, &str)]| {
            let mut lines = vec![Line::from(title.to_string()).bold()];
            lines.extend(keys.iter().map(|(k, what)| {
                Line::from(vec![Span::raw(format!("  {k:<10}")).fg(ACCENT), Span::raw(what.to_string())])
            }));
            lines.push(Line::default());
            lines
        };
        let mut lines = Vec::new();
        if let Slot::Ready(v) = &self.slot
            && !v.keys().is_empty()
        {
            lines.extend(section("This item", &v.keys()));
        }
        lines.extend(section(
            "Anywhere",
            &[
                ("n / p", "next / previous item"),
                ("tab", "list of everything, grouped by set"),
                ("G", "jump to the newest set and follow new media"),
                ("g", "first item"),
                ("f", "toggle following new media"),
                ("a / x", "approve / reject; the agent sees it on its next turn"),
                ("c", "comment for the agent"),
                ("o", "open in the system viewer"),
                ("y", "copy the file path"),
                ("r", "reload this item"),
                ("q", "quit"),
            ],
        ));
        let proto = format!("{:?}", self.picker.protocol_type()).to_lowercase();
        let font = self.picker.font_size();
        lines.push(Line::from(format!("graphics: {proto} · cell {}×{} px", font.width, font.height)).fg(DIM));
        Text::from(lines)
    }

    fn set_count(&self) -> usize {
        1 + self.items.windows(2).filter(|w| w[0].batch != w[1].batch || w[0].batch == 0).count()
    }

    fn draw_list(&self, f: &mut Frame, area: Rect, cursor: usize) {
        let mut lines = Vec::new();
        let mut cursor_line = 0;
        for (i, it) in self.items.iter().enumerate() {
            if i == 0 || it.batch != self.items[i - 1].batch || it.batch == 0 {
                let n = self.set_range(i).len();
                let count = if n > 1 { format!(" · {n} items") } else { String::new() };
                lines.push(Line::from(format!("── {} · {}{count}", it.source, ago(it.batch))).fg(Color::DarkGray));
            }
            if i == cursor {
                cursor_line = lines.len();
            }
            let style = match (i == cursor, i == self.sel) {
                (true, _) => Style::new().bg(Color::DarkGray).fg(Color::White),
                (false, true) => Style::new().fg(ACCENT),
                _ => Style::new(),
            };
            let mut spans = vec![
                Span::raw(if i == cursor { "▸" } else { " " }),
                Span::raw(format!("{:>3} ", i + 1)).fg(DIM),
                Span::raw(format!("{:<8}", format!("{:?}", it.kind).to_lowercase())).fg(ACCENT),
                Span::raw(it.label()),
            ];
            let marks = self.marks(it);
            if !marks.is_empty() {
                spans.push(Span::raw(format!(" {marks}")).fg(Color::Yellow));
            }
            if let Some(note) = it.note.as_deref().and_then(|n| n.lines().next()) {
                spans.push(Span::raw(format!("  {note}")).fg(DIM));
            }
            lines.push(Line::from(spans).style(style));
        }
        let height = area.height.max(1) as usize;
        let scroll = (cursor_line + 2).saturating_sub(height);
        f.render_widget(Paragraph::new(lines).scroll((scroll as u16, 0)), area);
    }

    fn header(&self, width: u16) -> Line<'static> {
        let project = match &self.scope {
            queue::Scope::Project(p) => crate::item::file_name(p),
            queue::Scope::All => "all projects".into(),
        };
        let mut spans =
            vec![Span::raw(" lightbox ").bold().fg(Color::Black).bg(ACCENT), Span::raw(format!(" {project} ")).fg(DIM)];
        if let Some(it) = self.items.get(self.sel) {
            spans.push(Span::raw(format!("{}/{} ", self.sel + 1, self.items.len())).fg(DIM));
            spans.push(Span::raw(format!("{:?} ", it.kind).to_lowercase()).fg(ACCENT));
            let used: usize = spans.iter().map(|s| s.width()).sum();
            spans.push(Span::raw(truncate(&it.label(), (width as usize).saturating_sub(used + 14))).bold());
            let marks = self.marks(it);
            if !marks.is_empty() {
                spans.push(Span::raw(format!(" {marks}")).fg(Color::Yellow));
            }
        }
        if self.unseen > 0 {
            spans.push(Span::raw(format!("  ● {} new · G", self.unseen)).bold().fg(Color::Yellow));
        } else if self.follow {
            spans.push(Span::raw("  ● live").fg(Color::Green));
        }
        Line::from(spans)
    }

    fn footer(&self, width: u16) -> Line<'static> {
        if let Some(text) = &self.input {
            let label = Span::raw(" comment: ").fg(ACCENT);
            let typed = Span::raw(tail(text, (width as usize).saturating_sub(label.width() + 1)) + "▏");
            let mut line = Line::from(vec![label, typed]);
            let hint = Span::raw("  enter send · esc cancel").fg(DIM);
            if line.width() + hint.width() <= width as usize {
                line.push_span(hint);
            }
            return line;
        }
        if let Some((msg, _)) = &self.flash {
            return Line::from(format!(" {msg}")).fg(Color::Green);
        }
        let keys = if self.list.is_some() {
            vec![("↑↓", "move"), ("enter", "open"), ("tab", "close"), ("q", "quit")]
        } else {
            let mut keys = match &self.slot {
                Slot::Ready(v) => v.keys(),
                _ => vec![],
            };
            keys.extend([("n/p", "item"), ("a/x/c", "review"), ("tab", "list"), ("?", "help")]);
            keys
        };
        let mut spans = vec![Span::raw(" ")];
        for (k, what) in keys {
            spans.push(Span::styled(k, Style::new().fg(ACCENT)));
            spans.push(Span::raw(format!(" {what}  ")).fg(DIM));
        }
        Line::from(spans)
    }
}

fn empty_text() -> String {
    [
        "Waiting for media…",
        "",
        "shell   lightbox show shot.png",
        "        lightbox compare before.png after.png",
        "reply   ![label](out.wav)  or a ```review block",
        "",
        "`lightbox setup` connects Claude Code, Codex and pi.",
    ]
    .join("\n")
}

fn plural(n: usize, word: &str) -> String {
    format!("{n} {word}{}", if n == 1 { "" } else { "s" })
}

fn note(it: &Item) -> Option<Paragraph<'static>> {
    let text = it.note.clone()?;
    Some(Paragraph::new(text).fg(Color::White).wrap(ratatui::widgets::Wrap { trim: true }))
}

/// Header, info, note, the item itself, and footer.
fn rows(note: Option<&Paragraph>, area: Rect) -> [Rect; 5] {
    let margin = ratatui::layout::Margin::new(1, 0);
    let note_h = note.map_or(0, |n| wrapped_height(n, area.inner(margin).width, 6));
    let heights = [
        Constraint::Length(1),
        Constraint::Length(1),
        Constraint::Length(note_h),
        Constraint::Fill(1),
        Constraint::Length(1),
    ];
    let [head, info, note, body, foot] = Layout::vertical(heights).areas(area);
    [head, info, note.inner(margin), body.inner(margin), foot]
}

/// Rows a paragraph fills at `width`, up to `max`. Counted from a render, since word breaks and
/// double-width characters make it more than characters over columns.
fn wrapped_height(p: &Paragraph, width: u16, max: u16) -> u16 {
    let mut buf = Buffer::empty(Rect::new(0, 0, width, max));
    p.render(buf.area, &mut buf);
    (0..max).rfind(|&y| (0..width).any(|x| buf[(x, y)].symbol() != " ")).map_or(0, |y| y + 1)
}

fn ago(batch_ms: u64) -> String {
    if batch_ms == 0 {
        return "earlier".into();
    }
    match queue::now_millis().saturating_sub(batch_ms) / 1000 {
        s if s < 60 => "just now".into(),
        s if s < 3600 => format!("{}m ago", s / 60),
        s if s < 86400 => format!("{}h ago", s / 3600),
        s => format!("{}d ago", s / 86400),
    }
}

/// Threads for work that can be split, few enough to leave the machine responsive.
pub const WORKERS: usize = 4;

/// `f(0)` to `f(n - 1)`, in order, computed on a few threads.
pub fn parallel<T: Send>(n: usize, f: impl Fn(usize) -> T + Sync) -> Vec<T> {
    let next = AtomicUsize::new(0);
    let work = || std::iter::from_fn(|| Some(next.fetch_add(1, Relaxed)).filter(|i| *i < n)).map(|i| (i, f(i)));
    let mut done: Vec<(usize, T)> = std::thread::scope(|s| {
        let workers: Vec<_> = (0..WORKERS.min(n)).map(|_| s.spawn(|| work().collect::<Vec<_>>())).collect();
        workers.into_iter().flat_map(|w| w.join().expect("worker panicked")).collect()
    });
    done.sort_unstable_by_key(|(i, _)| *i);
    done.into_iter().map(|(_, t)| t).collect()
}

/// How images fill the space they are given.
pub const SCALE: Resize = Resize::Scale(Some(FilterType::Triangle));

/// An image resized and encoded for `area`, which is too slow to do on the UI thread as it is drawn.
pub fn encoded(picker: &Picker, img: DynamicImage, area: Size) -> StatefulProtocol {
    let mut proto = picker.new_resize_protocol(img);
    let size = proto.size_for(SCALE, area);
    if let Some(size) = proto.needs_resize(&SCALE, size) {
        proto.resize_encode(&SCALE, size);
    }
    proto
}

/// Draws an image scaled to fit, centred in `area`; returns where it landed.
pub fn draw_image(f: &mut Frame, area: Rect, proto: &mut StatefulProtocol) -> Rect {
    draw_image_with(f, area, proto, SCALE)
}

/// Like `draw_image`, but never enlarges: keeps per-frame terminal output small for video.
pub fn draw_image_no_upscale(f: &mut Frame, area: Rect, proto: &mut StatefulProtocol) -> Rect {
    draw_image_with(f, area, proto, Resize::Fit(Some(FilterType::Triangle)))
}

fn draw_image_with(f: &mut Frame, area: Rect, proto: &mut StatefulProtocol, resize: Resize) -> Rect {
    let target = centred(proto.size_for(resize.clone(), area.as_size()), area);
    f.render_stateful_widget(StatefulImage::default().resize(resize), target, proto);
    target
}

pub fn centred(size: Size, area: Rect) -> Rect {
    let x = area.x + area.width.saturating_sub(size.width) / 2;
    let y = area.y + area.height.saturating_sub(size.height) / 2;
    Rect::new(x, y, size.width, size.height).intersection(area)
}

pub fn fmt_bytes(n: u64) -> String {
    match n {
        n if n >= 1 << 30 => format!("{:.1} GB", n as f64 / (1u64 << 30) as f64),
        n if n >= 1 << 20 => format!("{:.1} MB", n as f64 / (1u64 << 20) as f64),
        n if n >= 1 << 10 => format!("{:.0} KB", n as f64 / 1024.0),
        n => format!("{n} B"),
    }
}

/// Shortens `s` to `max` columns.
pub fn truncate(s: &str, max: usize) -> String {
    if Span::raw(s).width() <= max {
        return s.to_string();
    }
    let mut keep = s.to_string();
    while !keep.is_empty() && Span::raw(keep.as_str()).width() >= max {
        keep.pop();
    }
    keep + "…"
}

/// The end of `s` that fits in `max` columns.
fn tail(s: &str, max: usize) -> String {
    if Span::raw(s).width() <= max {
        return s.to_string();
    }
    let cut = s.char_indices().map(|(i, _)| i).find(|&i| Span::raw(&s[i..]).width() < max).unwrap_or(s.len());
    format!("…{}", &s[cut..])
}

/// Clipboard via OSC 52: works locally, over SSH and through tmux in most terminals.
fn copy_osc52(text: &str) {
    let b64 = base64::engine::general_purpose::STANDARD.encode(text);
    let mut out = std::io::stdout();
    let _ = write!(out, "\x1b]52;c;{b64}\x07");
    let _ = out.flush();
}

#[cfg(test)]
mod tests {
    use super::*;

    fn type_keys(app: &mut App, keys: &str) {
        for ch in keys.chars() {
            app.on_key(KeyCode::Char(ch), KeyModifiers::NONE);
        }
    }

    #[test]
    fn a_comment_stays_on_its_item() {
        let spool = std::env::temp_dir().join(format!("lightbox-pane-{}.jsonl", std::process::id()));
        let line = |batch| {
            let it = Item { batch, ..Item::new(Kind::Image, vec![format!("/{batch}.png").into()], "t") };
            serde_json::to_string(&it).unwrap() + "\n"
        };
        std::fs::write(&spool, line(1)).unwrap();
        let (reader, items) = queue::Reader::at(spool.clone());
        let mut app = App::new(queue::Scope::All, reader, items, Vec::new(), None);
        app.select(0);

        type_keys(&mut app, "ctoo dark");
        std::fs::write(&spool, line(1) + &line(2)).unwrap();
        assert!(app.ingest());
        assert_eq!((app.items[app.sel].batch, app.unseen), (1, 1));

        app.paste(" here\r\nfix it");
        assert_eq!(app.input.as_deref(), Some("too dark here fix it"));
        app.on_key(KeyCode::Char('w'), KeyModifiers::CONTROL);
        assert_eq!(app.input.as_deref(), Some("too dark here fix "));

        app.on_key(KeyCode::Esc, KeyModifiers::NONE);
        app.paste("q");
        std::fs::write(&spool, line(1) + &line(2) + &line(3)).unwrap();
        assert!(app.ingest());
        assert_eq!(app.items[app.sel].batch, 3);

        // Neither a chord nor a key meant for the item just replaced is a verdict.
        app.on_key(KeyCode::Char('x'), KeyModifiers::CONTROL);
        app.on_key(KeyCode::Char('a'), KeyModifiers::NONE);
        assert!(app.reviews.is_empty());
        std::fs::remove_file(&spool).unwrap();
    }

    #[test]
    fn notes_get_the_rows_they_fill() {
        let rows =
            |s: &str| wrapped_height(&Paragraph::new(s.to_string()).wrap(ratatui::widgets::Wrap { trim: true }), 10, 6);
        assert_eq!((rows("short"), rows("请检查这个图标的位置"), rows("sevenish sevenish")), (1, 2, 2));
        assert_eq!(rows(&"long ".repeat(50)), 6);
        assert_eq!(truncate("请检查图标", 6), "请检…");
        assert_eq!((tail("fits", 4).as_str(), tail("请检查图标", 6).as_str()), ("fits", "…图标"));
    }
}
