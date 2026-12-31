use serde::{Deserialize, Serialize};
use std::process::Command;

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct NightlyStatus {
    pub running: bool,
    pub last_started_at: u64,
    pub last_finished_at: u64,
    pub last_scheduled_date: String,
    pub last_result: String,
    pub prefetch_checked: u64,
    pub prefetch_stored: u64,
    pub prefetch_skipped_cached: u64,
    pub refresh_checked: u64,
    pub refresh_stale_removed: u64,
    pub verified: u64,
    pub corrupt_removed: u64,
    pub pruned_objects: u64,
    pub pruned_bytes: u64,
    pub tmp_removed: u64,
    pub quarantine_removed: u64,
    pub errors: u64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LocalClock {
    pub date: String,
    pub hour: u32,
    pub minute: u32,
}

/// Read the VM's local wall clock. std has no timezone support, so ask
/// the system `date` (present on Debian/Ubuntu); fall back to UTC.
pub fn local_clock() -> LocalClock {
    if let Ok(output) = Command::new("date").arg("+%Y-%m-%d %H %M").output() {
        if output.status.success() {
            let text = String::from_utf8_lossy(&output.stdout);
            let parts: Vec<&str> = text.split_whitespace().collect();
            if parts.len() == 3 {
                if let (Ok(hour), Ok(minute)) = (parts[1].parse(), parts[2].parse()) {
                    return LocalClock {
                        date: parts[0].to_owned(),
                        hour,
                        minute,
                    };
                }
            }
        }
    }
    let secs = crate::store::now();
    let days = (secs / 86_400) as i64;
    let (y, m, d) = civil_from_days(days);
    LocalClock {
        date: format!("{y:04}-{m:02}-{d:02}"),
        hour: ((secs % 86_400) / 3600) as u32,
        minute: ((secs % 3600) / 60) as u32,
    }
}

pub fn is_due(clock: &LocalClock, configured: (u32, u32), last_scheduled_date: &str) -> bool {
    clock.hour == configured.0 && clock.minute == configured.1 && last_scheduled_date != clock.date
}

pub fn next_run_label(clock: &LocalClock, configured: (u32, u32)) -> String {
    let now_minutes = clock.hour * 60 + clock.minute;
    let target = configured.0 * 60 + configured.1;
    let date = if now_minutes < target {
        clock.date.clone()
    } else {
        add_days(&clock.date, 1)
    };
    format!("{date} {:02}:{:02}", configured.0, configured.1)
}

fn add_days(date: &str, days: i64) -> String {
    let parts: Vec<i64> = date.split('-').filter_map(|p| p.parse().ok()).collect();
    if parts.len() != 3 {
        return date.to_owned();
    }
    let (y, m, d) = civil_from_days(days_from_civil(parts[0], parts[1], parts[2]) + days);
    format!("{y:04}-{m:02}-{d:02}")
}

// Howard Hinnant's civil calendar algorithms.
fn days_from_civil(y: i64, m: i64, d: i64) -> i64 {
    let y = if m <= 2 { y - 1 } else { y };
    let era = if y >= 0 { y } else { y - 399 } / 400;
    let yoe = y - era * 400;
    let mp = (m + 9) % 12;
    let doy = (153 * mp + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe - 719_468
}

fn civil_from_days(z: i64) -> (i64, i64, i64) {
    let z = z + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    (if m <= 2 { y + 1 } else { y }, m, d)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn clock(date: &str, hour: u32, minute: u32) -> LocalClock {
        LocalClock {
            date: date.to_owned(),
            hour,
            minute,
        }
    }

    #[test]
    fn due_once_per_day_at_configured_minute() {
        assert!(is_due(&clock("2026-12-31", 3, 0), (3, 0), ""));
        assert!(!is_due(&clock("2026-12-31", 3, 0), (3, 0), "2026-12-31"));
        assert!(!is_due(&clock("2026-12-31", 3, 1), (3, 0), ""));
        assert!(is_due(&clock("2027-01-01", 3, 0), (3, 0), "2026-12-31"));
    }

    #[test]
    fn next_run_rolls_over_month_and_year() {
        assert_eq!(
            next_run_label(&clock("2026-12-31", 2, 0), (3, 0)),
            "2026-12-31 03:00"
        );
        assert_eq!(
            next_run_label(&clock("2026-12-31", 3, 0), (3, 0)),
            "2027-01-01 03:00"
        );
        assert_eq!(
            next_run_label(&clock("2026-02-28", 23, 0), (3, 0)),
            "2026-03-01 03:00"
        );
    }
}
