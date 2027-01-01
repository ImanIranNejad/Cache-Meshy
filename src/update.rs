//! Panel self-update from GitHub releases.
//!
//! HTTPS is done with the system `curl` binary (already an installer
//! prerequisite, with ca-certificates) instead of adding a TLS stack to
//! the binary: certificate verification stays maintained by the distro
//! and the app gains no new dependency. Only fixed URLs for this
//! repository are ever fetched; the panel cannot supply a URL.

use serde::Serialize;
use sha2::{Digest, Sha256};
use std::fs::{self, File};
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Duration;

pub const REPO: &str = "ImanIranNejad/Cache-Meshy";
pub const LATEST_RELEASE_API: &str =
    "https://api.github.com/repos/ImanIranNejad/Cache-Meshy/releases/latest";
const MAX_BINARY_BYTES: u64 = 64 * 1024 * 1024;
const MAX_SUMS_BYTES: u64 = 64 * 1024;
const MAX_API_BYTES: u64 = 1024 * 1024;

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub struct Version(pub u64, pub u64, pub u64);

pub fn parse_version(value: &str) -> Option<Version> {
    let value = value.trim().strip_prefix('v').unwrap_or(value.trim());
    let mut parts = value.split('.');
    let major = parts.next()?.parse().ok()?;
    let minor = parts.next()?.parse().ok()?;
    let patch = parts.next()?.parse().ok()?;
    if parts.next().is_some() {
        return None;
    }
    Some(Version(major, minor, patch))
}

pub fn current_version() -> &'static str {
    env!("CARGO_PKG_VERSION")
}

pub fn asset_name(arch: &str) -> Option<String> {
    match arch {
        "x86_64" => Some("cache-meshy-linux-x86_64".to_owned()),
        "aarch64" => Some("cache-meshy-linux-aarch64".to_owned()),
        _ => None,
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct ReleaseInfo {
    pub tag: String,
    pub version: String,
    pub name: String,
    pub html_url: String,
    pub published_at: String,
    pub notes: String,
    pub update_available: bool,
    pub assets_ready: bool,
    pub asset_name: Option<String>,
    #[serde(skip)]
    pub asset_url: Option<String>,
    #[serde(skip)]
    pub sums_url: Option<String>,
}

fn valid_asset_url(url: &str, tag: &str, name: &str) -> bool {
    url == format!("https://github.com/{REPO}/releases/download/{tag}/{name}")
}

/// Parse a GitHub "latest release" API response for this repository.
pub fn parse_release(json: &serde_json::Value, arch: &str) -> Result<ReleaseInfo, String> {
    let tag = json
        .get("tag_name")
        .and_then(|v| v.as_str())
        .ok_or("release response has no tag_name")?
        .to_owned();
    let version = parse_version(&tag).ok_or_else(|| format!("unrecognized release tag: {tag}"))?;
    let current = parse_version(current_version()).expect("crate version is semver");
    let html_url = json
        .get("html_url")
        .and_then(|v| v.as_str())
        .unwrap_or_default()
        .to_owned();
    if html_url != format!("https://github.com/{REPO}/releases/tag/{tag}") {
        return Err("release URL does not belong to this repository".to_owned());
    }
    let wanted = asset_name(arch);
    let mut asset_url = None;
    let mut sums_url = None;
    if let Some(assets) = json.get("assets").and_then(|v| v.as_array()) {
        for asset in assets {
            let Some(name) = asset.get("name").and_then(|v| v.as_str()) else {
                continue;
            };
            let Some(url) = asset.get("browser_download_url").and_then(|v| v.as_str()) else {
                continue;
            };
            if Some(name) == wanted.as_deref() && valid_asset_url(url, &tag, name) {
                asset_url = Some(url.to_owned());
            }
            if name == "SHA256SUMS" && valid_asset_url(url, &tag, name) {
                sums_url = Some(url.to_owned());
            }
        }
    }
    let notes = json
        .get("body")
        .and_then(|v| v.as_str())
        .unwrap_or_default()
        .chars()
        .take(4000)
        .collect();
    Ok(ReleaseInfo {
        version: format!("{}.{}.{}", version.0, version.1, version.2),
        update_available: version > current,
        assets_ready: asset_url.is_some() && sums_url.is_some(),
        asset_name: wanted,
        asset_url,
        sums_url,
        tag,
        name: json
            .get("name")
            .and_then(|v| v.as_str())
            .unwrap_or_default()
            .to_owned(),
        html_url,
        published_at: json
            .get("published_at")
            .and_then(|v| v.as_str())
            .unwrap_or_default()
            .to_owned(),
        notes,
    })
}

fn curl_download(url: &str, dest: &Path, max_bytes: u64, timeout: Duration) -> Result<(), String> {
    if !url.starts_with("https://") {
        return Err("refusing non-HTTPS update URL".to_owned());
    }
    let output = Command::new("curl")
        .args([
            "-fsSL",
            "--proto",
            "=https",
            "--tlsv1.2",
            "--retry",
            "2",
            "--connect-timeout",
            "10",
            "--max-time",
            &timeout.as_secs().to_string(),
            "--max-filesize",
            &max_bytes.to_string(),
            "-H",
            "Accept: application/vnd.github+json",
            "-H",
            concat!("User-Agent: cache-meshy/", env!("CARGO_PKG_VERSION")),
            "-o",
        ])
        .arg(dest)
        .arg(url)
        .output()
        .map_err(|e| format!("cannot run curl (is it installed?): {e}"))?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        return Err(format!(
            "download failed for {url}: {}",
            stderr.trim().chars().take(300).collect::<String>()
        ));
    }
    let size = fs::metadata(dest).map(|m| m.len()).unwrap_or(0);
    if size == 0 || size > max_bytes {
        return Err(format!("downloaded file has unexpected size: {size} bytes"));
    }
    Ok(())
}

pub fn check_latest() -> Result<ReleaseInfo, String> {
    let temp =
        std::env::temp_dir().join(format!("cache-meshy-release-{}.json", std::process::id()));
    let result = (|| {
        curl_download(
            LATEST_RELEASE_API,
            &temp,
            MAX_API_BYTES,
            Duration::from_secs(30),
        )?;
        let bytes = fs::read(&temp).map_err(|e| e.to_string())?;
        let json: serde_json::Value =
            serde_json::from_slice(&bytes).map_err(|e| format!("invalid GitHub response: {e}"))?;
        parse_release(&json, std::env::consts::ARCH)
    })();
    let _ = fs::remove_file(&temp);
    result
}

/// Expected SHA-256 for `name` from a sha256sum-format file.
pub fn expected_sha256(sums: &str, name: &str) -> Option<String> {
    for line in sums.lines() {
        let mut parts = line.split_whitespace();
        let (Some(hash), Some(file)) = (parts.next(), parts.next()) else {
            continue;
        };
        if file.trim_start_matches('*') == name
            && hash.len() == 64
            && hash.chars().all(|c| c.is_ascii_hexdigit())
        {
            return Some(hash.to_ascii_lowercase());
        }
    }
    None
}

pub fn sha256_file(path: &Path) -> Result<String, String> {
    let mut file = File::open(path).map_err(|e| e.to_string())?;
    let mut hasher = Sha256::new();
    let mut buffer = [0_u8; 64 * 1024];
    loop {
        let read = file.read(&mut buffer).map_err(|e| e.to_string())?;
        if read == 0 {
            break;
        }
        hasher.update(&buffer[..read]);
    }
    Ok(format!("{:x}", hasher.finalize()))
}

#[cfg(unix)]
fn make_executable(path: &Path) -> Result<(), String> {
    use std::os::unix::fs::PermissionsExt;
    fs::set_permissions(path, fs::Permissions::from_mode(0o755)).map_err(|e| e.to_string())
}
#[cfg(not(unix))]
fn make_executable(_path: &Path) -> Result<(), String> {
    Ok(())
}

/// Sanity-run a downloaded binary and confirm it reports the expected
/// version before it is allowed to replace the running one.
pub fn verify_binary_version(path: &Path, expected_version: &str) -> Result<(), String> {
    make_executable(path)?;
    let output = Command::new(path)
        .arg("--version")
        .output()
        .map_err(|e| format!("downloaded binary does not run: {e}"))?;
    let stdout = String::from_utf8_lossy(&output.stdout);
    if !output.status.success() || !stdout.contains(expected_version) {
        return Err(format!(
            "downloaded binary reports unexpected version: {}",
            stdout.trim().chars().take(120).collect::<String>()
        ));
    }
    Ok(())
}

/// Atomically replace `target` with `downloaded`, keeping the previous
/// binary next to it as `<name>.prev` for manual rollback.
pub fn install_downloaded(downloaded: &Path, target: &Path) -> Result<PathBuf, String> {
    let dir = target
        .parent()
        .ok_or("update binary path has no parent directory")?;
    fs::create_dir_all(dir).map_err(|e| e.to_string())?;
    let prev = target.with_extension("prev");
    if target.exists() {
        fs::copy(target, &prev).map_err(|e| format!("cannot back up current binary: {e}"))?;
        make_executable(&prev)?;
    }
    // Stage inside the target directory so the final rename is atomic
    // on the same filesystem; a running binary can be replaced this way.
    let staged = dir.join(format!(".cache-meshy-update-{}", std::process::id()));
    let staged_result = (|| -> Result<(), String> {
        fs::copy(downloaded, &staged).map_err(|e| e.to_string())?;
        make_executable(&staged)?;
        File::open(&staged)
            .and_then(|f| f.sync_all())
            .map_err(|e| e.to_string())?;
        fs::rename(&staged, target).map_err(|e| e.to_string())
    })();
    if staged_result.is_err() {
        let _ = fs::remove_file(&staged);
    }
    staged_result?;
    Ok(prev)
}

/// Download, verify and install the release binary over `target`.
/// `progress` receives short status strings for the panel.
pub fn apply_update(
    release: &ReleaseInfo,
    target: &Path,
    progress: &dyn Fn(&str),
) -> Result<PathBuf, String> {
    let asset_name = release
        .asset_name
        .clone()
        .ok_or("no release asset for this CPU architecture")?;
    let asset_url = release
        .asset_url
        .clone()
        .ok_or("release has no binary asset attached yet")?;
    let sums_url = release
        .sums_url
        .clone()
        .ok_or("release has no SHA256SUMS asset attached yet")?;
    let dir = target
        .parent()
        .ok_or("update binary path has no parent directory")?;
    fs::create_dir_all(dir).map_err(|e| e.to_string())?;
    // Probe writability early with a clear migration message.
    let probe = dir.join(format!(".cache-meshy-write-test-{}", std::process::id()));
    File::create(&probe).map_err(|e| {
        format!(
            "cannot write to {} ({e}). Run the one-line installer once to migrate to the panel-updatable layout.",
            dir.display()
        )
    })?;
    let _ = fs::remove_file(&probe);

    let sums_path = dir.join(format!(".SHA256SUMS-{}", std::process::id()));
    let binary_path = dir.join(format!(".cache-meshy-download-{}", std::process::id()));
    let result = (|| -> Result<PathBuf, String> {
        progress("downloading-checksums");
        curl_download(
            &sums_url,
            &sums_path,
            MAX_SUMS_BYTES,
            Duration::from_secs(60),
        )?;
        let sums = fs::read_to_string(&sums_path).map_err(|e| e.to_string())?;
        let expected = expected_sha256(&sums, &asset_name)
            .ok_or("SHA256SUMS does not list the binary asset")?;
        progress("downloading-binary");
        curl_download(
            &asset_url,
            &binary_path,
            MAX_BINARY_BYTES,
            Duration::from_secs(600),
        )?;
        progress("verifying");
        let actual = sha256_file(&binary_path)?;
        if actual != expected {
            return Err("SHA-256 verification failed; update aborted, nothing changed".to_owned());
        }
        verify_binary_version(&binary_path, &release.version)?;
        progress("installing");
        install_downloaded(&binary_path, target)
    })();
    let _ = fs::remove_file(&sums_path);
    let _ = fs::remove_file(&binary_path);
    result
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fixture(tag: &str, assets: serde_json::Value) -> serde_json::Value {
        serde_json::json!({
            "tag_name": tag,
            "name": format!("Cache-Meshy {}", tag.trim_start_matches('v')),
            "html_url": format!("https://github.com/{REPO}/releases/tag/{tag}"),
            "published_at": "2027-01-01T00:00:00Z",
            "body": "notes",
            "assets": assets,
        })
    }

    #[test]
    fn semver_compare() {
        assert!(parse_version("v0.4.0") > parse_version("0.3.9"));
        assert!(parse_version("0.10.0") > parse_version("0.9.9"));
        assert_eq!(parse_version("v1.2"), None);
        assert_eq!(parse_version("latest"), None);
    }

    #[test]
    fn parse_release_selects_arch_asset_and_sums() {
        let json = fixture(
            "v99.0.0",
            serde_json::json!([
                {"name":"cache-meshy-linux-x86_64","browser_download_url":"https://github.com/ImanIranNejad/Cache-Meshy/releases/download/v99.0.0/cache-meshy-linux-x86_64"},
                {"name":"SHA256SUMS","browser_download_url":"https://github.com/ImanIranNejad/Cache-Meshy/releases/download/v99.0.0/SHA256SUMS"},
                {"name":"evil","browser_download_url":"https://example.com/x"}
            ]),
        );
        let release = parse_release(&json, "x86_64").unwrap();
        assert!(release.update_available);
        assert!(release.assets_ready);
        assert_eq!(release.version, "99.0.0");
        // Wrong-arch asset is not selected.
        let arm = parse_release(&json, "aarch64").unwrap();
        assert!(!arm.assets_ready);
    }

    #[test]
    fn parse_release_without_assets_is_not_ready() {
        let release = parse_release(&fixture("v99.0.0", serde_json::json!([])), "x86_64").unwrap();
        assert!(release.update_available);
        assert!(!release.assets_ready);
    }

    #[test]
    fn sums_parsing_and_hash_verify() {
        let dir = std::env::temp_dir().join(format!("cache-meshy-update-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let file = dir.join("cache-meshy-linux-x86_64");
        fs::write(&file, b"hello").unwrap();
        let hash = sha256_file(&file).unwrap();
        let sums = format!("{hash}  cache-meshy-linux-x86_64\n");
        assert_eq!(
            expected_sha256(&sums, "cache-meshy-linux-x86_64").as_deref(),
            Some(hash.as_str())
        );
        assert_eq!(expected_sha256(&sums, "other"), None);
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn install_downloaded_keeps_prev_and_replaces() {
        let dir = std::env::temp_dir().join(format!("cache-meshy-install-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let target = dir.join("cache-meshy");
        fs::write(&target, b"old").unwrap();
        let downloaded = dir.join("downloaded");
        fs::write(&downloaded, b"new").unwrap();
        let prev = install_downloaded(&downloaded, &target).unwrap();
        assert_eq!(fs::read(&target).unwrap(), b"new");
        assert_eq!(fs::read(&prev).unwrap(), b"old");
        fs::remove_dir_all(dir).unwrap();
    }
}
