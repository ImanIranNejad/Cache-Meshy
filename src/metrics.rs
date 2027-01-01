use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, VecDeque};
use std::fs::{self};
use std::io::{self, Write};
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};

static TEMP_COUNTER: AtomicU64 = AtomicU64::new(0);
use std::sync::Mutex;
use std::time::Instant;

use crate::store::now;

const MAX_RECENT_EVENTS: usize = 200;
const MAX_HOSTS: usize = 100;
/// Live speeds are smoothed over this trailing window so a 1-second panel
/// refresh still shows a readable number instead of jitter.
const LIVE_RATE_WINDOW_SECONDS: f64 = 3.0;
/// Samples closer together than this are not recorded separately.
const LIVE_SAMPLE_MIN_GAP_SECONDS: f64 = 0.2;

#[derive(Debug, Clone, Copy)]
struct LiveSample {
    /// Seconds since service start (monotonic).
    at: f64,
    internet_bytes: u64,
    client_bytes: u64,
}

#[derive(Debug, Clone, Copy, Default)]
pub struct LiveRates {
    pub internet_download_bps: f64,
    pub client_serve_bps: f64,
    pub window_seconds: f64,
}

/// Rate from the oldest to the newest sample. Samples are expected to be
/// pruned to roughly the trailing window (plus one boundary sample), so
/// idle time slides the window forward and the rate falls back to zero.
fn compute_live_rates(samples: &VecDeque<LiveSample>) -> LiveRates {
    let (Some(first), Some(last)) = (samples.front(), samples.back()) else {
        return LiveRates::default();
    };
    let elapsed = last.at - first.at;
    if elapsed < LIVE_SAMPLE_MIN_GAP_SECONDS {
        return LiveRates {
            window_seconds: elapsed.max(0.0),
            ..LiveRates::default()
        };
    }
    LiveRates {
        internet_download_bps: last.internet_bytes.saturating_sub(first.internet_bytes) as f64
            / elapsed,
        client_serve_bps: last.client_bytes.saturating_sub(first.client_bytes) as f64 / elapsed,
        window_seconds: elapsed,
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct HostMetrics {
    pub requests: u64,
    pub hits: u64,
    pub misses: u64,
    pub bytes_from_cache: u64,
    pub bytes_from_upstream: u64,
    pub last_seen_at: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ActivityEvent {
    /// Persistent monotonic sequence number (see Observation::seq).
    /// Legacy persisted events have 0 and are backfilled on load.
    #[serde(default)]
    pub seq: u64,
    pub timestamp: u64,
    pub client: String,
    pub method: String,
    pub host: String,
    pub path_and_query: String,
    pub result: String,
    pub status: u16,
    pub bytes_sent: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub miss_reason: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub coverage_percent: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct Counters {
    pub total_requests: u64,
    pub cache_candidates: u64,
    pub cache_hits: u64,
    pub cache_misses: u64,
    pub cache_misses_stored: u64,
    pub passthrough_requests: u64,
    pub rejected_requests: u64,
    pub error_requests: u64,
    /// Upstream answered 4xx/5xx: not a cache MISS, so it stays out of
    /// the hit-rate denominator. Its body bytes still count as fetched.
    #[serde(default)]
    pub upstream_error_requests: u64,
    /// HEAD requests: they transfer no body and must not count as
    /// MISS/pass-through downloads.
    #[serde(default)]
    pub head_requests: u64,
    /// 416 range errors answered from the cache/software store: not a
    /// HIT/download, and the error body is not cache bytes.
    #[serde(default)]
    pub range_error_requests: u64,
    #[serde(default)]
    pub software_head_requests: u64,
    /// Nightly prefetch downloads (no client PC involved). Their bytes
    /// are included in `bytes_from_upstream`.
    #[serde(default)]
    pub prefetch_requests: u64,
    #[serde(default)]
    pub prefetch_bytes_from_upstream: u64,
    pub software_downloads: u64,
    pub software_errors: u64,
    pub bytes_from_cache: u64,
    pub bytes_from_upstream: u64,
    pub passthrough_bytes: u64,
    pub software_bytes_served: u64,
    pub integrity_verified: u64,
    pub integrity_legacy_backfilled: u64,
    pub integrity_corrupt_removed: u64,
    pub last_activity_at: u64,
    pub hosts: BTreeMap<String, HostMetrics>,
    /// Candidate misses by reason (no-object, stale, ...), so a
    /// redownload loop is visible instead of a bare MISS count.
    #[serde(default)]
    pub miss_reasons: BTreeMap<String, u64>,
    /// Last sequence number handed out. Persisted so numbering keeps
    /// increasing across restarts; a stats reset keeps it.
    #[serde(default)]
    pub last_seq: u64,
    pub recent_events: Vec<ActivityEvent>,
}

pub struct Metrics {
    path: PathBuf,
    started_at: u64,
    started: Instant,
    active_proxy: AtomicU64,
    active_management: AtomicU64,
    /// Session-only in-flight byte counters for live speed. Kept separate
    /// from the persisted event counters so totals never double-count:
    /// these tick per copied chunk while a transfer is still running.
    live_internet_bytes: AtomicU64,
    live_client_bytes: AtomicU64,
    live_samples: Mutex<VecDeque<LiveSample>>,
    counters: Mutex<Counters>,
}

pub struct ActiveGuard<'a> {
    counter: &'a AtomicU64,
}

impl Drop for ActiveGuard<'_> {
    fn drop(&mut self) {
        self.counter.fetch_sub(1, Ordering::Relaxed);
    }
}

impl Metrics {
    pub fn load(path: PathBuf) -> Self {
        let mut counters: Counters = fs::read(&path)
            .ok()
            .and_then(|bytes| serde_json::from_slice(&bytes).ok())
            .unwrap_or_default();
        // Legacy state (before 0.6.2) has no seq: the recent events are
        // the tail of total_requests, so number them ending there and
        // continue after it. Never renumber events that have a seq.
        if counters.last_seq == 0 {
            counters.last_seq = counters.total_requests;
        }
        let len = counters.recent_events.len() as u64;
        let base = counters.last_seq.saturating_sub(len);
        for (index, event) in counters.recent_events.iter_mut().enumerate() {
            if event.seq == 0 {
                event.seq = base + index as u64 + 1;
            }
        }
        Self {
            path,
            started_at: now(),
            started: Instant::now(),
            active_proxy: AtomicU64::new(0),
            active_management: AtomicU64::new(0),
            live_internet_bytes: AtomicU64::new(0),
            live_client_bytes: AtomicU64::new(0),
            live_samples: Mutex::new(VecDeque::from([LiveSample {
                at: 0.0,
                internet_bytes: 0,
                client_bytes: 0,
            }])),
            counters: Mutex::new(counters),
        }
    }

    pub fn active_proxy(&self) -> ActiveGuard<'_> {
        self.active_proxy.fetch_add(1, Ordering::Relaxed);
        ActiveGuard {
            counter: &self.active_proxy,
        }
    }

    pub fn active_proxy_count(&self) -> u64 {
        self.active_proxy.load(Ordering::Relaxed)
    }

    pub fn active_management_count(&self) -> u64 {
        self.active_management.load(Ordering::Relaxed)
    }

    pub fn active_management(&self) -> ActiveGuard<'_> {
        self.active_management.fetch_add(1, Ordering::Relaxed);
        ActiveGuard {
            counter: &self.active_management,
        }
    }

    /// Bytes just read from the internet (upstream fill, pass-through, or
    /// nightly prefetch), counted while the transfer is in flight.
    pub fn add_live_internet_bytes(&self, bytes: u64) {
        self.live_internet_bytes.fetch_add(bytes, Ordering::Relaxed);
    }

    /// Bytes just written to a client PC (cache HIT, software download, or
    /// the client side of a MISS/pass-through).
    pub fn add_live_client_bytes(&self, bytes: u64) {
        self.live_client_bytes.fetch_add(bytes, Ordering::Relaxed);
    }

    /// Current smoothed speeds. Each call records a sample (the panel polls
    /// this), prunes samples older than the window keeping one boundary
    /// sample, and derives bytes/sec from the window delta.
    pub fn live_rates(&self) -> LiveRates {
        let now = self.started.elapsed().as_secs_f64();
        let sample = LiveSample {
            at: now,
            internet_bytes: self.live_internet_bytes.load(Ordering::Relaxed),
            client_bytes: self.live_client_bytes.load(Ordering::Relaxed),
        };
        let mut samples = self.live_samples.lock().unwrap_or_else(|e| e.into_inner());
        // First poll after a long idle gap (panel closed, service just
        // started): the old baseline would dilute the rate over the
        // whole idle period. Re-seed at now and report zero until a
        // second sample inside the window exists.
        if samples
            .back()
            .is_some_and(|last| now - last.at > LIVE_RATE_WINDOW_SECONDS)
        {
            samples.clear();
            samples.push_back(sample);
            return LiveRates::default();
        }
        match samples.back() {
            // Polls faster than the minimum gap do not move the newest
            // sample's timestamp forward (that would shrink the window
            // and inflate the rate); they just read the current rate.
            Some(last) if now - last.at < LIVE_SAMPLE_MIN_GAP_SECONDS => {}
            _ => samples.push_back(sample),
        }
        // Drop samples older than the window, but keep the newest of those
        // as the boundary baseline for the delta.
        while samples.len() > 2 {
            let second = samples[1];
            if second.at <= now - LIVE_RATE_WINDOW_SECONDS {
                samples.pop_front();
            } else {
                break;
            }
        }
        compute_live_rates(&samples)
    }

    /// Raise the sequence floor (startup reconciliation with the
    /// observation log) so a number is never reused.
    pub fn ensure_last_seq_at_least(&self, floor: u64) {
        let mut counters = self.counters.lock().unwrap_or_else(|e| e.into_inner());
        if counters.last_seq < floor {
            counters.last_seq = floor;
        }
    }

    pub fn last_seq(&self) -> u64 {
        self.counters
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .last_seq
    }

    /// Record an event, assigning the next sequence number when the
    /// caller did not supply one. Returns the event's seq so the same
    /// number can be written to the observation log.
    pub fn record(&self, mut event: ActivityEvent, candidate: bool) -> u64 {
        let mut counters = self.counters.lock().unwrap_or_else(|e| e.into_inner());
        if event.seq == 0 {
            counters.last_seq += 1;
            event.seq = counters.last_seq;
        } else {
            counters.last_seq = counters.last_seq.max(event.seq);
        }
        let seq = event.seq;
        counters.total_requests += 1;
        counters.last_activity_at = event.timestamp;
        if let Some(reason) = &event.miss_reason {
            *counters.miss_reasons.entry(reason.clone()).or_default() += 1;
        }
        if candidate {
            counters.cache_candidates += 1;
        }
        match event.result.as_str() {
            "HIT" => {
                counters.cache_hits += 1;
                counters.bytes_from_cache += event.bytes_sent;
            }
            "MISS" => {
                counters.cache_misses += 1;
                counters.bytes_from_upstream += event.bytes_sent;
            }
            "MISS-STORED" => {
                counters.cache_misses += 1;
                counters.cache_misses_stored += 1;
                counters.bytes_from_upstream += event.bytes_sent;
            }
            "PASSTHROUGH" => {
                counters.passthrough_requests += 1;
                counters.passthrough_bytes += event.bytes_sent;
                counters.bytes_from_upstream += event.bytes_sent;
            }
            "REJECTED" => counters.rejected_requests += 1,
            "ERROR" | "ERROR-PARTIAL" => counters.error_requests += 1,
            "UPSTREAM-ERROR" => {
                counters.upstream_error_requests += 1;
                counters.bytes_from_upstream += event.bytes_sent;
            }
            "HEAD" => counters.head_requests += 1,
            "RANGE-ERROR" => counters.range_error_requests += 1,
            "SOFTWARE" => {
                counters.software_downloads += 1;
                counters.software_bytes_served += event.bytes_sent;
            }
            "SOFTWARE-HEAD" => counters.software_head_requests += 1,
            "SOFTWARE-ERROR" => counters.software_errors += 1,
            _ => {}
        }
        if !event.host.is_empty() {
            if counters.hosts.len() >= MAX_HOSTS && !counters.hosts.contains_key(&event.host) {
                if let Some(oldest) = counters
                    .hosts
                    .iter()
                    .min_by_key(|(_, host)| host.last_seen_at)
                    .map(|(name, _)| name.clone())
                {
                    counters.hosts.remove(&oldest);
                }
            }
            let host = counters.hosts.entry(event.host.clone()).or_default();
            host.requests += 1;
            host.last_seen_at = event.timestamp;
            match event.result.as_str() {
                "HIT" => {
                    host.hits += 1;
                    host.bytes_from_cache += event.bytes_sent;
                }
                "MISS" | "MISS-STORED" | "PASSTHROUGH" => {
                    if event.result != "PASSTHROUGH" {
                        host.misses += 1;
                    }
                    host.bytes_from_upstream += event.bytes_sent;
                }
                "UPSTREAM-ERROR" => {
                    host.bytes_from_upstream += event.bytes_sent;
                }
                _ => {}
            }
        }
        counters.recent_events.push(event);
        if counters.recent_events.len() > MAX_RECENT_EVENTS {
            let excess = counters.recent_events.len() - MAX_RECENT_EVENTS;
            counters.recent_events.drain(..excess);
        }
        if let Err(error) = self.persist(&counters) {
            eprintln!("cannot persist metrics: {error}");
        }
        seq
    }

    /// Account a nightly prefetch download. It is not a client
    /// request, so `total_requests` and the recent-events log are left
    /// alone, but the internet bytes it fetched are real and belong in
    /// `bytes_from_upstream` (and the host totals).
    pub fn record_prefetch(&self, host: &str, bytes_from_upstream: u64, upstream_error: bool) {
        let mut counters = self.counters.lock().unwrap_or_else(|e| e.into_inner());
        counters.prefetch_requests += 1;
        counters.prefetch_bytes_from_upstream += bytes_from_upstream;
        counters.bytes_from_upstream += bytes_from_upstream;
        if upstream_error {
            counters.upstream_error_requests += 1;
        }
        let at = now();
        counters.last_activity_at = at;
        if !host.is_empty()
            && (counters.hosts.len() < MAX_HOSTS || counters.hosts.contains_key(host))
        {
            let entry = counters.hosts.entry(host.to_owned()).or_default();
            entry.bytes_from_upstream += bytes_from_upstream;
            entry.last_seen_at = at;
        }
        if let Err(error) = self.persist(&counters) {
            eprintln!("cannot persist metrics: {error}");
        }
    }

    pub fn record_integrity(&self, status: crate::store::VerifyStatus) {
        self.note_integrity(status);
        let counters = self.counters.lock().unwrap_or_else(|e| e.into_inner());
        if let Err(error) = self.persist(&counters) {
            eprintln!("cannot persist metrics: {error}");
        }
    }

    /// Increment without persisting; the proxy event recorded right after
    /// a HIT/MISS persists the counters, avoiding a second write per hit.
    pub fn note_integrity(&self, status: crate::store::VerifyStatus) {
        use crate::store::VerifyStatus;
        let mut counters = self.counters.lock().unwrap_or_else(|e| e.into_inner());
        match status {
            VerifyStatus::Verified => counters.integrity_verified += 1,
            VerifyStatus::LegacyBackfilled => counters.integrity_legacy_backfilled += 1,
            VerifyStatus::CorruptRemoved => counters.integrity_corrupt_removed += 1,
            VerifyStatus::Missing => {}
        }
    }

    pub fn record_integrity_counts(&self, verified: u64, legacy: u64, corrupt: u64) {
        let mut counters = self.counters.lock().unwrap_or_else(|e| e.into_inner());
        counters.integrity_verified += verified;
        counters.integrity_legacy_backfilled += legacy;
        counters.integrity_corrupt_removed += corrupt;
        if let Err(error) = self.persist(&counters) {
            eprintln!("cannot persist metrics: {error}");
        }
    }

    pub fn reset(&self) {
        let mut counters = self.counters.lock().unwrap_or_else(|e| e.into_inner());
        // Sequence numbers keep increasing across a stats reset, so a
        // log line number always identifies one event.
        let last_seq = counters.last_seq;
        *counters = Counters {
            last_seq,
            ..Counters::default()
        };
        if let Err(error) = self.persist(&counters) {
            eprintln!("cannot persist metrics: {error}");
        }
    }

    fn persist(&self, counters: &Counters) -> io::Result<()> {
        if let Some(parent) = self.path.parent() {
            if !parent.as_os_str().is_empty() {
                fs::create_dir_all(parent)?;
            }
        }
        // Unique per call: concurrent persists (proxy events, nightly
        // integrity counts, resets) must never share a temp file.
        let n = TEMP_COUNTER.fetch_add(1, Ordering::Relaxed);
        let temp = self
            .path
            .with_extension(format!("json.tmp-{}-{n}", std::process::id()));
        let mut file = fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&temp)?;
        let written = (|| -> io::Result<()> {
            file.write_all(&serde_json::to_vec_pretty(counters).map_err(io::Error::other)?)?;
            file.sync_all()?;
            drop(file);
            fs::rename(&temp, &self.path)
        })();
        if written.is_err() {
            let _ = fs::remove_file(&temp);
        }
        written
    }

    pub fn snapshot(&self) -> MetricsSnapshot {
        let counters = self
            .counters
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone();
        let hit_denominator = counters.cache_hits + counters.cache_misses;
        let hit_rate_percent = if hit_denominator == 0 {
            0.0
        } else {
            counters.cache_hits as f64 * 100.0 / hit_denominator as f64
        };
        let mut top_hosts: Vec<(String, HostMetrics)> =
            counters.hosts.clone().into_iter().collect();
        top_hosts.sort_by(|a, b| {
            (b.1.bytes_from_cache + b.1.bytes_from_upstream)
                .cmp(&(a.1.bytes_from_cache + a.1.bytes_from_upstream))
                .then_with(|| b.1.requests.cmp(&a.1.requests))
        });
        top_hosts.truncate(10);
        let live = self.live_rates();
        MetricsSnapshot {
            internet_download_bps: live.internet_download_bps,
            client_serve_bps: live.client_serve_bps,
            live_rate_window_seconds: live.window_seconds,
            started_at: self.started_at,
            uptime_seconds: self.started.elapsed().as_secs(),
            active_proxy_requests: self.active_proxy.load(Ordering::Relaxed),
            active_management_requests: self.active_management.load(Ordering::Relaxed),
            hit_rate_percent,
            estimated_saved_bytes: counters.bytes_from_cache,
            total_local_bytes_served: counters.bytes_from_cache + counters.software_bytes_served,
            counters: Counters {
                hosts: BTreeMap::new(),
                recent_events: Vec::new(),
                ..counters.clone()
            },
            top_hosts,
            recent_events: counters.recent_events.iter().rev().cloned().collect(),
        }
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct MetricsSnapshot {
    /// Live smoothed speeds in bytes/sec (session-only, in-flight aware).
    pub internet_download_bps: f64,
    pub client_serve_bps: f64,
    pub live_rate_window_seconds: f64,
    pub started_at: u64,
    pub uptime_seconds: u64,
    pub active_proxy_requests: u64,
    pub active_management_requests: u64,
    pub hit_rate_percent: f64,
    pub estimated_saved_bytes: u64,
    pub total_local_bytes_served: u64,
    #[serde(flatten)]
    pub counters: Counters,
    pub top_hosts: Vec<(String, HostMetrics)>,
    pub recent_events: Vec<ActivityEvent>,
}

#[cfg(test)]
mod tests {
    use super::*;

    fn event(result: &str, bytes: u64) -> ActivityEvent {
        ActivityEvent {
            seq: 0,
            timestamp: 123,
            client: "192.168.1.20:1234".to_owned(),
            method: "GET".to_owned(),
            host: "dl.delivery.mp.microsoft.com".to_owned(),
            path_and_query: "/file.cab?sig=REDACTED".to_owned(),
            result: result.to_owned(),
            status: 200,
            bytes_sent: bytes,
            miss_reason: None,
            coverage_percent: None,
            error: None,
        }
    }

    #[test]
    fn counters_persist_across_restart() {
        let root = std::env::temp_dir().join(format!("cache-meshy-metrics-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        let path = root.join("metrics.json");
        {
            let metrics = Metrics::load(path.clone());
            metrics.record(event("MISS-STORED", 100), true);
            metrics.record(event("HIT", 40), true);
            metrics.record(event("PASSTHROUGH", 10), false);
            metrics.record(event("SOFTWARE", 25), false);
        }
        let snapshot = Metrics::load(path).snapshot();
        assert_eq!(snapshot.counters.total_requests, 4);
        assert_eq!(snapshot.counters.cache_hits, 1);
        assert_eq!(snapshot.counters.cache_misses_stored, 1);
        assert_eq!(snapshot.counters.bytes_from_upstream, 110);
        assert_eq!(snapshot.estimated_saved_bytes, 40);
        assert_eq!(snapshot.total_local_bytes_served, 65);
        assert_eq!(snapshot.recent_events.len(), 4);
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn seq_increases_and_survives_restart_and_reset() {
        let root = std::env::temp_dir().join(format!("cache-meshy-seq-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        let path = root.join("metrics.json");
        {
            let metrics = Metrics::load(path.clone());
            assert_eq!(metrics.record(event("HIT", 1), true), 1);
            assert_eq!(metrics.record(event("HIT", 1), true), 2);
        }
        let metrics = Metrics::load(path.clone());
        assert_eq!(metrics.record(event("HIT", 1), true), 3);
        let seqs: Vec<u64> = metrics
            .snapshot()
            .recent_events
            .iter()
            .map(|event| event.seq)
            .collect();
        assert_eq!(seqs, vec![3, 2, 1], "newest has the highest number");
        metrics.reset();
        assert_eq!(metrics.record(event("HIT", 1), true), 4);
        // Startup reconciliation with a longer observation log.
        metrics.ensure_last_seq_at_least(100);
        assert_eq!(metrics.record(event("HIT", 1), true), 101);
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn legacy_events_are_backfilled_by_order() {
        let root = std::env::temp_dir().join(format!("cache-meshy-legacy-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(&root).unwrap();
        let path = root.join("metrics.json");
        // Pre-0.6.2 state: no last_seq, recent events without seq.
        fs::write(
            &path,
            r#"{"total_requests":10,"recent_events":[
              {"timestamp":1,"client":"a","method":"GET","host":"h","path_and_query":"/1","result":"HIT","status":200,"bytes_sent":1},
              {"timestamp":2,"client":"a","method":"GET","host":"h","path_and_query":"/2","result":"HIT","status":200,"bytes_sent":1}
            ]}"#,
        )
        .unwrap();
        let metrics = Metrics::load(path);
        let seqs: Vec<u64> = metrics
            .snapshot()
            .recent_events
            .iter()
            .map(|event| event.seq)
            .collect();
        assert_eq!(seqs, vec![10, 9]);
        assert_eq!(metrics.record(event("HIT", 1), true), 11);
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn live_rate_is_window_delta_per_second() {
        let samples = VecDeque::from([
            LiveSample {
                at: 10.0,
                internet_bytes: 1_000,
                client_bytes: 5_000,
            },
            LiveSample {
                at: 11.0,
                internet_bytes: 3_000,
                client_bytes: 5_500,
            },
            LiveSample {
                at: 13.0,
                internet_bytes: 7_000,
                client_bytes: 8_000,
            },
        ]);
        let rates = compute_live_rates(&samples);
        assert_eq!(rates.internet_download_bps, 2_000.0);
        assert_eq!(rates.client_serve_bps, 1_000.0);
        assert_eq!(rates.window_seconds, 3.0);
    }

    #[test]
    fn live_rate_is_zero_when_idle_or_too_short() {
        let idle = VecDeque::from([
            LiveSample {
                at: 0.0,
                internet_bytes: 42,
                client_bytes: 42,
            },
            LiveSample {
                at: 3.0,
                internet_bytes: 42,
                client_bytes: 42,
            },
        ]);
        let rates = compute_live_rates(&idle);
        assert_eq!(rates.internet_download_bps, 0.0);
        assert_eq!(rates.client_serve_bps, 0.0);

        let short = VecDeque::from([
            LiveSample {
                at: 1.0,
                internet_bytes: 0,
                client_bytes: 0,
            },
            LiveSample {
                at: 1.1,
                internet_bytes: 1_000,
                client_bytes: 1_000,
            },
        ]);
        assert_eq!(compute_live_rates(&short).internet_download_bps, 0.0);
        assert_eq!(compute_live_rates(&VecDeque::new()).client_serve_bps, 0.0);
    }

    #[test]
    fn head_range_and_upstream_errors_do_not_pollute_hit_rate() {
        let root = std::env::temp_dir().join(format!("cache-meshy-class-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        let metrics = Metrics::load(root.join("metrics.json"));
        metrics.record(event("HIT", 100), true);
        metrics.record(event("HEAD", 0), true);
        metrics.record(event("RANGE-ERROR", 22), true);
        metrics.record(event("UPSTREAM-ERROR", 30), true);
        metrics.record(event("SOFTWARE-HEAD", 0), false);
        metrics.record_prefetch("dl.delivery.mp.microsoft.com", 500, false);
        let snapshot = metrics.snapshot();
        assert_eq!(snapshot.counters.cache_hits, 1);
        assert_eq!(snapshot.counters.cache_misses, 0);
        assert_eq!(snapshot.hit_rate_percent, 100.0);
        assert_eq!(snapshot.counters.bytes_from_cache, 100);
        assert_eq!(snapshot.counters.head_requests, 1);
        assert_eq!(snapshot.counters.range_error_requests, 1);
        assert_eq!(snapshot.counters.upstream_error_requests, 1);
        assert_eq!(snapshot.counters.software_head_requests, 1);
        assert_eq!(snapshot.counters.software_downloads, 0);
        // Prefetch bytes are internet bytes, but not a client request.
        assert_eq!(snapshot.counters.bytes_from_upstream, 530);
        assert_eq!(snapshot.counters.prefetch_bytes_from_upstream, 500);
        assert_eq!(snapshot.counters.total_requests, 5);
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn live_rate_reseeds_after_idle_instead_of_diluting() {
        let root = std::env::temp_dir().join(format!("cache-meshy-idle-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        let mut metrics = Metrics::load(root.join("metrics.json"));
        metrics.add_live_internet_bytes(1_000_000);
        // Simulate the panel polling again an hour after start: the
        // session total must not be spread over that hour.
        metrics.started = Instant::now() - std::time::Duration::from_secs(3600);
        let rates = metrics.live_rates();
        assert_eq!(rates.internet_download_bps, 0.0);
        assert_eq!(rates.window_seconds, 0.0);
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn live_counters_do_not_touch_persisted_totals() {
        let root = std::env::temp_dir().join(format!("cache-meshy-live-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        let metrics = Metrics::load(root.join("metrics.json"));
        metrics.add_live_internet_bytes(10_000);
        metrics.add_live_client_bytes(20_000);
        let snapshot = metrics.snapshot();
        assert_eq!(snapshot.counters.bytes_from_upstream, 0);
        assert_eq!(snapshot.counters.bytes_from_cache, 0);
        assert_eq!(snapshot.counters.total_requests, 0);
        let _ = fs::remove_dir_all(root);
    }
}
