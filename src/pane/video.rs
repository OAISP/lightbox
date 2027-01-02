//! Video: poster + filmstrip for scrubbing, low-rate playback decoded by ffmpeg. Two videos are compared
//! by decoding both in one ffmpeg, which keeps them in step.

use std::io::Read;
use std::num::NonZeroU16;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::mpsc::{Receiver, TryRecvError, channel, sync_channel};
use std::time::Instant;

use anyhow::{Context, Result, anyhow, bail};
use crossterm::event::KeyCode;
use image::{DynamicImage, RgbImage};
use ratatui::Frame;
use ratatui::buffer::CellDiffOption;
use ratatui::layout::{Constraint, Layout, Rect, Size};
use ratatui::style::{Color, Stylize};
use ratatui::widgets::Paragraph;
use ratatui_image::picker::{Picker, ProtocolType};
use ratatui_image::protocol::StatefulProtocol;
use serde_json::Value;

use super::audio::{Clip, Player, progress_line};
use super::visual::pixel_diff;
use super::{ACCENT, DIM, ItemView, Keys, centred, draw_image, draw_image_no_upscale, fmt_bytes, parallel};
use crate::item::{file_name, fmt_time};
use crate::launch::which;

const STRIP: usize = 8;
const FPS: u32 = 12;
/// Widest frame sent to the terminal; above this, Sixel output per frame gets heavy enough to flicker.
const FRAME_PX: u32 = 640;
/// Pixels left free around each of two videos, so that they don't run into each other.
const GAP: u32 = 8;

pub struct Meta {
    duration: f64,
    width: u32,
    height: u32,
    codec: String,
    has_audio: bool,
}

/// A video being shown: one, or the before and after of a comparison.
#[derive(Clone)]
struct Source {
    path: PathBuf,
    /// When its last frame starts. Compared with a longer video, it stays on that frame.
    last: f64,
}

/// What the picture is made of.
#[derive(Clone, Copy, PartialEq, Debug)]
enum Shape {
    One(usize),
    /// Before and after, next to each other.
    Wide,
    /// Before above after.
    Tall,
    Diff,
}

impl Shape {
    /// Whichever way of showing two videos of this aspect makes them larger in `area` pixels.
    fn side(aspect: f64, (w, h): (f64, f64)) -> Self {
        let wide = (w / 2.0).min(h / aspect);
        let tall = w.min(h / 2.0 / aspect);
        if wide >= tall { Shape::Wide } else { Shape::Tall }
    }

    /// Videos across and down.
    fn grid(self) -> (u32, u32) {
        match self {
            Shape::Wide => (2, 1),
            Shape::Tall => (1, 2),
            Shape::One(_) | Shape::Diff => (1, 1),
        }
    }

    /// An ffmpeg that writes raw frames of `w`×`h` from `t` on, at playback speed when `live`.
    fn decoder(self, sources: &[Source], t: f64, (w, h): (u32, u32), live: bool) -> Command {
        let used = match self {
            Shape::One(i) => &sources[i..=i],
            _ => sources,
        };
        let mut cmd = Command::new("ffmpeg");
        cmd.args(["-v", "error"]);
        for s in used {
            cmd.args(["-ss", &format!("{:.3}", t.min(s.last))]);
            cmd.arg("-i").arg(&s.path);
        }
        let fps = if live { format!("fps={FPS},") } else { String::new() };
        let mut filter = match self {
            Shape::One(_) => format!("[0:v]{fps}scale={w}:{h}"),
            _ => {
                let (across, down) = self.grid();
                let (w, h) = (w / across, h / down);
                let tile = format!(
                    "{fps}scale={}:{}:force_original_aspect_ratio=decrease,pad={w}:{h}:-1:-1",
                    w.saturating_sub(GAP).max(1),
                    h.saturating_sub(GAP).max(1)
                );
                let stack = if self == Shape::Tall { "vstack" } else { "hstack" };
                format!("[0:v]{tile}[a];[1:v]{tile}[b];[a][b]{stack}")
            }
        };
        if live {
            // `-re` would also play what lies between the last keyframe and `t`, unseen.
            filter += ",realtime";
        } else {
            cmd.args(["-frames:v", "1"]);
        }
        cmd.args(["-an", "-filter_complex", &filter]);
        cmd.args(["-f", "rawvideo", "-pix_fmt", "rgb24", "-"]).stdin(Stdio::null());
        cmd
    }

    /// Bytes of a raw frame: before and after side by side where their difference is wanted.
    fn frame_bytes(self, (w, h): (u32, u32)) -> usize {
        (w * h * 3) as usize * if self == Shape::Diff { 2 } else { 1 }
    }

    fn picture(self, raw: Vec<u8>, (w, h): (u32, u32)) -> Option<RgbImage> {
        if self != Shape::Diff {
            return RgbImage::from_raw(w, h, raw);
        }
        let both = DynamicImage::ImageRgb8(RgbImage::from_raw(w * 2, h, raw)?);
        Some(pixel_diff(&both.crop_imm(0, 0, w, h), &both.crop_imm(w, 0, w, h)).0.into_rgb8())
    }
}

pub struct Loaded {
    sources: Vec<(Source, Meta)>,
    /// Height over width as displayed; the stream's own size ignores rotation.
    aspect: f64,
    shape: Shape,
    poster: DynamicImage,
}

/// None for a file with only sound in it.
pub fn load(path: &Path, at: f64) -> Result<Option<Loaded>> {
    need_ffmpeg()?;
    let (meta, poster) = std::thread::scope(|s| {
        let poster = s.spawn(|| frame_at(path, at, FRAME_PX));
        (probe(path), poster.join())
    });
    let Some(meta) = meta? else { return Ok(None) };
    let poster = match poster {
        Ok(Ok(img)) => img,
        _ => still(at.min(meta.duration), |t| frame_at(path, t, FRAME_PX))?,
    };
    let source = Source { path: path.into(), last: f64::INFINITY };
    Ok(Some(Loaded { sources: vec![(source, meta)], aspect: aspect(&poster), shape: Shape::One(0), poster }))
}

/// Two videos to compare, before and after. Either may be an image.
pub fn load_pair(paths: [&Path; 2], at: f64, picker: &Picker, area: Size) -> Result<Loaded> {
    need_ffmpeg()?;
    let source = |path: &Path| -> Result<(Source, Meta)> {
        let meta = probe(path).and_then(|m| m.context("no video stream")).with_context(|| file_name(path))?;
        // Just before the frame, as times are rounded.
        let last = (last_packet(path, "v:0").unwrap_or(0.0) - 0.002).max(0.0);
        Ok((Source { path: path.into(), last }, meta))
    };
    let sources = parallel(2, |i| source(paths[i])).into_iter().collect::<Result<Vec<_>>>()?;
    let aspect = aspect(&frame_at(paths[0], 0.0, FRAME_PX)?);
    let font = picker.font_size();
    let pixels = (area.width as f64 * font.width as f64, area.height as f64 * font.height as f64);
    let shape = Shape::side(aspect, pixels);
    let files: Vec<_> = sources.iter().map(|s| s.0.clone()).collect();
    let poster = still(at, |t| pair_at(&files, shape, t, aspect))?;
    Ok(Loaded { sources, aspect, shape, poster })
}

/// A frame to recognise a video by, a second in as many start blank.
pub fn thumbnail(path: &Path, max_w: u32) -> Result<DynamicImage> {
    still(1.0, |t| frame_at(path, t, max_w))
}

fn need_ffmpeg() -> Result<()> {
    if which("ffmpeg").is_none() || which("ffprobe").is_none() {
        bail!("video needs ffmpeg and ffprobe on PATH — press o to open it externally");
    }
    Ok(())
}

fn aspect(img: &DynamicImage) -> f64 {
    img.height().max(1) as f64 / img.width().max(1) as f64
}

/// None for a file with only sound in it.
fn probe(path: &Path) -> Result<Option<Meta>> {
    let out = Command::new("ffprobe")
        .args([
            "-v",
            "error",
            "-show_entries",
            "stream=codec_type,codec_name,width,height:format=duration",
            "-of",
            "json",
        ])
        .arg(path)
        .output()?;
    let v: Value = serde_json::from_slice(&out.stdout).context("ffprobe output")?;
    let streams = v["streams"].as_array().context("no streams")?;
    let has_audio = streams.iter().any(|s| s["codec_type"] == "audio");
    let Some(video) = streams.iter().find(|s| s["codec_type"] == "video") else {
        return if has_audio { Ok(None) } else { Err(anyhow!("no video stream")) };
    };
    let duration = v["format"]["duration"].as_str().and_then(|d| d.parse().ok());
    Ok(Some(Meta {
        duration: duration.or_else(|| last_packet(path, "")).unwrap_or(0.0),
        width: video["width"].as_u64().unwrap_or(0) as u32,
        height: video["height"].as_u64().unwrap_or(0) as u32,
        codec: video["codec_name"].as_str().unwrap_or("?").to_string(),
        has_audio,
    }))
}

/// When the last packet of `stream` starts, or of any stream if empty: the length of a file that doesn't
/// state one, such as a browser's recording.
fn last_packet(path: &Path, stream: &str) -> Option<f64> {
    let mut cmd = Command::new("ffprobe");
    if !stream.is_empty() {
        cmd.args(["-select_streams", stream]);
    }
    let args = ["-v", "error", "-show_entries", "packet=pts_time", "-of", "csv=p=0"];
    let out = cmd.args(args).arg(path).output().ok()?;
    let times = String::from_utf8_lossy(&out.stdout);
    times.lines().filter_map(|l| l.trim_end_matches(',').parse::<f64>().ok()).reduce(f64::max)
}

fn frame_at(path: &Path, t: f64, max_w: u32) -> Result<DynamicImage> {
    let out = Command::new("ffmpeg")
        .args(["-v", "error", "-ss", &format!("{t:.3}"), "-i"])
        .arg(path)
        .args(["-frames:v", "1", "-vf", &format!("scale='min({max_w},iw)':-2"), "-f", "image2pipe", "-c:v", "png", "-"])
        .stdin(Stdio::null())
        .output()?;
    if out.stdout.is_empty() {
        bail!("no frame at {t:.2}s");
    }
    Ok(image::load_from_memory(&out.stdout)?)
}

/// Before and after at `t`, each as large as a single video's frame.
fn pair_at(sources: &[Source], shape: Shape, t: f64, aspect: f64) -> Result<DynamicImage> {
    let (across, down) = shape.grid();
    let size = (FRAME_PX * across, (FRAME_PX as f64 * aspect).round().max(16.0) as u32 * down);
    let out = shape.decoder(sources, t, size, false).output()?;
    let whole = out.stdout.len() == shape.frame_bytes(size);
    let img = whole.then(|| shape.picture(out.stdout, size)).flatten();
    img.map(DynamicImage::ImageRgb8).with_context(|| format!("no frame at {t:.2}s"))
}

/// The `frame` shown at `t`, or the closest one before it: there is none at the very end, and audio can
/// outlast the video.
fn still(t: f64, frame: impl Fn(f64) -> Result<DynamicImage>) -> Result<DynamicImage> {
    let frame = [0.0, 0.1, 1.0, t].into_iter().find_map(|back| frame((t - back).max(0.0)).ok());
    frame.with_context(|| format!("no frame at {t:.2}s"))
}

/// A playback frame, already encoded on the reader thread when the terminal speaks Sixel.
enum Shown {
    Image(StatefulProtocol),
    Sixel { data: String, cols: u16, rows: u16 },
}

enum Decoded {
    Rgb(RgbImage),
    Sixel(String),
}

/// Fewer colours and light dithering cut a frame's Sixel size by roughly half at little visible cost.
fn encode_sixel(img: &RgbImage) -> Option<String> {
    let rgba = DynamicImage::ImageRgb8(img.clone()).to_rgba8();
    let opts = icy_sixel::EncodeOptions { max_colors: 96, diffusion: 0.25, ..Default::default() };
    icy_sixel::sixel_encode(rgba.as_raw(), img.width() as usize, img.height() as usize, &opts).ok()
}

/// Puts pre-encoded Sixel in place without erasing the area first. ratatui-image erases before
/// every image, which makes consecutive video frames flash; same-size frames fully cover each other.
fn render_sixel(f: &mut Frame, area: Rect, data: &str, cols: u16, rows: u16) {
    // Sixel can't be clipped; after the pane shrinks, frames of the right size are on their way.
    if cols > area.width || rows > area.height {
        return;
    }
    let x = area.x + area.width.saturating_sub(cols) / 2;
    let y = area.y + area.height.saturating_sub(rows) / 2;
    let target = Rect::new(x, y, cols, rows).intersection(area);
    let buf = f.buffer_mut();
    for (i, pos) in target.positions().enumerate() {
        if let Some(cell) = buf.cell_mut(pos) {
            if i == 0 {
                cell.set_symbol(data).set_diff_option(CellDiffOption::ForcedWidth(NonZeroU16::MIN));
            } else {
                cell.set_diff_option(CellDiffOption::Skip);
            }
        }
    }
}

struct Playback {
    child: Child,
    shape: Shape,
    /// Columns and rows its frames are sized for.
    cells: (u16, u16),
    frames: Receiver<Decoded>,
    started: Instant,
    from: f64,
}

impl Playback {
    fn start(
        sources: &[Source],
        shape: Shape,
        from: f64,
        (cols, rows, w, h): (u16, u16, u32, u32),
        sixel: bool,
    ) -> Result<Self> {
        let mut child =
            shape.decoder(sources, from, (w, h), true).stdout(Stdio::piped()).stderr(Stdio::null()).spawn()?;
        let mut stdout = child.stdout.take().context("ffmpeg stdout")?;
        let (tx, rx) = sync_channel(4);
        std::thread::spawn(move || {
            let mut buf = vec![0u8; shape.frame_bytes((w, h))];
            while stdout.read_exact(&mut buf).is_ok() {
                let Some(img) = shape.picture(buf.clone(), (w, h)) else { break };
                let frame = match sixel.then(|| encode_sixel(&img)).flatten() {
                    Some(data) => Decoded::Sixel(data),
                    None => Decoded::Rgb(img),
                };
                if tx.send(frame).is_err() {
                    break;
                }
            }
        });
        Ok(Self { child, shape, cells: (cols, rows), frames: rx, started: Instant::now(), from })
    }

    fn position(&self) -> f64 {
        self.from + self.started.elapsed().as_secs_f64()
    }
}

impl Drop for Playback {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

/// A moment, and what to show of it.
type Shot = (f64, Shape);

/// What a comparison shows.
#[derive(Clone, Copy, PartialEq)]
enum Mode {
    Side,
    Before,
    After,
    Diff,
}

pub struct VideoView {
    sources: Vec<Source>,
    duration: f64,
    mode: Mode,
    picker: Picker,
    aspect: f64,
    frame: Shown,
    /// What `frame` shows.
    shown: Shape,
    /// Evenly spaced frames, filled in as they are decoded.
    strip: Vec<(f64, Option<StatefulProtocol>)>,
    strip_frames: Receiver<(usize, DynamicImage)>,
    pos: f64,
    /// The frame being decoded for a paused seek, and what it is of.
    seeking: Option<(Shot, Receiver<Result<DynamicImage>>)>,
    playback: Option<Playback>,
    /// The sound of each source.
    audio: Vec<Option<Player>>,
    frame_area: Rect,
    error: Option<String>,
    info: String,
}

impl VideoView {
    pub fn new(l: Loaded, at: f64, picker: &Picker) -> Self {
        let info = describe(&l.sources);
        let duration = l.sources.iter().map(|(_, m)| m.duration).fold(0.0, f64::max);
        let times: Vec<f64> = (0..STRIP).map(|i| duration * (i as f64 + 0.5) / STRIP as f64).collect();
        let sound = |(s, m): &(Source, Meta)| m.has_audio.then(|| Player::new(Clip::soundtrack(&s.path, m.duration)));
        let audio = l.sources.iter().map(sound).collect();
        let sources: Vec<Source> = l.sources.into_iter().map(|(s, _)| s).collect();
        let (tx, strip_frames) = channel();
        let (video, at_times) = (sources[sources.len() - 1].clone(), times.clone());
        std::thread::spawn(move || {
            parallel(STRIP, |i| frame_at(&video.path, at_times[i].min(video.last), 320).map(|img| tx.send((i, img))));
        });
        Self {
            sources,
            mode: Mode::Side,
            picker: picker.clone(),
            aspect: l.aspect,
            frame: Shown::Image(picker.new_resize_protocol(l.poster)),
            shown: l.shape,
            strip: times.into_iter().map(|t| (t, None)).collect(),
            strip_frames,
            seeking: None,
            pos: at.min(duration),
            duration,
            playback: None,
            audio,
            frame_area: Rect::default(),
            error: None,
            info,
        }
    }

    fn playing(&self) -> bool {
        self.playback.is_some()
    }

    /// What the picture should be made of, for the mode and the space there is.
    fn shape(&self) -> Shape {
        if self.sources.len() == 1 {
            return Shape::One(0);
        }
        let font = self.picker.font_size();
        let area = self.frame_area;
        match self.mode {
            Mode::Side if area.is_empty() => self.shown,
            Mode::Side => Shape::side(
                self.aspect,
                (area.width as f64 * font.width as f64, area.height as f64 * font.height as f64),
            ),
            Mode::Before => Shape::One(0),
            Mode::After => Shape::One(1),
            Mode::Diff => Shape::Diff,
        }
    }

    /// The sound that goes with the picture: of the video shown, or of the after.
    fn sound(&mut self) -> Option<&mut Player> {
        let i = match self.mode {
            Mode::Before => 0,
            Mode::After => 1,
            _ => self.audio.iter().rposition(Option::is_some)?,
        };
        self.audio[i].as_mut()
    }

    /// Playback size in whole cells (so frames tile the same cells exactly) and the matching pixels.
    fn decode_size(&self) -> (u16, u16, u32, u32) {
        let font = self.picker.font_size();
        let (fw, fh) = (font.width.max(1) as f64, font.height.max(1) as f64);
        let (across, down) = self.shape().grid();
        let aspect = self.aspect * down as f64 / across as f64;
        let cap = if self.picker.protocol_type() == ProtocolType::Halfblocks { 320 } else { FRAME_PX };
        // Two videos share the pixels one may have.
        let cap = cap as f64 * (across as f64 / down as f64).sqrt();
        let mut cols = (self.frame_area.width as f64).min(cap / fw).max(8.0);
        let mut rows = (cols * fw * aspect / fh).round();
        if rows > self.frame_area.height as f64 {
            rows = (self.frame_area.height as f64).max(4.0);
            cols = (rows * fh / aspect / fw).round();
        }
        // Two videos take an even number of cells, so that both get the same.
        let (cols, rows) = (cols - cols % across as f64, rows - rows % down as f64);
        let (cols, rows) = (cols as u16, rows as u16);
        (cols, rows, cols as u32 * font.width as u32, rows as u32 * font.height as u32)
    }

    fn play_frames(&mut self) {
        let sixel = self.picker.protocol_type() == ProtocolType::Sixel;
        match Playback::start(&self.sources, self.shape(), self.pos, self.decode_size(), sixel) {
            Ok(p) => (self.playback, self.error) = (Some(p), None),
            Err(e) => self.error = Some(format!("{e:#}")),
        }
    }

    fn play(&mut self) {
        if self.pos >= self.duration - 0.1 {
            self.pos = 0.0;
        }
        self.seeking = None;
        self.play_frames();
        let pos = self.pos;
        if let Some(a) = self.sound()
            && pos < a.duration()
        {
            a.seek(pos);
            a.play();
        }
    }

    fn stop(&mut self) {
        if let Some(p) = self.playback.take() {
            self.pos = p.position().min(self.duration);
        }
        self.audio.iter_mut().flatten().for_each(Player::pause);
    }

    fn switch(&mut self, mode: Mode) {
        let was_playing = self.playing();
        self.stop();
        self.mode = mode;
        self.error = None;
        // Paused, `tick` notices that another picture is wanted.
        if was_playing && self.pos < self.duration - 0.1 {
            self.play();
        }
    }

    fn seek(&mut self, t: f64) {
        let was_playing = self.playing();
        self.stop();
        self.pos = t.clamp(0.0, self.duration);
        // At the end, `play` would start over.
        if was_playing && self.pos < self.duration - 0.1 {
            self.play();
        } else if self.seeking.is_none() {
            self.decode_still();
        }
    }

    fn decode_still(&mut self) {
        let (tx, rx) = channel();
        let (sources, shape, t, aspect) = (self.sources.clone(), self.shape(), self.pos, self.aspect);
        std::thread::spawn(move || {
            tx.send(still(t, |t| match shape {
                Shape::One(i) => frame_at(&sources[i].path, t.min(sources[i].last), FRAME_PX),
                _ => pair_at(&sources, shape, t, aspect),
            }))
        });
        self.seeking = Some(((t, shape), rx));
    }

    /// Takes in frames decoded in the background; returns whether any arrived.
    fn receive(&mut self) -> bool {
        let mut arrived = false;
        while let Ok((i, img)) = self.strip_frames.try_recv() {
            self.strip[i].1 = Some(self.picker.new_resize_protocol(img));
            arrived = true;
        }
        let Some((of, rx)) = &self.seeking else { return arrived };
        let decoded = match rx.try_recv() {
            Err(TryRecvError::Empty) => return arrived,
            r => r.unwrap_or_else(|_| Err(anyhow!("decoding crashed"))),
        };
        let (of, wanted) = (*of, (self.pos, self.shape()));
        self.seeking = None;
        match decoded {
            Ok(img) => {
                (self.frame, self.shown) = (Shown::Image(self.picker.new_resize_protocol(img)), of.1);
                self.error = None;
            }
            Err(e) => self.error = Some(format!("{e:#}")),
        }
        // Seeks made meanwhile were skipped, except the last.
        if of != wanted {
            self.decode_still();
        }
        true
    }

    /// Whether the last playback frame is now too big to draw.
    fn outgrown(&self) -> bool {
        let area = self.frame_area;
        matches!(self.frame, Shown::Sixel { cols, rows, .. } if cols > area.width || rows > area.height)
    }

    fn strip_index(&self) -> usize {
        ((self.pos / self.duration.max(0.001)) * STRIP as f64).floor().clamp(0.0, (STRIP - 1) as f64) as usize
    }
}

/// A line on the files: what two have in common once, and what changed as `before → after`.
fn describe(sources: &[(Source, Meta)]) -> String {
    let facts = sources.iter().map(|(s, m)| {
        [
            format!("{}×{}", m.width, m.height),
            fmt_time(m.duration),
            format!("{}{}", m.codec, if m.has_audio { " + audio" } else { "" }),
            std::fs::metadata(&s.path).map(|m| fmt_bytes(m.len())).unwrap_or_default(),
        ]
    });
    let merged = facts.reduce(|a, b| {
        std::array::from_fn(|i| if a[i] == b[i] { a[i].clone() } else { format!("{} → {}", a[i], b[i]) })
    });
    merged.unwrap_or_default().join(" · ")
}

impl ItemView for VideoView {
    fn render(&mut self, f: &mut Frame, area: Rect) {
        let strip_h = (area.height / 6).clamp(3, 8);
        let [label, main, strip, marker, bar] = Layout::vertical([
            Constraint::Length(if self.sources.len() > 1 { 1 } else { 0 }),
            Constraint::Fill(1),
            Constraint::Length(strip_h),
            Constraint::Length(1),
            Constraint::Length(1),
        ])
        .areas(area);
        self.frame_area = main;
        let drawn = match &mut self.frame {
            Shown::Image(proto) => draw_image_no_upscale(f, main, proto),
            Shown::Sixel { data, cols, rows } => {
                render_sixel(f, main, data, *cols, *rows);
                centred(Size::new(*cols, *rows), main)
            }
        };
        let names: &[&str] = match self.shown {
            Shape::Wide => &["before", "after"],
            Shape::Tall => &["before ▲ · ▼ after"],
            Shape::One(0) => &["before"],
            Shape::One(_) => &["after"],
            Shape::Diff => &["changed pixels"],
        };
        let above = Rect { x: drawn.x, width: drawn.width, ..label };
        let halves = Layout::horizontal(vec![Constraint::Fill(1); names.len()]).split(above);
        for (name, half) in names.iter().zip(halves.iter()) {
            f.render_widget(Paragraph::new(*name).fg(DIM).centered(), *half);
        }

        let cells = Layout::horizontal(vec![Constraint::Fill(1); self.strip.len().max(1)]).spacing(1).split(strip);
        let current = self.strip_index();
        for (i, ((_, proto), cell)) in self.strip.iter_mut().zip(cells.iter()).enumerate() {
            if let Some(proto) = proto {
                draw_image(f, *cell, proto);
            }
            let tick = if i == current { "▲" } else { "·" };
            let mark = Rect::new(cell.x, marker.y, cell.width, 1);
            f.render_widget(
                Paragraph::new(tick).centered().fg(if i == current { ACCENT } else { Color::DarkGray }),
                mark,
            );
        }
        let line = match &self.error {
            Some(e) => ratatui::text::Line::from(format!(" ⚠ {e}")).fg(Color::Yellow),
            None => progress_line(self.pos, self.duration, self.playing(), bar.width),
        };
        f.render_widget(line, bar);
    }

    fn key(&mut self, key: KeyCode) -> bool {
        let step = (self.duration / 20.0).clamp(1.0, 10.0);
        match key {
            KeyCode::Char(c @ ('1'..='4' | 'm' | 'd')) if self.sources.len() > 1 => {
                let modes = [Mode::Side, Mode::Before, Mode::After, Mode::Diff];
                self.switch(match c {
                    'm' => modes[(self.mode as usize + 1) % modes.len()],
                    'd' => Mode::Diff,
                    c => modes[c as usize - '1' as usize],
                });
            }
            KeyCode::Char(' ') => {
                if self.playing() {
                    self.stop()
                } else {
                    self.play()
                }
            }
            KeyCode::Right | KeyCode::Char('l') => self.seek(self.pos + step),
            KeyCode::Left | KeyCode::Char('h') => self.seek(self.pos - step),
            KeyCode::Char(']') => {
                if let Some(t) = self.strip.iter().map(|s| s.0).find(|t| *t > self.pos + 0.05) {
                    self.seek(t);
                }
            }
            KeyCode::Char('[') => {
                // While playing, the frame just jumped to is already a moment ago.
                let margin = if self.playing() { 1.0 } else { 0.05 };
                self.seek(self.strip.iter().map(|s| s.0).rfind(|t| *t < self.pos - margin).unwrap_or(0.0));
            }
            KeyCode::Home | KeyCode::Char('0') => self.seek(0.0),
            _ => return false,
        }
        true
    }

    /// Redraws only on a new frame or a new second on the clock.
    fn tick(&mut self) -> bool {
        let arrived = self.receive();
        let (cols, rows, ..) = self.decode_size();
        let shape = self.shape();
        let Some(p) = &mut self.playback else {
            if (self.outgrown() || self.shown != shape) && self.seeking.is_none() && self.error.is_none() {
                self.decode_still();
            }
            return arrived;
        };
        let second = self.pos as u64;
        self.pos = p.position().min(self.duration);
        if (p.cells, p.shape) != ((cols, rows), shape) {
            self.play_frames();
            return true;
        }
        let mut changed = arrived || self.pos as u64 != second;
        let mut latest = None;
        let ended = loop {
            match p.frames.try_recv() {
                Ok(img) => latest = Some(img),
                Err(TryRecvError::Empty) => break false,
                Err(TryRecvError::Disconnected) => break true,
            }
        };
        let failed = ended && !p.child.wait().is_ok_and(|s| s.success());
        if let Some(frame) = latest {
            self.frame = match frame {
                Decoded::Sixel(data) => Shown::Sixel { data, cols, rows },
                Decoded::Rgb(img) => Shown::Image(self.picker.new_resize_protocol(DynamicImage::ImageRgb8(img))),
            };
            self.shown = shape;
            changed = true;
        }
        if let Some(a) = self.sound() {
            changed |= a.tick() && ended;
        }
        if failed {
            self.stop();
            self.error = Some("ffmpeg couldn't play the file".into());
            return true;
        }
        // Sound can outlast the picture.
        if ended && !self.sound().is_some_and(|a| a.playing()) {
            self.stop();
            self.pos = self.duration;
            return true;
        }
        changed
    }

    fn info(&self) -> String {
        match self.audio.iter().flatten().find_map(|a| a.error.as_ref()) {
            Some(e) => format!("{} · ⚠ no sound: {e}", self.info),
            None => self.info.clone(),
        }
    }

    fn keys(&self) -> Keys {
        let mut keys = vec![("space", "play/pause"), ("←→", "seek")];
        if self.sources.len() > 1 {
            keys.extend([("m", "mode"), ("1-4", "side/before/after/diff")]);
        }
        keys.push(("[ ]", "filmstrip"));
        keys
    }

    fn path(&self) -> &Path {
        &self.sources[if self.mode == Mode::Before { 0 } else { self.sources.len() - 1 }].path
    }

    fn leave(&mut self) {
        self.stop();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn two_videos_are_placed_where_they_are_largest() {
        let (landscape, phone) = (9.0 / 16.0, 19.5 / 9.0);
        assert_eq!(Shape::side(landscape, (1100.0, 500.0)), Shape::Wide);
        assert_eq!(Shape::side(landscape, (600.0, 900.0)), Shape::Tall);
        assert_eq!(Shape::side(phone, (600.0, 900.0)), Shape::Wide);
    }
}
