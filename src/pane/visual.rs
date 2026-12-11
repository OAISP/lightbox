//! Still images, animated GIFs, before/after comparison and galleries.

use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use crossterm::event::KeyCode;
use image::{AnimationDecoder, DynamicImage, GenericImageView, Rgba, RgbaImage, imageops::FilterType};
use ratatui::Frame;
use ratatui::layout::{Constraint, Layout, Rect};
use ratatui::style::{Color, Style, Stylize};
use ratatui::text::Line;
use ratatui::widgets::{Block, Borders, Paragraph};
use ratatui_image::picker::Picker;
use ratatui_image::protocol::StatefulProtocol;

use super::{ACCENT, DIM, ItemView, Keys, draw_image, fmt_bytes};

const MAX_GIF_FRAMES: usize = 400;
const THUMB_PX: u32 = 480;

pub enum Decoded {
    Frames(Vec<(DynamicImage, Duration)>),
    Pair(DynamicImage, DynamicImage),
    Many(Vec<(PathBuf, DynamicImage)>),
}

pub fn decode_frames(path: &Path) -> Result<Vec<(DynamicImage, Duration)>> {
    let is_gif = path.extension().is_some_and(|e| e.eq_ignore_ascii_case("gif"));
    if is_gif {
        let file = std::io::BufReader::new(std::fs::File::open(path)?);
        let frames: Vec<_> =
            image::codecs::gif::GifDecoder::new(file)?.into_frames().take(MAX_GIF_FRAMES).collect::<Result<_, _>>()?;
        if frames.len() > 1 {
            return Ok(frames
                .into_iter()
                .map(|f| {
                    let ms = Duration::from(f.delay()).max(Duration::from_millis(20));
                    (DynamicImage::ImageRgba8(f.into_buffer()), ms)
                })
                .collect());
        }
    }
    Ok(vec![(open(path)?, Duration::ZERO)])
}

pub fn open(path: &Path) -> Result<DynamicImage> {
    image::ImageReader::open(path)?
        .with_guessed_format()?
        .decode()
        .with_context(|| format!("decode {}", path.display()))
}

pub fn decode_many(paths: &[PathBuf]) -> Vec<(PathBuf, DynamicImage)> {
    paths.iter().filter_map(|p| Some((p.clone(), open(p).ok()?.thumbnail(THUMB_PX, THUMB_PX)))).collect()
}

fn describe(path: &Path, img: &DynamicImage, extra: &str) -> String {
    let size = std::fs::metadata(path).map(|m| fmt_bytes(m.len())).unwrap_or_default();
    let (w, h) = img.dimensions();
    format!("{w}×{h}{extra} · {size}")
}

// ── single image / animation ────────────────────────────────────────────────

pub struct ImageView {
    path: PathBuf,
    frames: Vec<(StatefulProtocol, Duration)>,
    cur: usize,
    playing: bool,
    next_at: Instant,
    info: String,
}

impl ImageView {
    pub fn new(path: PathBuf, frames: Vec<(DynamicImage, Duration)>, picker: &Picker) -> Self {
        let extra = if frames.len() > 1 { format!(" · {} frames", frames.len()) } else { String::new() };
        let info = describe(&path, &frames[0].0, &extra);
        let frames = frames.into_iter().map(|(img, d)| (picker.new_resize_protocol(img), d)).collect();
        Self { path, frames, cur: 0, playing: true, next_at: Instant::now(), info }
    }

    fn animated(&self) -> bool {
        self.frames.len() > 1
    }
}

impl ItemView for ImageView {
    fn render(&mut self, f: &mut Frame, area: Rect) {
        draw_image(f, area, &mut self.frames[self.cur].0);
    }

    fn key(&mut self, key: KeyCode) -> bool {
        if !self.animated() {
            return false;
        }
        match key {
            KeyCode::Char(' ') => self.playing = !self.playing,
            KeyCode::Right | KeyCode::Char('l') => {
                self.playing = false;
                self.cur = (self.cur + 1) % self.frames.len();
            }
            KeyCode::Left | KeyCode::Char('h') => {
                self.playing = false;
                self.cur = (self.cur + self.frames.len() - 1) % self.frames.len();
            }
            _ => return false,
        }
        true
    }

    fn tick(&mut self) -> bool {
        if !self.animated() || !self.playing || Instant::now() < self.next_at {
            return false;
        }
        self.cur = (self.cur + 1) % self.frames.len();
        self.next_at = Instant::now() + self.frames[self.cur].1;
        true
    }

    fn info(&self) -> String {
        if self.animated() {
            format!("{} · frame {}/{}", self.info, self.cur + 1, self.frames.len())
        } else {
            self.info.clone()
        }
    }

    fn keys(&self) -> Keys {
        if self.animated() { vec![("space", "play/pause"), ("←→", "step")] } else { vec![] }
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
    a: DynamicImage,
    b: DynamicImage,
    mode: Mode,
    split: f32,
    showing_b: bool,
    protos: Vec<StatefulProtocol>,
    picker: Picker,
    stale: bool,
    diff: DynamicImage,
    stats: String,
}

impl CompareView {
    pub fn new(paths: [PathBuf; 2], a: DynamicImage, b: DynamicImage, picker: &Picker) -> Self {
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
        Self {
            paths,
            a,
            b,
            mode: Mode::Side,
            split: 0.5,
            showing_b: true,
            protos: vec![],
            picker: picker.clone(),
            stale: true,
            diff,
            stats,
        }
    }

    fn rebuild(&mut self) {
        let p = &self.picker;
        self.protos = match self.mode {
            Mode::Side => vec![p.new_resize_protocol(self.a.clone()), p.new_resize_protocol(self.b.clone())],
            Mode::Swipe => vec![p.new_resize_protocol(swipe(&self.a, &self.b, self.split))],
            Mode::Blink => vec![p.new_resize_protocol(if self.showing_b { self.b.clone() } else { self.a.clone() })],
            Mode::Diff => vec![p.new_resize_protocol(self.diff.clone())],
        };
        self.stale = false;
    }
}

/// Highlights changed pixels in magenta over a dimmed grayscale of the "after" image.
fn pixel_diff(a: &DynamicImage, b: &DynamicImage) -> (DynamicImage, String) {
    let (a, b) = (a.to_rgba8(), b.to_rgba8());
    let mut out = RgbaImage::new(a.width(), a.height());
    let (mut changed, mut min, mut max) = (0u64, (u32::MAX, u32::MAX), (0, 0));
    for (x, y, pa) in a.enumerate_pixels() {
        let pb = b.get_pixel(x, y);
        let delta = (0..4).map(|i| pa[i].abs_diff(pb[i])).max().unwrap_or(0);
        let px = if delta > 16 {
            changed += 1;
            min = (min.0.min(x), min.1.min(y));
            max = (max.0.max(x), max.1.max(y));
            Rgba([255, 0, 170, 255])
        } else {
            let l = ((pb[0] as u32 * 3 + pb[1] as u32 * 6 + pb[2] as u32) / 10 * 35 / 100) as u8;
            Rgba([l, l, l, 255])
        };
        out.put_pixel(x, y, px);
    }
    let pct = changed as f64 * 100.0 / (a.width() as f64 * a.height() as f64).max(1.0);
    let stats = if changed == 0 {
        "identical".into()
    } else {
        format!("Δ {pct:.2}% px in {}×{} at {},{}", max.0 - min.0 + 1, max.1 - min.1 + 1, min.0, min.1)
    };
    (DynamicImage::ImageRgba8(out), stats)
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
        if self.stale {
            self.rebuild();
        }
        let labelled = |f: &mut Frame, area: Rect, label: &str, proto: &mut StatefulProtocol| {
            let body = Rect { y: area.y + 1, height: area.height.saturating_sub(1), ..area };
            let img = draw_image(f, body, proto);
            let head = Rect { y: img.y - 1, height: 1, ..img };
            f.render_widget(Paragraph::new(label.to_string()).fg(DIM).centered(), head);
        };
        match self.mode {
            Mode::Side => {
                let font = self.picker.font_size();
                let wide = area.width as u32 * font.width as u32 >= area.height as u32 * font.height as u32;
                let halves = if wide {
                    Layout::horizontal([Constraint::Fill(1); 2]).spacing(1).split(area)
                } else {
                    Layout::vertical([Constraint::Fill(1); 2]).split(area)
                };
                let (pa, pb) = self.protos.split_at_mut(1);
                labelled(f, halves[0], "before", &mut pa[0]);
                labelled(f, halves[1], "after", &mut pb[0]);
            }
            Mode::Swipe => {
                labelled(f, area, &format!("before ◀ {:.0}% ▶ after", self.split * 100.0), &mut self.protos[0])
            }
            Mode::Blink => labelled(f, area, if self.showing_b { "after" } else { "before" }, &mut self.protos[0]),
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
                self.mode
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

pub struct GalleryView {
    thumbs: Vec<(PathBuf, StatefulProtocol)>,
    sel: usize,
    cols: usize,
    scroll: usize,
    focused: Option<StatefulProtocol>,
    picker: Picker,
    missing: usize,
}

impl GalleryView {
    pub fn new(images: Vec<(PathBuf, DynamicImage)>, requested: usize, picker: &Picker) -> Self {
        let missing = requested - images.len();
        let thumbs = images.into_iter().map(|(p, img)| (p, picker.new_resize_protocol(img))).collect();
        Self { thumbs, sel: 0, cols: 1, scroll: 0, focused: None, picker: picker.clone(), missing }
    }
}

impl ItemView for GalleryView {
    fn render(&mut self, f: &mut Frame, area: Rect) {
        if let Some(proto) = &mut self.focused {
            draw_image(f, area, proto);
            return;
        }
        self.cols = (area.width as usize / 26).clamp(1, self.thumbs.len().max(1));
        let tile_w = area.width / self.cols as u16;
        let tile_h = (tile_w / 2 + 2).min(area.height / 2).max(5);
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
            let block =
                Block::new()
                    .borders(Borders::ALL)
                    .border_style(Style::new().fg(if selected { ACCENT } else { Color::DarkGray }))
                    .title_bottom(
                        Line::from(super::truncate(&crate::item::file_name(path), tile_w as usize - 2))
                            .fg(if selected { Color::White } else { DIM }),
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
        if self.focused.is_some() {
            return match key {
                KeyCode::Enter | KeyCode::Esc => {
                    self.focused = None;
                    true
                }
                _ => false,
            };
        }
        match key {
            KeyCode::Right | KeyCode::Char('l') => self.sel = (self.sel + 1).min(n - 1),
            KeyCode::Left | KeyCode::Char('h') => self.sel = self.sel.saturating_sub(1),
            KeyCode::Down | KeyCode::Char('j') => self.sel = (self.sel + self.cols).min(n - 1),
            KeyCode::Up | KeyCode::Char('k') => self.sel = self.sel.saturating_sub(self.cols),
            KeyCode::Enter => {
                let full = open(&self.thumbs[self.sel].0).unwrap_or_else(|_| DynamicImage::new_rgba8(1, 1));
                self.focused = Some(self.picker.new_resize_protocol(full));
            }
            _ => return false,
        }
        true
    }

    fn info(&self) -> String {
        let missing = if self.missing > 0 { format!(" · {} unreadable", self.missing) } else { String::new() };
        format!("{}/{}{missing}", self.sel + 1, self.thumbs.len())
    }

    fn keys(&self) -> Keys {
        if self.focused.is_some() {
            vec![("enter/esc", "back to grid")]
        } else {
            vec![("←↑↓→", "select"), ("enter", "full size")]
        }
    }

    fn path(&self) -> &Path {
        self.thumbs.get(self.sel).map_or(Path::new(""), |t| &t.0)
    }
}
