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
    /// Fetched (or attempted) but not stored: non-200, no-store,
    /// over quota, encoded, and similar. Distinct from already-cached
    /// skips and from transport errors (counted in `errors`).
    #[serde(default)]
    pub prefetch_not_stored: u64,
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

/// Read the wall clock in the configured IANA timezone, or the VM's
/// system local time when none is configured. std has no timezone
/// support, so ask the system `date` (present on Debian/Ubuntu) with
/// TZ set; fall back to UTC.
pub fn local_clock(timezone: Option<&str>) -> LocalClock {
    let mut command = Command::new("date");
    command.arg("+%Y-%m-%d %H %M");
    if let Some(timezone) = timezone {
        command.env("TZ", timezone);
    }
    if let Ok(output) = command.output() {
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

/// Due at or after the configured minute, once per local date. The
/// at-or-after rule is the catch-up: a VM that was off (or a service
/// that was stopped) at 03:00 runs the missed maintenance when it
/// comes back later that day instead of silently skipping a day.
/// `last_scheduled_date` is only recorded after a successful run, so
/// a failed run stays due (the scheduler throttles retries).
pub fn is_due(clock: &LocalClock, configured: (u32, u32), last_scheduled_date: &str) -> bool {
    clock.hour * 60 + clock.minute >= configured.0 * 60 + configured.1
        && last_scheduled_date != clock.date
}

pub fn next_run_label(
    clock: &LocalClock,
    configured: (u32, u32),
    last_scheduled_date: &str,
) -> String {
    // Still due today (not yet run, or the last attempt failed): the
    // next run is today at the configured time, i.e. as soon as the
    // scheduler's retry throttle allows, not tomorrow.
    let date = if is_due(clock, configured, last_scheduled_date)
        || clock.hour * 60 + clock.minute < configured.0 * 60 + configured.1
    {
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

/// Whether an upstream response may be stored, and until when a HIT
/// may serve it without revalidation.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Freshness {
    NoStore,
    Store { fresh_until: u64 },
}

pub const MUTABLE_METADATA_TTL_SECONDS: u64 = 300;
pub const DEFAULT_FRESH_SECONDS: u64 = 7 * 86_400;
/// Immutable payloads (hash/UUID/versioned URL) cannot change at
/// their path, so a short upstream max-age must not force constant
/// revalidation/redownload of multi-GB files.
pub const IMMUTABLE_MIN_FRESH_SECONDS: u64 = 30 * 86_400;
const MAX_FRESH_SECONDS: u64 = 30 * 86_400;

/// Mutable metadata (XML/JSON/text manifests) changes in place at the
/// same URL, unlike versioned payload files. It gets a short TTL so a
/// stale copy is revalidated within minutes, not served for days.
pub fn is_mutable_metadata(path_and_query: &str, content_type: Option<&str>) -> bool {
    let path = path_and_query.split('?').next().unwrap_or("");
    let extension = path
        .rsplit('.')
        .next()
        .filter(|_| path.contains('.'))
        .unwrap_or("")
        .to_ascii_lowercase();
    if matches!(
        extension.as_str(),
        "xml" | "json" | "txt" | "ini" | "manifest" | "html" | "htm" | "yaml" | "yml"
    ) {
        return true;
    }
    content_type.is_some_and(|ct| {
        let ct = ct.to_ascii_lowercase();
        ct.contains("xml") || ct.contains("json") || ct.contains("text/html")
    })
}

/// Honor upstream freshness headers: `Cache-Control: no-store`,
/// `private` or `no-cache`, a `Set-Cookie`, or a `Vary` the cache key
/// does not capture all mean do not store. Otherwise `max-age` /
/// `s-maxage` / `Expires` bound the freshness window, mutable
/// metadata is capped short, and immutable payloads default to a
/// week (nightly revalidation normally extends them first).
pub fn freshness(
    headers: &std::collections::HashMap<String, String>,
    path_and_query: &str,
    content_type: Option<&str>,
    at: u64,
) -> Freshness {
    if headers.contains_key("set-cookie") {
        return Freshness::NoStore;
    }
    if let Some(vary) = headers.get("vary") {
        let captured = vary
            .split(',')
            .all(|v| v.trim().eq_ignore_ascii_case("accept-encoding"));
        if !captured {
            return Freshness::NoStore;
        }
    }
    let mut max_age: Option<u64> = None;
    let mut shared_max_age: Option<u64> = None;
    let mut immutable_directive = false;
    if let Some(control) = headers.get("cache-control") {
        for directive in control.split(',') {
            let directive = directive.trim();
            let (name, value) = match directive.split_once('=') {
                Some((name, value)) => (name.trim(), Some(value.trim().trim_matches('"'))),
                None => (directive, None),
            };
            match name.to_ascii_lowercase().as_str() {
                "no-store" | "private" | "no-cache" => return Freshness::NoStore,
                "max-age" => max_age = value.and_then(|v| v.parse().ok()),
                "s-maxage" => shared_max_age = value.and_then(|v| v.parse().ok()),
                "immutable" => immutable_directive = true,
                _ => {}
            }
        }
    }
    // Current age of the response: the Age header, or apparent age
    // from Date when the CDN clock is behind ours. Freshness is
    // what remains after that age, not a full max-age from now.
    let age_header = headers
        .get("age")
        .and_then(|v| v.trim().parse::<u64>().ok())
        .unwrap_or(0);
    let apparent_age = headers
        .get("date")
        .and_then(|v| parse_http_date(v))
        .map(|date| at.saturating_sub(date))
        .unwrap_or(0);
    let age = age_header.max(apparent_age);
    let mutable = is_mutable_metadata(path_and_query, content_type);
    let immutable =
        !mutable && (immutable_directive || crate::cache_key::is_immutable_payload(path_and_query));
    let mut until = match shared_max_age.or(max_age) {
        Some(0) => return Freshness::NoStore,
        Some(lifetime) => {
            let remaining = lifetime.min(MAX_FRESH_SECONDS).saturating_sub(age);
            if remaining == 0 && !immutable {
                // Already stale on arrival; storing it would only
                // force an immediate revalidation loop.
                return Freshness::NoStore;
            }
            at.saturating_add(remaining)
        }
        None => match headers.get("expires").and_then(|v| parse_http_date(v)) {
            Some(expires) if expires <= at && !immutable => return Freshness::NoStore,
            Some(expires) => expires.min(at.saturating_add(MAX_FRESH_SECONDS)),
            None if mutable => at.saturating_add(MUTABLE_METADATA_TTL_SECONDS),
            None => at.saturating_add(DEFAULT_FRESH_SECONDS),
        },
    };
    if mutable {
        until = until.min(at.saturating_add(MUTABLE_METADATA_TTL_SECONDS));
    } else if immutable {
        until = until.max(at.saturating_add(IMMUTABLE_MIN_FRESH_SECONDS));
    }
    Freshness::Store { fresh_until: until }
}

/// Parse an IMF-fixdate (`Wed, 21 Oct 2015 07:28:00 GMT`) to Unix time.
pub fn parse_http_date(value: &str) -> Option<u64> {
    let mut parts = value.split_whitespace();
    let _weekday = parts.next()?;
    let day: i64 = parts.next()?.parse().ok()?;
    let month = match parts.next()? {
        "Jan" => 1,
        "Feb" => 2,
        "Mar" => 3,
        "Apr" => 4,
        "May" => 5,
        "Jun" => 6,
        "Jul" => 7,
        "Aug" => 8,
        "Sep" => 9,
        "Oct" => 10,
        "Nov" => 11,
        "Dec" => 12,
        _ => return None,
    };
    let year: i64 = parts.next()?.parse().ok()?;
    let mut time = parts.next()?.split(':');
    let hour: i64 = time.next()?.parse().ok()?;
    let minute: i64 = time.next()?.parse().ok()?;
    let second: i64 = time.next()?.parse().ok()?;
    if !(1..=31).contains(&day) || hour > 23 || minute > 59 || second > 60 {
        return None;
    }
    let days = days_from_civil(year, month, day);
    let secs = days * 86_400 + hour * 3600 + minute * 60 + second;
    u64::try_from(secs).ok()
}

/// Nightly revalidation candidates: pinned objects are never refreshed
/// (or removed), signed/redacted paths cannot be reconstructed, and
/// filtering happens before the limit so ineligible recent objects do
/// not starve eligible ones. Complete objects first, then the ones
/// revalidated longest ago, so the limit rotates through everything.
pub fn refresh_candidates(
    mut objects: Vec<crate::store::ObjectMeta>,
    microsoft_hosts: &[String],
    limit: usize,
) -> Vec<crate::store::ObjectMeta> {
    objects.retain(|meta| {
        !meta.pinned
            && !meta.path_and_query.contains("REDACTED")
            && crate::allowlist::is_allowed(microsoft_hosts, &meta.host)
    });
    objects.sort_by_key(|meta| {
        (
            std::cmp::Reverse(meta.complete),
            meta.revalidated_at.unwrap_or(meta.created_at),
        )
    });
    objects.truncate(limit);
    objects
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RefreshDecision {
    /// Non-200 (other than 404/410): validators are never updated
    /// from an error/redirect response; keep the object as-is.
    Ignore,
    /// Gone, changed generation, or now uncacheable: remove it so the
    /// next client refetches.
    Remove,
    /// Same generation on a 200: update validators/freshness.
    Keep {
        etag: Option<String>,
        last_modified: Option<String>,
        fresh_until: u64,
    },
}

pub fn refresh_decision(
    meta: &crate::store::ObjectMeta,
    status: u16,
    headers: &std::collections::HashMap<String, String>,
    at: u64,
) -> RefreshDecision {
    if status == 404 || status == 410 {
        return RefreshDecision::Remove;
    }
    if status != 200 {
        return RefreshDecision::Ignore;
    }
    let fresh_until = match freshness(
        headers,
        &meta.path_and_query,
        headers
            .get("content-type")
            .map(String::as_str)
            .or(meta.content_type.as_deref()),
        at,
    ) {
        Freshness::NoStore => return RefreshDecision::Remove,
        Freshness::Store { fresh_until } => fresh_until,
    };
    if let Some(length) = headers
        .get("content-length")
        .and_then(|v| v.parse::<u64>().ok())
    {
        if length != meta.length {
            return RefreshDecision::Remove;
        }
    }
    // Missing validators are no evidence of a new generation: CDN
    // shards drop/reformat them between requests for the same file,
    // and deleting on absence caused full redownloads. Remove only
    // on a length change (above) or both validators conflicting on
    // a mutable URL; immutable same-length payloads always keep and
    // extend freshness.
    let immutable = crate::cache_key::is_immutable_payload(&meta.path_and_query);
    if !immutable
        && crate::store::both_validators_conflict(
            meta.etag.as_deref(),
            meta.last_modified.as_deref(),
            headers.get("etag").map(String::as_str),
            headers.get("last-modified").map(String::as_str),
        )
    {
        return RefreshDecision::Remove;
    }
    RefreshDecision::Keep {
        // Fill gaps from the 200; never erase a stored validator
        // just because this shard omitted it.
        etag: headers.get("etag").cloned().or_else(|| meta.etag.clone()),
        last_modified: headers
            .get("last-modified")
            .cloned()
            .or_else(|| meta.last_modified.clone()),
        fresh_until,
    }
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
    fn configured_timezone_drives_the_clock() {
        // Asia/Tehran is UTC+03:30 year-round: its minute is always
        // 30 ahead of UTC's, whatever the host's own timezone is.
        let utc = local_clock(Some("UTC"));
        let tehran = local_clock(Some("Asia/Tehran"));
        assert_eq!((tehran.minute + 60 - utc.minute) % 60, 30);
    }

    #[test]
    fn due_once_per_day_at_or_after_configured_minute() {
        assert!(is_due(&clock("2026-12-31", 3, 0), (3, 0), ""));
        assert!(!is_due(&clock("2026-12-31", 3, 0), (3, 0), "2026-12-31"));
        // Catch-up: the VM was off at 03:00 and came back at 09:30.
        assert!(is_due(&clock("2026-12-31", 9, 30), (3, 0), "2026-12-30"));
        assert!(!is_due(&clock("2026-12-31", 2, 59), (3, 0), ""));
        assert!(is_due(&clock("2027-01-01", 3, 0), (3, 0), "2026-12-31"));
    }

    #[test]
    fn next_run_rolls_over_month_and_year() {
        assert_eq!(
            next_run_label(&clock("2026-12-31", 2, 0), (3, 0), ""),
            "2026-12-31 03:00"
        );
        // Ran successfully today: next is tomorrow.
        assert_eq!(
            next_run_label(&clock("2026-12-31", 3, 0), (3, 0), "2026-12-31"),
            "2027-01-01 03:00"
        );
        // Missed/failed today: still due today (catch-up).
        assert_eq!(
            next_run_label(&clock("2026-12-31", 9, 0), (3, 0), "2026-12-30"),
            "2026-12-31 03:00"
        );
        assert_eq!(
            next_run_label(&clock("2026-02-28", 23, 0), (3, 0), "2026-02-28"),
            "2026-03-01 03:00"
        );
    }
    fn headers(pairs: &[(&str, &str)]) -> std::collections::HashMap<String, String> {
        pairs
            .iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect()
    }

    fn meta(host: &str, pinned: bool, revalidated_at: Option<u64>) -> crate::store::ObjectMeta {
        crate::store::ObjectMeta {
            key: "a".repeat(64),
            service: "microsoft".to_owned(),
            host: host.to_owned(),
            path_and_query: "/file.cab".to_owned(),
            length: 10,
            etag: Some("\"gen1\"".to_owned()),
            last_modified: None,
            content_type: None,
            created_at: 100,
            last_accessed_at: 100,
            pinned,
            sha256: None,
            verified_at: None,
            complete: true,
            intervals: Vec::new(),
            fresh_until: None,
            revalidated_at,
        }
    }

    #[test]
    fn freshness_honors_no_store_private_cookie_and_mutable_ttl() {
        let at = 1_000_000;
        for control in ["no-store", "private", "no-cache", "max-age=0"] {
            assert_eq!(
                freshness(&headers(&[("cache-control", control)]), "/f.cab", None, at),
                Freshness::NoStore,
                "{control}"
            );
        }
        assert_eq!(
            freshness(&headers(&[("set-cookie", "a=b")]), "/f.cab", None, at),
            Freshness::NoStore
        );
        assert_eq!(
            freshness(&headers(&[("vary", "User-Agent")]), "/f.cab", None, at),
            Freshness::NoStore
        );
        assert_eq!(
            freshness(
                &headers(&[("cache-control", "public, max-age=3600")]),
                "/f.cab",
                None,
                at
            ),
            Freshness::Store {
                fresh_until: at + 3600
            }
        );
        // Mutable metadata is capped short even with a long max-age.
        assert_eq!(
            freshness(
                &headers(&[("cache-control", "max-age=86400")]),
                "/meta.xml",
                None,
                at
            ),
            Freshness::Store {
                fresh_until: at + MUTABLE_METADATA_TTL_SECONDS
            }
        );
        assert_eq!(
            freshness(&headers(&[]), "/meta.json", None, at),
            Freshness::Store {
                fresh_until: at + MUTABLE_METADATA_TTL_SECONDS
            }
        );
        assert_eq!(
            parse_http_date("Wed, 21 Oct 2015 07:28:00 GMT"),
            Some(1_445_412_480)
        );
    }

    #[test]
    fn refresh_filters_before_limit_and_never_pinned() {
        let hosts = vec!["*.microsoft.com".to_owned()];
        let mut pinned = meta("dl.microsoft.com", true, Some(1));
        pinned.key = "b".repeat(64);
        let mut redacted = meta("dl.microsoft.com", false, Some(2));
        redacted.key = "c".repeat(64);
        redacted.path_and_query = "/f?P4=REDACTED".to_owned();
        let mut eligible = meta("dl.microsoft.com", false, Some(3));
        eligible.key = "d".repeat(64);
        let candidates = refresh_candidates(vec![pinned, redacted, eligible], &hosts, 1);
        assert_eq!(candidates.len(), 1);
        assert_eq!(candidates[0].key, "d".repeat(64));
    }

    #[test]
    fn refresh_decision_only_updates_validators_on_200() {
        let at = 1_000_000;
        let object = meta("dl.microsoft.com", false, None);
        // Error responses never update validators or remove.
        assert_eq!(
            refresh_decision(&object, 500, &headers(&[("etag", "\"gen2\"")]), at),
            RefreshDecision::Ignore
        );
        assert_eq!(
            refresh_decision(&object, 404, &headers(&[]), at),
            RefreshDecision::Remove
        );
        // One changed or missing validator on 200: keep (shard
        // format/omission differences are not a new generation).
        assert!(matches!(
            refresh_decision(&object, 200, &headers(&[("etag", "\"gen2\"")]), at),
            RefreshDecision::Keep { .. }
        ));
        match refresh_decision(&object, 200, &headers(&[]), at) {
            RefreshDecision::Keep { etag, .. } => {
                assert_eq!(etag.as_deref(), Some("\"gen1\""));
            }
            other => panic!("expected Keep, got {other:?}"),
        }
        // Both validators conflicting on a mutable URL: remove.
        let mut both = meta("dl.microsoft.com", false, None);
        both.last_modified = Some("Wed, 01 Jan 2027 00:00:00 GMT".to_owned());
        assert_eq!(
            refresh_decision(
                &both,
                200,
                &headers(&[
                    ("etag", "\"gen2\""),
                    ("last-modified", "Thu, 02 Jan 2027 00:00:00 GMT"),
                    ("content-length", "10"),
                ]),
                at
            ),
            RefreshDecision::Remove
        );
        // Length change: remove. Immutable same-length: keep even
        // when both validators disagree.
        assert_eq!(
            refresh_decision(&object, 200, &headers(&[("content-length", "11")]), at),
            RefreshDecision::Remove
        );
        let mut immutable = both.clone();
        immutable.path_and_query =
            "/d/msdownload/update/software/defu/2026/12/am_delta.exe".to_owned();
        assert!(matches!(
            refresh_decision(
                &immutable,
                200,
                &headers(&[
                    ("etag", "\"gen2\""),
                    ("last-modified", "Thu, 02 Jan 2027 00:00:00 GMT"),
                    ("content-length", "10"),
                    ("cache-control", "max-age=60"),
                ]),
                at
            ),
            RefreshDecision::Keep { fresh_until, .. }
                if fresh_until >= at + IMMUTABLE_MIN_FRESH_SECONDS
        ));
        // Same ETag, Last-Modified filled in from the 200.
        match refresh_decision(
            &object,
            200,
            &headers(&[
                ("etag", "\"gen1\""),
                ("last-modified", "Wed, 01 Jan 2027 00:00:00 GMT"),
                ("content-length", "10"),
            ]),
            at,
        ) {
            RefreshDecision::Keep {
                etag,
                last_modified,
                ..
            } => {
                assert_eq!(etag.as_deref(), Some("\"gen1\""));
                assert!(last_modified.is_some());
            }
            other => panic!("expected Keep, got {other:?}"),
        }
    }
}

#[cfg(test)]
mod freshness_age_tests {
    use super::*;

    fn headers(pairs: &[(&str, &str)]) -> std::collections::HashMap<String, String> {
        pairs
            .iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect()
    }

    #[test]
    fn age_and_date_consume_max_age() {
        let at = 1_800_000_000;
        // Age header: only the remainder is fresh.
        assert_eq!(
            freshness(
                &headers(&[("cache-control", "max-age=3600"), ("age", "600")]),
                "/f.cab",
                None,
                at
            ),
            Freshness::Store {
                fresh_until: at + 3000
            }
        );
        // Already older than max-age on arrival: do not store.
        assert_eq!(
            freshness(
                &headers(&[("cache-control", "max-age=60"), ("age", "600")]),
                "/f.cab",
                None,
                at
            ),
            Freshness::NoStore
        );
        // Immutable payload: short max-age/Age still gets the long
        // minimum window instead of a revalidation loop.
        assert_eq!(
            freshness(
                &headers(&[("cache-control", "max-age=60"), ("age", "600")]),
                "/d/msdownload/update/software/defu/2026/12/am_delta.exe",
                None,
                at
            ),
            Freshness::Store {
                fresh_until: at + IMMUTABLE_MIN_FRESH_SECONDS
            }
        );
        // no-store still wins over immutable identity.
        assert_eq!(
            freshness(
                &headers(&[("cache-control", "no-store")]),
                "/d/msdownload/update/software/defu/2026/12/am_delta.exe",
                None,
                at
            ),
            Freshness::NoStore
        );
    }
}
