use serde::{Deserialize, Serialize};
use std::fs;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum UnknownHostPolicy {
    Passthrough,
    Reject,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Quotas {
    pub microsoft_bytes: u64,
    pub software_bytes: u64,
    pub total_bytes: u64,
}

impl Default for Quotas {
    fn default() -> Self {
        Self {
            microsoft_bytes: 180 * 1024 * 1024 * 1024,
            software_bytes: 60 * 1024 * 1024 * 1024,
            total_bytes: 260 * 1024 * 1024 * 1024,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BackgroundDownloads {
    pub max_concurrent: usize,
    pub max_bytes_per_second: u64,
}

impl Default for BackgroundDownloads {
    fn default() -> Self {
        Self {
            max_concurrent: 2,
            max_bytes_per_second: 0,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct Config {
    pub proxy_listen: SocketAddr,
    pub management_listen: SocketAddr,
    pub cache_dir: PathBuf,
    pub software_dir: PathBuf,
    pub catalog_path: PathBuf,
    pub observation_log: PathBuf,
    pub metrics_path: PathBuf,
    #[serde(default)]
    pub management_token: Option<String>,
    pub microsoft_hosts: Vec<String>,
    pub unknown_host_policy: UnknownHostPolicy,
    pub upstream_timeout_seconds: u64,
    /// Normally 80. A different value is useful only for local tests.
    pub upstream_port: u16,
    pub quotas: Quotas,
    pub background_downloads: BackgroundDownloads,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            proxy_listen: "0.0.0.0:80".parse().expect("static socket address"),
            management_listen: "0.0.0.0:8080".parse().expect("static socket address"),
            cache_dir: PathBuf::from("/var/lib/cache-meshy/cache"),
            software_dir: PathBuf::from("/var/lib/cache-meshy/software"),
            catalog_path: PathBuf::from("/etc/cache-meshy/software.toml"),
            observation_log: PathBuf::from("/var/log/cache-meshy/observations.jsonl"),
            metrics_path: PathBuf::from("/var/lib/cache-meshy/metrics.json"),
            management_token: None,
            microsoft_hosts: vec![
                "*.windowsupdate.com".to_owned(),
                "*.delivery.mp.microsoft.com".to_owned(),
                "dl.delivery.mp.microsoft.com".to_owned(),
            ],
            unknown_host_policy: UnknownHostPolicy::Passthrough,
            upstream_timeout_seconds: 30,
            upstream_port: 80,
            quotas: Quotas::default(),
            background_downloads: BackgroundDownloads::default(),
        }
    }
}

impl Config {
    pub fn load(path: &Path) -> Result<Self, String> {
        let text = fs::read_to_string(path)
            .map_err(|e| format!("cannot read config {}: {e}", path.display()))?;
        let config: Self =
            toml::from_str(&text).map_err(|e| format!("invalid config {}: {e}", path.display()))?;
        config.validate()?;
        Ok(config)
    }

    pub fn validate(&self) -> Result<(), String> {
        if self.microsoft_hosts.is_empty() {
            return Err("microsoft_hosts must not be empty".to_owned());
        }
        for host in &self.microsoft_hosts {
            crate::allowlist::validate_pattern(host)?;
        }
        if self.quotas.total_bytes == 0
            || self.quotas.microsoft_bytes == 0
            || self.quotas.software_bytes == 0
        {
            return Err("all quotas must be greater than zero".to_owned());
        }
        if self.quotas.microsoft_bytes > self.quotas.total_bytes
            || self.quotas.software_bytes > self.quotas.total_bytes
        {
            return Err("a category quota cannot exceed total_bytes".to_owned());
        }
        if self.background_downloads.max_concurrent == 0 {
            return Err("background_downloads.max_concurrent must be greater than zero".to_owned());
        }
        if self
            .management_token
            .as_deref()
            .is_some_and(|token| token.trim().is_empty())
        {
            return Err("management_token must not be empty".to_owned());
        }
        if self.upstream_timeout_seconds == 0 {
            return Err("upstream_timeout_seconds must be greater than zero".to_owned());
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_config_is_valid() {
        Config::default().validate().unwrap();
    }

    #[test]
    fn rejects_quota_above_total() {
        let mut config = Config::default();
        config.quotas.microsoft_bytes = config.quotas.total_bytes + 1;
        assert!(config.validate().is_err());
    }
}
