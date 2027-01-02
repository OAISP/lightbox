//! Still images, animated GIFs, before/after comparison and galleries.

use std::fs::File;
use std::io::BufReader;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;
use std::sync::mpsc::{Receiver, Sender, TryRecvError, channel};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
use crossterm::event::KeyCode;
use image::codecs::gif::GifDecoder;
use image::imageops::FilterType;
use image::metadata::Orientation;
use image::{AnimationDecoder, DynamicImage, GenericImageView, ImageDecoder, Rgb, RgbImage, Rgba, RgbaImage};
use ratatui::Frame;
use ratatui::layout::{Constraint, Layout, Position, Rect, Size};
use ratatui::style::{Color, Style, Stylize};
use ratatui::text::Line;
use ratatui::widgets::{Block, Borders, Paragraph};
use ratatui_image::Image;
use ratatui_image::picker::Picker;
use ratatui_image::protocol::{Protocol, StatefulProtocol};

use super::video::{self, VideoView};
use super::{ACCENT, DIM, ItemView, Keys, SCALE, WORKERS, centred, draw_image, encoded, fmt_bytes, parallel};
use crate::item::{Kind, kind_for_path};

const MAX_GIF_FRAMES: usize = 400;
/// Most memory for an animation's encoded frames; one that needs more is shown smaller.
const MAX_GIF_BYTES: f64 = 96e6;
const THUMB_PX: u32 = 480;

/// Builds the view of an image file, encoded for `area`.
pub fn view(path: PathBuf, picker: &Picker, area: Size) -> Result<Box<dyn ItemView + Send>> {
    let is_gif = path.extension().is_some_and(|e| e.eq_ignore_ascii_case("gif"));
    // A mislabelled GIF still opens as whatever it is.
    let frames = if is_gif { count_frames(&path).unwrap_or(1) } else { 1 };
    Ok(if frames > 1 {
        Box::new(GifView::new(path, frames, picker)?)
    } else {
        Box::new(ImageView::new(path, picker, area)?)
    })
}

fn open(path: &Path) -> Result<DynamicImage> {
    let decode = || -> Result<DynamicImage> {
        let mut decoder = image::ImageReader::open(path)?.with_guessed_format()?.into_decoder()?;
        // As `ImageReader::decode` does: a huge image is an error rather than all of the memory.
        image::Limits::default().reserve(decoder.total_bytes())?;
        let turned = decoder.orientation().unwrap_or(Orientation::NoTransforms);
        let mut img = DynamicImage::from_decoder(decoder)?;
        img.apply_orientation(turned);
        Ok(img)
    };
    decode().with_context(|| format!("decode {}", path.display()))
}

fn describe(path: &Path, (w, h): (u32, u32), extra: &str) -> String {
    let size = std::fs::metadata(path).map(|m| fmt_bytes(m.len())).unwrap_or_default();
    format!("{w}×{h}{extra} · {size}")
}

/// `area` in pixels.
fn pixels(area: Size, picker: &Picker) -> (u32, u32) {
    let font = picker.font_size();
    (area.width as u32 * font.width as u32, area.height as u32 * font.height as u32)
}

// ── single image ────────────────────────────────────────────────────────────

struct ImageView {
    path: PathBuf,
    image: StatefulProtocol,
    info: String,
}

impl ImageView {
    fn new(path: PathBuf, picker: &Picker, area: Size) -> Result<Self> {
        let img = open(&path)?;
        let info = describe(&path, img.dimensions(), "");
        Ok(Self { path, image: encoded(picker, img, area), info })
    }
}

impl ItemView for ImageView {
    fn render(&mut self, f: &mut Frame, area: Rect) {
        draw_image(f, area, &mut self.image);
    }

    fn info(&self) -> String {
        self.info.clone()
    }

    fn keys(&self) -> Keys {
        vec![]
    }

    fn path(&self) -> &Path {
        &self.path
    }
}

// ── animation ───────────────────────────────────────────────────────────────

type GifFrame = (Protocol, Duration);

/// An animated GIF. Frames are decoded and encoded for the pane once, in the background, and kept only
/// in that form; it plays as they arrive.
struct GifView {
    path: PathBuf,
    picker: Picker,
    total: usize,
    info: String,
    /// The area `frames` are encoded for.
    area: Size,
    frames: Vec<GifFrame>,
    /// Frames still on their way.
    incoming: Option<Receiver<GifFrame>>,
    cur: usize,
    playing: bool,
    next_at: Instant,
}

fn gif_decoder(path: &Path) -> Result<GifDecoder<BufReader<File>>> {
    Ok(GifDecoder::new(BufReader::new(File::open(path)?))?)
}

fn count_frames(path: &Path) -> Result<usize> {
    let mut options = gif::DecodeOptions::new();
    options.skip_frame_decoding(true);
    let mut gif = options.read_info(BufReader::new(File::open(path)?))?;
    let mut n = 0;
    // A file cut short still has the frames before the cut.
    while n <= MAX_GIF_FRAMES && matches!(gif.next_frame_info(), Ok(Some(_))) {
        n += 1;
    }
    Ok(n)
}

fn encode_frame(frame: &image::Frame, picker: &Picker, area: Size) -> Result<Protocol> {
    Ok(picker.new_protocol(DynamicImage::ImageRgba8(frame.buffer().clone()), area, SCALE)?)
}

fn encoded_bytes(proto: &Protocol, picker: &Picker) -> usize {
    let (w, h) = pixels(proto.size(), picker);
    match proto {
        Protocol::Sixel(p) => p.data.len(),
        Protocol::ITerm2(p) => p.data.len(),
        // RGBA as base64, unless the terminal takes something smaller.
        Protocol::Kitty(_) => (w * h) as usize * 16 / 3,
        Protocol::Halfblocks(_) => 0,
    }
}

/// Decodes and encodes every frame in order, a few at a time, until done or nobody is listening.
fn encode_gif(path: &Path, picker: &Picker, area: Size, total: usize, tx: &Sender<GifFrame>) -> Result<()> {
    let first = gif_decoder(path)?.into_frames().next().context("no frames")??;
    let bytes = encoded_bytes(&encode_frame(&first, picker, area)?, picker) * total;
    let shrink = (MAX_GIF_BYTES / bytes as f64).sqrt().min(1.0);
    let shrunk = |cells: u16| ((cells as f64 * shrink) as u16).max(1);
    let area = Size::new(shrunk(area.width), shrunk(area.height));

    let mut frames = gif_decoder(path)?.into_frames().take(MAX_GIF_FRAMES);
    loop {
        let batch: Vec<_> = frames.by_ref().take(WORKERS).map_while(|f| f.ok()).collect();
        if batch.is_empty() {
            return Ok(());
        }
        let encoded = parallel(batch.len(), |i| {
            let delay = Duration::from(batch[i].delay()).max(Duration::from_millis(20));
            encode_frame(&batch[i], picker, area).map(|p| (p, delay))
        });
        for frame in encoded {
            tx.send(frame?)?;
        }
    }
}

impl GifView {
    fn new(path: PathBuf, total: usize, picker: &Picker) -> Result<Self> {
        let first = if total > MAX_GIF_FRAMES { "first " } else { "" };
        let total = total.min(MAX_GIF_FRAMES);
        let info = describe(&path, gif_decoder(&path)?.dimensions(), &format!(" · {first}{total} frames"));
        Ok(Self {
            path,
            picker: picker.clone(),
            total,
            info,
            area: Size::default(),
            frames: Vec::new(),
            incoming: None,
            cur: 0,
            playing: true,
            next_at: Instant::now(),
        })
    }

    fn encode_for(&mut self, area: Size) {
        let (tx, rx) = channel();
        let (path, picker, total) = (self.path.clone(), self.picker.clone(), self.total);
        std::thread::spawn(move || encode_gif(&path, &picker, area, total, &tx));
        (self.area, self.frames, self.incoming, self.cur) = (area, Vec::new(), Some(rx), 0);
    }

    /// Takes in frames as they are ready; returns whether there is now one to show, or none to come.
    fn receive(&mut self) -> bool {
        let Some(rx) = &self.incoming else { return false };
        let waiting = self.frames.is_empty();
        loop {
            match rx.try_recv() {
                Ok(frame) => self.frames.push(frame),
                Err(TryRecvError::Empty) => return waiting && !self.frames.is_empty(),
                Err(TryRecvError::Disconnected) => break,
            }
        }
        // Decoding stops early in a file that was cut short.
        (self.incoming, self.total) = (None, self.frames.len());
        waiting
    }

    fn step(&mut self, by: usize) {
        self.playing = false;
        if !self.frames.is_empty() {
            self.cur = (self.cur + by) % self.frames.len();
        }
    }
}

impl ItemView for GifView {
    fn render(&mut self, f: &mut Frame, area: Rect) {
        if area.is_empty() {
            return;
        }
        if self.area != area.as_size() {
            self.encode_for(area.as_size());
        }
        if let Some((frame, _)) = self.frames.get(self.cur) {
            f.render_widget(Image::new(frame), centred(frame.size(), area));
        } else if self.incoming.is_none() {
            f.render_widget(Paragraph::new("⚠ no frame could be decoded").fg(Color::Yellow), area);
        }
    }

    fn key(&mut self, key: KeyCode) -> bool {
        match key {
            KeyCode::Char(' ') => (self.playing, self.next_at) = (!self.playing, Instant::now()),
            KeyCode::Right | KeyCode::Char('l') => self.step(1),
            KeyCode::Left | KeyCode::Char('h') => self.step(self.frames.len().saturating_sub(1)),
            _ => return false,
        }
        true
    }

    fn tick(&mut self) -> bool {
        if self.receive() {
            self.next_at = Instant::now() + self.frames.first().map_or(Duration::ZERO, |f| f.1);
            return true;
        }
        let now = Instant::now();
        if !self.playing || now < self.next_at {
            return false;
        }
        if now - self.next_at > Duration::from_secs(1) {
            self.next_at = now;
        }
        let before = self.cur;
        // Frames already over are skipped: ticks come too seldom to show each on time.
        while self.next_at <= now {
            // At the last frame so far, wait for the next one rather than start over.
            self.cur = match self.cur + 1 {
                n if n < self.frames.len() => n,
                _ if self.incoming.is_none() && !self.frames.is_empty() => 0,
                _ => break,
            };
            self.next_at += self.frames[self.cur].1;
        }
        self.cur != before
    }

    fn info(&self) -> String {
        format!("{} · frame {}/{}", self.info, self.cur + 1, self.total)
    }

    fn keys(&self) -> Keys {
        vec![("space", "play/pause"), ("←→", "step")]
    }

    fn path(&self) -> &Path {
        &self.path
    }
}

// ── compare ─────────────────────────────────────────────────────────────────

#[derive(Clone, Copy, PartialEq)]
enum Mode {
    Side,
    Swipe,
    Blink,
    Diff,
}

pub struct CompareView {
    paths: [PathBuf; 2],
    /// Before, after, and their difference.
    full: [DynamicImage; 3],
    /// The same, no larger than `area` can show, so that moving the swipe stays quick.
    fitted: [OnceLock<DynamicImage>; 3],
    area: Size,
    mode: Mode,
    split: f32,
    showing_b: bool,
    protos: Vec<StatefulProtocol>,
    picker: Picker,
    stale: bool,
    stats: String,
}

impl CompareView {
    pub fn open(paths: [PathBuf; 2], picker: &Picker, area: Size) -> Result<Self> {
        let images = parallel(2, |i| open(&paths[i])).into_iter().collect::<Result<Vec<_>>>()?;
        let [a, b]: [_; 2] = images.try_into().expect("two images");
        let size_note = if a.dimensions() != b.dimensions() {
            format!(" (after was {}×{}, scaled)", b.width(), b.height())
        } else {
            String::new()
        };
        let b = if a.dimensions() == b.dimensions() {
            b
        } else {
            b.resize_exact(a.width(), a.height(), FilterType::Triangle)
        };
        let (diff, stats) = pixel_diff(&a, &b);
        let stats = format!("{}×{} · {stats}{size_note}", a.width(), a.height());
        let mut view = Self {
            paths,
            full: [a, b, diff],
            fitted: Default::default(),
            area,
            mode: Mode::Side,
            split: 0.5,
            showing_b: true,
            protos: vec![],
            picker: picker.clone(),
            stale: true,
            stats,
        };
        view.rebuild();
        Ok(view)
    }

    fn fitted(&self, i: usize) -> &DynamicImage {
        self.fitted[i].get_or_init(|| {
            let (img, (w, h)) = (&self.full[i], pixels(self.area, &self.picker));
            if img.width() <= w && img.height() <= h {
                img.clone()
            } else {
                img.resize(w.max(1), h.max(1), FilterType::Triangle)
            }
        })
    }

    /// Where images go: before and after next to each other, or one at a time.
    fn slots(&self, area: Rect) -> Vec<Rect> {
        if self.mode != Mode::Side {
            return vec![area];
        }
        let (w, h) = pixels(area.as_size(), &self.picker);
        if w >= h {
            Layout::horizontal([Constraint::Fill(1); 2]).spacing(1).split(area).to_vec()
        } else {
            Layout::vertical([Constraint::Fill(1); 2]).split(area).to_vec()
        }
    }

    fn rebuild(&mut self) {
        let slots = self.slots(Rect::from((Position::ORIGIN, self.area)));
        let image = |i| match self.mode {
            Mode::Side | Mode::Blink => self.fitted(i).clone(),
            Mode::Swipe => swipe(self.fitted(0), self.fitted(1), self.split),
            Mode::Diff => self.fitted(2).clone(),
        };
        let count = if matches!(self.mode, Mode::Side | Mode::Blink) { 2 } else { 1 };
        self.protos =
            parallel(count, |i| encoded(&self.picker, image(i), under_label(slots[i.min(slots.len() - 1)]).as_size()));
        self.stale = false;
    }
}

/// The part of a slot below its label.
fn under_label(slot: Rect) -> Rect {
    Rect { y: slot.y + 1, height: slot.height.saturating_sub(1), ..slot }
}

/// Highlights changed pixels in magenta over a dimmed grayscale of the "after" image.
pub fn pixel_diff(a: &DynamicImage, b: &DynamicImage) -> (DynamicImage, String) {
    let (a, b) = (a.to_rgba8(), b.to_rgba8());
    let mut out = RgbImage::new(a.width(), a.height());
    let (mut changed, mut min, mut max) = (0u64, (u32::MAX, u32::MAX), (0, 0));
    let mut faint = false;
    for (x, y, pa) in a.enumerate_pixels() {
        let pb = b.get_pixel(x, y);
        let delta = (0..4).map(|i| pa[i].abs_diff(pb[i])).max().unwrap_or(0);
        faint |= delta > 0;
        let px = if delta > 16 {
            changed += 1;
            min = (min.0.min(x), min.1.min(y));
            max = (max.0.max(x), max.1.max(y));
            Rgb([255, 0, 170])
        } else {
            let l = ((pb[0] as u32 * 3 + pb[1] as u32 * 6 + pb[2] as u32) / 10 * 35 / 100) as u8;
            Rgb([l, l, l])
        };
        out.put_pixel(x, y, px);
    }
    let pct = changed as f64 * 100.0 / (a.width() as f64 * a.height() as f64).max(1.0);
    let stats = if changed == 0 {
        if faint { "only faint differences".into() } else { "identical".into() }
    } else {
        format!("Δ {pct:.2}% px in {}×{} at {},{}", max.0 - min.0 + 1, max.1 - min.1 + 1, min.0, min.1)
    };
    (DynamicImage::ImageRgb8(out), stats)
}

fn swipe(a: &DynamicImage, b: &DynamicImage, split: f32) -> DynamicImage {
    let (a, b) = (a.to_rgba8(), b.to_rgba8());
    let cut = (a.width() as f32 * split) as u32;
    let bar = (a.width() / 300).max(2);
    let out = RgbaImage::from_fn(a.width(), a.height(), |x, y| match x {
        x if x.abs_diff(cut) < bar => Rgba([255, 200, 0, 255]),
        x if x < cut => *a.get_pixel(x, y),
        _ => *b.get_pixel(x, y),
    });
    DynamicImage::ImageRgba8(out)
}

impl ItemView for CompareView {
    fn render(&mut self, f: &mut Frame, area: Rect) {
        if self.area != area.as_size() {
            (self.area, self.fitted, self.stale) = (area.as_size(), Default::default(), true);
        }
        if self.stale {
            self.rebuild();
        }
        let labelled = |f: &mut Frame, area: Rect, label: &str, proto: &mut StatefulProtocol| {
            let img = draw_image(f, under_label(area), proto);
            let head = Rect { y: img.y - 1, height: 1, ..img };
            f.render_widget(Paragraph::new(label.to_string()).fg(DIM).centered(), head);
        };
        match self.mode {
            Mode::Side => {
                let halves = self.slots(area);
                let (pa, pb) = self.protos.split_at_mut(1);
                labelled(f, halves[0], "before", &mut pa[0]);
                labelled(f, halves[1], "after", &mut pb[0]);
            }
            Mode::Swipe => {
                labelled(f, area, &format!("before ◀ {:.0}% ▶ after", self.split * 100.0), &mut self.protos[0])
            }
            Mode::Blink => {
                let label = if self.showing_b { "after" } else { "before" };
                labelled(f, area, label, &mut self.protos[self.showing_b as usize])
            }
            Mode::Diff => labelled(f, area, "changed pixels", &mut self.protos[0]),
        }
    }

    fn key(&mut self, key: KeyCode) -> bool {
        let mode = match key {
            KeyCode::Char('1') => Mode::Side,
            KeyCode::Char('2') => Mode::Swipe,
            KeyCode::Char('3') => Mode::Blink,
            KeyCode::Char('4') | KeyCode::Char('d') => Mode::Diff,
            KeyCode::Char('m') => match self.mode {
                Mode::Side => Mode::Swipe,
                Mode::Swipe => Mode::Blink,
                Mode::Blink => Mode::Diff,
                Mode::Diff => Mode::Side,
            },
            KeyCode::Char(' ') if self.mode == Mode::Blink => {
                self.showing_b = !self.showing_b;
                return true;
            }
            KeyCode::Left | KeyCode::Char('h') if self.mode == Mode::Swipe => {
                self.split = (self.split - 0.05).max(0.0);
                self.mode
            }
            KeyCode::Right | KeyCode::Char('l') if self.mode == Mode::Swipe => {
                self.split = (self.split + 0.05).min(1.0);
                self.mode
            }
            _ => return false,
        };
        self.mode = mode;
        self.stale = true;
        true
    }

    fn info(&self) -> String {
        self.stats.clone()
    }

    fn keys(&self) -> Keys {
        let mut k = vec![("m", "mode"), ("1-4", "side/swipe/blink/diff")];
        match self.mode {
            Mode::Swipe => k.push(("←→", "move split")),
            Mode::Blink => k.push(("space", "flip")),
            _ => {}
        }
        k
    }

    fn path(&self) -> &Path {
        &self.paths[if self.mode == Mode::Blink && !self.showing_b { 0 } else { 1 }]
    }
}

// ── gallery ─────────────────────────────────────────────────────────────────

/// One file of a gallery at full size.
enum Focused {
    Loading(Receiver<Full>),
    Image(Box<StatefulProtocol>),
    Video(Box<VideoView>),
}

enum Full {
    Image(Box<StatefulProtocol>),
    Video(video::Loaded),
}

fn is_video(path: &Path) -> bool {
    kind_for_path(path) == Some(Kind::Video)
}

fn open_full(path: &Path, picker: &Picker, area: Size) -> Result<Full> {
    Ok(if is_video(path) {
        Full::Video(video::load(path, 0.0)?.context("no video stream")?)
    } else {
        Full::Image(Box::new(encoded(picker, open(path)?, area)))
    })
}

/// Columns of tiles, and the size of one.
fn tiles(area: Size, count: usize) -> (usize, Size) {
    let cols = (area.width as usize / 26).clamp(1, count.max(1));
    let width = area.width / cols as u16;
    (cols, Size::new(width, (width / 2 + 2).min(area.height / 2).max(5)))
}

pub struct GalleryView {
    thumbs: Vec<(PathBuf, StatefulProtocol)>,
    sel: usize,
    cols: usize,
    scroll: usize,
    area: Size,
    focused: Option<Focused>,
    picker: Picker,
    missing: usize,
}

impl GalleryView {
    pub fn open(paths: &[PathBuf], picker: &Picker, area: Size) -> Result<Self> {
        let (cols, tile) = tiles(area, paths.len());
        let inside = Size::new(tile.width.saturating_sub(2), tile.height - 2);
        let thumbs: Vec<_> = parallel(paths.len(), |i| {
            let path = &paths[i];
            let img = if is_video(path) { video::thumbnail(path, THUMB_PX) } else { open(path) };
            let img = img.ok()?.thumbnail(THUMB_PX, THUMB_PX);
            Some((paths[i].clone(), encoded(picker, img, inside)))
        });
        let thumbs: Vec<_> = thumbs.into_iter().flatten().collect();
        if thumbs.is_empty() {
            bail!("none of the {} files could be read", paths.len());
        }
        let missing = paths.len() - thumbs.len();
        Ok(Self { thumbs, sel: 0, cols, scroll: 0, area, focused: None, picker: picker.clone(), missing })
    }
}

impl ItemView for GalleryView {
    fn render(&mut self, f: &mut Frame, area: Rect) {
        self.area = area.as_size();
        match &mut self.focused {
            Some(Focused::Image(proto)) => {
                draw_image(f, area, proto);
                return;
            }
            Some(Focused::Video(video)) => return video.render(f, area),
            Some(Focused::Loading(_)) => {
                f.render_widget(Paragraph::new("loading…").fg(DIM), area);
                return;
            }
            None => {}
        }
        let (cols, Size { width: tile_w, height: tile_h }) = tiles(self.area, self.thumbs.len());
        self.cols = cols;
        let rows = (area.height / tile_h).max(1) as usize;
        let sel_row = self.sel / self.cols;
        self.scroll = self.scroll.clamp(sel_row.saturating_sub(rows - 1), sel_row);
        for (i, (path, proto)) in
            self.thumbs.iter_mut().enumerate().skip(self.scroll * self.cols).take(rows * self.cols)
        {
            let (r, c) = (i / self.cols - self.scroll, i % self.cols);
            let tile =
                Rect::new(area.x + c as u16 * tile_w, area.y + r as u16 * tile_h, tile_w, tile_h).intersection(area);
            let selected = i == self.sel;
            let name = format!("{}{}", if is_video(path) { "▶ " } else { "" }, crate::item::file_name(path));
            let block = Block::new()
                .borders(Borders::ALL)
                .border_style(Style::new().fg(if selected { ACCENT } else { Color::DarkGray }))
                .title_bottom(
                    Line::from(super::truncate(&name, (tile_w as usize).saturating_sub(2))).fg(if selected {
                        Color::White
                    } else {
                        DIM
                    }),
                );
            let inner = block.inner(tile);
            f.render_widget(block, tile);
            draw_image(f, inner, proto);
        }
    }

    fn key(&mut self, key: KeyCode) -> bool {
        let n = self.thumbs.len();
        if n == 0 {
            return false;
        }
        if let Some(focused) = &mut self.focused {
            return match (key, focused) {
                (KeyCode::Enter | KeyCode::Esc, _) => {
                    self.focused = None;
                    true
                }
                (key, Focused::Video(video)) => video.key(key),
                _ => false,
            };
        }
        match key {
            KeyCode::Right | KeyCode::Char('l') => self.sel = (self.sel + 1).min(n - 1),
            KeyCode::Left | KeyCode::Char('h') => self.sel = self.sel.saturating_sub(1),
            KeyCode::Down | KeyCode::Char('j') => self.sel = (self.sel + self.cols).min(n - 1),
            KeyCode::Up | KeyCode::Char('k') => self.sel = self.sel.saturating_sub(self.cols),
            KeyCode::Enter => {
                let (tx, rx) = channel();
                let (path, picker, area) = (self.thumbs[self.sel].0.clone(), self.picker.clone(), self.area);
                std::thread::spawn(move || open_full(&path, &picker, area).map(|full| tx.send(full)));
                self.focused = Some(Focused::Loading(rx));
            }
            _ => return false,
        }
        true
    }

    fn tick(&mut self) -> bool {
        let rx = match &mut self.focused {
            Some(Focused::Loading(rx)) => rx,
            Some(Focused::Video(video)) => return video.tick(),
            _ => return false,
        };
        self.focused = match rx.try_recv() {
            Ok(Full::Image(proto)) => Some(Focused::Image(proto)),
            Ok(Full::Video(loaded)) => Some(Focused::Video(Box::new(VideoView::new(loaded, 0.0, &self.picker)))),
            Err(TryRecvError::Empty) => return false,
            Err(TryRecvError::Disconnected) => None,
        };
        true
    }

    fn info(&self) -> String {
        let missing = if self.missing > 0 { format!(" · {} unreadable", self.missing) } else { String::new() };
        let video = match &self.focused {
            Some(Focused::Video(video)) => format!(" · {}", video.info()),
            _ => String::new(),
        };
        format!("{}/{}{missing}{video}", self.sel + 1, self.thumbs.len())
    }

    fn keys(&self) -> Keys {
        let mut keys = match &self.focused {
            None => return vec![("←↑↓→", "select"), ("enter", "full size")],
            Some(Focused::Video(video)) => video.keys(),
            Some(_) => vec![],
        };
        keys.push(("enter/esc", "back to grid"));
        keys
    }

    fn leave(&mut self) {
        if let Some(Focused::Video(video)) = &mut self.focused {
            video.leave();
        }
    }

    fn path(&self) -> &Path {
        self.thumbs.get(self.sel).map_or(Path::new(""), |t| &t.0)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn faint_differences_are_not_identical() {
        let grey = |v| DynamicImage::ImageRgb8(RgbImage::from_pixel(4, 4, Rgb([v; 3])));
        let stats = |b| pixel_diff(&grey(240), &grey(b)).1;
        assert_eq!((stats(240).as_str(), stats(228).as_str()), ("identical", "only faint differences"));
        assert!(stats(200).starts_with("Δ 100.00%"));
    }

    #[test]
    fn animations_keep_every_frame_in_order() {
        use image::codecs::gif::GifEncoder;
        let path = std::env::temp_dir().join(format!("lightbox-anim-{}.gif", std::process::id()));
        let delays: Vec<Duration> = (2..12).map(|i| Duration::from_millis(i * 10)).collect();
        let frames = delays.iter().enumerate().map(|(i, d)| {
            let img = RgbaImage::from_pixel(8, 8, Rgba([i as u8 * 20, 0, 0, 255]));
            image::Frame::from_parts(img, 0, 0, image::Delay::from_saturating_duration(*d))
        });
        GifEncoder::new(File::create(&path).unwrap()).encode_frames(frames).unwrap();
        let whole = std::fs::read(&path).unwrap();

        let decoded = || {
            let mut gif = GifView::new(path.clone(), count_frames(&path).unwrap(), &Picker::halfblocks()).unwrap();
            gif.encode_for(Size::new(20, 10));
            while gif.incoming.is_some() {
                gif.receive();
            }
            assert_eq!(gif.total, gif.frames.len());
            gif.frames.iter().map(|f| f.1).collect::<Vec<_>>()
        };
        assert_eq!(decoded(), delays);
        std::fs::write(&path, &whole[..whole.len() * 2 / 3]).unwrap();
        let cut = decoded();
        assert!(!cut.is_empty() && cut.len() < delays.len() && delays.starts_with(&cut));
        std::fs::remove_file(&path).unwrap();
    }
}
