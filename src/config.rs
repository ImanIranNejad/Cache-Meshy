use serde::{Deserialize, Serialize};
use std::fs::{self, File};
use std::io::Write;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Mutex;

static TEMP_COUNTER: AtomicU64 = AtomicU64::new(0);
/// Serializes config saves process-wide: two concurrent settings
/// updates must not interleave temp files or rename an older config
/// over a newer one.
static SAVE_LOCK: Mutex<()> = Mutex::new(());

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

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct NightlyMaintenance {
    pub enabled: bool,
    /// Local wall-clock time, 24-hour HH:MM.
    pub time: String,
    /// Explicit allowlisted Microsoft HTTP URLs to prefetch. Empty by
    /// default: a Linux cache cannot know a PC's future KB/driver URLs.
    pub prefetch_urls: Vec<String>,
    pub refresh_recent: bool,
    pub refresh_limit: usize,
    pub verify_all: bool,
    pub prune_to_quota: bool,
    pub cleanup_tmp_after_hours: u64,
    pub cleanup_quarantine_after_days: u64,
}

impl Default for NightlyMaintenance {
    fn default() -> Self {
        Self {
            enabled: true,
            time: "03:00".to_owned(),
            prefetch_urls: Vec::new(),
            refresh_recent: true,
            refresh_limit: 20,
            verify_all: true,
            prune_to_quota: true,
            cleanup_tmp_after_hours: 24,
            cleanup_quarantine_after_days: 30,
        }
    }
}

fn default_binary_path() -> PathBuf {
    PathBuf::from("/var/lib/cache-meshy/bin/cache-meshy")
}

fn legacy_setup_completed() -> bool {
    // Configs written before the wizard existed belong to an installed
    // system; never force setup on them. The installer explicitly writes
    // setup_completed = false only for a brand-new config.
    true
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
pub struct Updates {
    /// Check GitHub once when the panel loads (cached server-side).
    /// The manual "Check for updates" button always works.
    pub check_on_panel_load: bool,
}

impl Default for Updates {
    fn default() -> Self {
        Self {
            check_on_panel_load: true,
        }
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct Network {
    /// Shop internet with no IPv6 at all: upstream connects use IPv4
    /// addresses only, never attempting AAAA answers. Default off
    /// preserves the previous IPv4-first-then-IPv6 behaviour.
    pub ipv4_only: bool,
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
    /// Runnable binary the panel self-update replaces. The installer
    /// places it under the data dir, owned by the service user.
    #[serde(default = "default_binary_path")]
    pub binary_path: PathBuf,
    #[serde(default)]
    pub management_token: Option<String>,
    pub microsoft_hosts: Vec<String>,
    pub unknown_host_policy: UnknownHostPolicy,
    /// IANA timezone name (e.g. "Asia/Tehran") for the nightly
    /// schedule and panel timestamps. None (the default, and what
    /// older configs get) keeps the previous behaviour: the VM's
    /// system local time.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub timezone: Option<String>,
    pub upstream_timeout_seconds: u64,
    /// Normally 80. A different value is useful only for local tests.
    pub upstream_port: u16,
    /// Connect to this host instead of resolving the request host.
    /// Local tests only; the Host header still carries the real host.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub upstream_connect_host: Option<String>,
    pub quotas: Quotas,
    pub background_downloads: BackgroundDownloads,
    #[serde(default = "legacy_setup_completed")]
    pub setup_completed: bool,
    #[serde(default)]
    pub nightly: NightlyMaintenance,
    #[serde(default)]
    pub updates: Updates,
    #[serde(default)]
    pub network: Network,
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
            binary_path: default_binary_path(),
            management_token: None,
            microsoft_hosts: vec![
                "*.windowsupdate.com".to_owned(),
                "*.delivery.mp.microsoft.com".to_owned(),
                "dl.delivery.mp.microsoft.com".to_owned(),
            ],
            unknown_host_policy: UnknownHostPolicy::Passthrough,
            timezone: None,
            upstream_timeout_seconds: 30,
            upstream_port: 80,
            upstream_connect_host: None,
            quotas: Quotas::default(),
            background_downloads: BackgroundDownloads::default(),
            setup_completed: true,
            nightly: NightlyMaintenance::default(),
            updates: Updates::default(),
            network: Network::default(),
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
        if self.background_downloads.max_concurrent == 0
            || self.background_downloads.max_concurrent > 8
        {
            return Err("background_downloads.max_concurrent must be between 1 and 8".to_owned());
        }
        if let Some(timezone) = &self.timezone {
            validate_timezone(timezone)?;
        }
        parse_time_of_day(&self.nightly.time)?;
        if self.nightly.refresh_limit > 200 {
            return Err("nightly.refresh_limit must not exceed 200".to_owned());
        }
        if self.nightly.prefetch_urls.len() > 100 {
            return Err("nightly.prefetch_urls must not contain more than 100 URLs".to_owned());
        }
        for url in &self.nightly.prefetch_urls {
            let (host, _) = parse_prefetch_url(url)?;
            if !crate::allowlist::is_allowed(&self.microsoft_hosts, &host) {
                return Err(format!("nightly prefetch host is not allowlisted: {host}"));
            }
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

    /// Atomically replace the TOML config. Comments are not preserved;
    /// every field (including paths, listeners and token) is written.
    pub fn save_atomic(&self, path: &Path) -> Result<(), String> {
        let _save_guard = SAVE_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        self.validate()?;
        let text =
            toml::to_string_pretty(self).map_err(|e| format!("cannot serialize config: {e}"))?;
        if let Some(parent) = path.parent() {
            if !parent.as_os_str().is_empty() {
                fs::create_dir_all(parent)
                    .map_err(|e| format!("cannot create {}: {e}", parent.display()))?;
            }
        }
        let n = TEMP_COUNTER.fetch_add(1, Ordering::Relaxed);
        let temp = path.with_extension(format!("toml.tmp-{}-{n}", std::process::id()));
        let write = (|| -> std::io::Result<()> {
            // The config can hold the management token: create the temp
            // file 0600 so the renamed config is never group/world
            // readable, whatever the umask or previous file mode was.
            let mut options = fs::OpenOptions::new();
            // create_new: the unique temp name must not already exist
            // (a leftover or a planted symlink is never followed).
            options.write(true).create_new(true);
            #[cfg(unix)]
            {
                use std::os::unix::fs::OpenOptionsExt;
                options.mode(0o600);
            }
            let mut file = options.open(&temp)?;
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                file.set_permissions(fs::Permissions::from_mode(0o600))?;
            }
            file.write_all(text.as_bytes())?;
            file.sync_all()?;
            drop(file);
            fs::rename(&temp, path)?;
            // Fsync the directory so the rename itself survives a crash.
            if let Some(parent) = path.parent() {
                if !parent.as_os_str().is_empty() {
                    File::open(parent)?.sync_all()?;
                }
            }
            Ok(())
        })();
        if let Err(error) = write {
            let _ = fs::remove_file(&temp);
            return Err(format!("cannot write config {}: {error}", path.display()));
        }
        Ok(())
    }
}

/// Validate an IANA timezone name against the system tzdata, so a
/// typo is rejected at save time instead of silently scheduling the
/// nightly run in the wrong zone. Empty means "system local" and is
/// handled by the caller storing None, never by storing "".
pub fn validate_timezone(name: &str) -> Result<(), String> {
    let invalid = || {
        format!(
            "invalid timezone '{name}': use an IANA name like Asia/Tehran, \
             or leave it empty for the server's system local time"
        )
    };
    if name.is_empty()
        || name.trim() != name
        || name.starts_with('/')
        || name.contains("\\")
        || name.split('/').any(|part| {
            part.is_empty()
                || part == "."
                || part == ".."
                || !part
                    .chars()
                    .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-' | '+'))
        })
    {
        return Err(invalid());
    }
    if name == "UTC" {
        return Ok(());
    }
    let zoneinfo = std::env::var_os("TZDIR")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("/usr/share/zoneinfo"));
    if zoneinfo.join(name).is_file() {
        Ok(())
    } else {
        Err(invalid())
    }
}

pub fn parse_time_of_day(value: &str) -> Result<(u32, u32), String> {
    let (hour, minute) = value
        .split_once(':')
        .ok_or_else(|| format!("invalid time of day: {value}"))?;
    if hour.len() != 2 || minute.len() != 2 {
        return Err(format!("time must use HH:MM format: {value}"));
    }
    let hour: u32 = hour
        .parse()
        .map_err(|_| format!("invalid time of day: {value}"))?;
    let minute: u32 = minute
        .parse()
        .map_err(|_| format!("invalid time of day: {value}"))?;
    if hour > 23 || minute > 59 {
        return Err(format!("invalid time of day: {value}"));
    }
    Ok((hour, minute))
}

/// Parse an explicit nightly prefetch URL. Only plain HTTP is accepted:
/// HTTPS payloads cannot be transparently cached and must not be fetched
/// into the Microsoft store under a false sense of coverage.
pub fn parse_prefetch_url(url: &str) -> Result<(String, String), String> {
    let rest = url
        .trim()
        .strip_prefix("http://")
        .ok_or_else(|| format!("prefetch URL must start with http://: {url}"))?;
    if rest.contains(char::is_whitespace) || rest.contains('#') {
        return Err(format!("invalid prefetch URL: {url}"));
    }
    let (authority, path) = match rest.split_once('/') {
        Some((authority, path)) => (authority, format!("/{path}")),
        None => (rest, "/".to_owned()),
    };
    // Rejects userinfo and any port other than 80 instead of silently
    // fetching port 80 for a URL that named a different service.
    let host = crate::allowlist::parse_authority(authority)
        .map_err(|_| format!("invalid prefetch URL host: {url}"))?;
    Ok((host, path))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_config_is_valid() {
        Config::default().validate().unwrap();
    }

    #[test]
    fn legacy_config_without_setup_flag_is_completed() {
        let config: Config = toml::from_str("proxy_listen = \"0.0.0.0:80\"").unwrap();
        assert!(config.setup_completed);
        assert!(config.nightly.enabled);
        assert!(config.nightly.prefetch_urls.is_empty());
    }

    #[test]
    fn settings_round_trip_through_atomic_save() {
        let root = std::env::temp_dir().join(format!("cache-meshy-config-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        let path = root.join("config.toml");
        let mut config = Config {
            setup_completed: false,
            ..Config::default()
        };
        config.quotas.total_bytes = 300 * 1024 * 1024 * 1024;
        config.nightly.time = "04:30".to_owned();
        config.timezone = Some("Asia/Tehran".to_owned());
        config.nightly.prefetch_urls =
            vec!["http://dl.delivery.mp.microsoft.com/example.cab".to_owned()];
        config.save_atomic(&path).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = fs::metadata(&path).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o600, "config may hold the management token");
        }
        let loaded = Config::load(&path).unwrap();
        assert!(!loaded.setup_completed);
        assert_eq!(loaded.quotas.total_bytes, config.quotas.total_bytes);
        assert_eq!(loaded.nightly.time, "04:30");
        assert_eq!(loaded.timezone.as_deref(), Some("Asia/Tehran"));
        assert_eq!(loaded.nightly.prefetch_urls.len(), 1);
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn rejects_bad_nightly_time_and_prefetch_urls() {
        let mut config = Config::default();
        config.nightly.time = "25:00".to_owned();
        assert!(config.validate().is_err());
        config.nightly.time = "03:00".to_owned();
        config.nightly.prefetch_urls =
            vec!["https://dl.delivery.mp.microsoft.com/x.cab".to_owned()];
        assert!(config.validate().is_err());
        config.nightly.prefetch_urls = vec!["http://example.com/x.cab".to_owned()];
        assert!(config.validate().is_err());
        config.nightly.prefetch_urls =
            vec!["http://dl.delivery.mp.microsoft.com:8080/x.cab".to_owned()];
        assert!(config.validate().is_err());
    }

    #[test]
    fn timezone_defaults_to_system_local_and_validates() {
        // Older configs have no timezone field: system local, as before.
        let config: Config = toml::from_str("proxy_listen = \"0.0.0.0:80\"").unwrap();
        assert_eq!(config.timezone, None);
        let mut config = Config {
            timezone: Some("Asia/Tehran".to_owned()),
            ..Config::default()
        };
        config.validate().unwrap();
        config.timezone = Some("UTC".to_owned());
        config.validate().unwrap();
        for bad in [
            "",
            "Tehran",
            "Asia/Tehrann",
            "../etc/passwd",
            "/Asia/Tehran",
            "Asia//Tehran",
            "Asia/Tehran ",
        ] {
            config.timezone = Some(bad.to_owned());
            assert!(config.validate().is_err(), "{bad:?} must be rejected");
        }
    }

    #[test]
    fn ipv4_only_defaults_off_and_parses() {
        let config: Config = toml::from_str("proxy_listen = \"0.0.0.0:80\"").unwrap();
        assert!(!config.network.ipv4_only);
        let config: Config = toml::from_str("[network]\nipv4_only = true\n").unwrap();
        assert!(config.network.ipv4_only);
    }

    #[test]
    fn rejects_quota_above_total() {
        let mut config = Config::default();
        config.quotas.microsoft_bytes = config.quotas.total_bytes + 1;
        assert!(config.validate().is_err());
    }
}
