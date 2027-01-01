use serde::Serialize;
use std::fs::{self, OpenOptions};
use std::io::{self, Write};
use std::path::Path;
use std::sync::Mutex;

#[derive(Debug, Clone, Serialize)]
pub struct Observation {
    /// Persistent monotonic sequence number: every new event gets the
    /// next number, so newer logs always have higher numbers. Legacy
    /// lines written before 0.6.2 have no `seq` field.
    #[serde(default)]
    pub seq: u64,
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

    /// Highest sequence implied by the existing log file: the larger
    /// of its line count (legacy lines without `seq` are numbered by
    /// position, 1..=count) and the largest `seq` present. Used at
    /// startup so numbering never reuses a number after a restart,
    /// even if metrics were reset.
    pub fn existing_max_seq(path: &Path) -> u64 {
        use std::io::BufRead;
        let Ok(file) = fs::File::open(path) else {
            return 0;
        };
        let mut count: u64 = 0;
        let mut max_seq: u64 = 0;
        for line in io::BufReader::new(file).lines() {
            let Ok(line) = line else { break };
            if line.trim().is_empty() {
                continue;
            }
            count += 1;
            if let Some(seq) = extract_seq(&line) {
                max_seq = max_seq.max(seq);
            }
        }
        count.max(max_seq)
    }

    pub fn path(&self) -> &Path {
        &self.path
    }
}

/// Read the `seq` value out of one JSONL line without a full parse.
pub fn extract_seq(line: &str) -> Option<u64> {
    let rest = line.split("\"seq\":").nth(1)?;
    let digits: String = rest
        .trim_start()
        .chars()
        .take_while(|c| c.is_ascii_digit())
        .collect();
    digits.parse().ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn existing_max_seq_covers_legacy_and_seq_lines() {
        let root = std::env::temp_dir().join(format!("cache-meshy-obs-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(&root).unwrap();
        let path = root.join("observations.jsonl");
        // Three legacy lines (no seq): numbered by position, max is 3.
        fs::write(
            &path,
            "{\"timestamp\":1}\n{\"timestamp\":2}\n{\"timestamp\":3}\n",
        )
        .unwrap();
        assert_eq!(ObservationLog::existing_max_seq(&path), 3);
        // Seq lines continue after legacy; gaps (software events that
        // are not in this file) do not lower the maximum.
        fs::write(
            &path,
            "{\"timestamp\":1}\n{\"seq\":5,\"timestamp\":2}\n{\"seq\":9,\"timestamp\":3}\n",
        )
        .unwrap();
        assert_eq!(ObservationLog::existing_max_seq(&path), 9);
        assert_eq!(
            ObservationLog::existing_max_seq(&root.join("missing.jsonl")),
            0
        );
        let _ = fs::remove_dir_all(&root);
    }
}
