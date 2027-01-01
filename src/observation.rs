use serde::Serialize;
use std::fs::{self, OpenOptions};
use std::io::{self, Write};
use std::path::Path;
use std::sync::Mutex;

#[derive(Debug, Clone, Serialize)]
pub struct Observation {
    pub timestamp: u64,
    pub client: String,
    pub method: String,
    pub host: String,
    pub path_and_query: String,
    pub range: Option<String>,
    pub cache_candidate: bool,
    pub cache_result: String,
    pub status: u16,
    pub bytes_sent: u64,
    /// Why a candidate was not a HIT (no-object, stale,
    /// partial-coverage, corrupt, ...), when known.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub miss_reason: Option<String>,
    /// Stored coverage of the object at miss time, percent.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub coverage_percent: Option<f64>,
    /// Upstream failure detail for ERROR results (address tried,
    /// OS error), so a 502 is diagnosable from the log alone.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

pub struct ObservationLog {
    path: std::path::PathBuf,
    lock: Mutex<()>,
}

impl ObservationLog {
    pub fn new(path: std::path::PathBuf) -> Self {
        Self {
            path,
            lock: Mutex::new(()),
        }
    }

    pub fn append(&self, observation: &Observation) -> io::Result<()> {
        let _guard = self.lock.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(parent) = self.path.parent() {
            if !parent.as_os_str().is_empty() {
                fs::create_dir_all(parent)?;
            }
        }
        let mut file = OpenOptions::new()
            .create(true)
            .append(true)
            .open(&self.path)?;
        file.write_all(&serde_json::to_vec(observation).map_err(io::Error::other)?)?;
        file.write_all(b"\n")
    }

    pub fn path(&self) -> &Path {
        &self.path
    }
}
