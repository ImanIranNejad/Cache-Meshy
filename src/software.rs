use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::fs::{self, File};
use std::io::{self, Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum SoftwareSource {
    Winget,
    Chocolatey,
    Manual,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SoftwareVersion {
    pub version: String,
    pub filename: String,
    pub sha256: String,
    pub size_bytes: u64,
    #[serde(default)]
    pub released_at: String,
    #[serde(default)]
    pub source_url: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SoftwareApp {
    pub id: String,
    pub name: String,
    pub source: SoftwareSource,
    pub package_id: String,
    #[serde(default)]
    pub silent_args: Vec<String>,
    #[serde(default)]
    pub versions: Vec<SoftwareVersion>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct Catalog {
    #[serde(default)]
    pub apps: Vec<SoftwareApp>,
}

impl Catalog {
    pub fn load(path: &Path) -> Result<Self, String> {
        if !path.exists() {
            return Ok(Self::default());
        }
        let text = fs::read_to_string(path)
            .map_err(|e| format!("cannot read catalog {}: {e}", path.display()))?;
        let catalog: Self = toml::from_str(&text)
            .map_err(|e| format!("invalid catalog {}: {e}", path.display()))?;
        catalog.validate()?;
        Ok(catalog)
    }

    pub fn validate(&self) -> Result<(), String> {
        let mut app_ids = Vec::new();
        for app in &self.apps {
            validate_component(&app.id, "app id")?;
            if app_ids.contains(&app.id) {
                return Err(format!("duplicate app id: {}", app.id));
            }
            app_ids.push(app.id.clone());
            let mut versions = Vec::new();
            for version in &app.versions {
                validate_component(&version.version, "version")?;
                validate_component(&version.filename, "filename")?;
                if versions.contains(&version.version) {
                    return Err(format!(
                        "duplicate version {} for {}",
                        version.version, app.id
                    ));
                }
                versions.push(version.version.clone());
                if version.sha256.len() != 64
                    || !version.sha256.chars().all(|c| c.is_ascii_hexdigit())
                {
                    return Err(format!("invalid sha256 for {} {}", app.id, version.version));
                }
            }
        }
        Ok(())
    }

    pub fn find<'a>(
        &'a self,
        id: &str,
        version: &str,
    ) -> Option<(&'a SoftwareApp, &'a SoftwareVersion)> {
        let app = self.apps.iter().find(|app| app.id == id)?;
        let version = app.versions.iter().find(|v| v.version == version)?;
        Some((app, version))
    }
}

fn validate_component(value: &str, label: &str) -> Result<(), String> {
    if value.is_empty()
        || value == "."
        || value == ".."
        || value.contains('/')
        || value.contains('\\')
        || value.contains('\0')
    {
        return Err(format!("invalid {label}: {value}"));
    }
    Ok(())
}

pub fn version_path(root: &Path, app: &SoftwareApp, version: &SoftwareVersion) -> PathBuf {
    root.join(&app.id)
        .join(&version.version)
        .join(&version.filename)
}

pub fn sha256_file(path: &Path) -> io::Result<String> {
    let mut file = File::open(path)?;
    let mut hasher = Sha256::new();
    let mut buffer = [0_u8; 64 * 1024];
    loop {
        let read = file.read(&mut buffer)?;
        if read == 0 {
            break;
        }
        hasher.update(&buffer[..read]);
    }
    Ok(crate::cache_key::hex(&hasher.finalize()))
}

pub enum SoftwareFile {
    Missing,
    /// Present but size or SHA-256 disagrees with the catalog: never
    /// serve these bytes.
    Corrupt,
    /// Open file whose size and SHA-256 were just verified; serving
    /// from this handle serves exactly the verified bytes.
    Verified(File),
}

pub fn verify_and_open(
    root: &Path,
    app: &SoftwareApp,
    version: &SoftwareVersion,
) -> io::Result<SoftwareFile> {
    let path = version_path(root, app, version);
    let mut file = match File::open(&path) {
        Ok(file) => file,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(SoftwareFile::Missing),
        Err(error) => return Err(error),
    };
    if file.metadata()?.len() != version.size_bytes {
        return Ok(SoftwareFile::Corrupt);
    }
    let mut hasher = Sha256::new();
    let mut buffer = [0_u8; 64 * 1024];
    loop {
        let read = file.read(&mut buffer)?;
        if read == 0 {
            break;
        }
        hasher.update(&buffer[..read]);
    }
    if !crate::cache_key::hex(&hasher.finalize()).eq_ignore_ascii_case(&version.sha256) {
        return Ok(SoftwareFile::Corrupt);
    }
    file.seek(SeekFrom::Start(0))?;
    Ok(SoftwareFile::Verified(file))
}

pub fn verify_version(
    root: &Path,
    app: &SoftwareApp,
    version: &SoftwareVersion,
) -> io::Result<bool> {
    let path = version_path(root, app, version);
    if !path.exists() || fs::metadata(&path)?.len() != version.size_bytes {
        return Ok(false);
    }
    Ok(sha256_file(&path)?.eq_ignore_ascii_case(&version.sha256))
}

/// Versions are ordered by release date, then by their catalog order for equal
/// dates. The first two are current and previous; the rest may be removed.
pub fn retention_candidates(app: &SoftwareApp) -> Vec<&SoftwareVersion> {
    let mut indexed: Vec<(usize, &SoftwareVersion)> = app.versions.iter().enumerate().collect();
    indexed.sort_by(|a, b| {
        b.1.released_at
            .cmp(&a.1.released_at)
            .then_with(|| a.0.cmp(&b.0))
    });
    indexed.into_iter().skip(2).map(|(_, v)| v).collect()
}

pub fn apply_retention(root: &Path, catalog: &Catalog, dry_run: bool) -> io::Result<Vec<PathBuf>> {
    let mut removed = Vec::new();
    for app in &catalog.apps {
        for version in retention_candidates(app) {
            let path = version_path(root, app, version);
            if path.exists() {
                if !dry_run {
                    fs::remove_file(&path)?;
                }
                removed.push(path);
            }
        }
    }
    Ok(removed)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn app() -> SoftwareApp {
        SoftwareApp {
            id: "example".to_owned(),
            name: "Example".to_owned(),
            source: SoftwareSource::Winget,
            package_id: "Example.Example".to_owned(),
            silent_args: vec!["/S".to_owned()],
            versions: ["1", "2", "3"]
                .iter()
                .map(|v| SoftwareVersion {
                    version: (*v).to_owned(),
                    filename: "setup.exe".to_owned(),
                    sha256: "0".repeat(64),
                    size_bytes: 3,
                    released_at: format!("2026-01-0{v}"),
                    source_url: None,
                })
                .collect(),
        }
    }

    #[test]
    fn retention_keeps_current_and_previous() {
        let app = app();
        let candidates = retention_candidates(&app);
        assert_eq!(candidates.len(), 1);
        assert_eq!(candidates[0].version, "1");
    }

    #[test]
    fn verifies_hash_and_size() {
        let root =
            std::env::temp_dir().join(format!("cache-meshy-software-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        let mut app = app();
        app.versions.truncate(1);
        app.versions[0].sha256 =
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad".to_owned();
        let path = version_path(&root, &app, &app.versions[0]);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(&path, b"abc").unwrap();
        assert!(verify_version(&root, &app, &app.versions[0]).unwrap());
        fs::remove_dir_all(root).unwrap();
    }
    #[test]
    fn verify_and_open_rejects_corrupt_installer() {
        let root = std::env::temp_dir().join(format!(
            "cache-meshy-software-corrupt-{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&root);
        let mut app = app();
        app.versions.truncate(1);
        app.versions[0].sha256 =
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad".to_owned();
        assert!(matches!(
            verify_and_open(&root, &app, &app.versions[0]).unwrap(),
            SoftwareFile::Missing
        ));
        let path = version_path(&root, &app, &app.versions[0]);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(&path, b"abd").unwrap(); // same size, wrong hash
        assert!(matches!(
            verify_and_open(&root, &app, &app.versions[0]).unwrap(),
            SoftwareFile::Corrupt
        ));
        fs::write(&path, b"abcd").unwrap(); // wrong size
        assert!(matches!(
            verify_and_open(&root, &app, &app.versions[0]).unwrap(),
            SoftwareFile::Corrupt
        ));
        fs::write(&path, b"abc").unwrap();
        assert!(matches!(
            verify_and_open(&root, &app, &app.versions[0]).unwrap(),
            SoftwareFile::Verified(_)
        ));
        fs::remove_dir_all(root).unwrap();
    }
}
