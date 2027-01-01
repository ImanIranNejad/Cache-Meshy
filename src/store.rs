use crate::cache_key::{hex, CacheKey};
use crate::range::ByteRange;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::HashMap;
use std::fs::{self, File};
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, RwLock, Weak};
use std::time::{SystemTime, UNIX_EPOCH};

static TEMP_COUNTER: AtomicU64 = AtomicU64::new(0);

/// One covered byte interval of a partially cached object, with the
/// SHA-256 of exactly those bytes recorded when they were filled.
/// Adjacent intervals are merged (hash recomputed) up to a cap so a
/// multi-GB Delivery Optimization file does not grow tens of thousands
/// of metadata entries, while verifying a served range stays cheap.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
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
    /// Unix time after which a HIT must revalidate upstream instead of
    /// serving. Set from freshness headers, and capped short for
    /// mutable metadata. `None` on legacy/immutable payloads, which
    /// nightly revalidation covers.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fresh_until: Option<u64>,
    /// Last successful upstream revalidation (nightly HEAD).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub revalidated_at: Option<u64>,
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

impl ObjectMeta {
    pub fn is_fresh(&self, at: u64) -> bool {
        self.fresh_until.is_none_or(|until| until > at)
    }
}

/// How one validator pair compares across two responses for the
/// same object. A validator missing on either side is no evidence
/// of a new generation: CDN shards routinely drop or reformat
/// ETag/Last-Modified between requests for the identical file.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ValidatorVerdict {
    Match,
    Conflict,
    Missing,
}

fn normalize_etag(value: Option<&str>) -> Option<String> {
    let value = value?.trim();
    // Weak validators and quoting differ between shards for the
    // same bytes: W/"abc", "abc" and abc are one validator.
    let value = value
        .strip_prefix("W/")
        .or_else(|| value.strip_prefix("w/"))
        .unwrap_or(value)
        .trim()
        .trim_matches('"')
        .trim();
    (!value.is_empty()).then(|| value.to_owned())
}

fn etag_verdict(old: Option<&str>, new: Option<&str>) -> ValidatorVerdict {
    match (normalize_etag(old), normalize_etag(new)) {
        (Some(a), Some(b)) if a == b => ValidatorVerdict::Match,
        (Some(_), Some(_)) => ValidatorVerdict::Conflict,
        _ => ValidatorVerdict::Missing,
    }
}

fn modified_verdict(old: Option<&str>, new: Option<&str>) -> ValidatorVerdict {
    fn norm(v: Option<&str>) -> Option<&str> {
        v.map(str::trim).filter(|v| !v.is_empty())
    }
    match (norm(old), norm(new)) {
        (Some(a), Some(b)) => {
            // Same instant in a different date format is a match.
            let same = a == b
                || matches!(
                    (
                        crate::maintenance::parse_http_date(a),
                        crate::maintenance::parse_http_date(b)
                    ),
                    (Some(x), Some(y)) if x == y
                );
            if same {
                ValidatorVerdict::Match
            } else {
                ValidatorVerdict::Conflict
            }
        }
        _ => ValidatorVerdict::Missing,
    }
}

/// Whether bytes from a new response may be mixed with / trusted
/// against a stored generation of the same total length:
///
/// - a missing validator alone never invalidates coverage;
/// - one conflicting validator with the other matching is a shard
///   format difference: compatible, and the stored validator is
///   updated to the new form;
/// - both validators conflicting is a real new generation;
/// - an immutable payload URL (hash/UUID/versioned path) plus the
///   same total length is identity enough on its own.
pub fn generation_compatible(
    old_etag: Option<&str>,
    old_modified: Option<&str>,
    new_etag: Option<&str>,
    new_modified: Option<&str>,
    immutable: bool,
) -> bool {
    use ValidatorVerdict::*;
    let etag = etag_verdict(old_etag, new_etag);
    let modified = modified_verdict(old_modified, new_modified);
    match (etag, modified) {
        (Conflict, Conflict) => immutable,
        (Conflict, Missing) | (Missing, Conflict) => immutable,
        _ => true,
    }
}

/// True only when both validators are present on both sides and
/// both disagree: the one unambiguous new-generation signal.
pub fn both_validators_conflict(
    old_etag: Option<&str>,
    old_modified: Option<&str>,
    new_etag: Option<&str>,
    new_modified: Option<&str>,
) -> bool {
    etag_verdict(old_etag, new_etag) == ValidatorVerdict::Conflict
        && modified_verdict(old_modified, new_modified) == ValidatorVerdict::Conflict
}

/// Fold a new response's validators into stored metadata: a present
/// new value wins (filling a gap or replacing a format variant the
/// compatibility check already accepted), a missing one keeps the
/// stored value instead of erasing identity.
pub fn merge_validators(meta: &mut ObjectMeta, etag: Option<String>, modified: Option<String>) {
    if etag.as_deref().is_some_and(|v| !v.trim().is_empty()) {
        meta.etag = etag;
    }
    if modified.as_deref().is_some_and(|v| !v.trim().is_empty()) {
        meta.last_modified = modified;
    }
}

/// Identity of a stored generation for recheck-before-write purposes:
/// plain equality, including both validators being absent (unlike
/// partial reuse, which requires a validator to mix intervals).
pub fn same_generation(a: &ObjectMeta, b: &ObjectMeta) -> bool {
    fn norm(v: Option<&str>) -> Option<&str> {
        v.map(str::trim).filter(|v| !v.is_empty())
    }
    a.length == b.length
        && a.complete == b.complete
        && norm(a.etag.as_deref()) == norm(b.etag.as_deref())
        && norm(a.last_modified.as_deref()) == norm(b.last_modified.as_deref())
        && a.sha256 == b.sha256
}

fn is_sha256(value: &str) -> bool {
    value.len() == 64 && value.bytes().all(|b| b.is_ascii_hexdigit())
}

fn clean_field(value: &str) -> bool {
    !value.is_empty() && !value.chars().any(|c| c.is_control())
}

/// Structural validation of on-disk metadata. Anything failing this is
/// corrupt: the pair is quarantined and the caller falls back upstream
/// instead of trusting (or crashing on) it.
pub fn validate_meta(meta: &ObjectMeta, key: &CacheKey) -> bool {
    if meta.key != key.as_str()
        || CacheKey::parse(&meta.key).is_none()
        || !clean_field(&meta.service)
        || !clean_field(&meta.host)
        || !clean_field(&meta.path_and_query)
        || meta.etag.as_deref().is_some_and(|v| !clean_field(v))
        || meta
            .last_modified
            .as_deref()
            .is_some_and(|v| !clean_field(v))
        || meta
            .content_type
            .as_deref()
            .is_some_and(|v| !clean_field(v))
        || meta.sha256.as_deref().is_some_and(|v| !is_sha256(v))
    {
        return false;
    }
    if meta.complete {
        return meta.intervals.is_empty();
    }
    if meta.length == 0 {
        return false;
    }
    let mut previous_end: Option<u64> = None;
    for interval in &meta.intervals {
        if interval.start > interval.end_inclusive
            || interval.end_inclusive >= meta.length
            || !is_sha256(&interval.sha256)
            || previous_end.is_some_and(|end| interval.start <= end)
        {
            return false;
        }
        previous_end = Some(interval.end_inclusive);
    }
    true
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
    /// Per-object verification errors (I/O etc.). One bad object must
    /// not abort verification of the rest.
    pub errors: u64,
    pub bytes_checked: u64,
}

#[derive(Debug, Clone, Default)]
pub struct RemovalOutcome {
    pub objects: u64,
    pub bytes: u64,
}

// Transient return value, never stored in bulk.
#[allow(clippy::large_enum_variant)]
enum VerifyStep {
    Done((VerifyOutcome, Option<(File, KeyReadGuard)>)),
    Retry,
}

#[derive(Debug, Clone)]
pub struct InventoryItem {
    pub meta: ObjectMeta,
    pub actual_length: Option<u64>,
}

/// Read guard for one object, held while its verified bytes are
/// served. Writers (chunk/full commit, delete, quarantine) take the
/// write side, so a serve can never observe a half-overwritten sparse
/// file or a replaced generation. Dropping the guard releases it.
pub struct KeyReadGuard {
    _guard: std::sync::RwLockReadGuard<'static, ()>,
    // Keeps the lock alive for the guard's lifetime; the registry only
    // holds a Weak, so idle keys do not accumulate.
    _lock: Arc<RwLock<()>>,
}

struct KeyWriteGuard {
    _guard: std::sync::RwLockWriteGuard<'static, ()>,
    _lock: Arc<RwLock<()>>,
}

#[derive(Debug, Clone)]
pub struct Store {
    root: PathBuf,
    /// Serializes metadata mutation. Downloads stream to per-request
    /// temp files outside this lock, so parallel Delivery Optimization
    /// connections for one object do not stall each other. Lock order
    /// is always per-key lock first, then this one.
    mutation: Arc<Mutex<()>>,
    key_locks: Arc<Mutex<HashMap<String, Weak<RwLock<()>>>>>,
}

impl Store {
    pub fn new(root: PathBuf) -> Self {
        Self {
            root,
            mutation: Arc::new(Mutex::new(())),
            key_locks: Arc::new(Mutex::new(HashMap::new())),
        }
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, ()> {
        self.mutation.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn key_lock(&self, key: &CacheKey) -> Arc<RwLock<()>> {
        let mut locks = self.key_locks.lock().unwrap_or_else(|e| e.into_inner());
        // Opportunistically drop dead entries so the registry cannot
        // grow without bound over distinct keys.
        if locks.len() > 1024 {
            locks.retain(|_, weak| weak.strong_count() > 0);
        }
        if let Some(lock) = locks.get(key.as_str()).and_then(Weak::upgrade) {
            return lock;
        }
        let lock = Arc::new(RwLock::new(()));
        locks.insert(key.as_str().to_owned(), Arc::downgrade(&lock));
        lock
    }

    fn read_guard(&self, key: &CacheKey) -> KeyReadGuard {
        let lock = self.key_lock(key);
        // SAFETY of the transmute: the guard borrows the lock, and the
        // Arc keeping it alive is stored in the same struct, declared
        // after the guard so it drops last.
        let guard: std::sync::RwLockReadGuard<'static, ()> =
            unsafe { std::mem::transmute(lock.read().unwrap_or_else(|e| e.into_inner())) };
        KeyReadGuard {
            _guard: guard,
            _lock: lock,
        }
    }

    fn write_guard(&self, key: &CacheKey) -> KeyWriteGuard {
        let lock = self.key_lock(key);
        let guard: std::sync::RwLockWriteGuard<'static, ()> =
            unsafe { std::mem::transmute(lock.write().unwrap_or_else(|e| e.into_inner())) };
        KeyWriteGuard {
            _guard: guard,
            _lock: lock,
        }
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
        let Some(meta) = self.read_meta(key)? else {
            return Ok(None);
        };
        let data_path = self.data_path(key);
        match fs::metadata(&data_path) {
            Ok(m) if m.len() == meta.length => Ok(Some((meta, data_path))),
            Ok(_) => {
                // Length disagrees with metadata: corrupt pair.
                let _write = self.write_guard(key);
                let _guard = self.lock();
                if let Some(fresh) = self.read_meta_locked(key)? {
                    if fs::metadata(&data_path).map_or(true, |m| m.len() != fresh.length) {
                        self.quarantine_locked(key)?;
                    }
                }
                Ok(None)
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
            Err(error) => Err(error),
        }
    }

    /// Read and validate metadata. Corrupt metadata quarantines the
    /// pair and reports a miss, so callers fall back upstream instead
    /// of failing the request. Callers already holding the mutation
    /// lock must use `read_meta_locked`.
    fn read_meta(&self, key: &CacheKey) -> io::Result<Option<ObjectMeta>> {
        let _guard = self.lock();
        self.read_meta_locked(key)
    }

    fn read_meta_locked(&self, key: &CacheKey) -> io::Result<Option<ObjectMeta>> {
        let meta_path = self.meta_path(key);
        let bytes = match fs::read(&meta_path) {
            Ok(bytes) => bytes,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(error) => return Err(error),
        };
        let parsed: Result<ObjectMeta, _> = serde_json::from_slice(&bytes);
        match parsed {
            Ok(meta) if validate_meta(&meta, key) => Ok(Some(meta)),
            _ => {
                // Generation recheck: if the file changed since the
                // read (a commit landed), judge the new bytes instead
                // of quarantining a healthy object.
                match fs::read(&meta_path) {
                    Ok(fresh) if fresh != bytes => {
                        return match serde_json::from_slice::<ObjectMeta>(&fresh) {
                            Ok(meta) if validate_meta(&meta, key) => Ok(Some(meta)),
                            _ => {
                                self.quarantine_locked(key)?;
                                Ok(None)
                            }
                        };
                    }
                    Ok(_) => {}
                    Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
                    Err(error) => return Err(error),
                }
                self.quarantine_locked(key)?;
                Ok(None)
            }
        }
    }

    /// Verify length and SHA-256 before an object may be served.
    /// Legacy objects without a hash are hashed once and backfilled.
    /// Corrupt objects are quarantined and reported as a miss by callers.
    pub fn verify(&self, key: &CacheKey) -> io::Result<VerifyOutcome> {
        Ok(self.verify_inner(key, None)?.0)
    }

    /// Like `verify`, but returns the already-open verified file plus
    /// the per-key read guard, so the caller serves exactly the bytes
    /// that were hashed and no commit can overwrite them mid-serve.
    pub fn verify_and_open(
        &self,
        key: &CacheKey,
    ) -> io::Result<(VerifyOutcome, Option<(File, KeyReadGuard)>)> {
        self.verify_inner(key, None)
    }

    /// Serve-ready check for one range of a partial object.
    pub fn verify_range(
        &self,
        key: &CacheKey,
        range: ByteRange,
    ) -> io::Result<(VerifyOutcome, Option<(File, KeyReadGuard)>)> {
        self.verify_inner(key, Some(range))
    }

    fn verify_inner(
        &self,
        key: &CacheKey,
        range: Option<ByteRange>,
    ) -> io::Result<(VerifyOutcome, Option<(File, KeyReadGuard)>)> {
        // A generation change discovered after hashing retries against
        // the new object instead of writing metadata or quarantining
        // based on the stale snapshot.
        for _ in 0..3 {
            match self.verify_once(key, range)? {
                VerifyStep::Done(result) => return Ok(result),
                VerifyStep::Retry => continue,
            }
        }
        Ok((
            VerifyOutcome {
                status: VerifyStatus::Missing,
                meta: None,
            },
            None,
        ))
    }

    fn verify_once(&self, key: &CacheKey, range: Option<ByteRange>) -> io::Result<VerifyStep> {
        let read_guard = self.read_guard(key);
        let Some(meta) = self.read_meta(key)? else {
            return Ok(VerifyStep::Done((
                VerifyOutcome {
                    status: VerifyStatus::Missing,
                    meta: None,
                },
                None,
            )));
        };
        if !meta.complete {
            return self.verify_partial(key, meta, range, read_guard);
        }
        let data_path = self.data_path(key);
        let mut file = match File::open(&data_path) {
            Ok(file) => file,
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                return Ok(VerifyStep::Done((
                    VerifyOutcome {
                        status: VerifyStatus::Missing,
                        meta: Some(meta),
                    },
                    None,
                )));
            }
            Err(error) => return Err(error),
        };
        if file.metadata()?.len() != meta.length {
            drop(file);
            drop(read_guard);
            return self.quarantine_if_unchanged(key, &meta);
        }
        let digest = hash_reader(&mut file)?;
        file.seek(SeekFrom::Start(0))?;
        if let Some(expected) = &meta.sha256 {
            if !expected.eq_ignore_ascii_case(&digest) {
                drop(file);
                drop(read_guard);
                return self.quarantine_if_unchanged(key, &meta);
            }
        }
        // Metadata write under the mutation lock, only if the stored
        // generation is still the one that was hashed.
        let mut updated = meta.clone();
        if updated.sha256.is_none() {
            updated.sha256 = Some(digest);
        }
        updated.verified_at = Some(now());
        {
            let _guard = self.lock();
            match self.read_meta_locked(key)? {
                Some(fresh) if same_generation(&fresh, &meta) => {
                    // Preserve fields a concurrent touch/pin may have set.
                    updated.pinned = fresh.pinned;
                    updated.last_accessed_at = fresh.last_accessed_at;
                    updated.fresh_until = fresh.fresh_until;
                    updated.revalidated_at = fresh.revalidated_at;
                    self.write_meta(&updated)?;
                }
                Some(_) => return Ok(VerifyStep::Retry),
                None => {
                    return Ok(VerifyStep::Done((
                        VerifyOutcome {
                            status: VerifyStatus::Missing,
                            meta: None,
                        },
                        None,
                    )))
                }
            }
        }
        let status = if meta.sha256.is_none() {
            VerifyStatus::LegacyBackfilled
        } else {
            VerifyStatus::Verified
        };
        Ok(VerifyStep::Done((
            VerifyOutcome {
                status,
                meta: Some(updated),
            },
            Some((file, read_guard)),
        )))
    }

    /// Quarantine only if the object on disk is still the generation
    /// that failed verification; a newer commit is retried instead.
    fn quarantine_if_unchanged(
        &self,
        key: &CacheKey,
        expected: &ObjectMeta,
    ) -> io::Result<VerifyStep> {
        let _write = self.write_guard(key);
        let _guard = self.lock();
        match self.read_meta_locked(key)? {
            Some(fresh) if same_generation(&fresh, expected) => {
                self.quarantine_locked(key)?;
                Ok(VerifyStep::Done((
                    VerifyOutcome {
                        status: VerifyStatus::CorruptRemoved,
                        meta: Some(fresh),
                    },
                    None,
                )))
            }
            Some(_) => Ok(VerifyStep::Retry),
            None => Ok(VerifyStep::Done((
                VerifyOutcome {
                    status: VerifyStatus::Missing,
                    meta: None,
                },
                None,
            ))),
        }
    }

    /// Verify covered intervals of a partial object. With `range`, only
    /// intervals overlapping it are checked and the open file is returned
    /// when the range is fully covered by verified bytes. Corrupt
    /// intervals are dropped from coverage (never served) so the caller
    /// refetches exactly those bytes. The read guard is held across
    /// hashing and returned for the serve, so a chunk commit cannot
    /// overwrite the sparse file underneath either.
    fn verify_partial(
        &self,
        key: &CacheKey,
        meta: ObjectMeta,
        range: Option<ByteRange>,
        read_guard: KeyReadGuard,
    ) -> io::Result<VerifyStep> {
        let data_path = self.data_path(key);
        let mut file = match File::open(&data_path) {
            Ok(file) => file,
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                return Ok(VerifyStep::Done((
                    VerifyOutcome {
                        status: VerifyStatus::Missing,
                        meta: Some(meta),
                    },
                    None,
                )));
            }
            Err(error) => return Err(error),
        };
        if file.metadata()?.len() != meta.length {
            drop(file);
            drop(read_guard);
            return self.quarantine_if_unchanged(key, &meta);
        }
        let mut corrupt = false;
        let mut kept = Vec::new();
        for interval in &meta.intervals {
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
            kept.push(interval.clone());
        }
        let covered = range.is_some_and(|r| interval_covers(&kept, r));
        let mut updated = meta.clone();
        updated.intervals = kept;
        if corrupt || covered {
            if covered {
                updated.verified_at = Some(now());
            }
            let _guard = self.lock();
            match self.read_meta_locked(key)? {
                // Intervals/generation must be unchanged before the
                // corrupt-drop or verified stamp is written.
                Some(fresh)
                    if same_generation(&fresh, &meta) && fresh.intervals == meta.intervals =>
                {
                    updated.pinned = fresh.pinned;
                    updated.last_accessed_at = fresh.last_accessed_at;
                    updated.fresh_until = fresh.fresh_until;
                    updated.revalidated_at = fresh.revalidated_at;
                    self.write_meta(&updated)?;
                }
                Some(_) => return Ok(VerifyStep::Retry),
                None => {
                    return Ok(VerifyStep::Done((
                        VerifyOutcome {
                            status: VerifyStatus::Missing,
                            meta: None,
                        },
                        None,
                    )))
                }
            }
        }
        let status = if corrupt {
            VerifyStatus::CorruptRemoved
        } else {
            VerifyStatus::Verified
        };
        file.seek(SeekFrom::Start(0))?;
        Ok(VerifyStep::Done((
            VerifyOutcome {
                status,
                meta: Some(updated),
            },
            covered.then_some((file, read_guard)),
        )))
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
        if total == 0 || chunk_len == 0 || start.checked_add(chunk_len).is_none_or(|e| e > total) {
            let _ = fs::remove_file(temp);
            return Ok(false);
        }
        let end = start + chunk_len - 1;
        let _write = self.write_guard(&key);
        let _guard = self.lock();
        let existing = self.read_meta_locked(&key)?;
        let immutable = crate::cache_key::is_immutable_payload(&template.path_and_query);
        let generation_matches = |old: &ObjectMeta| {
            old.length == total
                && generation_compatible(
                    old.etag.as_deref(),
                    old.last_modified.as_deref(),
                    template.etag.as_deref(),
                    template.last_modified.as_deref(),
                    immutable,
                )
        };
        let mut meta = match existing {
            Some(mut old) if old.complete && generation_matches(&old) => {
                // The upstream chunk confirms this generation. Extend
                // the freshness window instead of discarding the
                // chunk and leaving the object stale forever (the
                // redownload loop: stale -> fetch chunk -> discard ->
                // still stale -> fetch again).
                let _ = fs::remove_file(temp);
                merge_validators(
                    &mut old,
                    template.etag.clone(),
                    template.last_modified.clone(),
                );
                old.fresh_until = match (old.fresh_until, template.fresh_until) {
                    (Some(a), Some(b)) => Some(a.max(b)),
                    (a, b) => b.or(a),
                };
                old.revalidated_at = Some(now());
                old.host = template.host.clone();
                old.path_and_query = template.path_and_query.clone();
                if template.content_type.is_some() {
                    old.content_type = template.content_type.clone();
                }
                self.write_meta(&old)?;
                return Ok(true);
            }
            Some(old) if old.complete => {
                // One incompatible chunk (length change or both
                // validators conflicting on a mutable URL) never
                // deletes a complete object: the chunk may be a
                // shard anomaly, and the complete bytes stay until a
                // full response or nightly revalidation replaces
                // them. The chunk itself is not stored.
                let _ = fs::remove_file(temp);
                let _ = old;
                return Ok(false);
            }
            Some(mut old) if !old.complete && generation_matches(&old) => {
                // Same generation: keep coverage and pin, refresh the
                // freshness window and validators from this response.
                merge_validators(
                    &mut old,
                    template.etag.clone(),
                    template.last_modified.clone(),
                );
                old.fresh_until = template.fresh_until.or(old.fresh_until);
                old.revalidated_at = Some(now());
                old.host = template.host.clone();
                old.path_and_query = template.path_and_query.clone();
                if template.content_type.is_some() {
                    old.content_type = template.content_type.clone();
                }
                old
            }
            // Partial coverage of a genuinely different generation
            // (length changed, or both validators conflict on a
            // mutable URL): mixing intervals would assemble a file
            // that never existed upstream, so start the partial
            // fresh. Complete objects never reach this arm.
            Some(old) => {
                let _ = self.delete_locked(&key);
                template.length = total;
                template.complete = false;
                template.intervals = Vec::new();
                template.sha256 = None;
                template.pinned = old.pinned;
                if template.created_at == 0 {
                    template.created_at = old.created_at;
                }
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
            // Coverage metadata no longer describes this file.
            meta.intervals.clear();
        }
        // Verify every old interval before merging or splitting it:
        // a corrupt interval is dropped whole, never laundered into a
        // merged interval with a freshly computed (matching) hash.
        let mut verified_old = Vec::new();
        for interval in meta.intervals.drain(..) {
            let digest = hash_segment(&mut file, interval.start, interval.len())?;
            if digest.eq_ignore_ascii_case(&interval.sha256) {
                verified_old.push(interval);
            }
        }
        meta.intervals = verified_old;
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
            // Completion re-verifies every interval, not just the
            // chunk that closed the gap.
            let mut all_verified = Vec::new();
            for interval in meta.intervals.drain(..) {
                let digest = hash_segment(&mut file, interval.start, interval.len())?;
                if digest.eq_ignore_ascii_case(&interval.sha256) {
                    all_verified.push(interval);
                }
            }
            meta.intervals = all_verified;
            if coverage_bytes(&meta.intervals) >= total {
                meta.complete = true;
                meta.intervals = Vec::new();
                file.seek(SeekFrom::Start(0))?;
                meta.sha256 = Some(hash_reader(&mut file)?);
                meta.verified_at = Some(timestamp);
            }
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
        // Both keys' write guards, in key order to avoid deadlock.
        let (first, second) = if old.as_str() < new.as_str() {
            (old, new)
        } else {
            (new, old)
        };
        let _write_first = self.write_guard(first);
        let _write_second = self.write_guard(second);
        let _guard = self.lock();
        if self.meta_path(new).exists() || self.data_path(new).exists() {
            return Ok(false);
        }
        let Some(mut meta) = self.read_meta_locked(old)? else {
            return Ok(false);
        };
        if !self.data_path(old).exists() {
            self.quarantine_locked(old)?;
            return Ok(false);
        }
        fs::create_dir_all(self.object_dir(new))?;
        fs::rename(self.data_path(old), self.data_path(new))?;
        let _ = fs::remove_file(self.meta_path(old));
        meta.key = new.as_str().to_owned();
        meta.host = host.to_owned();
        meta.path_and_query = path_and_query.to_owned();
        self.write_meta(&meta)?;
        Ok(true)
    }

    /// Merge a legacy/shard object (`src`) into the canonical object
    /// (`dst`) and remove `src`. Safe cases only: same total length
    /// and generation-compatible validators (or immutable identity).
    /// Partial+partial unions coverage through `commit_chunk`, so
    /// every interval is hash-verified before it is trusted; a
    /// complete side wins over a partial. Incompatible objects are
    /// left untouched and `false` is returned.
    pub fn merge_into(&self, dst: &CacheKey, src: &CacheKey) -> io::Result<bool> {
        if dst == src {
            return Ok(true);
        }
        let (Some(dst_meta), Some(src_meta)) = (self.peek_meta(dst)?, self.peek_meta(src)?) else {
            return Ok(false);
        };
        let immutable = crate::cache_key::is_immutable_payload(&dst_meta.path_and_query)
            || crate::cache_key::is_immutable_payload(&src_meta.path_and_query);
        let compatible = dst_meta.length == src_meta.length
            && generation_compatible(
                dst_meta.etag.as_deref(),
                dst_meta.last_modified.as_deref(),
                src_meta.etag.as_deref(),
                src_meta.last_modified.as_deref(),
                immutable,
            );
        if !compatible {
            return Ok(false);
        }
        if dst_meta.complete {
            // Canonical already has every byte; the shard copy is a
            // duplicate. Preserve a pin from either side.
            if src_meta.pinned && !dst_meta.pinned {
                let _ = self.set_pinned(dst, true)?;
            }
            return self.delete(src);
        }
        if src_meta.complete {
            // Complete shard copy replaces partial canonical coverage.
            if !self.delete(dst)? {
                return Ok(false);
            }
            return self.rekey(src, dst, &dst_meta.host, &dst_meta.path_and_query);
        }
        // Both partial: replay each verified src interval into dst.
        for interval in &src_meta.intervals {
            let bytes = self.read_range(&self.data_path(src), interval.start, interval.len())?;
            if !hex(&Sha256::digest(&bytes)).eq_ignore_ascii_case(&interval.sha256) {
                // Corrupt src interval: never merged. Keep src for
                // the verify path to drop it properly.
                return Ok(false);
            }
            let temp = self.temp_path(dst)?;
            fs::write(&temp, &bytes)?;
            let mut template = src_meta.clone();
            template.key = dst.as_str().to_owned();
            template.host = dst_meta.host.clone();
            template.path_and_query = dst_meta.path_and_query.clone();
            if !self.commit_chunk(&temp, template, src_meta.length, interval.start)? {
                return Ok(false);
            }
        }
        if src_meta.pinned {
            let _ = self.set_pinned(dst, true)?;
        }
        self.delete(src)
    }

    pub fn verify_all(&self) -> io::Result<VerifyAllOutcome> {
        let mut outcome = VerifyAllOutcome::default();
        for meta in self.list()? {
            outcome.checked += 1;
            outcome.bytes_checked += meta.stored_bytes();
            let key = CacheKey(meta.key.clone());
            match self.verify(&key) {
                Ok(verified) => match verified.status {
                    VerifyStatus::Verified => outcome.verified += 1,
                    VerifyStatus::LegacyBackfilled => outcome.legacy_backfilled += 1,
                    VerifyStatus::CorruptRemoved => outcome.corrupt_removed += 1,
                    VerifyStatus::Missing => outcome.missing += 1,
                },
                Err(error) => {
                    outcome.errors += 1;
                    eprintln!("verify-all: cannot verify {}: {error}", meta.key);
                }
            }
        }
        Ok(outcome)
    }

    pub fn delete(&self, key: &CacheKey) -> io::Result<bool> {
        let _write = self.write_guard(key);
        let _guard = self.lock();
        self.delete_locked(key)
    }

    /// Delete only if the object is still unpinned when the lock is
    /// taken; returns the bytes actually removed, re-read under the
    /// lock (a pin or a larger replacement may have landed since the
    /// caller listed it). `None` means nothing was removed.
    pub fn delete_if_unpinned(&self, key: &CacheKey) -> io::Result<Option<u64>> {
        let _write = self.write_guard(key);
        let _guard = self.lock();
        let Some(meta) = self.read_meta_locked(key)? else {
            return Ok(None);
        };
        if meta.pinned {
            return Ok(None);
        }
        let bytes = meta.stored_bytes();
        Ok(self.delete_locked(key)?.then_some(bytes))
    }

    /// Nightly-refresh removal: delete only if still unpinned and
    /// still the generation that was revalidated upstream.
    pub fn delete_if_generation(&self, key: &CacheKey, expected: &ObjectMeta) -> io::Result<bool> {
        let _write = self.write_guard(key);
        let _guard = self.lock();
        let Some(meta) = self.read_meta_locked(key)? else {
            return Ok(false);
        };
        if meta.pinned || !same_generation(&meta, expected) {
            return Ok(false);
        }
        self.delete_locked(key)
    }

    /// Record a successful revalidation: update validators and the
    /// freshness window, only for the generation that was checked.
    /// Pinned objects are revalidated too (pinning bars deletion,
    /// not freshness); otherwise a stale pinned object would refetch
    /// forever. Returns false when skipped.
    pub fn mark_revalidated(
        &self,
        key: &CacheKey,
        expected: &ObjectMeta,
        etag: Option<String>,
        last_modified: Option<String>,
        fresh_until: Option<u64>,
    ) -> io::Result<bool> {
        let _guard = self.lock();
        let Some(mut meta) = self.read_meta_locked(key)? else {
            return Ok(false);
        };
        if !same_generation(&meta, expected) {
            return Ok(false);
        }
        merge_validators(&mut meta, etag, last_modified);
        meta.fresh_until = fresh_until;
        meta.revalidated_at = Some(now());
        self.write_meta(&meta)?;
        Ok(true)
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

    fn quarantine_locked(&self, key: &CacheKey) -> io::Result<()> {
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
        let Some(mut meta) = self.read_meta_locked(key)? else {
            return Ok(None);
        };
        meta.pinned = pinned;
        self.write_meta(&meta)?;
        Ok(Some(meta))
    }

    pub fn clear(&self, keep_pinned: bool) -> io::Result<RemovalOutcome> {
        let mut outcome = RemovalOutcome::default();
        for meta in self.list()? {
            let key = CacheKey(meta.key.clone());
            // Pinned/size are rechecked under the lock at delete time.
            let removed = if keep_pinned {
                self.delete_if_unpinned(&key)?
            } else {
                let _write = self.write_guard(&key);
                let _guard = self.lock();
                match self.read_meta_locked(&key)? {
                    Some(fresh) => {
                        let bytes = fresh.stored_bytes();
                        self.delete_locked(&key)?.then_some(bytes)
                    }
                    None => None,
                }
            };
            if let Some(bytes) = removed {
                outcome.objects += 1;
                outcome.bytes += bytes;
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
        if let Some(mut meta) = self.read_meta_locked(key)? {
            meta.last_accessed_at = now();
            self.write_meta(&meta)?;
        }
        Ok(())
    }

    pub fn commit_temp(&self, temp: &Path, mut meta: ObjectMeta) -> io::Result<PathBuf> {
        let key = CacheKey(meta.key.clone());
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
        // Write guard first: an in-progress verified serve of the old
        // generation finishes before the object is replaced.
        let _write = self.write_guard(&key);
        let _guard = self.lock();
        if let Some(old) = self.read_meta_locked(&key)? {
            meta.pinned = old.pinned;
            if meta.created_at == 0 {
                meta.created_at = old.created_at;
            }
        }
        fs::create_dir_all(self.object_dir(&key))?;
        let data_path = self.data_path(&key);
        // Atomic replace: no window with metadata pointing at a
        // missing data file.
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
        // Held across the scan so the orphan sweep cannot race a
        // commit's data-then-metadata window.
        let _guard = self.lock();
        let mut objects = Vec::new();
        let root = self.root.join("objects");
        let shards = match fs::read_dir(&root) {
            Ok(shards) => shards,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(objects),
            Err(error) => return Err(error),
        };
        for shard in shards {
            let shard = match shard {
                Ok(shard) => shard,
                Err(error) if error.kind() == io::ErrorKind::NotFound => continue,
                Err(error) => return Err(error),
            };
            if !shard.file_type().map(|t| t.is_dir()).unwrap_or(false) {
                continue;
            }
            let entries = match fs::read_dir(shard.path()) {
                Ok(entries) => entries,
                Err(error) if error.kind() == io::ErrorKind::NotFound => continue,
                Err(error) => return Err(error),
            };
            let mut stems: Vec<String> = Vec::new();
            for entry in entries {
                let entry = match entry {
                    Ok(entry) => entry,
                    Err(error) if error.kind() == io::ErrorKind::NotFound => continue,
                    Err(error) => return Err(error),
                };
                let path = entry.path();
                let extension = path.extension().and_then(|s| s.to_str());
                if !matches!(extension, Some("json") | Some("bin")) {
                    continue;
                }
                if let Some(stem) = path.file_stem().and_then(|s| s.to_str()) {
                    if !stems.iter().any(|s| s == stem) {
                        stems.push(stem.to_owned());
                    }
                }
            }
            for stem in stems {
                let Some(key) = CacheKey::parse(&stem) else {
                    continue;
                };
                if key.as_str()[..2] != *shard.file_name().to_string_lossy() {
                    continue;
                }
                let has_meta = self.meta_path(&key).exists();
                let has_data = self.data_path(&key).exists();
                if has_meta && has_data {
                    // Validates; corrupt metadata quarantines the pair.
                    if let Some(meta) = self.read_meta_locked(&key)? {
                        objects.push(meta);
                    }
                } else if has_meta || has_data {
                    // Orphan half of a pair: quarantine it so it stops
                    // counting as (or shadowing) a cache object.
                    self.quarantine_locked(&key)?;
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
    ///
    /// A tmp file that is still open (an active fill, however slow) is
    /// never removed. Quarantine age is measured from the quarantine
    /// timestamp embedded in the file name, not the file mtime:
    /// renaming preserves the original object's mtime, so an old
    /// object quarantined today would otherwise be deleted at once.
    pub fn cleanup_old(
        &self,
        tmp_max_age_seconds: u64,
        quarantine_max_age_seconds: u64,
    ) -> io::Result<(u64, u64)> {
        fn mtime(entry: &fs::DirEntry) -> u64 {
            entry
                .metadata()
                .ok()
                .and_then(|m| m.modified().ok())
                .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
                .map(|d| d.as_secs())
                .unwrap_or_else(now)
        }
        fn sweep(
            dir: &Path,
            max_age: u64,
            age_of: &dyn Fn(&fs::DirEntry) -> u64,
            skip: &dyn Fn(&Path) -> bool,
        ) -> io::Result<u64> {
            if max_age == 0 || !dir.exists() {
                return Ok(0);
            }
            let cutoff = now().saturating_sub(max_age);
            let mut removed = 0;
            for entry in fs::read_dir(dir)? {
                let entry = match entry {
                    Ok(entry) => entry,
                    Err(_) => continue,
                };
                if !entry.file_type().map(|t| t.is_file()).unwrap_or(false) {
                    continue;
                }
                if skip(&entry.path()) {
                    continue;
                }
                if age_of(&entry) <= cutoff && fs::remove_file(entry.path()).is_ok() {
                    removed += 1;
                }
            }
            Ok(removed)
        }
        let open = open_file_paths();
        let tmp_removed = sweep(
            &self.root.join("tmp"),
            tmp_max_age_seconds,
            &mtime,
            &|path| {
                let canonical = fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
                open.contains(&canonical)
            },
        )?;
        let quarantine_removed = sweep(
            &self.root.join("quarantine"),
            quarantine_max_age_seconds,
            &|entry| quarantine_timestamp(&entry.path()).unwrap_or_else(|| mtime(entry)),
            &|_| false,
        )?;
        Ok((tmp_removed, quarantine_removed))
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
            // Pin and size rechecked under the lock: an object pinned
            // or replaced since the listing is not pruned on stale data.
            if let Some(bytes) = self.delete_if_unpinned(&CacheKey(meta.key.clone()))? {
                usage = usage.saturating_sub(bytes);
                outcome.objects += 1;
                outcome.bytes += bytes;
            }
        }
        Ok(outcome)
    }
}

/// Quarantine file names are `<key>-<unix-stamp>-<counter>.<ext>`.
fn quarantine_timestamp(path: &Path) -> Option<u64> {
    let stem = path.file_stem()?.to_str()?;
    let mut parts = stem.rsplitn(3, '-');
    let _counter = parts.next()?;
    parts.next()?.parse().ok()
}

/// Canonical paths of files currently open by any process (Linux
/// `/proc`). Used to keep cleanup away from active fills. Empty on
/// other platforms or when /proc is unreadable; the age threshold
/// still applies there.
fn open_file_paths() -> std::collections::HashSet<PathBuf> {
    let mut open = std::collections::HashSet::new();
    let Ok(processes) = fs::read_dir("/proc") else {
        return open;
    };
    for process in processes.flatten() {
        if !process
            .file_name()
            .to_str()
            .is_some_and(|name| name.bytes().all(|b| b.is_ascii_digit()))
        {
            continue;
        }
        let Ok(fds) = fs::read_dir(process.path().join("fd")) else {
            continue;
        };
        for fd in fds.flatten() {
            if let Ok(target) = fs::read_link(fd.path()) {
                let text = target.to_string_lossy();
                let path = text.strip_suffix(" (deleted)").unwrap_or(&text);
                open.insert(PathBuf::from(path));
            }
        }
    }
    open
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

    #[cfg(unix)]
    #[test]
    fn cleanup_uses_quarantine_stamp_and_skips_open_tmp() {
        let root = temp_dir("cleanup");
        let store = Store::new(root.clone());
        let quarantine = root.join("quarantine");
        let tmp = root.join("tmp");
        fs::create_dir_all(&quarantine).unwrap();
        fs::create_dir_all(&tmp).unwrap();
        let stamp = now();
        // Quarantined just now, but the object itself is ancient:
        // mtime must not make it instantly deletable.
        let recent = quarantine.join(format!("{}-{stamp}-1.bin", "a".repeat(64)));
        fs::write(&recent, b"x").unwrap();
        let ancient = quarantine.join(format!("{}-{}-2.bin", "b".repeat(64), stamp - 40 * 86_400));
        fs::write(&ancient, b"x").unwrap();
        let stale_tmp = tmp.join("stale.part");
        fs::write(&stale_tmp, b"x").unwrap();
        let active_tmp = tmp.join("active.part");
        fs::write(&active_tmp, b"x").unwrap();
        // Age every mtime far into the past.
        for path in [&recent, &ancient, &stale_tmp, &active_tmp] {
            let status = std::process::Command::new("touch")
                .args(["-d", "@1000000000"])
                .arg(path)
                .status()
                .unwrap();
            assert!(status.success());
        }
        // Keep the active fill open, like a slow download would.
        let _active = File::open(&active_tmp).unwrap();
        let (tmp_removed, quarantine_removed) = store.cleanup_old(3600, 30 * 86_400).unwrap();
        assert_eq!(tmp_removed, 1, "only the stale, closed tmp file");
        assert_eq!(quarantine_removed, 1, "only the long-quarantined file");
        assert!(recent.exists());
        assert!(active_tmp.exists());
        assert!(!ancient.exists());
        assert!(!stale_tmp.exists());
        fs::remove_dir_all(root).unwrap();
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
                        fresh_until: None,
                        revalidated_at: None,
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
                    fresh_until: None,
                    revalidated_at: None,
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
            etag: Some("\"gen1\"".to_owned()),
            last_modified: Some("Wed, 01 Jan 2027 00:00:00 GMT".to_owned()),
            content_type: None,
            created_at: 0,
            last_accessed_at: 0,
            pinned: false,
            sha256: None,
            verified_at: None,
            complete: false,
            intervals: Vec::new(),
            fresh_until: None,
            revalidated_at: None,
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
        drop(file); // release the read guard before mutating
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
                    fresh_until: None,
                    revalidated_at: None,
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
    #[test]
    fn commit_chunk_drops_corrupt_old_interval_before_merge() {
        let root = temp_dir("chunk-corrupt-old");
        let store = Store::new(root.clone());
        let key = CacheKey::new("microsoft", "dl.delivery.mp.microsoft.com", "/h", None);
        let temp = store.temp_path(&key).unwrap();
        fs::write(&temp, b"0123456789").unwrap();
        assert!(store
            .commit_chunk(&temp, chunk_template(&key), 20, 0)
            .unwrap());
        // Corrupt the stored interval, then commit the adjacent chunk:
        // the corrupt interval must be dropped, not merged/laundered.
        let path = store.data_path(&key);
        let mut bytes = fs::read(&path).unwrap();
        bytes[3] = b'X';
        fs::write(&path, bytes).unwrap();
        let temp = store.temp_path(&key).unwrap();
        fs::write(&temp, b"abcdefghij").unwrap();
        assert!(store
            .commit_chunk(&temp, chunk_template(&key), 20, 10)
            .unwrap());
        let meta = store.peek_meta(&key).unwrap().unwrap();
        assert!(!meta.complete);
        assert_eq!(meta.stored_bytes(), 10);
        assert_eq!(meta.intervals[0].start, 10);
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn generation_compatibility_rules() {
        let lm1 = Some("Wed, 01 Jan 2027 00:00:00 GMT");
        let lm2 = Some("Thu, 02 Jan 2027 00:00:00 GMT");
        // Missing validators alone never invalidate.
        assert!(generation_compatible(Some("\"a\""), lm1, None, None, false));
        assert!(generation_compatible(None, None, None, None, false));
        // ETag quoting/weak-prefix differences are the same validator.
        assert!(generation_compatible(
            Some("W/\"a\""),
            None,
            Some("a"),
            None,
            false
        ));
        // One conflict + other match: shard format difference.
        assert!(generation_compatible(
            Some("\"a\""),
            lm1,
            Some("\"b\""),
            lm1,
            false
        ));
        assert!(generation_compatible(
            Some("\"a\""),
            lm1,
            Some("\"a\""),
            lm2,
            false
        ));
        // One conflict + other missing: only immutable identity saves it.
        assert!(!generation_compatible(
            Some("\"a\""),
            None,
            Some("\"b\""),
            None,
            false
        ));
        assert!(generation_compatible(
            Some("\"a\""),
            None,
            Some("\"b\""),
            None,
            true
        ));
        // Both conflict: new generation, unless the URL is immutable.
        assert!(!generation_compatible(
            Some("\"a\""),
            lm1,
            Some("\"b\""),
            lm2,
            false
        ));
        assert!(generation_compatible(
            Some("\"a\""),
            lm1,
            Some("\"b\""),
            lm2,
            true
        ));
        assert!(both_validators_conflict(
            Some("\"a\""),
            lm1,
            Some("\"b\""),
            lm2
        ));
        assert!(!both_validators_conflict(Some("\"a\""), lm1, None, lm2));
    }

    #[test]
    fn missing_or_one_conflicting_validator_keeps_partial_coverage() {
        let root = temp_dir("validators-keep");
        let store = Store::new(root.clone());
        let key = CacheKey::new("microsoft", "download.windowsupdate.com", "/v.cab", None);
        let mut first = chunk_template(&key);
        first.path_and_query = "/v.cab".to_owned();
        let temp = store.temp_path(&key).unwrap();
        fs::write(&temp, b"0123456789").unwrap();
        assert!(store.commit_chunk(&temp, first, 20, 0).unwrap());
        // Second shard drops ETag: the partial must complete, not
        // restart from zero.
        let mut second = chunk_template(&key);
        second.path_and_query = "/v.cab".to_owned();
        second.etag = None;
        let temp = store.temp_path(&key).unwrap();
        fs::write(&temp, b"abcdefghij").unwrap();
        assert!(store.commit_chunk(&temp, second, 20, 10).unwrap());
        let meta = store.peek_meta(&key).unwrap().unwrap();
        assert!(meta.complete);
        assert_eq!(meta.stored_bytes(), 20);
        // Stored ETag survived the missing-validator response.
        assert_eq!(meta.etag.as_deref(), Some("\"gen1\""));
        assert_eq!(
            meta.last_modified.as_deref(),
            Some("Wed, 01 Jan 2027 00:00:00 GMT")
        );
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn no_validator_partial_completes() {
        let root = temp_dir("validators-none");
        let store = Store::new(root.clone());
        let key = CacheKey::new("microsoft", "download.windowsupdate.com", "/n.cab", None);
        for (start, bytes) in [(0_u64, &b"0123456789"[..]), (10, &b"abcdefghij"[..])] {
            let mut template = chunk_template(&key);
            template.path_and_query = "/n.cab".to_owned();
            template.etag = None;
            template.last_modified = None;
            let temp = store.temp_path(&key).unwrap();
            fs::write(&temp, bytes).unwrap();
            assert!(store.commit_chunk(&temp, template, 20, start).unwrap());
        }
        assert!(store.peek_meta(&key).unwrap().unwrap().complete);
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn both_validators_conflicting_restarts_partial_but_never_deletes_complete() {
        let root = temp_dir("validators-both");
        let store = Store::new(root.clone());
        let key = CacheKey::new("microsoft", "download.windowsupdate.com", "/b.cab", None);
        let mut first = chunk_template(&key);
        first.path_and_query = "/b.cab".to_owned();
        let temp = store.temp_path(&key).unwrap();
        fs::write(&temp, b"0123456789").unwrap();
        assert!(store.commit_chunk(&temp, first, 20, 0).unwrap());
        // Both validators conflict on a mutable URL: partial restarts.
        let mut changed = chunk_template(&key);
        changed.path_and_query = "/b.cab".to_owned();
        changed.etag = Some("\"gen2\"".to_owned());
        changed.last_modified = Some("Thu, 02 Jan 2027 00:00:00 GMT".to_owned());
        let temp = store.temp_path(&key).unwrap();
        fs::write(&temp, b"abcdefghij").unwrap();
        assert!(store.commit_chunk(&temp, changed.clone(), 20, 10).unwrap());
        let meta = store.peek_meta(&key).unwrap().unwrap();
        assert!(!meta.complete);
        assert_eq!(meta.stored_bytes(), 10);
        assert_eq!(meta.intervals[0].start, 10);
        // Complete it, then an incompatible chunk must not delete it.
        let temp = store.temp_path(&key).unwrap();
        fs::write(&temp, b"0123456789").unwrap();
        assert!(store.commit_chunk(&temp, changed, 20, 0).unwrap());
        assert!(store.peek_meta(&key).unwrap().unwrap().complete);
        let mut alien = chunk_template(&key);
        alien.path_and_query = "/b.cab".to_owned();
        alien.etag = Some("\"gen3\"".to_owned());
        alien.last_modified = Some("Fri, 03 Jan 2027 00:00:00 GMT".to_owned());
        let temp = store.temp_path(&key).unwrap();
        fs::write(&temp, b"ZZZZZZZZZZ").unwrap();
        assert!(!store.commit_chunk(&temp, alien, 20, 0).unwrap());
        let meta = store.peek_meta(&key).unwrap().unwrap();
        assert!(meta.complete);
        assert_eq!(meta.etag.as_deref(), Some("\"gen2\""));
        // Length-changing chunk also leaves the complete object alone.
        let mut longer = chunk_template(&key);
        longer.path_and_query = "/b.cab".to_owned();
        let temp = store.temp_path(&key).unwrap();
        fs::write(&temp, b"0123456789").unwrap();
        assert!(!store.commit_chunk(&temp, longer, 30, 0).unwrap());
        assert!(store.peek_meta(&key).unwrap().unwrap().complete);
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn compatible_chunk_extends_stale_complete_freshness() {
        let root = temp_dir("stale-complete");
        let store = Store::new(root.clone());
        let key = CacheKey::new("microsoft", "download.windowsupdate.com", "/s.cab", None);
        let mut template = chunk_template(&key);
        template.path_and_query = "/s.cab".to_owned();
        template.length = 20;
        template.complete = true;
        template.fresh_until = Some(1_000);
        let temp = store.temp_path(&key).unwrap();
        fs::write(&temp, b"0123456789abcdefghij").unwrap();
        store.commit_temp(&temp, template).unwrap();
        assert!(!store.peek_meta(&key).unwrap().unwrap().is_fresh(2_000));
        // Upstream chunk from another shard, ETag dropped: confirms
        // the generation and extends freshness so HITs resume.
        let mut chunk = chunk_template(&key);
        chunk.path_and_query = "/s.cab".to_owned();
        chunk.etag = None;
        chunk.fresh_until = Some(9_999);
        let temp = store.temp_path(&key).unwrap();
        fs::write(&temp, b"0123456789").unwrap();
        assert!(store.commit_chunk(&temp, chunk, 20, 0).unwrap());
        let meta = store.peek_meta(&key).unwrap().unwrap();
        assert!(meta.complete);
        assert_eq!(meta.fresh_until, Some(9_999));
        assert!(meta.revalidated_at.is_some());
        assert!(meta.is_fresh(2_000));
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn corrupt_metadata_and_orphans_are_quarantined() {
        let root = temp_dir("corrupt-meta");
        let store = Store::new(root.clone());
        let key = CacheKey::new("microsoft", "example.com", "/x.cab", None);
        let temp = store.temp_path(&key).unwrap();
        fs::write(&temp, b"data").unwrap();
        let mut template = chunk_template(&key);
        template.length = 4;
        template.complete = true;
        store.commit_temp(&temp, template).unwrap();
        fs::write(store.meta_path(&key), b"{not json").unwrap();
        // Peek reports a miss (upstream fallback) and quarantines pair.
        assert!(store.peek_meta(&key).unwrap().is_none());
        assert!(!store.data_path(&key).exists());
        assert!(root.join("quarantine").exists());
        // Orphan data file with no metadata is swept by list().
        let orphan = CacheKey::new("microsoft", "example.com", "/orphan.cab", None);
        fs::create_dir_all(store.object_dir(&orphan)).unwrap();
        fs::write(store.data_path(&orphan), b"orphan").unwrap();
        assert!(store.list().unwrap().is_empty());
        assert!(!store.data_path(&orphan).exists());
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn pinned_recheck_and_revalidation_guards() {
        let root = temp_dir("pinned-recheck");
        let store = Store::new(root.clone());
        let key = CacheKey::new("microsoft", "example.com", "/p.cab", None);
        let temp = store.temp_path(&key).unwrap();
        fs::write(&temp, b"data").unwrap();
        let mut template = chunk_template(&key);
        template.length = 4;
        template.complete = true;
        template.pinned = true;
        store.commit_temp(&temp, template).unwrap();
        let meta = store.peek_meta(&key).unwrap().unwrap();
        // Pinned: prune/clear/nightly deletion must not touch it,
        // but revalidation may still extend its freshness.
        assert_eq!(store.delete_if_unpinned(&key).unwrap(), None);
        assert!(!store.delete_if_generation(&key, &meta).unwrap());
        assert!(store
            .mark_revalidated(&key, &meta, Some("\"new\"".to_owned()), None, Some(123))
            .unwrap());
        assert_eq!(
            store.peek_meta(&key).unwrap().unwrap().fresh_until,
            Some(123)
        );
        assert_eq!(store.prune_to_quota(0).unwrap(), 0);
        assert_eq!(store.clear(true).unwrap().objects, 0);
        // Unpinned but generation changed since the check: no delete.
        store.set_pinned(&key, false).unwrap();
        let mut stale = meta.clone();
        stale.etag = Some("\"other\"".to_owned());
        assert!(!store.delete_if_generation(&key, &stale).unwrap());
        let meta = store.peek_meta(&key).unwrap().unwrap();
        assert!(store
            .mark_revalidated(&key, &meta, Some("\"gen1\"".to_owned()), None, Some(999))
            .unwrap());
        assert_eq!(
            store.peek_meta(&key).unwrap().unwrap().fresh_until,
            Some(999)
        );
        fs::remove_dir_all(root).unwrap();
    }
}
