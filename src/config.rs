//! `config.toml`: speech and reply tags.

use std::collections::BTreeMap;
use std::io::ErrorKind;
use std::path::PathBuf;

use anyhow::{Context, Result, bail};
use serde::Deserialize;

use crate::item::home_dir;
use crate::speak::Tts;
use crate::tags::Tag;

#[derive(Deserialize, Default)]
#[serde(deny_unknown_fields)]
pub struct Config {
    pub tts: Option<Tts>,
    #[serde(default)]
    pub tags: BTreeMap<String, Tag>,
}

pub fn path() -> PathBuf {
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

/// The config, or the empty one when the file doesn't exist.
pub fn load() -> Result<Config> {
    let path = path();
    let text = match std::fs::read_to_string(&path) {
        Err(e) if e.kind() == ErrorKind::NotFound => return Ok(Config::default()),
        r => r.with_context(|| format!("read {}", path.display()))?,
    };
    let config: Config = toml::from_str(&text).with_context(|| format!("{} is invalid", path.display()))?;
    for name in config.tags.keys() {
        if name == "speak" {
            bail!("{}: [tags.speak] is reserved for speech; configure it under [tts]", path.display());
        }
        if !crate::tags::valid_name(name) {
            bail!("{}: tag name {name:?} must be lowercase letters, digits and dashes", path.display());
        }
    }
    crate::tags::record("config", &Ok(()));
    Ok(config)
}
