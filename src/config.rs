//! `~/.config/omq/config.json`: optional, read when the loop starts.

use std::path::PathBuf;

use anyhow::{Context as _, Result, bail};
use serde::Deserialize;

use crate::files;
use crate::spool::{instance_name, xdg};

#[derive(Debug, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Config {
    /// How many jobs may run at once.
    pub capacity: usize,
}

impl Default for Config {
    fn default() -> Self {
        Self { capacity: 2 }
    }
}

impl Config {
    fn path() -> Result<PathBuf> {
        Ok(xdg("XDG_CONFIG_HOME", ".config")?
            .join(instance_name()?)
            .join("config.json"))
    }

    pub fn load() -> Result<Self> {
        let path = Self::path()?;
        let config: Self = files::read_json(&path)
            .with_context(|| path.display().to_string())?
            .unwrap_or_default();
        if config.capacity == 0 {
            bail!("{}: capacity must be at least 1", path.display());
        }
        Ok(config)
    }
}
