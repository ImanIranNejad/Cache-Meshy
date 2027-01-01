use crate::cache_key::{hex, CacheKey};
use crate::range::ByteRange;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::fs::{self, File};
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{SystemTime, UNIX_EPOCH};

static TEMP_COUNTER: AtomicU64 = AtomicU64::new(0);

/// One covered byte interval of a partially cached object, with the
/// SHA-256 of exactly those bytes recorded when they were filled.
/// Adjacent intervals are merged (hash recomputed) up to a cap so a
/// multi-GB Delivery Optimization file does not grow tens of thousands
/// of metadata entries, while verifying a served range stays cheap.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Interval {
    pub start: u64,
    pub end_inclusive: u64,
    pub sha256: String,
}

impl Interval {
    pub fn len(&self) -> u64 {
        self.end_inclusive - self.start + 1
    }
    pub fn is_empty(&self) -> bool {
        false
    }
}

const MAX_INTERVAL_BYTES: u64 = 4 * 1024 * 1024;

fn default_complete() -> bool {
    true
}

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
    /// False while only some byte intervals are cached (sparse file of
    /// `length` bytes). Objects stored before 0.4.1 have no field and
    /// are complete.
    #[serde(default = "default_complete")]
    pub complete: bool,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub intervals: Vec<Interval>,
}

impl ObjectMeta {
    /// Bytes actually on disk for this object (coverage for partials).
    pub fn stored_bytes(&self) -> u64 {
        if self.complete {
            self.length
        } else {
            coverage_bytes(&self.intervals)
        }
    }

    pub fn coverage_percent(&self) -> f64 {
        if self.length == 0 {
            100.0
        } else {
            self.stored_bytes() as f64 * 100.0 / self.length as f64
        }
    }
}

pub fn coverage_bytes(intervals: &[Interval]) -> u64 {
    let mut spans: Vec<(u64, u64)> = intervals
        .iter()
        .map(|i| (i.start, i.end_inclusive))
        .collect();
    spans.sort_unstable();
    let mut total = 0_u64;
    let mut current: Option<(u64, u64)> = None;
    for (start, end) in spans {
        match current {
            Some((cs, ce)) if start <= ce.saturating_add(1) => {
                current = Some((cs, ce.max(end)));
            }
            Some((cs, ce)) => {
                total += ce - cs + 1;
                current = Some((start, end));
            }
            None => current = Some((start, end)),
        }
    }
    if let Some((cs, ce)) = current {
        total += ce - cs + 1;
    }
    total
}

fn interval_covers(intervals: &[Interval], range: ByteRange) -> bool {
    let mut next = range.start;
    let mut spans: Vec<(u64, u64)> = intervals
        .iter()
        .map(|i| (i.start, i.end_inclusive))
        .collect();
    spans.sort_unstable();
    for (start, end) in spans {
        if start > next {
            break;
        }
        if end >= next {
            if end >= range.end_inclusive {
                return true;
            }
            next = end + 1;
        }
    }
    false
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
    /// Serializes metadata/sparse-file mutation (chunk commits, corrupt
    /// interval removal). Downloads themselves stream to per-request temp
    /// files outside this lock, so parallel Delivery Optimization
    /// connections for one object do not stall each other.
    mutation: Arc<Mutex<()>>,
}

impl Store {
    pub fn new(root: PathBuf) -> Self {
        Self {
            root,
            mutation: Arc::new(Mutex::new(())),
        }
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, ()> {
        self.mutation.lock().unwrap_or_else(|e| e.into_inner())
    }

    pub fn peek_meta(&self, key: &CacheKey) -> io::Result<Option<ObjectMeta>> {
        self.read_meta(key)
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
        if !meta.complete {
            return self.verify_partial(key, meta, None);
        }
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

    /// Verify covered intervals of a partial object. With `range`, only
    /// intervals overlapping it are checked and the open file is returned
    /// when the range is fully covered by verified bytes. Corrupt
    /// intervals are dropped from coverage (never served) so the caller
    /// refetches exactly those bytes.
    fn verify_partial(
        &self,
        key: &CacheKey,
        mut meta: ObjectMeta,
        range: Option<ByteRange>,
    ) -> io::Result<(VerifyOutcome, Option<File>)> {
        let _guard = self.lock();
        // Re-read under the lock: a concurrent chunk commit may have
        // updated coverage since the caller peeked.
        if let Some(fresh) = self.read_meta(key)? {
            meta = fresh;
        }
        if meta.complete {
            drop(_guard);
            return self.verify_inner(key);
        }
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
        if file.metadata()?.len() != meta.length {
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
        let mut corrupt = false;
        let mut kept = Vec::new();
        for interval in meta.intervals.drain(..) {
            let overlaps = match range {
                None => true,
                Some(r) => interval.start <= r.end_inclusive && r.start <= interval.end_inclusive,
            };
            if overlaps {
                let digest = hash_segment(&mut file, interval.start, interval.len())?;
                if !digest.eq_ignore_ascii_case(&interval.sha256) {
                    corrupt = true;
                    continue;
                }
            }
            kept.push(interval);
        }
        meta.intervals = kept;
        if corrupt {
            self.write_meta(&meta)?;
        }
        let covered = range.is_some_and(|r| interval_covers(&meta.intervals, r));
        let status = if corrupt {
            VerifyStatus::CorruptRemoved
        } else {
            VerifyStatus::Verified
        };
        if covered {
            meta.verified_at = Some(now());
            self.write_meta(&meta)?;
            file.seek(SeekFrom::Start(0))?;
            Ok((
                VerifyOutcome {
                    status,
                    meta: Some(meta),
                },
                Some(file),
            ))
        } else {
            Ok((
                VerifyOutcome {
                    status,
                    meta: Some(meta),
                },
                None,
            ))
        }
    }

    /// Serve-ready check for one range of a partial object.
    pub fn verify_range(
        &self,
        key: &CacheKey,
        range: ByteRange,
    ) -> io::Result<(VerifyOutcome, Option<File>)> {
        let Some(meta) = self.read_meta(key)? else {
            return Ok((
                VerifyOutcome {
                    status: VerifyStatus::Missing,
                    meta: None,
                },
                None,
            ));
        };
        if meta.complete {
            return self.verify_inner(key);
        }
        self.verify_partial(key, meta, Some(range))
    }

    /// Commit one downloaded 206 chunk (in `temp`) into the sparse
    /// object. Returns true when the chunk is now covered.
    pub fn commit_chunk(
        &self,
        temp: &Path,
        mut template: ObjectMeta,
        total: u64,
        start: u64,
    ) -> io::Result<bool> {
        let key = CacheKey(template.key.clone());
        let chunk_len = fs::metadata(temp)?.len();
        if total == 0 || chunk_len == 0 || start.checked_add(chunk_len).map_or(true, |e| e > total)
        {
            let _ = fs::remove_file(temp);
            return Ok(false);
        }
        let end = start + chunk_len - 1;
        let _guard = self.lock();
        let existing = self.read_meta(&key)?;
        let mut meta = match existing {
            Some(old) if old.complete => {
                let _ = fs::remove_file(temp);
                return Ok(old.length == total);
            }
            Some(old)
                if old.length == total
                    && match (&old.etag, &template.etag) {
                        (Some(a), Some(b)) => a == b,
                        _ => true,
                    } =>
            {
                old
            }
            // Total length or ETag changed: old coverage describes a
            // different object. Invalidate it and start fresh.
            Some(_) => {
                let _ = self.delete_locked(&key);
                template.length = total;
                template.complete = false;
                template.intervals = Vec::new();
                template.sha256 = None;
                template
            }
            None => {
                template.length = total;
                template.complete = false;
                template.intervals = Vec::new();
                template.sha256 = None;
                template
            }
        };
        fs::create_dir_all(self.object_dir(&key))?;
        let data_path = self.data_path(&key);
        let mut file = fs::OpenOptions::new()
            .create(true)
            .read(true)
            .write(true)
            .truncate(false)
            .open(&data_path)?;
        if file.metadata()?.len() != total {
            file.set_len(total)?;
        }
        // Subtract the new span from existing intervals; surviving
        // pieces get fresh hashes (their bytes are outside the span).
        let mut intervals: Vec<Interval> = Vec::new();
        for interval in meta.intervals.drain(..) {
            if interval.end_inclusive < start || interval.start > end {
                intervals.push(interval);
                continue;
            }
            if interval.start < start {
                let piece_end = start - 1;
                let digest =
                    hash_segment(&mut file, interval.start, piece_end - interval.start + 1)?;
                intervals.push(Interval {
                    start: interval.start,
                    end_inclusive: piece_end,
                    sha256: digest,
                });
            }
            if interval.end_inclusive > end {
                let piece_start = end + 1;
                let digest = hash_segment(
                    &mut file,
                    piece_start,
                    interval.end_inclusive - piece_start + 1,
                )?;
                intervals.push(Interval {
                    start: piece_start,
                    end_inclusive: interval.end_inclusive,
                    sha256: digest,
                });
            }
        }
        // Copy the chunk in, then hash what landed.
        {
            let mut source = File::open(temp)?;
            file.seek(SeekFrom::Start(start))?;
            io::copy(&mut source, &mut file)?;
            file.sync_all()?;
        }
        let _ = fs::remove_file(temp);
        let digest = hash_segment(&mut file, start, chunk_len)?;
        intervals.push(Interval {
            start,
            end_inclusive: end,
            sha256: digest,
        });
        // Merge adjacent intervals up to the cap, recomputing hashes.
        intervals.sort_by_key(|i| i.start);
        let mut merged: Vec<Interval> = Vec::new();
        for interval in intervals {
            match merged.last_mut() {
                Some(last)
                    if interval.start <= last.end_inclusive.saturating_add(1)
                        && interval.end_inclusive - last.start < MAX_INTERVAL_BYTES =>
                {
                    last.end_inclusive = last.end_inclusive.max(interval.end_inclusive);
                    last.sha256 = hash_segment(&mut file, last.start, last.len())?;
                }
                _ => merged.push(interval),
            }
        }
        meta.intervals = merged;
        let timestamp = now();
        if meta.created_at == 0 {
            meta.created_at = timestamp;
        }
        meta.last_accessed_at = timestamp;
        if coverage_bytes(&meta.intervals) >= total {
            meta.complete = true;
            meta.intervals = Vec::new();
            file.seek(SeekFrom::Start(0))?;
            meta.sha256 = Some(hash_reader(&mut file)?);
            meta.verified_at = Some(timestamp);
        }
        self.write_meta(&meta)?;
        Ok(true)
    }

    /// Move an object stored under an old key to its canonical key,
    /// rewriting host/path metadata. No-op when the target exists.
    pub fn rekey(
        &self,
        old: &CacheKey,
        new: &CacheKey,
        host: &str,
        path_and_query: &str,
    ) -> io::Result<bool> {
        if old == new {
            return Ok(true);
        }
        let _guard = self.lock();
        if self.meta_path(new).exists() {
            return Ok(false);
        }
        let Some(mut meta) = self.read_meta(old)? else {
            return Ok(false);
        };
        fs::create_dir_all(self.object_dir(new))?;
        fs::rename(self.data_path(old), self.data_path(new))?;
        let _ = fs::remove_file(self.meta_path(old));
        meta.key = new.as_str().to_owned();
        meta.host = host.to_owned();
        meta.path_and_query = path_and_query.to_owned();
        self.write_meta(&meta)?;
        Ok(true)
    }

    pub fn verify_all(&self) -> io::Result<VerifyAllOutcome> {
        let mut outcome = VerifyAllOutcome::default();
        for meta in self.list()? {
            outcome.checked += 1;
            outcome.bytes_checked += meta.stored_bytes();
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
        let _guard = self.lock();
        self.delete_locked(key)
    }

    fn delete_locked(&self, key: &CacheKey) -> io::Result<bool> {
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
        let _guard = self.lock();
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
                outcome.bytes += meta.stored_bytes();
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
        let _guard = self.lock();
        if let Some(mut meta) = self.read_meta(key)? {
            meta.last_accessed_at = now();
            self.write_meta(&meta)?;
        }
        Ok(())
    }

    pub fn commit_temp(&self, temp: &Path, mut meta: ObjectMeta) -> io::Result<PathBuf> {
        let _guard = self.lock();
        let key = CacheKey(meta.key.clone());
        if let Ok(Some(old)) = self.read_meta(&key) {
            meta.pinned = old.pinned;
            if meta.created_at == 0 {
                meta.created_at = old.created_at;
            }
        }
        meta.complete = true;
        meta.intervals = Vec::new();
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
        let n = TEMP_COUNTER.fetch_add(1, Ordering::Relaxed);
        let temp = path.with_extension(format!("json.tmp-{}-{n}", std::process::id()));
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
        Ok(self.list()?.iter().map(|m| m.stored_bytes()).sum())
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
        let mut usage: u64 = objects.iter().map(|m| m.stored_bytes()).sum();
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
                usage = usage.saturating_sub(meta.stored_bytes());
                outcome.objects += 1;
                outcome.bytes += meta.stored_bytes();
            }
        }
        Ok(outcome)
    }
}

pub fn hash_file(path: &Path) -> io::Result<String> {
    hash_reader(&mut File::open(path)?)
}

fn hash_segment(file: &mut File, start: u64, length: u64) -> io::Result<String> {
    file.seek(SeekFrom::Start(start))?;
    let mut hasher = Sha256::new();
    let mut remaining = length;
    let mut buffer = [0_u8; 128 * 1024];
    while remaining > 0 {
        let wanted = remaining.min(buffer.len() as u64) as usize;
        let read = file.read(&mut buffer[..wanted])?;
        if read == 0 {
            return Err(io::Error::new(
                io::ErrorKind::UnexpectedEof,
                "cached segment ended early",
            ));
        }
        hasher.update(&buffer[..read]);
        remaining -= read as u64;
    }
    Ok(hex(&hasher.finalize()))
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
                        complete: true,
                        intervals: Vec::new(),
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
                    complete: true,
                    intervals: Vec::new(),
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

    fn chunk_template(key: &CacheKey) -> ObjectMeta {
        ObjectMeta {
            key: key.as_str().to_owned(),
            service: "microsoft".to_owned(),
            host: "dl.delivery.mp.microsoft.com".to_owned(),
            path_and_query: "/filestreamingservice/files/abc".to_owned(),
            length: 0,
            etag: None,
            last_modified: None,
            content_type: None,
            created_at: 0,
            last_accessed_at: 0,
            pinned: false,
            sha256: None,
            verified_at: None,
            complete: false,
            intervals: Vec::new(),
        }
    }

    #[test]
    fn chunks_assemble_verify_and_complete() {
        let root = temp_dir("chunks");
        let store = Store::new(root.clone());
        let key = CacheKey::new(
            "microsoft",
            "tlu.dl.delivery.mp.microsoft.com",
            "/f?P4=x",
            None,
        );
        let data: Vec<u8> = (0..100_u8).collect();
        // Varying boundaries, out of order, overlapping.
        for (start, end) in [(50_usize, 100_usize), (0, 30), (20, 60)] {
            let temp = store.temp_path(&key).unwrap();
            fs::write(&temp, &data[start..end]).unwrap();
            assert!(store
                .commit_chunk(&temp, chunk_template(&key), 100, start as u64)
                .unwrap());
        }
        let meta = store.peek_meta(&key).unwrap().unwrap();
        assert!(meta.complete);
        assert_eq!(meta.stored_bytes(), 100);
        assert!(meta.sha256.is_some());
        assert_eq!(store.usage_bytes().unwrap(), 100);
        let (outcome, file) = store
            .verify_range(
                &key,
                ByteRange {
                    start: 10,
                    end_inclusive: 19,
                },
            )
            .unwrap();
        assert_eq!(outcome.status, VerifyStatus::Verified);
        assert!(file.is_some());
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn partial_coverage_corrupt_interval_and_total_mismatch() {
        let root = temp_dir("partial");
        let store = Store::new(root.clone());
        let key = CacheKey::new("microsoft", "dl.delivery.mp.microsoft.com", "/g", None);
        let temp = store.temp_path(&key).unwrap();
        fs::write(&temp, b"0123456789").unwrap();
        assert!(store
            .commit_chunk(&temp, chunk_template(&key), 20, 0)
            .unwrap());
        let meta = store.peek_meta(&key).unwrap().unwrap();
        assert!(!meta.complete);
        assert_eq!(meta.stored_bytes(), 10);
        assert_eq!(meta.coverage_percent(), 50.0);
        assert_eq!(store.usage_bytes().unwrap(), 10);
        // Uncovered range is a miss; covered range verifies.
        let (_, file) = store
            .verify_range(
                &key,
                ByteRange {
                    start: 5,
                    end_inclusive: 14,
                },
            )
            .unwrap();
        assert!(file.is_none());
        let (_, file) = store
            .verify_range(
                &key,
                ByteRange {
                    start: 2,
                    end_inclusive: 5,
                },
            )
            .unwrap();
        assert!(file.is_some());
        // Corrupt one covered byte: interval dropped, never served.
        let path = store.data_path(&key);
        let mut bytes = fs::read(&path).unwrap();
        bytes[3] = b'X';
        fs::write(&path, bytes).unwrap();
        let (outcome, file) = store
            .verify_range(
                &key,
                ByteRange {
                    start: 2,
                    end_inclusive: 5,
                },
            )
            .unwrap();
        assert_eq!(outcome.status, VerifyStatus::CorruptRemoved);
        assert!(file.is_none());
        assert_eq!(store.peek_meta(&key).unwrap().unwrap().stored_bytes(), 0);
        // A chunk claiming a different total invalidates old coverage.
        let temp = store.temp_path(&key).unwrap();
        fs::write(&temp, b"abcd").unwrap();
        assert!(store
            .commit_chunk(&temp, chunk_template(&key), 20, 0)
            .unwrap());
        let temp = store.temp_path(&key).unwrap();
        fs::write(&temp, b"xyz").unwrap();
        assert!(store
            .commit_chunk(&temp, chunk_template(&key), 30, 10)
            .unwrap());
        let meta = store.peek_meta(&key).unwrap().unwrap();
        assert_eq!(meta.length, 30);
        assert_eq!(meta.stored_bytes(), 3);
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn concurrent_chunk_commits_do_not_corrupt() {
        let root = temp_dir("concurrent-chunks");
        let store = Store::new(root.clone());
        let key = CacheKey::new("microsoft", "dl.delivery.mp.microsoft.com", "/big", None);
        let data: Vec<u8> = (0..800_u32).map(|i| (i % 251) as u8).collect();
        let mut handles = Vec::new();
        for chunk in 0..8_usize {
            let store = store.clone();
            let key = key.clone();
            let slice = data[chunk * 100..(chunk + 1) * 100].to_vec();
            handles.push(std::thread::spawn(move || {
                let temp = store.temp_path(&key).unwrap();
                fs::write(&temp, &slice).unwrap();
                assert!(store
                    .commit_chunk(&temp, chunk_template(&key), 800, (chunk * 100) as u64)
                    .unwrap());
            }));
        }
        for handle in handles {
            handle.join().unwrap();
        }
        let meta = store.peek_meta(&key).unwrap().unwrap();
        assert!(meta.complete);
        assert_eq!(fs::read(store.data_path(&key)).unwrap(), data);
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
                    complete: true,
                    intervals: Vec::new(),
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
