//! config.json (in `%APPDATA%\Luma Arcade`, `~/Library/Application Support/Luma
//! Arcade` or `~/.local/share/luma-arcade`), and checking a server address.

use std::path::PathBuf;

use anyhow::{bail, Context, Result};
use serde::{Deserialize, Serialize};

#[derive(Debug, Default, Serialize, Deserialize)]
pub struct Config {
    /// e.g. `https://arcade.lumaplayground.com` (no trailing slash, no /stream).
    pub server: Option<String>,
    /// The stream's volume, 0-100 (the side panel's slider).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub volume: Option<u8>,
}

pub fn data_dir() -> PathBuf {
    let env = |name: &str| std::env::var_os(name).map(PathBuf::from).filter(|p| p.is_absolute());
    let home = |rest: &str| env("HOME").map(|h| h.join(rest));
    let (base, name) = if cfg!(windows) {
        (env("APPDATA"), "Luma Arcade")
    } else if cfg!(target_os = "macos") {
        (home("Library/Application Support"), "Luma Arcade")
    } else {
        (env("XDG_DATA_HOME").or_else(|| home(".local/share")), "luma-arcade")
    };
    base.unwrap_or_else(std::env::temp_dir).join(name)
}

fn path() -> PathBuf {
    data_dir().join("config.json")
}

impl Config {
    pub fn load() -> Config {
        std::fs::read_to_string(path()).ok().and_then(|s| serde_json::from_str(&s).ok()).unwrap_or_default()
    }

    pub fn save(&self) -> Result<()> {
        std::fs::create_dir_all(data_dir())?;
        std::fs::write(path(), serde_json::to_string_pretty(self)?)?;
        Ok(())
    }
}

/// What the user typed -> `scheme://host[:port]`.
pub fn normalize(input: &str) -> Result<String> {
    let mut s = input.trim().to_string();
    if s.is_empty() {
        bail!("Type the address of your Luma Arcade server.");
    }
    if !s.contains("://") {
        s = format!("https://{s}");
    }
    let url = url::Url::parse(&s).context("That doesn't look like a web address.")?;
    if !matches!(url.scheme(), "http" | "https") || url.host_str().is_none() {
        bail!("That doesn't look like a web address.");
    }
    Ok(url.origin().ascii_serialization())
}

/// Accepts the address if `{server}/stream/` serves the Luma Arcade web app.
pub async fn check_server(input: &str) -> Result<String> {
    let server = normalize(input)?;
    let client = luma_stream::http::client()?;
    let res = match client.get(format!("{server}/stream/")).send().await {
        Ok(res) => res,
        Err(e) => {
            log::info!("checking {server}: {e:#}");
            bail!("Couldn't reach {server}. Check the address and your connection.");
        }
    };
    if !res.status().is_success() {
        bail!("{server} answered HTTP {} - is that a Luma Arcade server?", res.status().as_u16());
    }
    let body = res.text().await.unwrap_or_default();
    if !body.contains("Luma Arcade") {
        bail!("{server} doesn't look like a Luma Arcade server.");
    }
    Ok(server)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn older_files_load() {
        let c: Config = serde_json::from_str(r#"{"server":"https://a.example"}"#).unwrap();
        assert_eq!((c.server.as_deref(), c.volume), (Some("https://a.example"), None));
    }

    #[test]
    fn addresses() {
        assert_eq!(normalize("arcade.example.com").unwrap(), "https://arcade.example.com");
        assert_eq!(normalize(" https://arcade.example.com/stream/ ").unwrap(), "https://arcade.example.com");
        assert_eq!(normalize("http://127.0.0.1:4500").unwrap(), "http://127.0.0.1:4500");
        assert!(normalize("").is_err());
        assert!(normalize("ftp://x").is_err());
    }
}
