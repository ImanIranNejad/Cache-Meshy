//! One-click diagnostic bundle for the panel: version, effective
//! settings (secrets redacted), metrics and the tail of the
//! observation log in a single text file, so diagnosing a MISS or
//! ERROR never needs shell access to the cache server.

use crate::config::Config;
use std::fs::File;
use std::io::{Read, Seek, SeekFrom};
use std::path::Path;

pub const DEFAULT_LINES: usize = 500;
pub const MAX_LINES: usize = 5000;
/// Hard cap on bytes read from the tail of the observation log.
const MAX_LOG_BYTES: u64 = 4 * 1024 * 1024;
/// Hard cap on the whole bundle.
const MAX_BUNDLE_BYTES: usize = 5 * 1024 * 1024;

pub fn parse_lines(query: &str) -> usize {
    for pair in query.split('&') {
        if let Some(value) = pair.strip_prefix("lines=") {
            if let Ok(lines) = value.parse::<usize>() {
                return lines.clamp(1, MAX_LINES);
            }
        }
    }
    DEFAULT_LINES
}

/// Effective settings as TOML with every secret explicitly redacted.
/// The management token is replaced before serialization, and the
/// caller additionally scrubs the token value from the whole bundle.
fn redacted_settings(config: &Config) -> String {
    let mut redacted = config.clone();
    let token_set = redacted.management_token.is_some();
    redacted.management_token = token_set.then(|| "[REDACTED]".to_owned());
    match toml::to_string_pretty(&redacted) {
        Ok(text) => text,
        Err(error) => format!("(cannot serialize settings: {error})\n"),
    }
}

/// Last `lines` lines of the log at `path`, reading at most
/// MAX_LOG_BYTES from the end of the file. Errors are returned as a
/// readable section body, never as an opaque failure.
fn log_tail(path: &Path, lines: usize) -> String {
    let mut file = match File::open(path) {
        Ok(file) => file,
        Err(error) => {
            return format!(
                "(observation log unavailable: cannot open {}: {error})\n",
                path.display()
            );
        }
    };
    let length = match file.metadata() {
        Ok(metadata) => metadata.len(),
        Err(error) => return format!("(observation log unavailable: {error})\n"),
    };
    let start = length.saturating_sub(MAX_LOG_BYTES);
    // Absolute position of legacy lines (no `seq` field) is their
    // 1-based line number in the whole file, so count newlines in
    // the part before the tail window.
    let mut lines_before: u64 = 0;
    if start > 0 {
        let mut remaining = start;
        let mut chunk = [0u8; 64 * 1024];
        while remaining > 0 {
            let want = remaining.min(chunk.len() as u64) as usize;
            match file.read(&mut chunk[..want]) {
                Ok(0) => break,
                Ok(read) => {
                    lines_before += chunk[..read].iter().filter(|&&b| b == b'\n').count() as u64;
                    remaining -= read as u64;
                }
                Err(error) => return format!("(observation log unavailable: {error})\n"),
            }
        }
    }
    if let Err(error) = file.seek(SeekFrom::Start(start)) {
        return format!("(observation log unavailable: {error})\n");
    }
    let mut buffer = Vec::with_capacity((length - start) as usize);
    if let Err(error) = file.read_to_end(&mut buffer) {
        return format!("(observation log unavailable: {error})\n");
    }
    let text = String::from_utf8_lossy(&buffer);
    let mut tail: Vec<&str> = text.lines().collect();
    if start > 0 && !tail.is_empty() {
        // The first line may be cut in half by the byte cap.
        tail.remove(0);
    }
    let skip = tail.len().saturating_sub(lines);
    let mut out = String::new();
    if start > 0 {
        out.push_str("(log tail truncated to the last 4 MiB)\n");
    }
    let shown = &tail[skip..];
    // Each line is prefixed with its persistent sequence number:
    // newer events have higher numbers, matching the panel. Legacy
    // lines without `seq` use their absolute position in the file.
    let first_position = lines_before + skip as u64 + 1;
    let numbers: Vec<u64> = shown
        .iter()
        .enumerate()
        .map(|(index, line)| {
            crate::observation::extract_seq(line).unwrap_or(first_position + index as u64)
        })
        .collect();
    let width = numbers.iter().max().map_or(1, |n| n.to_string().len());
    for (number, line) in numbers.iter().zip(shown.iter()) {
        out.push_str(&format!("{number:>width$}: {line}\n"));
    }
    if out.is_empty() {
        out.push_str("(observation log is empty)\n");
    }
    out
}

pub fn build_bundle(
    config: &Config,
    metrics: &serde_json::Value,
    generated_at_epoch: u64,
    lines: usize,
) -> String {
    let lines = lines.clamp(1, MAX_LINES);
    let mut bundle = String::new();
    bundle.push_str("Cache-Meshy diagnostics\n");
    bundle.push_str(&format!("version: {}\n", env!("CARGO_PKG_VERSION")));
    bundle.push_str(&format!("generated_at_epoch: {generated_at_epoch}\n"));
    bundle.push_str(&format!(
        "timezone: {}\n",
        config.timezone.as_deref().unwrap_or("(system local)")
    ));
    bundle.push_str("\n== Effective settings (secrets redacted) ==\n");
    bundle.push_str(&redacted_settings(config));
    bundle.push_str("\n== Metrics ==\n");
    bundle.push_str(
        &serde_json::to_string_pretty(metrics)
            .unwrap_or_else(|error| format!("(cannot serialize metrics: {error})")),
    );
    bundle.push('\n');
    bundle.push_str(&format!("\n== Observation log (last {lines} lines) ==\n"));
    bundle.push_str(&log_tail(&config.observation_log, lines));
    // Defense in depth: the token value must never appear anywhere in
    // the bundle, even if some other field somehow contained it.
    if let Some(token) = config.management_token.as_deref() {
        if !token.is_empty() {
            bundle = bundle.replace(token, "[REDACTED]");
        }
    }
    if bundle.len() > MAX_BUNDLE_BYTES {
        bundle.truncate(MAX_BUNDLE_BYTES);
        bundle.push_str("\n(bundle truncated at 5 MiB)\n");
    }
    bundle
}

#[cfg(test)]
mod tests {
    use super::*;

    fn config_with_token(root: &Path) -> Config {
        Config {
            management_token: Some("super-secret-token-value".to_owned()),
            observation_log: root.join("observations.jsonl"),
            ..Config::default()
        }
    }

    #[test]
    fn bundle_has_all_sections_and_never_the_token() {
        let root =
            std::env::temp_dir().join(format!("cache-meshy-diagnostics-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        std::fs::write(
            root.join("observations.jsonl"),
            "{\"cache_result\":\"HIT\"}\n{\"cache_result\":\"ERROR\"}\n",
        )
        .unwrap();
        let config = config_with_token(&root);
        let bundle = build_bundle(
            &config,
            &serde_json::json!({"version": "test", "note": "super-secret-token-value"}),
            1_798_818_000,
            500,
        );
        assert!(bundle.contains("Cache-Meshy diagnostics"));
        assert!(bundle.contains(&format!("version: {}", env!("CARGO_PKG_VERSION"))));
        assert!(bundle.contains("== Effective settings (secrets redacted) =="));
        assert!(bundle.contains("[REDACTED]"));
        assert!(bundle.contains("== Metrics =="));
        assert!(bundle.contains("== Observation log (last 500 lines) =="));
        assert!(bundle.contains("1: {\"cache_result\":\"HIT\"}"));
        assert!(bundle.contains("2: {\"cache_result\":\"ERROR\"}"));
        assert!(
            !bundle.contains("super-secret-token-value"),
            "token leaked into diagnostics bundle"
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn log_lines_show_seq_and_legacy_position() {
        let root = std::env::temp_dir().join(format!(
            "cache-meshy-diagnostics-seq-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        std::fs::write(
            root.join("observations.jsonl"),
            "{\"timestamp\":1}\n{\"timestamp\":2}\n{\"seq\":7,\"timestamp\":3}\n{\"seq\":8,\"timestamp\":4}\n",
        )
        .unwrap();
        let config = config_with_token(&root);
        let bundle = build_bundle(&config, &serde_json::json!({}), 0, 2);
        // Only the last two lines, with their real seq numbers.
        assert!(bundle.contains("7: {\"seq\":7"), "{bundle}");
        assert!(bundle.contains("8: {\"seq\":8"), "{bundle}");
        let bundle = build_bundle(&config, &serde_json::json!({}), 0, 500);
        assert!(bundle.contains("1: {\"timestamp\":1}"), "{bundle}");
        assert!(bundle.contains("2: {\"timestamp\":2}"), "{bundle}");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn missing_log_is_a_clear_section_not_an_error() {
        let root = std::env::temp_dir().join(format!(
            "cache-meshy-diagnostics-missing-{}",
            std::process::id()
        ));
        let config = config_with_token(&root);
        let bundle = build_bundle(&config, &serde_json::json!({}), 0, 10);
        assert!(bundle.contains("observation log unavailable"));
    }

    #[test]
    fn lines_query_is_capped() {
        assert_eq!(parse_lines(""), DEFAULT_LINES);
        assert_eq!(parse_lines("lines=10"), 10);
        assert_eq!(parse_lines("lines=99999"), MAX_LINES);
        assert_eq!(parse_lines("lines=0"), 1);
        assert_eq!(parse_lines("lines=abc"), DEFAULT_LINES);
    }
}
