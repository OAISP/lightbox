//! Speech: `<speak>` blocks in agent replies, read aloud through any OpenAI-compatible
//! `/audio/speech` endpoint configured in `config.toml`.

use std::fs;
use std::io::{ErrorKind, Write};
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::sync::LazyLock;
use std::sync::mpsc::RecvTimeoutError;
use std::time::Duration;

use anyhow::{Context, Result, bail};
use regex::Regex;
use serde::Deserialize;
use serde_json::{Value, json};

use crate::item::{home_dir, prose};
use crate::pane::{Pcm, Stream, decode_bytes};
use crate::queue::{now_millis, state_dir};

/// Silence before speech starts: Bluetooth outputs drop the first second or two while they wake.
const DEFAULT_WARM_UP: f64 = 1.5;

/// OpenAI's limit per request; longer text is split at sentence ends.
const MAX_INPUT: usize = 4096;

static SPEAK: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r#"(?s)<speak(?:\s+voice\s*=\s*["']([^"']*)["'])?\s*>(.*?)</speak>"#).unwrap());

#[derive(Deserialize)]
struct ConfigFile {
    tts: Option<Tts>,
}

#[derive(Deserialize, Debug)]
#[serde(deny_unknown_fields)]
pub struct Tts {
    endpoint: String,
    model: String,
    voice: String,
    api_key: Option<String>,
    api_key_env: Option<String>,
    instructions: Option<String>,
    speed: Option<f64>,
    #[serde(default)]
    response_format: Format,
    warm_up: Option<f64>,
}

/// What to ask the server for: WAV describes itself; `pcm` is OpenAI's raw 24 kHz mono s16le.
#[derive(Deserialize, Debug, Default, Clone, Copy)]
#[serde(rename_all = "lowercase")]
enum Format {
    #[default]
    Wav,
    Pcm,
}

#[derive(Debug, PartialEq)]
pub struct Speech {
    pub voice: Option<String>,
    pub text: String,
}

pub fn config_path() -> PathBuf {
    if let Some(p) = std::env::var_os("LIGHTBOX_CONFIG") {
        return PathBuf::from(p);
    }
    let base = if cfg!(windows) {
        std::env::var_os("APPDATA").map(PathBuf::from)
    } else {
        std::env::var_os("XDG_CONFIG_HOME").map(PathBuf::from).or_else(|| home_dir().map(|h| h.join(".config")))
    };
    base.unwrap_or_default().join("lightbox").join("config.toml")
}

fn muted() -> bool {
    std::env::var("LIGHTBOX_TTS").is_ok_and(|v| v == "off" || v == "0")
}

/// The `[tts]` settings; `None` when speech isn't configured or is muted with `LIGHTBOX_TTS=off`.
pub fn config() -> Result<Option<Tts>> {
    if muted() {
        return Ok(None);
    }
    let path = config_path();
    let text = match fs::read_to_string(&path) {
        Err(e) if e.kind() == ErrorKind::NotFound => return Ok(None),
        r => r.with_context(|| format!("read {}", path.display()))?,
    };
    let file: ConfigFile = toml::from_str(&text).with_context(|| format!("{} is invalid", path.display()))?;
    Ok(file.tts)
}

impl Tts {
    fn api_key(&self) -> Option<String> {
        let from_env = || std::env::var(self.key_env()).ok();
        self.api_key.clone().or_else(from_env).filter(|k| !k.is_empty())
    }

    fn key_env(&self) -> &str {
        self.api_key_env.as_deref().unwrap_or("OPENAI_API_KEY")
    }

    /// A key written in the config file, while others can read the file.
    pub fn key_exposed(&self) -> bool {
        #[cfg(unix)]
        if self.api_key.is_some() {
            use std::os::unix::fs::PermissionsExt;
            return fs::metadata(config_path()).is_ok_and(|m| m.permissions().mode() & 0o077 != 0);
        }
        false
    }

    /// One line for `doctor`.
    pub fn describe(&self) -> String {
        let key = match (&self.api_key, self.api_key()) {
            (Some(_), _) => "key in config".to_string(),
            (None, Some(_)) => format!("key from ${}", self.key_env()),
            (None, None) => format!("no key (${} unset; fine for local servers)", self.key_env()),
        };
        format!("{} · {} at {}, {key}", self.model, self.voice, self.endpoint)
    }

    fn synthesize(&self, text: &str, voice: Option<&str>) -> Result<Pcm> {
        // ring keeps the release builds free of cmake/nasm; it lacks only post-quantum key exchange.
        #[allow(deprecated)]
        let _ = rustls::crypto::ring::default_provider().install_default();
        let url = speech_url(&self.endpoint);
        let mut body = json!({
            "model": self.model,
            "input": text,
            "voice": voice.unwrap_or(&self.voice),
            "response_format": match self.response_format {
                Format::Wav => "wav",
                Format::Pcm => "pcm",
            },
        });
        if let Some(i) = &self.instructions {
            body["instructions"] = i.as_str().into();
        }
        if let Some(s) = self.speed {
            body["speed"] = s.into();
        }
        let agent: ureq::Agent = ureq::Agent::config_builder()
            .http_status_as_error(false)
            .timeout_global(Some(Duration::from_secs(120)))
            .build()
            .into();
        let mut req = agent.post(&url).header("Content-Type", "application/json");
        if let Some(key) = self.api_key() {
            req = req.header("Authorization", format!("Bearer {key}"));
        }
        let mut resp = req.send(body.to_string()).with_context(|| format!("POST {url}"))?;
        let status = resp.status();
        let bytes = resp.body_mut().with_config().limit(256 << 20).read_to_vec()?;
        if !status.is_success() {
            bail!("{url}: {status}: {}", api_error(&bytes));
        }
        match self.response_format {
            Format::Wav => {
                decode_bytes(fix_streamed_wav(bytes), "wav").context("the endpoint did not return WAV audio")
            }
            Format::Pcm => Ok(pcm_s16le(&bytes)),
        }
    }
}

fn pcm_s16le(bytes: &[u8]) -> Pcm {
    let samples = bytes.as_chunks::<2>().0.iter().map(|b| i16::from_le_bytes(*b) as f32 / 32768.0).collect();
    Pcm { samples: std::sync::Arc::new(samples), rate: 24000, channels: 1 }
}

/// Streaming servers send WAV before they know its length, with `0xFFFFFFFF` as the RIFF and data
/// sizes, which decoders reject. Sets both to what actually arrived.
fn fix_streamed_wav(mut wav: Vec<u8>) -> Vec<u8> {
    let u32_at = |b: &[u8], i: usize| u32::from_le_bytes(b[i..i + 4].try_into().unwrap()) as usize;
    if wav.len() < 12 || &wav[..4] != b"RIFF" || &wav[8..12] != b"WAVE" {
        return wav;
    }
    let total = wav.len();
    wav[4..8].copy_from_slice(&((total - 8) as u32).to_le_bytes());
    let mut at = 12;
    while at + 8 <= total {
        let size = u32_at(&wav, at + 4);
        if &wav[at..at + 4] == b"data" {
            let actual = (total - at - 8).min(size);
            wav[at + 4..at + 8].copy_from_slice(&(actual as u32).to_le_bytes());
            break;
        }
        at += 8 + size + size % 2;
    }
    wav
}

/// Accepts the base URL (`…/v1`) or the full one (`…/v1/audio/speech`).
fn speech_url(endpoint: &str) -> String {
    let base = endpoint.trim_end_matches('/');
    if base.ends_with("/audio/speech") { base.to_string() } else { format!("{base}/audio/speech") }
}

fn api_error(body: &[u8]) -> String {
    let text = String::from_utf8_lossy(body);
    let v: Value = serde_json::from_str(&text).unwrap_or_default();
    match v["error"]["message"].as_str().or(v["detail"].as_str()).or(v["error"].as_str()) {
        Some(m) => m.to_string(),
        None => text.trim().chars().take(300).collect(),
    }
}

/// The `<speak>` blocks of a reply, outside code; consecutive blocks with one voice are joined.
pub fn extract(reply: &str) -> Vec<Speech> {
    let mut out: Vec<Speech> = Vec::new();
    for c in SPEAK.captures_iter(&prose(reply)) {
        let text = c[2].trim();
        if text.is_empty() {
            continue;
        }
        let voice = c.get(1).map(|v| v.as_str().trim().to_string()).filter(|v| !v.is_empty());
        match out.last_mut() {
            Some(last) if last.voice == voice => {
                last.text.push_str("\n\n");
                last.text.push_str(text);
            }
            _ => out.push(Speech { voice, text: text.to_string() }),
        }
    }
    out
}

/// Splits text into pieces of at most `max` bytes, preferring sentence ends, then spaces.
fn chunks(text: &str, max: usize) -> Vec<&str> {
    let mut out = Vec::new();
    let mut rest = text.trim();
    while rest.len() > max {
        let end = (0..=max).rev().find(|&i| rest.is_char_boundary(i)).unwrap_or(0);
        let window = &rest[..end];
        let cut = window
            .rfind(['.', '!', '?', '\n'])
            .map(|i| i + 1)
            .filter(|&i| i > max / 2)
            .or_else(|| window.rfind(char::is_whitespace))
            .filter(|&i| i > 0)
            .unwrap_or(end);
        out.push(rest[..cut].trim());
        rest = rest[cut..].trim_start();
    }
    if !rest.is_empty() {
        out.push(rest);
    }
    out
}

fn speaking_path() -> PathBuf {
    state_dir().join("speaking")
}

fn error_path() -> PathBuf {
    state_dir().join("speak.error")
}

/// Says each piece in order through one stream, synthesizing the next while the current one plays.
/// Starting another `say`, or `stop`, cuts this one off.
fn say(tts: &Tts, speech: &[Speech]) -> Result<()> {
    fs::create_dir_all(state_dir())?;
    let token = format!("{}-{}", std::process::id(), now_millis());
    fs::write(speaking_path(), &token)?;
    let current = || fs::read_to_string(speaking_path()).is_ok_and(|t| t == token);
    let jobs: Vec<(&str, Option<&str>)> =
        speech.iter().flat_map(|s| chunks(&s.text, MAX_INPUT).into_iter().map(|c| (c, s.voice.as_deref()))).collect();
    let (tx, rx) = std::sync::mpsc::sync_channel(1);
    let result = std::thread::scope(|scope| {
        scope.spawn(move || {
            for (text, voice) in jobs {
                if tx.send(tts.synthesize(text, voice)).is_err() {
                    break;
                }
            }
        });
        let rx = rx;
        // Opened before the first clip exists, so waking the output device overlaps synthesis.
        let mut stream = Stream::open()?;
        let mut first = true;
        loop {
            let pcm = match rx.recv_timeout(Duration::from_millis(20)) {
                Ok(pcm) => pcm?,
                Err(RecvTimeoutError::Timeout) if current() => {
                    stream.fill()?;
                    continue;
                }
                Err(RecvTimeoutError::Timeout) => return Ok(()),
                Err(RecvTimeoutError::Disconnected) => break,
            };
            if first && !stream.pad_to(tts.warm_up.unwrap_or(DEFAULT_WARM_UP), &current)? {
                return Ok(());
            }
            first = false;
            if !stream.play(&pcm, &current)? {
                return Ok(());
            }
        }
        stream.finish(&current);
        Ok(())
    });
    if current() {
        let _ = fs::remove_file(speaking_path());
    }
    result
}

pub fn stop() {
    let _ = fs::remove_file(speaking_path());
}

/// Says `text`, or with `reply`, the `<speak>` blocks in it.
pub fn run(text: &str, voice: Option<String>, reply: bool) -> Result<()> {
    let Some(tts) = config()? else {
        if muted() {
            bail!("speech is muted (LIGHTBOX_TTS=off)");
        }
        bail!("speech isn't configured: add a [tts] section to {}", config_path().display());
    };
    let speech = if reply { extract(text) } else { vec![Speech { voice, text: text.trim().to_string() }] };
    if speech.iter().all(|s| s.text.is_empty()) {
        return Ok(());
    }
    say(&tts, &speech)
}

/// For the background process: the last failure, shown by `doctor`, or nothing after a success.
pub fn record(result: &Result<()>) {
    match result {
        Ok(()) => {
            let _ = fs::remove_file(error_path());
        }
        Err(e) => {
            let _ = fs::create_dir_all(state_dir());
            let _ = fs::write(error_path(), format!("{e:#}"));
        }
    }
}

pub fn last_error() -> Option<String> {
    fs::read_to_string(error_path()).ok()
}

/// Says a reply's `<speak>` blocks from a detached process, so the agent's turn never waits on
/// the network. Returns whether there was anything to say.
pub fn reply_in_background(reply: &str) -> bool {
    if !SPEAK.is_match(reply) || extract(reply).is_empty() {
        return false;
    }
    match config() {
        Ok(Some(_)) => {}
        Ok(None) => return false,
        Err(e) => {
            record(&Err(e));
            return false;
        }
    }
    let spawned = (|| -> Result<()> {
        let mut cmd = Command::new(std::env::current_exe()?);
        cmd.args(["speak", "--reply", "--background"])
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        // Out of the hook's process group, so the host ending the hook doesn't cut speech off.
        #[cfg(unix)]
        std::os::unix::process::CommandExt::process_group(&mut cmd, 0);
        #[cfg(windows)]
        std::os::windows::process::CommandExt::creation_flags(&mut cmd, 0x0800_0000 | 0x0000_0200);
        let mut child = cmd.spawn()?;
        child.stdin.take().context("no stdin")?.write_all(reply.as_bytes())?;
        Ok(())
    })();
    record(&spawned);
    spawned.is_ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn extracts_speech_outside_code() {
        let reply = "Done.\n<speak>Tests pass.</speak>\n`<speak>quoted</speak>`\n```\n<speak>example</speak>\n```\n\
                     <speak>\n  Two fixes.\n</speak> <speak voice=\"nova\">Bye!</speak>";
        assert_eq!(
            extract(reply),
            vec![
                Speech { voice: None, text: "Tests pass.\n\nTwo fixes.".into() },
                Speech { voice: Some("nova".into()), text: "Bye!".into() },
            ]
        );
    }

    #[test]
    fn streamed_wav_decodes() {
        let mut wav = b"RIFF\xff\xff\xff\xffWAVEfmt ".to_vec();
        for v in [16u32.to_le_bytes().as_slice(), &1u16.to_le_bytes(), &1u16.to_le_bytes()] {
            wav.extend_from_slice(v);
        }
        for v in [24000u32, 48000] {
            wav.extend_from_slice(&v.to_le_bytes());
        }
        wav.extend_from_slice(&[2, 0, 16, 0]);
        wav.extend_from_slice(b"data\xff\xff\xff\xff");
        wav.extend(std::iter::repeat_n(0u8, 4800));
        let pcm = decode_bytes(fix_streamed_wav(wav), "wav").unwrap();
        assert_eq!((pcm.rate, pcm.channels, pcm.samples.len()), (24000, 1, 2400));
    }

    #[test]
    fn endpoint_may_be_base_or_full_url() {
        assert_eq!(speech_url("http://h:1/v1/"), "http://h:1/v1/audio/speech");
        assert_eq!(speech_url("http://h:1/v1/audio/speech"), "http://h:1/v1/audio/speech");
    }

    #[test]
    fn chunks_break_at_sentences_and_respect_the_limit() {
        let text = "One two three. Four five six seven. Eight nine.";
        let parts = chunks(text, 20);
        assert_eq!(parts, ["One two three.", "Four five six seven.", "Eight nine."]);
        let long = "é".repeat(30);
        assert!(chunks(&long, 7).iter().all(|c| c.len() <= 7 && !c.is_empty()));
        assert_eq!(chunks(&long, 7).concat(), long);
    }
}
