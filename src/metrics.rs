use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::fs::{self, File};
use std::io::{self, Write};
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Mutex;
use std::time::Instant;

use crate::store::now;

const MAX_RECENT_EVENTS: usize = 200;
const MAX_HOSTS: usize = 100;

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
    pub timestamp: u64,
    pub client: String,
    pub method: String,
    pub host: String,
    pub path_and_query: String,
    pub result: String,
    pub status: u16,
    pub bytes_sent: u64,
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
    pub recent_events: Vec<ActivityEvent>,
}

pub struct Metrics {
    path: PathBuf,
    started_at: u64,
    started: Instant,
    active_proxy: AtomicU64,
    active_management: AtomicU64,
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
        let counters = fs::read(&path)
            .ok()
            .and_then(|bytes| serde_json::from_slice(&bytes).ok())
            .unwrap_or_default();
        Self {
            path,
            started_at: now(),
            started: Instant::now(),
            active_proxy: AtomicU64::new(0),
            active_management: AtomicU64::new(0),
            counters: Mutex::new(counters),
        }
    }

    pub fn active_proxy(&self) -> ActiveGuard<'_> {
        self.active_proxy.fetch_add(1, Ordering::Relaxed);
        ActiveGuard {
            counter: &self.active_proxy,
        }
    }

    pub fn active_management(&self) -> ActiveGuard<'_> {
        self.active_management.fetch_add(1, Ordering::Relaxed);
        ActiveGuard {
            counter: &self.active_management,
        }
    }

    pub fn record(&self, event: ActivityEvent, candidate: bool) {
        let mut counters = self.counters.lock().unwrap_or_else(|e| e.into_inner());
        counters.total_requests += 1;
        counters.last_activity_at = event.timestamp;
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
            "ERROR" => counters.error_requests += 1,
            "SOFTWARE" => {
                counters.software_downloads += 1;
                counters.software_bytes_served += event.bytes_sent;
            }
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
        *counters = Counters::default();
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
        let temp = self
            .path
            .with_extension(format!("json.tmp-{}", std::process::id()));
        let mut file = File::create(&temp)?;
        file.write_all(&serde_json::to_vec_pretty(counters).map_err(io::Error::other)?)?;
        file.sync_all()?;
        fs::rename(temp, &self.path)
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
        MetricsSnapshot {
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
            timestamp: 123,
            client: "192.168.1.20:1234".to_owned(),
            method: "GET".to_owned(),
            host: "dl.delivery.mp.microsoft.com".to_owned(),
            path_and_query: "/file.cab?sig=REDACTED".to_owned(),
            result: result.to_owned(),
            status: 200,
            bytes_sent: bytes,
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
}
