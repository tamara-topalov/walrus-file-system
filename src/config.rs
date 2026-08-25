use anyhow::{Context, Result};
use serde::Deserialize;
use std::path::PathBuf;

#[derive(Debug, Clone, Deserialize)]
#[serde(default)]
pub struct Config {
    pub dropbox_path: PathBuf,
    pub batch_size_bytes: u64,
    pub batch_time_secs: u64,
    pub reservoir_lease_epochs: u64,
    pub renewal_check_interval_secs: u64,
    pub renewal_threshold_epochs: u64,
    pub default_sync_path: String,
    pub publisher_url: String,
    pub aggregator_url: String,
    pub network_timeout_secs: u64,
    pub n_shards: u64,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            dropbox_path: default_dropbox_path(),
            batch_size_bytes: 1_048_576,
            batch_time_secs: 60,
            reservoir_lease_epochs: 5,
            renewal_check_interval_secs: 300,
            renewal_threshold_epochs: 1,
            default_sync_path: "/".to_string(),
            publisher_url: "http://127.0.0.1:31415".to_string(),
            aggregator_url: "http://127.0.0.1:31416".to_string(),
            network_timeout_secs: 1800,
            n_shards: 1000,
        }
    }
}

fn home_dir() -> Result<PathBuf> {
    let home = std::env::var("HOME").context("HOME environment variable is not set")?;
    Ok(PathBuf::from(home))
}

fn default_dropbox_path() -> PathBuf {
    home_dir().map_or_else(|_| PathBuf::from("wfs-dropbox"), |home| home.join("wfs-dropbox"))
}

fn config_path() -> Result<PathBuf> {
    Ok(home_dir()?.join(".wfs").join("config.toml"))
}

pub fn load() -> Result<Config> {
    let path = config_path()?;

    if !path.exists() {
        return Ok(Config::default());
    }

    let contents = std::fs::read_to_string(&path)
        .with_context(|| format!("failed to read {}", path.display()))?;
    toml::from_str(&contents).with_context(|| format!("failed to parse {} as TOML", path.display()))
}
