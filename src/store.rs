use crate::cache_key::{hex, CacheKey};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::fs::{self, File};
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

static TEMP_COUNTER: AtomicU64 = AtomicU64::new(0);

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ObjectMeta {
    pub key: String,
    pub service: String,
    pub host: String,
    pub path_and_query: String,
    pub length: u64,
    pub etag: Option<String>,
    pub last_modified: Option<String>,
    pub content_type: Option<String>,
    pub created_at: u64,
    pub last_accessed_at: u64,
    #[serde(default)]
    pub pinned: bool,
    /// SHA-256 of the complete object. Missing on objects stored by
    /// versions before integrity checking; those are hashed and
    /// backfilled on first verified use.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sha256: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub verified_at: Option<u64>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum VerifyStatus {
    Verified,
    LegacyBackfilled,
    CorruptRemoved,
    Missing,
}

impl VerifyStatus {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Verified => "verified",
            Self::LegacyBackfilled => "legacy-backfilled",
            Self::CorruptRemoved => "corrupt-removed",
            Self::Missing => "missing",
        }
    }
}

#[derive(Debug, Clone)]
pub struct VerifyOutcome {
    pub status: VerifyStatus,
    pub meta: Option<ObjectMeta>,
}

#[derive(Debug, Clone, Default)]
pub struct VerifyAllOutcome {
    pub checked: u64,
    pub verified: u64,
    pub legacy_backfilled: u64,
    pub corrupt_removed: u64,
    pub missing: u64,
    pub bytes_checked: u64,
}

#[derive(Debug, Clone, Default)]
pub struct RemovalOutcome {
    pub objects: u64,
    pub bytes: u64,
}

#[derive(Debug, Clone)]
pub struct InventoryItem {
    pub meta: ObjectMeta,
    pub actual_length: Option<u64>,
}

#[derive(Debug, Clone)]
pub struct Store {
    root: PathBuf,
}

impl Store {
    pub fn new(root: PathBuf) -> Self {
        Self { root }
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    fn object_dir(&self, key: &CacheKey) -> PathBuf {
        self.root.join("objects").join(&key.as_str()[..2])
    }

    pub fn data_path(&self, key: &CacheKey) -> PathBuf {
        self.object_dir(key).join(format!("{}.bin", key.as_str()))
    }

    pub fn meta_path(&self, key: &CacheKey) -> PathBuf {
        self.object_dir(key).join(format!("{}.json", key.as_str()))
    }

    pub fn temp_path(&self, key: &CacheKey) -> io::Result<PathBuf> {
        let dir = self.root.join("tmp");
        fs::create_dir_all(&dir)?;
        let n = TEMP_COUNTER.fetch_add(1, Ordering::Relaxed);
        Ok(dir.join(format!("{}-{}-{n}.part", key.as_str(), std::process::id())))
    }

    pub fn get(&self, key: &CacheKey) -> io::Result<Option<(ObjectMeta, PathBuf)>> {
        let meta_path = self.meta_path(key);
        let data_path = self.data_path(key);
        if !meta_path.exists() || !data_path.exists() {
            return Ok(None);
        }
        let meta: ObjectMeta = serde_json::from_slice(&fs::read(&meta_path)?)
            .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
        if fs::metadata(&data_path)?.len() != meta.length {
            return Ok(None);
        }
        Ok(Some((meta, data_path)))
    }

    fn read_meta(&self, key: &CacheKey) -> io::Result<Option<ObjectMeta>> {
        let meta_path = self.meta_path(key);
        if !meta_path.exists() {
            return Ok(None);
        }
        let meta: ObjectMeta = serde_json::from_slice(&fs::read(&meta_path)?)
            .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
        if meta.key != key.as_str() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "cache metadata key mismatch",
            ));
        }
        Ok(Some(meta))
    }

    /// Verify length and SHA-256 before an object may be served.
    /// Legacy objects without a hash are hashed once and backfilled.
    /// Corrupt objects are quarantined and reported as a miss by callers.
    pub fn verify(&self, key: &CacheKey) -> io::Result<VerifyOutcome> {
        Ok(self.verify_inner(key)?.0)
    }

    /// Like `verify`, but returns the already-open verified file so the
    /// caller serves exactly the bytes that were hashed.
    pub fn verify_and_open(&self, key: &CacheKey) -> io::Result<(VerifyOutcome, Option<File>)> {
        self.verify_inner(key)
    }

    fn verify_inner(&self, key: &CacheKey) -> io::Result<(VerifyOutcome, Option<File>)> {
        let Some(mut meta) = self.read_meta(key)? else {
            return Ok((
                VerifyOutcome {
                    status: VerifyStatus::Missing,
                    meta: None,
                },
                None,
            ));
        };
        let data_path = self.data_path(key);
        let mut file = match File::open(&data_path) {
            Ok(file) => file,
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                return Ok((
                    VerifyOutcome {
                        status: VerifyStatus::Missing,
                        meta: Some(meta),
                    },
                    None,
                ));
            }
            Err(error) => return Err(error),
        };
        let actual_length = file.metadata()?.len();
        if actual_length != meta.length {
            drop(file);
            self.quarantine(key)?;
            return Ok((
                VerifyOutcome {
                    status: VerifyStatus::CorruptRemoved,
                    meta: Some(meta),
                },
                None,
            ));
        }
        let digest = hash_reader(&mut file)?;
        file.seek(SeekFrom::Start(0))?;
        match &meta.sha256 {
            Some(expected) if expected.eq_ignore_ascii_case(&digest) => {
                meta.verified_at = Some(now());
                self.write_meta(&meta)?;
                Ok((
                    VerifyOutcome {
                        status: VerifyStatus::Verified,
                        meta: Some(meta),
                    },
                    Some(file),
                ))
            }
            Some(_) => {
                drop(file);
                self.quarantine(key)?;
                Ok((
                    VerifyOutcome {
                        status: VerifyStatus::CorruptRemoved,
                        meta: Some(meta),
                    },
                    None,
                ))
            }
            None => {
                meta.sha256 = Some(digest);
                meta.verified_at = Some(now());
                self.write_meta(&meta)?;
                Ok((
                    VerifyOutcome {
                        status: VerifyStatus::LegacyBackfilled,
                        meta: Some(meta),
                    },
                    Some(file),
                ))
            }
        }
    }

    pub fn verify_all(&self) -> io::Result<VerifyAllOutcome> {
        let mut outcome = VerifyAllOutcome::default();
        for meta in self.list()? {
            outcome.checked += 1;
            outcome.bytes_checked += meta.length;
            let key = CacheKey(meta.key.clone());
            match self.verify(&key)?.status {
                VerifyStatus::Verified => outcome.verified += 1,
                VerifyStatus::LegacyBackfilled => outcome.legacy_backfilled += 1,
                VerifyStatus::CorruptRemoved => outcome.corrupt_removed += 1,
                VerifyStatus::Missing => outcome.missing += 1,
            }
        }
        Ok(outcome)
    }

    pub fn delete(&self, key: &CacheKey) -> io::Result<bool> {
        let existed = self.meta_path(key).exists() || self.data_path(key).exists();
        match fs::remove_file(self.data_path(key)) {
            Ok(()) => {}
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => return Err(error),
        }
        match fs::remove_file(self.meta_path(key)) {
            Ok(()) => {}
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => return Err(error),
        }
        Ok(existed)
    }

    fn quarantine(&self, key: &CacheKey) -> io::Result<()> {
        let dir = self.root.join("quarantine");
        fs::create_dir_all(&dir)?;
        let stamp = now();
        let n = TEMP_COUNTER.fetch_add(1, Ordering::Relaxed);
        for (source, extension) in [(self.data_path(key), "bin"), (self.meta_path(key), "json")] {
            if source.exists() {
                let target = dir.join(format!("{}-{stamp}-{n}.{extension}", key.as_str()));
                if fs::rename(&source, &target).is_err() {
                    fs::remove_file(&source)?;
                }
            }
        }
        Ok(())
    }

    pub fn set_pinned(&self, key: &CacheKey, pinned: bool) -> io::Result<Option<ObjectMeta>> {
        let Some(mut meta) = self.read_meta(key)? else {
            return Ok(None);
        };
        meta.pinned = pinned;
        self.write_meta(&meta)?;
        Ok(Some(meta))
    }

    pub fn clear(&self, keep_pinned: bool) -> io::Result<RemovalOutcome> {
        let mut outcome = RemovalOutcome::default();
        for meta in self.list()? {
            if keep_pinned && meta.pinned {
                continue;
            }
            if self.delete(&CacheKey(meta.key.clone()))? {
                outcome.objects += 1;
                outcome.bytes += meta.length;
            }
        }
        Ok(outcome)
    }

    pub fn inventory(&self) -> io::Result<Vec<InventoryItem>> {
        let mut items = Vec::new();
        for meta in self.list()? {
            let key = CacheKey(meta.key.clone());
            let actual_length = fs::metadata(self.data_path(&key)).ok().map(|m| m.len());
            items.push(InventoryItem {
                meta,
                actual_length,
            });
        }
        items.sort_by(|a, b| {
            b.meta
                .last_accessed_at
                .cmp(&a.meta.last_accessed_at)
                .then_with(|| b.meta.length.cmp(&a.meta.length))
        });
        Ok(items)
    }

    pub fn touch(&self, key: &CacheKey) -> io::Result<()> {
        if let Some((mut meta, _)) = self.get(key)? {
            meta.last_accessed_at = now();
            self.write_meta(&meta)?;
        }
        Ok(())
    }

    pub fn commit_temp(&self, temp: &Path, mut meta: ObjectMeta) -> io::Result<PathBuf> {
        let key = CacheKey(meta.key.clone());
        let actual = fs::metadata(temp)?.len();
        if actual != meta.length {
            let _ = fs::remove_file(temp);
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!(
                    "cached length mismatch: metadata {}, file {}",
                    meta.length, actual
                ),
            ));
        }
        // Hash the complete temporary file before it becomes visible as a
        // cache object. Later HITs re-verify against this digest.
        meta.sha256 = Some(hash_file(temp)?);
        meta.verified_at = Some(now());
        fs::create_dir_all(self.object_dir(&key))?;
        let data_path = self.data_path(&key);
        if data_path.exists() {
            fs::remove_file(&data_path)?;
        }
        fs::rename(temp, &data_path)?;
        let timestamp = now();
        if meta.created_at == 0 {
            meta.created_at = timestamp;
        }
        meta.last_accessed_at = timestamp;
        self.write_meta(&meta)?;
        Ok(data_path)
    }

    fn write_meta(&self, meta: &ObjectMeta) -> io::Result<()> {
        let key = CacheKey(meta.key.clone());
        fs::create_dir_all(self.object_dir(&key))?;
        let path = self.meta_path(&key);
        let temp = path.with_extension("json.tmp");
        let mut file = File::create(&temp)?;
        file.write_all(&serde_json::to_vec_pretty(meta).map_err(io::Error::other)?)?;
        file.sync_all()?;
        fs::rename(temp, path)
    }

    pub fn read_range(&self, path: &Path, start: u64, length: u64) -> io::Result<Vec<u8>> {
        let mut file = File::open(path)?;
        file.seek(SeekFrom::Start(start))?;
        let mut buffer = vec![0; length as usize];
        file.read_exact(&mut buffer)?;
        Ok(buffer)
    }

    pub fn list(&self) -> io::Result<Vec<ObjectMeta>> {
        let mut objects = Vec::new();
        let root = self.root.join("objects");
        if !root.exists() {
            return Ok(objects);
        }
        for shard in fs::read_dir(root)? {
            let shard = shard?;
            if !shard.file_type()?.is_dir() {
                continue;
            }
            for entry in fs::read_dir(shard.path())? {
                let entry = entry?;
                if entry.path().extension().and_then(|s| s.to_str()) == Some("json") {
                    if let Ok(meta) = serde_json::from_slice::<ObjectMeta>(&fs::read(entry.path())?)
                    {
                        objects.push(meta);
                    }
                }
            }
        }
        Ok(objects)
    }

    pub fn usage_bytes(&self) -> io::Result<u64> {
        Ok(self.list()?.iter().map(|m| m.length).sum())
    }

    /// Remove stale partial downloads and old quarantined objects.
    /// Returns (tmp_removed, quarantine_removed).
    pub fn cleanup_old(
        &self,
        tmp_max_age_seconds: u64,
        quarantine_max_age_seconds: u64,
    ) -> io::Result<(u64, u64)> {
        fn sweep(dir: &Path, max_age: u64) -> io::Result<u64> {
            if max_age == 0 || !dir.exists() {
                return Ok(0);
            }
            let cutoff = now().saturating_sub(max_age);
            let mut removed = 0;
            for entry in fs::read_dir(dir)? {
                let entry = entry?;
                if !entry.file_type()?.is_file() {
                    continue;
                }
                let modified = entry
                    .metadata()?
                    .modified()
                    .ok()
                    .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
                    .map(|d| d.as_secs())
                    .unwrap_or(now());
                if modified <= cutoff && fs::remove_file(entry.path()).is_ok() {
                    removed += 1;
                }
            }
            Ok(removed)
        }
        Ok((
            sweep(&self.root.join("tmp"), tmp_max_age_seconds)?,
            sweep(&self.root.join("quarantine"), quarantine_max_age_seconds)?,
        ))
    }

    pub fn prune_to_quota(&self, quota: u64) -> io::Result<u64> {
        Ok(self.prune_to_quota_outcome(quota)?.bytes)
    }

    pub fn prune_to_quota_outcome(&self, quota: u64) -> io::Result<RemovalOutcome> {
        let mut objects = self.list()?;
        let mut usage: u64 = objects.iter().map(|m| m.length).sum();
        objects.sort_by_key(|m| m.last_accessed_at);
        let mut outcome = RemovalOutcome::default();
        for meta in objects {
            if usage <= quota {
                break;
            }
            if meta.pinned {
                continue;
            }
            if self.delete(&CacheKey(meta.key.clone()))? {
                usage = usage.saturating_sub(meta.length);
                outcome.objects += 1;
                outcome.bytes += meta.length;
            }
        }
        Ok(outcome)
    }
}

pub fn hash_file(path: &Path) -> io::Result<String> {
    hash_reader(&mut File::open(path)?)
}

fn hash_reader(reader: &mut impl Read) -> io::Result<String> {
    let mut hasher = Sha256::new();
    let mut buffer = [0_u8; 128 * 1024];
    loop {
        let read = reader.read(&mut buffer)?;
        if read == 0 {
            break;
        }
        hasher.update(&buffer[..read]);
    }
    Ok(hex(&hasher.finalize()))
}

pub fn now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_dir(name: &str) -> PathBuf {
        let path = std::env::temp_dir().join(format!(
            "cache-meshy-{name}-{}-{}",
            std::process::id(),
            TEMP_COUNTER.fetch_add(1, Ordering::Relaxed)
        ));
        let _ = fs::remove_dir_all(&path);
        path
    }

    #[test]
    fn stores_reads_ranges_and_prunes_oldest_unpinned() {
        let root = temp_dir("store");
        let store = Store::new(root.clone());
        for (name, accessed, pinned) in [("a", 1, false), ("b", 2, true)] {
            let key = CacheKey::new("microsoft", "example.com", &format!("/{name}"), None);
            let temp = store.temp_path(&key).unwrap();
            fs::write(&temp, b"0123456789").unwrap();
            store
                .commit_temp(
                    &temp,
                    ObjectMeta {
                        key: key.as_str().to_owned(),
                        service: "microsoft".to_owned(),
                        host: "example.com".to_owned(),
                        path_and_query: format!("/{name}"),
                        length: 10,
                        etag: None,
                        last_modified: None,
                        content_type: None,
                        created_at: accessed,
                        last_accessed_at: accessed,
                        pinned,
                        sha256: None,
                        verified_at: None,
                    },
                )
                .unwrap();
            let (_, path) = store.get(&key).unwrap().unwrap();
            assert_eq!(store.read_range(&path, 2, 3).unwrap(), b"234");
        }
        assert_eq!(store.usage_bytes().unwrap(), 20);
        assert_eq!(store.prune_to_quota(10).unwrap(), 10);
        assert_eq!(store.usage_bytes().unwrap(), 10);
        fs::remove_dir_all(root).unwrap();
    }
    #[test]
    fn commit_records_hash_and_corruption_is_quarantined() {
        let root = temp_dir("integrity");
        let store = Store::new(root.clone());
        let key = CacheKey::new("microsoft", "example.com", "/driver.cab", None);
        let temp = store.temp_path(&key).unwrap();
        fs::write(&temp, b"driver-bytes").unwrap();
        store
            .commit_temp(
                &temp,
                ObjectMeta {
                    key: key.as_str().to_owned(),
                    service: "microsoft".to_owned(),
                    host: "example.com".to_owned(),
                    path_and_query: "/driver.cab".to_owned(),
                    length: 12,
                    etag: None,
                    last_modified: None,
                    content_type: None,
                    created_at: 0,
                    last_accessed_at: 0,
                    pinned: false,
                    sha256: None,
                    verified_at: None,
                },
            )
            .unwrap();
        let (meta, path) = store.get(&key).unwrap().unwrap();
        assert!(meta.sha256.is_some());
        assert!(meta.verified_at.is_some());
        assert_eq!(store.verify(&key).unwrap().status, VerifyStatus::Verified);

        fs::write(&path, b"driver-byteX").unwrap();
        assert_eq!(
            store.verify(&key).unwrap().status,
            VerifyStatus::CorruptRemoved
        );
        assert!(store.get(&key).unwrap().is_none());
        assert!(root.join("quarantine").exists());
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn legacy_object_is_backfilled_and_controls_work() {
        let root = temp_dir("legacy");
        let store = Store::new(root.clone());
        let key = CacheKey::new("microsoft", "example.com", "/old.cab", None);
        let temp = store.temp_path(&key).unwrap();
        fs::write(&temp, b"old").unwrap();
        store
            .commit_temp(
                &temp,
                ObjectMeta {
                    key: key.as_str().to_owned(),
                    service: "microsoft".to_owned(),
                    host: "example.com".to_owned(),
                    path_and_query: "/old.cab".to_owned(),
                    length: 3,
                    etag: None,
                    last_modified: None,
                    content_type: None,
                    created_at: 0,
                    last_accessed_at: 0,
                    pinned: false,
                    sha256: None,
                    verified_at: None,
                },
            )
            .unwrap();
        // Simulate metadata written before SHA-256 existed.
        let meta_path = store.meta_path(&key);
        let mut value: serde_json::Value =
            serde_json::from_slice(&fs::read(&meta_path).unwrap()).unwrap();
        value.as_object_mut().unwrap().remove("sha256");
        value.as_object_mut().unwrap().remove("verified_at");
        fs::write(&meta_path, serde_json::to_vec(&value).unwrap()).unwrap();

        assert_eq!(
            store.verify(&key).unwrap().status,
            VerifyStatus::LegacyBackfilled
        );
        assert!(store.get(&key).unwrap().unwrap().0.sha256.is_some());
        assert!(store.set_pinned(&key, true).unwrap().unwrap().pinned);
        assert_eq!(store.clear(true).unwrap().objects, 0);
        assert_eq!(store.clear(false).unwrap().objects, 1);
        assert!(!store.delete(&key).unwrap());
        fs::remove_dir_all(root).unwrap();
    }
}
