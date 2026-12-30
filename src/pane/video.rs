//! Video: poster + filmstrip for scrubbing, low-rate playback decoded by ffmpeg.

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
use ratatui::layout::{Constraint, Layout, Rect};
use ratatui::style::{Color, Stylize};
use ratatui::widgets::Paragraph;
use ratatui_image::picker::{Picker, ProtocolType};
use ratatui_image::protocol::StatefulProtocol;
use serde_json::Value;

use super::audio::{Clip, Player, progress_line};
use super::{ACCENT, ItemView, Keys, draw_image, draw_image_no_upscale, fmt_bytes, parallel};
use crate::item::fmt_time;
use crate::launch::which;

const STRIP: usize = 8;
const FPS: u32 = 12;
/// Widest frame sent to the terminal; above this, Sixel output per frame gets heavy enough to flicker.
const FRAME_PX: u32 = 640;

pub struct Meta {
    duration: f64,
    width: u32,
    height: u32,
    codec: String,
    has_audio: bool,
}

pub struct Loaded {
    meta: Meta,
    poster: DynamicImage,
}

pub fn load(path: &Path, at: f64) -> Result<Loaded> {
    if which("ffmpeg").is_none() || which("ffprobe").is_none() {
        bail!("video needs ffmpeg and ffprobe on PATH — press o to open it externally");
    }
    let (meta, poster) = std::thread::scope(|s| {
        let poster = s.spawn(|| frame_at(path, at, FRAME_PX));
        (probe(path), poster.join())
    });
    let meta = meta?;
    let poster = match poster {
        Ok(Ok(img)) => img,
        _ => still(path, at.min(meta.duration))?,
    };
    Ok(Loaded { meta, poster })
}

fn probe(path: &Path) -> Result<Meta> {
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
    let video = streams.iter().find(|s| s["codec_type"] == "video").context("no video stream")?;
    let duration = v["format"]["duration"].as_str().and_then(|d| d.parse().ok());
    Ok(Meta {
        duration: duration.or_else(|| last_packet(path)).unwrap_or(0.0),
        width: video["width"].as_u64().unwrap_or(0) as u32,
        height: video["height"].as_u64().unwrap_or(0) as u32,
        codec: video["codec_name"].as_str().unwrap_or("?").to_string(),
        has_audio: streams.iter().any(|s| s["codec_type"] == "audio"),
    })
}

/// The length of a file that doesn't state one, such as a browser's recording.
fn last_packet(path: &Path) -> Option<f64> {
    let args = ["-v", "error", "-show_entries", "packet=pts_time", "-of", "csv=p=0"];
    let out = Command::new("ffprobe").args(args).arg(path).output().ok()?;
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

/// The frame shown at `t`, or the closest one before it: there is none at the very end, and audio can
/// outlast the video.
fn still(path: &Path, t: f64) -> Result<DynamicImage> {
    let frame = [0.0, 0.1, 1.0, t].into_iter().find_map(|back| frame_at(path, (t - back).max(0.0), FRAME_PX).ok());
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
    /// Columns and rows its frames are sized for.
    cells: (u16, u16),
    frames: Receiver<Decoded>,
    started: Instant,
    from: f64,
}

impl Playback {
    fn start(path: &Path, from: f64, (cols, rows, w, h): (u16, u16, u32, u32), sixel: bool) -> Result<Self> {
        let mut child = Command::new("ffmpeg")
            .args(["-v", "error", "-ss", &format!("{from:.3}"), "-re", "-i"])
            .arg(path)
            .args(["-an", "-vf", &format!("fps={FPS},scale={w}:{h}"), "-f", "rawvideo", "-pix_fmt", "rgb24", "-"])
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()?;
        let mut stdout = child.stdout.take().context("ffmpeg stdout")?;
        let (tx, rx) = sync_channel(4);
        std::thread::spawn(move || {
            let mut buf = vec![0u8; (w * h * 3) as usize];
            while stdout.read_exact(&mut buf).is_ok() {
                let Some(img) = RgbImage::from_raw(w, h, buf.clone()) else { break };
                let frame = match sixel.then(|| encode_sixel(&img)).flatten() {
                    Some(data) => Decoded::Sixel(data),
                    None => Decoded::Rgb(img),
                };
                if tx.send(frame).is_err() {
                    break;
                }
            }
        });
        Ok(Self { child, cells: (cols, rows), frames: rx, started: Instant::now(), from })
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

pub struct VideoView {
    path: PathBuf,
    meta: Meta,
    picker: Picker,
    /// Height over width as displayed; the stream's own size ignores rotation.
    aspect: f64,
    frame: Shown,
    /// Evenly spaced frames, filled in as they are decoded.
    strip: Vec<(f64, Option<StatefulProtocol>)>,
    strip_frames: Receiver<(usize, DynamicImage)>,
    pos: f64,
    /// The frame being decoded for a paused seek, and its position.
    seeking: Option<(f64, Receiver<Result<DynamicImage>>)>,
    playback: Option<Playback>,
    audio: Option<Player>,
    frame_area: Rect,
    error: Option<String>,
    info: String,
}

impl VideoView {
    pub fn new(path: PathBuf, l: Loaded, at: f64, picker: &Picker) -> Self {
        let size = std::fs::metadata(&path).map(|m| fmt_bytes(m.len())).unwrap_or_default();
        let m = &l.meta;
        let info = format!(
            "{}×{} · {} · {}{} · {size}",
            m.width,
            m.height,
            fmt_time(m.duration),
            m.codec,
            if m.has_audio { " + audio" } else { "" }
        );
        let times: Vec<f64> = (0..STRIP).map(|i| m.duration * (i as f64 + 0.5) / STRIP as f64).collect();
        let audio = m.has_audio.then(|| Player::new(Clip::soundtrack(&path, m.duration)));
        let (tx, strip_frames) = channel();
        let (video, at_times) = (path.clone(), times.clone());
        std::thread::spawn(move || {
            parallel(STRIP, |i| frame_at(&video, at_times[i], 320).map(|img| tx.send((i, img))));
        });
        Self {
            path,
            picker: picker.clone(),
            aspect: l.poster.height().max(1) as f64 / l.poster.width().max(1) as f64,
            frame: Shown::Image(picker.new_resize_protocol(l.poster)),
            strip: times.into_iter().map(|t| (t, None)).collect(),
            strip_frames,
            seeking: None,
            pos: at.min(l.meta.duration),
            meta: l.meta,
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

    /// Playback size in whole cells (so frames tile the same cells exactly) and the matching pixels.
    fn decode_size(&self) -> (u16, u16, u32, u32) {
        let font = self.picker.font_size();
        let (fw, fh) = (font.width.max(1) as f64, font.height.max(1) as f64);
        let cap = if self.picker.protocol_type() == ProtocolType::Halfblocks { 320 } else { FRAME_PX };
        let mut cols = (self.frame_area.width as f64).min(cap as f64 / fw).max(8.0);
        let mut rows = (cols * fw * self.aspect / fh).round();
        if rows > self.frame_area.height as f64 {
            rows = (self.frame_area.height as f64).max(4.0);
            cols = (rows * fh / self.aspect / fw).round();
        }
        let (cols, rows) = (cols as u16, rows as u16);
        (cols, rows, cols as u32 * font.width as u32, rows as u32 * font.height as u32)
    }

    fn play_frames(&mut self) {
        let sixel = self.picker.protocol_type() == ProtocolType::Sixel;
        match Playback::start(&self.path, self.pos, self.decode_size(), sixel) {
            Ok(p) => (self.playback, self.error) = (Some(p), None),
            Err(e) => self.error = Some(format!("{e:#}")),
        }
    }

    fn play(&mut self) {
        if self.pos >= self.meta.duration - 0.1 {
            self.pos = 0.0;
        }
        self.seeking = None;
        self.play_frames();
        if let Some(a) = &mut self.audio {
            a.seek(self.pos);
            a.play();
        }
    }

    fn stop(&mut self) {
        if let Some(p) = self.playback.take() {
            self.pos = p.position().min(self.meta.duration);
        }
        if let Some(a) = &mut self.audio {
            a.pause();
        }
    }

    fn seek(&mut self, t: f64) {
        let was_playing = self.playing();
        self.stop();
        self.pos = t.clamp(0.0, self.meta.duration);
        // At the end, `play` would start over.
        if was_playing && self.pos < self.meta.duration - 0.1 {
            self.play();
        } else if self.seeking.is_none() {
            self.decode_still();
        }
    }

    fn decode_still(&mut self) {
        let (tx, rx) = channel();
        let (path, t) = (self.path.clone(), self.pos);
        std::thread::spawn(move || tx.send(still(&path, t)));
        self.seeking = Some((t, rx));
    }

    /// Takes in frames decoded in the background; returns whether any arrived.
    fn receive(&mut self) -> bool {
        let mut arrived = false;
        while let Ok((i, img)) = self.strip_frames.try_recv() {
            self.strip[i].1 = Some(self.picker.new_resize_protocol(img));
            arrived = true;
        }
        let Some((t, rx)) = &self.seeking else { return arrived };
        let decoded = match rx.try_recv() {
            Err(TryRecvError::Empty) => return arrived,
            r => r.unwrap_or_else(|_| Err(anyhow!("decoding crashed"))),
        };
        let moved_on = *t != self.pos;
        self.seeking = None;
        match decoded {
            Ok(img) => (self.frame, self.error) = (Shown::Image(self.picker.new_resize_protocol(img)), None),
            Err(e) => self.error = Some(format!("{e:#}")),
        }
        // Seeks made meanwhile were skipped, except the last.
        if moved_on {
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
        ((self.pos / self.meta.duration.max(0.001)) * STRIP as f64).floor().clamp(0.0, (STRIP - 1) as f64) as usize
    }
}

impl ItemView for VideoView {
    fn render(&mut self, f: &mut Frame, area: Rect) {
        let strip_h = (area.height / 6).clamp(3, 8);
        let [main, strip, marker, bar] = Layout::vertical([
            Constraint::Fill(1),
            Constraint::Length(strip_h),
            Constraint::Length(1),
            Constraint::Length(1),
        ])
        .areas(area);
        self.frame_area = main;
        match &mut self.frame {
            Shown::Image(proto) => {
                draw_image_no_upscale(f, main, proto);
            }
            Shown::Sixel { data, cols, rows } => render_sixel(f, main, data, *cols, *rows),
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
            None => progress_line(self.pos, self.meta.duration, self.playing(), bar.width),
        };
        f.render_widget(line, bar);
    }

    fn key(&mut self, key: KeyCode) -> bool {
        let step = (self.meta.duration / 20.0).clamp(1.0, 10.0);
        match key {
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
        let Some(p) = &mut self.playback else {
            if self.outgrown() && self.seeking.is_none() && self.error.is_none() {
                self.decode_still();
            }
            return arrived;
        };
        let second = self.pos as u64;
        self.pos = p.position().min(self.meta.duration);
        if p.cells != (cols, rows) {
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
            changed = true;
        }
        if let Some(a) = &mut self.audio {
            changed |= a.tick() && ended;
        }
        if failed {
            self.stop();
            self.error = Some("ffmpeg couldn't play the file".into());
            return true;
        }
        // Sound can outlast the picture.
        if ended && !self.audio.as_ref().is_some_and(Player::playing) {
            self.stop();
            self.pos = self.meta.duration;
            return true;
        }
        changed
    }

    fn info(&self) -> String {
        match self.audio.as_ref().and_then(|a| a.error.as_ref()) {
            Some(e) => format!("{} · ⚠ no sound: {e}", self.info),
            None => self.info.clone(),
        }
    }

    fn keys(&self) -> Keys {
        vec![("space", "play/pause"), ("←→", "seek"), ("[ ]", "filmstrip")]
    }

    fn path(&self) -> &Path {
        &self.path
    }

    fn leave(&mut self) {
        self.stop();
    }
}
