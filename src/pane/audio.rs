//! Audio: decode to PCM, play through the platform's output, draw a waveform.

use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::Arc;
use std::time::Instant;

use anyhow::{Context, Result, bail};
use crossterm::event::KeyCode;
use ratatui::Frame;
use ratatui::layout::{Constraint, Layout, Rect};
use ratatui::style::{Color, Stylize};
use ratatui::symbols::Marker;
use ratatui::text::{Line, Span};
use ratatui::widgets::Paragraph;
use ratatui::widgets::canvas::{Canvas, Line as CLine};

use super::{ACCENT, ItemView, Keys, fmt_bytes};
use crate::item::fmt_time;
use crate::launch::which;

const PEAK_BUCKETS: usize = 4096;

#[derive(Clone)]
pub struct Pcm {
    pub samples: Arc<Vec<f32>>,
    pub rate: u32,
    pub channels: u16,
}

impl Pcm {
    pub fn duration(&self) -> f64 {
        self.samples.len() as f64 / (self.rate as f64 * self.channels as f64)
    }

    /// Max absolute amplitude per bucket, normalised so the loudest bucket is 1.0.
    fn peaks(&self, buckets: usize) -> Vec<f32> {
        let ch = self.channels as usize;
        let frames = self.samples.len() / ch;
        let per = frames.div_ceil(buckets).max(1);
        let raw: Vec<f32> = self.samples.chunks(per * ch).map(|c| c.iter().fold(0f32, |m, s| m.max(s.abs()))).collect();
        let top = raw.iter().copied().fold(f32::EPSILON, f32::max);
        raw.into_iter().map(|p| p / top).collect()
    }
}

/// Pure-Rust decode first; ffmpeg covers what symphonia can't (opus, audio tracks inside video).
pub fn decode(path: &Path) -> Result<Pcm> {
    decode_symphonia(path).or_else(|e| if which("ffmpeg").is_some() { decode_ffmpeg(path) } else { Err(e) })
}

/// Decodes audio held in memory, such as a speech endpoint's response; `ext` hints the format.
pub fn decode_bytes(bytes: Vec<u8>, ext: &str) -> Result<Pcm> {
    decode_source(Box::new(std::io::Cursor::new(bytes)), Some(ext))
}

fn decode_symphonia(path: &Path) -> Result<Pcm> {
    decode_source(Box::new(std::fs::File::open(path)?), path.extension().and_then(|e| e.to_str()))
}

fn decode_source(source: Box<dyn symphonia::core::io::MediaSource>, ext: Option<&str>) -> Result<Pcm> {
    use symphonia::core::codecs::audio::AudioDecoderOptions;
    use symphonia::core::errors::Error;
    use symphonia::core::formats::TrackType;
    use symphonia::core::formats::probe::Hint;
    use symphonia::core::io::MediaSourceStream;

    let mss = MediaSourceStream::new(source, Default::default());
    let mut hint = Hint::new();
    if let Some(ext) = ext {
        hint.with_extension(ext);
    }
    let mut format = symphonia::default::get_probe().probe(&hint, mss, Default::default(), Default::default())?;
    let track = format.default_track(TrackType::Audio).context("no audio track")?;
    let params = track.codec_params.as_ref().and_then(|p| p.audio()).context("no audio parameters")?;
    let mut decoder = symphonia::default::get_codecs().make_audio_decoder(params, &AudioDecoderOptions::default())?;
    let track_id = track.id;

    let (mut samples, mut rate, mut channels) = (Vec::new(), 0, 0);
    let mut chunk: Vec<f32> = Vec::new();
    while let Some(packet) = format.next_packet()? {
        if packet.track_id != track_id {
            continue;
        }
        match decoder.decode(&packet) {
            Ok(buf) => {
                rate = buf.spec().rate();
                channels = buf.spec().channels().count() as u16;
                chunk.resize(buf.samples_interleaved(), 0.0);
                buf.copy_to_slice_interleaved(&mut chunk);
                samples.extend_from_slice(&chunk);
            }
            Err(Error::DecodeError(_)) => {}
            Err(e) => return Err(e.into()),
        }
    }
    if samples.is_empty() || rate == 0 {
        bail!("no audio decoded");
    }
    Ok(Pcm { samples: Arc::new(samples), rate, channels })
}

pub fn decode_ffmpeg(path: &Path) -> Result<Pcm> {
    let out = Command::new("ffmpeg")
        .args(["-v", "error", "-i"])
        .arg(path)
        .args(["-vn", "-f", "f32le", "-ac", "2", "-ar", "48000", "-"])
        .stdin(Stdio::null())
        .output()?;
    if !out.status.success() || out.stdout.is_empty() {
        bail!("ffmpeg could not decode audio: {}", String::from_utf8_lossy(&out.stderr).trim());
    }
    let samples = out.stdout.as_chunks::<4>().0.iter().map(|b| f32::from_le_bytes(*b)).collect();
    Ok(Pcm { samples: Arc::new(samples), rate: 48000, channels: 2 })
}

// ── playback ────────────────────────────────────────────────────────────────

/// Plays `pcm` to the end, or until `keep_going` returns false.
pub fn play_until(pcm: &Pcm, keep_going: impl Fn() -> bool) -> Result<()> {
    let mut out = backend::Output::start(pcm, 0)?;
    // A stalled output device must not hold the process forever.
    let deadline = Instant::now() + std::time::Duration::from_secs_f64(pcm.duration() + 10.0);
    while !out.finished() && keep_going() && Instant::now() < deadline {
        std::thread::sleep(std::time::Duration::from_millis(50));
    }
    Ok(())
}

/// Position is tracked by wall clock; pause and seek restart output at an offset,
/// which keeps every backend down to "play these samples from here, or stop".
pub struct Player {
    pcm: Pcm,
    offset: f64,
    started: Option<Instant>,
    out: Option<backend::Output>,
    pub error: Option<String>,
}

impl Player {
    pub fn new(pcm: Pcm) -> Self {
        Self { pcm, offset: 0.0, started: None, out: None, error: None }
    }

    pub fn duration(&self) -> f64 {
        self.pcm.duration()
    }

    pub fn playing(&self) -> bool {
        self.started.is_some()
    }

    pub fn position(&self) -> f64 {
        let p = self.offset + self.started.map_or(0.0, |s| s.elapsed().as_secs_f64());
        p.min(self.duration())
    }

    pub fn play(&mut self) {
        if self.position() >= self.duration() - 0.05 {
            self.offset = 0.0;
        }
        let frame = (self.offset * self.pcm.rate as f64) as usize;
        match backend::Output::start(&self.pcm, frame * self.pcm.channels as usize) {
            Ok(out) => {
                self.out = Some(out);
                self.started = Some(Instant::now());
                self.error = None;
            }
            Err(e) => self.error = Some(format!("{e:#}")),
        }
    }

    pub fn pause(&mut self) {
        self.offset = self.position();
        self.started = None;
        self.out = None;
    }

    pub fn toggle(&mut self) {
        if self.playing() { self.pause() } else { self.play() }
    }

    pub fn seek(&mut self, t: f64) {
        let was_playing = self.playing();
        self.pause();
        self.offset = t.clamp(0.0, self.duration());
        if was_playing {
            self.play();
        }
    }

    /// Returns true while the playhead moves.
    pub fn tick(&mut self) -> bool {
        if self.playing() && self.position() >= self.duration() {
            self.pause();
        }
        self.playing()
    }
}

/// The program Linux playback pipes samples to, in order of preference.
#[cfg(target_os = "linux")]
pub fn linux_player() -> Option<&'static str> {
    ["pw-play", "paplay", "aplay", "ffplay"].into_iter().find(|cmd| crate::launch::which(cmd).is_some())
}

#[cfg(target_os = "linux")]
mod backend {
    //! Pipes raw f32 samples to whichever player the system has; no ALSA headers needed to build.
    use std::io::Write;
    use std::process::{Child, Command, Stdio};

    use anyhow::{Result, bail};

    use super::Pcm;

    pub struct Output(Child);

    impl Output {
        pub fn start(pcm: &Pcm, from: usize) -> Result<Self> {
            let (r, c) = (pcm.rate.to_string(), pcm.channels.to_string());
            let layout = if pcm.channels == 1 { "mono" } else { "stereo" };
            let candidates: [(&str, Vec<&str>); 4] = [
                ("pw-play", vec!["--rate", &r, "--channels", &c, "--format", "f32", "-"]),
                ("paplay", vec!["--raw", "--format=float32le", "--rate", &r, "--channels", &c]),
                ("aplay", vec!["-q", "-t", "raw", "-f", "FLOAT_LE", "-r", &r, "-c", &c, "-"]),
                (
                    "ffplay",
                    vec![
                        "-nodisp",
                        "-autoexit",
                        "-loglevel",
                        "quiet",
                        "-f",
                        "f32le",
                        "-ar",
                        &r,
                        "-ch_layout",
                        layout,
                        "-",
                    ],
                ),
            ];
            let player = super::linux_player();
            let Some((cmd, args)) = candidates.into_iter().find(|(cmd, _)| Some(*cmd) == player) else {
                bail!("no audio player found (install pipewire, pulseaudio-utils, alsa-utils or ffmpeg)");
            };
            let mut child = Command::new(cmd)
                .args(args)
                .stdin(Stdio::piped())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .spawn()?;
            let mut stdin = child.stdin.take().expect("piped stdin");
            let samples = pcm.samples.clone();
            std::thread::spawn(move || {
                for chunk in samples[from.min(samples.len())..].chunks(8192) {
                    let bytes: Vec<u8> = chunk.iter().flat_map(|s| s.to_le_bytes()).collect();
                    if stdin.write_all(&bytes).is_err() {
                        break;
                    }
                }
            });
            Ok(Self(child))
        }

        /// The player exits once it has played everything written to it.
        pub fn finished(&mut self) -> bool {
            matches!(self.0.try_wait(), Ok(Some(_)))
        }
    }

    impl Drop for Output {
        fn drop(&mut self) {
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }
}

#[cfg(not(target_os = "linux"))]
mod backend {
    //! Native output (CoreAudio, WASAPI) via rodio.
    use std::num::NonZero;

    use anyhow::{Context, Result};
    use rodio::buffer::SamplesBuffer;
    use rodio::{DeviceSinkBuilder, MixerDeviceSink, Player};

    use super::Pcm;

    pub struct Output {
        player: Player,
        _sink: MixerDeviceSink,
    }

    impl Output {
        pub fn start(pcm: &Pcm, from: usize) -> Result<Self> {
            let mut sink = DeviceSinkBuilder::open_default_sink().context("no audio output device")?;
            sink.log_on_drop(false);
            let player = Player::connect_new(sink.mixer());
            let channels = NonZero::new(pcm.channels).context("zero channels")?;
            let rate = NonZero::new(pcm.rate).context("zero sample rate")?;
            player.append(SamplesBuffer::new(channels, rate, pcm.samples[from.min(pcm.samples.len())..].to_vec()));
            Ok(Self { player, _sink: sink })
        }

        pub fn finished(&mut self) -> bool {
            self.player.empty()
        }
    }

    impl Drop for Output {
        fn drop(&mut self) {
            self.player.stop();
        }
    }
}

// ── view ────────────────────────────────────────────────────────────────────

pub struct AudioView {
    path: PathBuf,
    player: Player,
    peaks: Vec<f32>,
    info: String,
}

impl AudioView {
    pub fn new(path: PathBuf, pcm: Pcm, at: Option<f64>) -> Self {
        let peaks = pcm.peaks(PEAK_BUCKETS);
        let size = std::fs::metadata(&path).map(|m| fmt_bytes(m.len())).unwrap_or_default();
        let ch = match pcm.channels {
            1 => "mono".to_string(),
            2 => "stereo".to_string(),
            n => format!("{n} ch"),
        };
        let info = format!("{} · {:.1} kHz · {ch} · {size}", fmt_time(pcm.duration()), pcm.rate as f64 / 1000.0);
        let mut player = Player::new(pcm);
        if let Some(t) = at {
            player.seek(t);
        }
        Self { path, player, peaks, info }
    }
}

pub fn draw_waveform(f: &mut Frame, area: Rect, peaks: &[f32], progress: f64) {
    let cols = area.width as usize * 2;
    let played = (progress * cols as f64) as usize;
    let canvas =
        Canvas::default().marker(Marker::HalfBlock).x_bounds([0.0, cols as f64]).y_bounds([-1.0, 1.0]).paint(|ctx| {
            for x in 0..cols {
                let (lo, hi) = (x * peaks.len() / cols, ((x + 1) * peaks.len() / cols).max(x * peaks.len() / cols + 1));
                let p = peaks[lo..hi.min(peaks.len())].iter().copied().fold(0.02f32, f32::max) as f64;
                let color = if x < played { ACCENT } else { Color::DarkGray };
                ctx.draw(&CLine::new(x as f64, -p, x as f64, p, color));
            }
            ctx.draw(&CLine::new(played as f64, -1.0, played as f64, 1.0, Color::White));
        });
    f.render_widget(canvas, area);
}

pub fn progress_line(pos: f64, dur: f64, playing: bool, width: u16) -> Line<'static> {
    let label = format!(" {} / {} ", fmt_time(pos), fmt_time(dur));
    let bar_w = (width as usize).saturating_sub(label.len() + 3);
    let filled = ((pos / dur.max(0.001)) * bar_w as f64).round() as usize;
    Line::from(vec![
        Span::raw(if playing { " ▶" } else { " ⏸" }).fg(ACCENT),
        Span::raw(label),
        Span::raw("━".repeat(filled.min(bar_w))).fg(ACCENT),
        Span::raw("─".repeat(bar_w.saturating_sub(filled))).fg(Color::DarkGray),
    ])
}

impl ItemView for AudioView {
    fn render(&mut self, f: &mut Frame, area: Rect) {
        let [wave, bar, err] =
            Layout::vertical([Constraint::Fill(1), Constraint::Length(1), Constraint::Length(1)]).areas(area);
        let dur = self.player.duration();
        draw_waveform(
            f,
            wave.inner(ratatui::layout::Margin::new(1, 0)),
            &self.peaks,
            self.player.position() / dur.max(0.001),
        );
        f.render_widget(progress_line(self.player.position(), dur, self.player.playing(), bar.width), bar);
        if let Some(e) = &self.player.error {
            f.render_widget(Paragraph::new(format!(" ⚠ {e}")).fg(Color::Yellow), err);
        }
    }

    fn key(&mut self, key: KeyCode) -> bool {
        let step = (self.player.duration() / 20.0).clamp(1.0, 10.0);
        let pos = self.player.position();
        match key {
            KeyCode::Char(' ') => self.player.toggle(),
            KeyCode::Right | KeyCode::Char('l') => self.player.seek(pos + step),
            KeyCode::Left | KeyCode::Char('h') => self.player.seek(pos - step),
            KeyCode::Home | KeyCode::Char('0') => self.player.seek(0.0),
            _ => return false,
        }
        true
    }

    fn tick(&mut self) -> bool {
        self.player.tick()
    }

    fn info(&self) -> String {
        self.info.clone()
    }

    fn keys(&self) -> Keys {
        vec![("space", "play/pause"), ("←→", "seek"), ("0", "start")]
    }

    fn path(&self) -> &Path {
        &self.path
    }

    fn has_graphics(&self) -> bool {
        false
    }

    fn leave(&mut self) {
        self.player.pause();
    }
}
