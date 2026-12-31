//! Audio: decode to PCM, play through the platform's output, draw a waveform.

use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdout, Command, Stdio};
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
use symphonia::core::codecs::audio::{AudioDecoder, AudioDecoderOptions};
use symphonia::core::formats::probe::Hint;
use symphonia::core::formats::{FormatReader, SeekMode, SeekTo, TrackType};
use symphonia::core::io::{MediaSource, MediaSourceStream};
use symphonia::core::units::{Time, TimeBase};

use super::{ACCENT, ItemView, Keys, fmt_bytes};
use crate::item::fmt_time;
use crate::launch::which;

const PEAK_BUCKETS: usize = 4096;

/// Interleaved samples.
pub struct Pcm {
    pub samples: Vec<f32>,
    pub rate: u32,
    pub channels: u16,
}

/// Decodes audio held in memory, such as a speech endpoint's response; `ext` hints the format.
pub fn decode_bytes(bytes: Vec<u8>, ext: &str) -> Result<Pcm> {
    let mut decoder = Native::new(Box::new(std::io::Cursor::new(bytes)), Some(ext))?;
    let mut all = decoder.next()?.context("no audio decoded")?;
    while let Some(pcm) = decoder.next()? {
        all.samples.extend(pcm.samples);
    }
    Ok(all)
}

/// An audio file, or a video's soundtrack. Decoded as it plays, so its length costs no memory.
#[derive(Clone)]
pub struct Clip {
    path: PathBuf,
    rate: u32,
    channels: u16,
    duration: f64,
    ffmpeg: bool,
}

impl Clip {
    /// Reads a file through once for its length and waveform. Pure-Rust decode first; ffmpeg covers
    /// what symphonia can't (opus, audio tracks inside video).
    pub fn scan(path: &Path) -> Result<(Self, Vec<f32>)> {
        Self::scan_with(path, false)
            .or_else(|e| if which("ffmpeg").is_some() { Self::scan_with(path, true) } else { Err(e) })
    }

    fn scan_with(path: &Path, ffmpeg: bool) -> Result<(Self, Vec<f32>)> {
        let mut decoder = Decoder::open(path, ffmpeg, 0.0)?;
        let (mut frames, mut rate, mut channels, mut peaks) = (0, 0, 0, Peaks::default());
        while let Some(pcm) = decoder.next()? {
            (rate, channels) = (pcm.rate, pcm.channels);
            frames += pcm.samples.len() / channels as usize;
            peaks.add(&pcm);
        }
        if frames == 0 {
            bail!("no audio decoded");
        }
        let duration = frames as f64 / rate as f64;
        Ok((Self { path: path.to_path_buf(), rate, channels, duration, ffmpeg }, peaks.normalised()))
    }

    pub fn soundtrack(video: &Path, duration: f64) -> Self {
        Self { path: video.to_path_buf(), rate: FFMPEG_RATE, channels: FFMPEG_CHANNELS, duration, ffmpeg: true }
    }

    /// Decodes from `at` seconds on, until the end or until `sink` returns false.
    fn feed(&self, at: f64, mut sink: impl FnMut(Vec<f32>) -> bool) {
        let Ok(mut decoder) = Decoder::open(&self.path, self.ffmpeg, at) else { return };
        while let Ok(Some(pcm)) = decoder.next() {
            if !sink(pcm.samples) {
                return;
            }
        }
    }
}

/// The loudest sample of each stretch of audio, in at most twice `PEAK_BUCKETS` stretches: they double
/// in length whenever there would be more.
struct Peaks {
    values: Vec<f32>,
    stretch: usize,
    peak: f32,
    frames: usize,
}

impl Default for Peaks {
    fn default() -> Self {
        Self { values: Vec::new(), stretch: 1, peak: 0.0, frames: 0 }
    }
}

impl Peaks {
    fn add(&mut self, pcm: &Pcm) {
        let channels = pcm.channels as usize;
        let mut rest = &pcm.samples[..];
        while !rest.is_empty() {
            let (now, later) = rest.split_at(((self.stretch - self.frames) * channels).min(rest.len()));
            self.peak = now.iter().fold(self.peak, |m, s| m.max(s.abs()));
            self.frames += now.len() / channels;
            rest = later;
            if self.frames == self.stretch {
                self.values.push(self.peak);
                (self.peak, self.frames) = (0.0, 0);
            }
            if self.values.len() == 2 * PEAK_BUCKETS {
                self.values = self.values.chunks(2).map(|c| c[0].max(c[1])).collect();
                self.stretch *= 2;
            }
        }
    }

    /// Scaled so the loudest is 1.0.
    fn normalised(mut self) -> Vec<f32> {
        if self.frames > 0 {
            self.values.push(self.peak);
        }
        let top = self.values.iter().copied().fold(f32::EPSILON, f32::max);
        self.values.into_iter().map(|p| p / top).collect()
    }
}

enum Decoder {
    Native(Native),
    Ffmpeg(Ffmpeg),
}

impl Decoder {
    fn open(path: &Path, ffmpeg: bool, at: f64) -> Result<Self> {
        if ffmpeg {
            return Ok(Self::Ffmpeg(Ffmpeg::open(path, at)?));
        }
        let open = || Native::new(Box::new(std::fs::File::open(path)?), path.extension().and_then(|e| e.to_str()));
        let mut native = open()?;
        if at > 0.0 && native.seek(at).is_err() {
            native = open()?;
            native.skip = at;
        }
        Ok(Self::Native(native))
    }

    /// The next stretch of audio; `None` at the end.
    fn next(&mut self) -> Result<Option<Pcm>> {
        match self {
            Self::Native(d) => d.next(),
            Self::Ffmpeg(d) => d.next(),
        }
    }
}

struct Native {
    format: Box<dyn FormatReader>,
    decoder: Box<dyn AudioDecoder>,
    track: u32,
    time_base: Option<TimeBase>,
    /// Seconds still to drop, after a seek that landed early.
    skip: f64,
}

impl Native {
    fn new(source: Box<dyn MediaSource>, ext: Option<&str>) -> Result<Self> {
        let mss = MediaSourceStream::new(source, Default::default());
        let mut hint = Hint::new();
        if let Some(ext) = ext {
            hint.with_extension(ext);
        }
        let format = symphonia::default::get_probe().probe(&hint, mss, Default::default(), Default::default())?;
        let track = format.default_track(TrackType::Audio).context("no audio track")?;
        let params = track.codec_params.as_ref().and_then(|p| p.audio()).context("no audio parameters")?;
        let decoder = symphonia::default::get_codecs().make_audio_decoder(params, &AudioDecoderOptions::default())?;
        let (track, time_base) = (track.id, track.time_base);
        Ok(Self { format, decoder, track, time_base, skip: 0.0 })
    }

    fn seek(&mut self, at: f64) -> Result<()> {
        let time = Time::try_from_secs_f64(at).context("position out of range")?;
        let to = self.format.seek(SeekMode::Accurate, SeekTo::Time { time, track_id: Some(self.track) })?;
        self.decoder.reset();
        let secs = |ts| self.time_base.and_then(|b| b.calc_time(ts)).map(|t| t.as_secs_f64());
        self.skip = (at - secs(to.actual_ts).context("no time base")?).max(0.0);
        Ok(())
    }

    fn next(&mut self) -> Result<Option<Pcm>> {
        while let Some(packet) = self.format.next_packet()? {
            if packet.track_id != self.track {
                continue;
            }
            let buf = match self.decoder.decode(&packet) {
                Ok(buf) => buf,
                Err(symphonia::core::errors::Error::DecodeError(_)) => continue,
                Err(e) => return Err(e.into()),
            };
            let (rate, channels) = (buf.spec().rate(), buf.spec().channels().count() as u16);
            let mut samples = vec![0.0; buf.samples_interleaved()];
            buf.copy_to_slice_interleaved(&mut samples);
            if self.skip > 0.0 {
                let drop = ((self.skip * rate as f64).round() as usize * channels as usize).min(samples.len());
                samples.drain(..drop);
                self.skip -= (drop / channels.max(1) as usize) as f64 / rate as f64;
                if samples.is_empty() {
                    continue;
                }
                self.skip = 0.0;
            }
            if !samples.is_empty() {
                return Ok(Some(Pcm { samples, rate, channels }));
            }
        }
        Ok(None)
    }
}

const FFMPEG_RATE: u32 = 48_000;
const FFMPEG_CHANNELS: u16 = 2;

struct Ffmpeg {
    child: Child,
    out: ChildStdout,
}

impl Ffmpeg {
    fn open(path: &Path, at: f64) -> Result<Self> {
        let mut child = Command::new("ffmpeg")
            .args(["-v", "error", "-ss", &format!("{at:.3}"), "-i"])
            .arg(path)
            .args(["-vn", "-f", "f32le", "-ac", &FFMPEG_CHANNELS.to_string(), "-ar", &FFMPEG_RATE.to_string(), "-"])
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()?;
        let out = child.stdout.take().context("ffmpeg stdout")?;
        Ok(Self { child, out })
    }

    fn next(&mut self) -> Result<Option<Pcm>> {
        let mut bytes = Vec::new();
        self.out.by_ref().take(64 << 10).read_to_end(&mut bytes)?;
        let samples: Vec<f32> = bytes.as_chunks::<4>().0.iter().map(|b| f32::from_le_bytes(*b)).collect();
        Ok((!samples.is_empty()).then_some(Pcm { samples, rate: FFMPEG_RATE, channels: FFMPEG_CHANNELS }))
    }
}

impl Drop for Ffmpeg {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

// ── playback ────────────────────────────────────────────────────────────────

const STREAM_RATE: u32 = 24_000;
/// How far writing may run ahead of playback, which bounds how late a stop takes effect.
const AHEAD: f64 = 0.4;

/// One output kept open across clips, playing silence whenever nothing is ready, so an output
/// device (such as Bluetooth earbuds) woken when it opens stays awake until the end.
pub struct Stream {
    sink: backend::Sink,
    opened: Instant,
    frames: usize,
}

impl Stream {
    pub fn open() -> Result<Self> {
        Ok(Self { sink: backend::Sink::open(STREAM_RATE, 1)?, opened: Instant::now(), frames: 0 })
    }

    fn written(&self) -> f64 {
        self.frames as f64 / STREAM_RATE as f64
    }

    fn write(&mut self, samples: &[f32]) -> Result<()> {
        self.sink.write(samples)?;
        self.frames += samples.len();
        Ok(())
    }

    /// Writes silence up to just ahead of playback, without blocking.
    pub fn fill(&mut self) -> Result<()> {
        let short = self.opened.elapsed().as_secs_f64() + AHEAD - self.written();
        if short > 0.0 {
            self.write(&vec![0.0; (short * STREAM_RATE as f64) as usize])?;
        }
        Ok(())
    }

    /// Writes silence until `secs` of audio have been written in all. False once `keep_going` is.
    pub fn pad_to(&mut self, secs: f64, keep_going: &impl Fn() -> bool) -> Result<bool> {
        let frames = ((secs - self.written()).max(0.0) * STREAM_RATE as f64) as usize;
        self.paced(&vec![0.0; frames], keep_going)
    }

    pub fn play(&mut self, pcm: &Pcm, keep_going: &impl Fn() -> bool) -> Result<bool> {
        self.paced(&to_stream_format(pcm), keep_going)
    }

    fn paced(&mut self, samples: &[f32], keep_going: &impl Fn() -> bool) -> Result<bool> {
        for chunk in samples.chunks(STREAM_RATE as usize / 20) {
            while self.written() - self.opened.elapsed().as_secs_f64() > AHEAD {
                if !keep_going() {
                    return Ok(false);
                }
                std::thread::sleep(std::time::Duration::from_millis(10));
            }
            self.write(chunk)?;
        }
        Ok(keep_going())
    }

    /// Waits for everything written to play.
    pub fn finish(mut self, keep_going: &impl Fn() -> bool) {
        self.sink.drain(keep_going);
    }
}

/// Mono at `STREAM_RATE`; linear resampling is plenty for speech.
fn to_stream_format(pcm: &Pcm) -> Vec<f32> {
    let ch = pcm.channels.max(1) as usize;
    let mono: Vec<f32> = pcm.samples.chunks(ch).map(|f| f.iter().sum::<f32>() / ch as f32).collect();
    if pcm.rate == STREAM_RATE {
        return mono;
    }
    let step = pcm.rate as f64 / STREAM_RATE as f64;
    (0..(mono.len() as f64 / step) as usize)
        .map(|i| {
            let x = i as f64 * step;
            let (j, t) = (x as usize, x.fract() as f32);
            let a = mono[j];
            a + (mono.get(j + 1).copied().unwrap_or(a) - a) * t
        })
        .collect()
}

/// Position is tracked by wall clock; pause and seek restart output at an offset,
/// which keeps every backend down to "play this from here, or stop".
pub struct Player {
    clip: Clip,
    offset: f64,
    started: Option<Instant>,
    out: Option<backend::Output>,
    pub error: Option<String>,
}

impl Player {
    pub fn new(clip: Clip) -> Self {
        Self { clip, offset: 0.0, started: None, out: None, error: None }
    }

    pub fn duration(&self) -> f64 {
        self.clip.duration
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
        match backend::Output::start(&self.clip, self.offset) {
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
        // At the end, `play` would start over.
        if was_playing && self.offset < self.duration() - 0.05 {
            self.play();
        }
    }

    /// Returns true when the playhead moved or playback ended.
    pub fn tick(&mut self) -> bool {
        let (Some(started), Some(out)) = (self.started, &mut self.out) else { return false };
        let over = self.offset + started.elapsed().as_secs_f64() - self.clip.duration;
        if let Some(e) = out.failure(over) {
            self.pause();
            self.error = Some(e);
        } else if over >= 0.0 && out.finished() {
            self.pause();
        }
        true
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
    use std::io::ErrorKind;
    use std::io::Write;
    use std::os::fd::AsRawFd;
    use std::process::{Child, ChildStdin, Command, Stdio};
    use std::sync::{Arc, Mutex};
    use std::time::{Duration, Instant};

    use anyhow::{Context, Result, bail};

    use super::Clip;

    fn spawn(rate: u32, channels: u16) -> Result<(Child, ChildStdin, &'static str)> {
        let (r, c) = (rate.to_string(), channels.to_string());
        let layout = if channels == 1 { "mono" } else { "stereo" };
        let candidates: [(&str, Vec<&str>); 4] = [
            ("pw-play", vec!["--rate", &r, "--channels", &c, "--format", "f32", "-"]),
            // WSLg's sound server now and then drops whatever is buffered when it wakes: 2 s by default,
            // which is all of a short clip.
            ("paplay", vec!["--raw", "--format=float32le", "--rate", &r, "--channels", &c, "--latency-msec=200"]),
            ("aplay", vec!["-q", "-t", "raw", "-f", "FLOAT_LE", "-r", &r, "-c", &c, "-"]),
            (
                "ffplay",
                vec!["-nodisp", "-autoexit", "-loglevel", "quiet", "-f", "f32le", "-ar", &r, "-ch_layout", layout, "-"],
            ),
        ];
        let player = super::linux_player();
        let Some((cmd, args)) = candidates.into_iter().find(|(cmd, _)| Some(*cmd) == player) else {
            bail!("no audio player found (install pipewire, pulseaudio-utils, alsa-utils or ffmpeg)");
        };
        let mut child =
            Command::new(cmd).args(args).stdin(Stdio::piped()).stdout(Stdio::null()).stderr(Stdio::null()).spawn()?;
        let stdin = child.stdin.take().expect("piped stdin");
        Ok((child, stdin, cmd))
    }

    /// A player that takes no audio for this long has stalled, usually on a sound server that
    /// stopped responding; without a limit, speech would wait on it forever.
    const STALL: Duration = Duration::from_secs(3);
    /// How long the last of a clip may take to play out.
    const OVERRUN: f64 = 2.0;
    const SERVER_HINT: &str = "is the sound server running? (check `pactl info`)";

    fn bytes(samples: &[f32]) -> Vec<u8> {
        samples.iter().flat_map(|s| s.to_le_bytes()).collect()
    }

    pub struct Output {
        child: Child,
        player: &'static str,
        /// Since when the player has been taking the current stretch of audio.
        writing: Arc<Mutex<Option<Instant>>>,
    }

    impl Output {
        pub fn start(clip: &Clip, at: f64) -> Result<Self> {
            let (child, mut stdin, player) = spawn(clip.rate, clip.channels)?;
            let clip = clip.clone();
            let writing = Arc::new(Mutex::new(None));
            let shared = Arc::clone(&writing);
            std::thread::spawn(move || {
                clip.feed(at, |samples| {
                    *shared.lock().unwrap() = Some(Instant::now());
                    let taken = stdin.write_all(&bytes(&samples)).is_ok();
                    *shared.lock().unwrap() = None;
                    taken
                })
            });
            Ok(Self { child, player, writing })
        }

        /// Why the player gave up, if it did, `over` seconds after the clip should have ended.
        pub fn failure(&mut self, over: f64) -> Option<String> {
            match self.child.try_wait().ok()? {
                Some(status) => (!status.success()).then(|| format!("{} exited: {SERVER_HINT}", self.player)),
                None => {
                    let stuck = self.writing.lock().unwrap().is_some_and(|since| since.elapsed() > STALL);
                    (stuck || over > OVERRUN).then(|| format!("{} stopped taking audio: {SERVER_HINT}", self.player))
                }
            }
        }

        /// The player exits once it has played everything.
        pub fn finished(&mut self) -> bool {
            !matches!(self.child.try_wait(), Ok(None))
        }
    }

    impl Drop for Output {
        fn drop(&mut self) {
            let _ = self.child.kill();
            let _ = self.child.wait();
        }
    }

    /// Output fed as audio becomes available.
    pub struct Sink {
        child: Child,
        stdin: Option<ChildStdin>,
        player: &'static str,
    }

    impl Sink {
        pub fn open(rate: u32, channels: u16) -> Result<Self> {
            let (child, stdin, player) = spawn(rate, channels)?;
            // SAFETY: fcntl on a pipe this struct owns.
            unsafe {
                let fd = stdin.as_raw_fd();
                libc::fcntl(fd, libc::F_SETFL, libc::fcntl(fd, libc::F_GETFL) | libc::O_NONBLOCK);
            }
            Ok(Self { child, stdin: Some(stdin), player })
        }

        pub fn write(&mut self, samples: &[f32]) -> Result<()> {
            let bytes = bytes(samples);
            let stdin = self.stdin.as_mut().context("output closed")?;
            let (mut rest, mut progress) = (&bytes[..], Instant::now());
            while !rest.is_empty() {
                match stdin.write(rest) {
                    Ok(n) => (rest, progress) = (&rest[n..], Instant::now()),
                    Err(e) if e.kind() == ErrorKind::WouldBlock && progress.elapsed() < STALL => {
                        std::thread::sleep(Duration::from_millis(10))
                    }
                    Err(e) if e.kind() == ErrorKind::WouldBlock => {
                        bail!("{} stopped taking audio: {SERVER_HINT}", self.player)
                    }
                    Err(e) if e.kind() == ErrorKind::BrokenPipe => bail!("{} exited: {SERVER_HINT}", self.player),
                    Err(e) => return Err(e.into()),
                }
            }
            Ok(())
        }

        /// Ends the input; the player exits once it has played the rest.
        pub fn drain(&mut self, keep_going: &dyn Fn() -> bool) {
            self.stdin = None;
            let deadline = Instant::now() + STALL;
            while keep_going() && Instant::now() < deadline && matches!(self.child.try_wait(), Ok(None)) {
                std::thread::sleep(Duration::from_millis(20));
            }
        }
    }

    impl Drop for Sink {
        fn drop(&mut self) {
            let _ = self.child.kill();
            let _ = self.child.wait();
        }
    }
}

#[cfg(not(target_os = "linux"))]
mod backend {
    //! Native output (CoreAudio, WASAPI) via rodio.
    use std::num::NonZero;
    use std::sync::mpsc::{Receiver, sync_channel};
    use std::time::Duration;

    use anyhow::{Context, Result};
    use rodio::buffer::SamplesBuffer;
    use rodio::{ChannelCount, DeviceSinkBuilder, MixerDeviceSink, Player, SampleRate, Source};

    use super::Clip;

    pub struct Output {
        player: Player,
        _sink: MixerDeviceSink,
    }

    impl Output {
        fn open() -> Result<Self> {
            let mut sink = DeviceSinkBuilder::open_default_sink().context("no audio output device")?;
            sink.log_on_drop(false);
            Ok(Self { player: Player::connect_new(sink.mixer()), _sink: sink })
        }

        pub fn start(clip: &Clip, at: f64) -> Result<Self> {
            let out = Self::open()?;
            let (channels, rate) = spec(clip.rate, clip.channels)?;
            let (tx, rx) = sync_channel(8);
            let clip = clip.clone();
            std::thread::spawn(move || clip.feed(at, |samples| tx.send(samples).is_ok()));
            out.player.append(Fed { rx, now: Vec::new().into_iter(), channels, rate });
            Ok(out)
        }

        pub fn failure(&mut self, _over: f64) -> Option<String> {
            None
        }

        pub fn finished(&mut self) -> bool {
            self.player.empty()
        }
    }

    fn spec(rate: u32, channels: u16) -> Result<(ChannelCount, SampleRate)> {
        Ok((NonZero::new(channels).context("zero channels")?, NonZero::new(rate).context("zero sample rate")?))
    }

    /// Audio that arrives from a decoding thread as it plays.
    struct Fed {
        rx: Receiver<Vec<f32>>,
        now: std::vec::IntoIter<f32>,
        channels: ChannelCount,
        rate: SampleRate,
    }

    impl Iterator for Fed {
        type Item = f32;

        fn next(&mut self) -> Option<f32> {
            loop {
                if let Some(sample) = self.now.next() {
                    return Some(sample);
                }
                self.now = self.rx.recv().ok()?.into_iter();
            }
        }
    }

    impl Source for Fed {
        fn current_span_len(&self) -> Option<usize> {
            None
        }

        fn channels(&self) -> ChannelCount {
            self.channels
        }

        fn sample_rate(&self) -> SampleRate {
            self.rate
        }

        fn total_duration(&self) -> Option<Duration> {
            None
        }
    }

    /// Output fed as audio becomes available.
    pub struct Sink {
        out: Output,
        channels: ChannelCount,
        rate: SampleRate,
    }

    impl Sink {
        pub fn open(rate: u32, channels: u16) -> Result<Self> {
            let (channels, rate) = spec(rate, channels)?;
            Ok(Self { out: Output::open()?, channels, rate })
        }

        pub fn write(&mut self, samples: &[f32]) -> Result<()> {
            self.out.player.append(SamplesBuffer::new(self.channels, self.rate, samples.to_vec()));
            Ok(())
        }

        pub fn drain(&mut self, keep_going: &dyn Fn() -> bool) {
            while keep_going() && !self.out.player.empty() {
                std::thread::sleep(Duration::from_millis(20));
            }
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
    pub fn new(path: PathBuf, clip: Clip, peaks: Vec<f32>, at: Option<f64>) -> Self {
        let size = std::fs::metadata(&path).map(|m| fmt_bytes(m.len())).unwrap_or_default();
        let ch = match clip.channels {
            1 => "mono".to_string(),
            2 => "stereo".to_string(),
            n => format!("{n} ch"),
        };
        let info = format!("{} · {:.1} kHz · {ch} · {size}", fmt_time(clip.duration), clip.rate as f64 / 1000.0);
        let mut player = Player::new(clip);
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn clips_become_mono_at_the_stream_rate() {
        let stereo_48k = Pcm { samples: [0.5, -0.5, 1.0, 1.0].repeat(4800), rate: 48000, channels: 2 };
        let out = to_stream_format(&stereo_48k);
        assert_eq!(out.len(), 4800);
        assert!(out.iter().all(|s| (0.0..=1.0).contains(s)));
    }

    /// A mono WAV that climbs from 0 to 1, so every sample tells its position.
    fn ramp(frames: usize) -> PathBuf {
        let mut wav = b"RIFF\0\0\0\0WAVEfmt \x10\0\0\0\x01\0\x01\0".to_vec();
        let data = (frames * 2) as u32;
        wav[4..8].copy_from_slice(&(36 + data).to_le_bytes());
        for v in [8000u32, 16000, 0x0010_0002] {
            wav.extend(v.to_le_bytes());
        }
        wav.extend(b"data");
        wav.extend(data.to_le_bytes());
        wav.extend((0..frames).flat_map(|i| ((i * 32767 / frames) as i16).to_le_bytes()));
        let path = std::env::temp_dir().join(format!("lightbox-ramp-{}-{frames}.wav", std::process::id()));
        std::fs::write(&path, wav).unwrap();
        path
    }

    #[test]
    fn clips_are_measured_and_played_from_any_point() {
        let path = ramp(40_000);
        let (clip, peaks) = Clip::scan(&path).unwrap();
        assert_eq!((clip.duration, clip.rate, clip.channels), (5.0, 8000, 1));
        assert!(peaks.len() >= PEAK_BUCKETS && peaks.len() <= 2 * PEAK_BUCKETS);
        assert!(peaks.is_sorted() && peaks.last() == Some(&1.0));

        let mut rest = Vec::new();
        clip.feed(3.0, |samples| {
            rest.extend(samples);
            true
        });
        assert_eq!(rest.len(), 16_000);
        assert!((rest[0] - 0.6).abs() < 0.001);
        std::fs::remove_file(&path).unwrap();
    }
}
