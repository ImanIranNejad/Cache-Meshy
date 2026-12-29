pub fn normalize_host(host: &str) -> String {
    let host = host.trim().trim_end_matches('.').to_ascii_lowercase();
    if let Some(stripped) = host.strip_prefix('[') {
        if let Some(end) = stripped.find(']') {
            return stripped[..end].to_owned();
        }
    }
    match host.rsplit_once(':') {
        Some((name, port)) if !name.is_empty() && port.chars().all(|c| c.is_ascii_digit()) => {
            name.to_owned()
        }
        _ => host,
    }
}

pub fn validate_pattern(pattern: &str) -> Result<(), String> {
    let host = pattern.strip_prefix("*.").unwrap_or(pattern);
    if host.is_empty()
        || host.contains('*')
        || host.contains('/')
        || host.contains(':')
        || host.starts_with('.')
        || host.ends_with('.')
        || !host
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '.')
    {
        return Err(format!("invalid host pattern: {pattern}"));
    }
    Ok(())
}

pub fn is_allowed(patterns: &[String], host: &str) -> bool {
    let host = normalize_host(host);
    patterns.iter().any(|pattern| {
        let pattern = pattern.to_ascii_lowercase();
        if let Some(suffix) = pattern.strip_prefix("*.") {
            host.len() > suffix.len() + 1 && host.ends_with(&format!(".{suffix}"))
        } else {
            host == pattern
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn wildcard_matches_subdomains_only() {
        let patterns = vec!["*.windowsupdate.com".to_owned()];
        assert!(is_allowed(&patterns, "au.download.windowsupdate.com:80"));
        assert!(!is_allowed(&patterns, "windowsupdate.com"));
        assert!(!is_allowed(&patterns, "evilwindowsupdate.com"));
        assert!(!is_allowed(&patterns, "windowsupdate.com.evil.example"));
    }
}
