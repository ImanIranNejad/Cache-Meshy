use crate::cache_key::CacheKey;
use serde::{Deserialize, Serialize};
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

    pub fn prune_to_quota(&self, quota: u64) -> io::Result<u64> {
        let mut objects = self.list()?;
        let mut usage: u64 = objects.iter().map(|m| m.length).sum();
        objects.sort_by_key(|m| m.last_accessed_at);
        let mut removed = 0;
        for meta in objects {
            if usage <= quota {
                break;
            }
            if meta.pinned {
                continue;
            }
            let key = CacheKey(meta.key);
            let _ = fs::remove_file(self.data_path(&key));
            let _ = fs::remove_file(self.meta_path(&key));
            usage = usage.saturating_sub(meta.length);
            removed += meta.length;
        }
        Ok(removed)
    }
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
}
