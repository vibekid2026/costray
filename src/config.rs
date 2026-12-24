use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

pub const DEFAULT_PROXY_PORT: u16 = 18080;
pub const DEFAULT_TAP_MAX_BYTES: usize = 32 * 1024 * 1024;

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(default)]
pub struct UpstreamConfig {
    pub anthropic: String,
    pub openai: String,
    pub gemini: String,
    pub gemini_internal: String,
    pub openrouter: String,
    pub codex: String,
}

impl Default for UpstreamConfig {
    fn default() -> Self {
        Self {
            anthropic: "https://api.anthropic.com".to_string(),
            openai: "https://api.openai.com".to_string(),
            gemini: "https://generativelanguage.googleapis.com".to_string(),
            gemini_internal: "https://cloudcode-pa.googleapis.com".to_string(),
            openrouter: "https://openrouter.ai/api".to_string(),
            codex: "https://chatgpt.com".to_string(),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct Config {
    pub db_path: PathBuf,
    pub prices_path: PathBuf,
    pub proxy_port: u16,
    pub tap_max_bytes: usize,
    pub redact: bool,
    pub budget_usd: Option<f64>,
    pub upstreams: UpstreamConfig,
}

impl Default for Config {
    fn default() -> Self {
        let dir = default_data_dir();
        Self {
            db_path: dir.join("costray.db"),
            prices_path: dir.join("prices.toml"),
            proxy_port: DEFAULT_PROXY_PORT,
            tap_max_bytes: DEFAULT_TAP_MAX_BYTES,
            redact: true,
            budget_usd: None,
            upstreams: UpstreamConfig::default(),
        }
    }
}

pub fn default_data_dir() -> PathBuf {
    if let Ok(custom) = std::env::var("COSTRAY_HOME") {
        if !custom.trim().is_empty() {
            return PathBuf::from(custom);
        }
    }
    dirs::home_dir()
        .unwrap_or_else(|| PathBuf::from("."))
        .join(".costray")
}

pub fn default_db_path() -> PathBuf {
    if let Ok(custom) = std::env::var("COSTRAY_DB") {
        if !custom.trim().is_empty() {
            return PathBuf::from(custom);
        }
    }
    default_data_dir().join("costray.db")
}

impl Config {
    pub fn load() -> anyhow::Result<Self> {
        let cfg_path = default_data_dir().join("config.toml");
        let mut cfg = if cfg_path.exists() {
            Self::load_from_file(&cfg_path)?
        } else {
            Self::default()
        };
        if let Ok(db) = std::env::var("COSTRAY_DB") {
            if !db.trim().is_empty() {
                cfg.db_path = PathBuf::from(db);
            }
        }
        if let Ok(port_str) = std::env::var("COSTRAY_PORT") {
            if let Ok(port) = port_str.parse::<u16>() {
                cfg.proxy_port = port;
            }
        }
        if let Ok(budget_str) = std::env::var("COSTRAY_BUDGET") {
            if let Ok(b) = budget_str.parse::<f64>() {
                if b.is_finite() && b > 0.0 {
                    cfg.budget_usd = Some(b);
                }
            }
        }
        Ok(cfg)
    }

    pub fn load_from_file(path: &Path) -> anyhow::Result<Self> {
        let text = std::fs::read_to_string(path)?;
        let mut cfg: Self = toml::from_str(&text)?;
        if let Some(b) = cfg.budget_usd {
            if !b.is_finite() || b <= 0.0 {
                cfg.budget_usd = None;
            }
        }
        if cfg.tap_max_bytes == 0 {
            cfg.tap_max_bytes = DEFAULT_TAP_MAX_BYTES;
        }
        Ok(cfg)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_default_paths_and_toml_loading() {
        let dir = default_data_dir();
        assert!(dir.ends_with(".costray"));
        let db = default_db_path();
        assert!(db.ends_with("costray.db"));

        let tmp = tempfile::tempdir().unwrap();
        let cfg_path = tmp.path().join("config.toml");
        std::fs::write(
            &cfg_path,
            r#"
proxy_port = 19090
budget_usd = 12.5
redact = true

[upstreams]
anthropic = "https://custom.anthropic.local"
"#,
        )
        .unwrap();
        let cfg = Config::load_from_file(&cfg_path).unwrap();
        assert_eq!(cfg.proxy_port, 19090);
        assert_eq!(cfg.budget_usd, Some(12.5));
        assert!(cfg.redact);
        assert_eq!(cfg.upstreams.anthropic, "https://custom.anthropic.local");
        assert_eq!(cfg.upstreams.openai, "https://api.openai.com");
    }
}
