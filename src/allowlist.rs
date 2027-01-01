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

/// Parse an HTTP authority (`host`, `host:80`, `[::1]`, `[::1]:80`) and
/// return the normalized host. Only port 80 (or no port) is accepted:
/// this cache speaks plain HTTP on port 80, and silently fetching a
/// different port than the client asked for would serve the wrong
/// service. Userinfo is rejected rather than treated as part of the host.
pub fn parse_authority(authority: &str) -> Result<String, String> {
    let authority = authority.trim();
    if authority.is_empty()
        || authority.contains('@')
        || authority.contains('/')
        || authority.chars().any(char::is_whitespace)
    {
        return Err("invalid upstream host".to_owned());
    }
    let (host, port) = if let Some(rest) = authority.strip_prefix('[') {
        let (host, rest) = rest
            .split_once(']')
            .ok_or_else(|| "invalid upstream host".to_owned())?;
        let port = match rest {
            "" => None,
            _ => Some(
                rest.strip_prefix(':')
                    .ok_or_else(|| "invalid upstream host".to_owned())?,
            ),
        };
        (host, port)
    } else {
        match authority.split_once(':') {
            Some((host, port)) => {
                if port.contains(':') {
                    return Err("invalid upstream host".to_owned());
                }
                (host, Some(port))
            }
            None => (authority, None),
        }
    };
    if host.is_empty() {
        return Err("missing upstream host".to_owned());
    }
    if let Some(port) = port {
        let port: u16 = port
            .parse()
            .map_err(|_| "invalid upstream port".to_owned())?;
        if port != 80 {
            return Err(format!(
                "only port 80 is supported by this cache (got {port})"
            ));
        }
    }
    // The port is already validated and stripped above; normalize_host
    // would also eat the last group of a bare IPv6 address.
    Ok(host.trim().trim_end_matches('.').to_ascii_lowercase())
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
    fn authority_accepts_only_port_80() {
        assert_eq!(parse_authority("Example.COM").unwrap(), "example.com");
        assert_eq!(parse_authority("example.com:80").unwrap(), "example.com");
        assert_eq!(parse_authority("[::1]:80").unwrap(), "::1");
        assert!(parse_authority("example.com:8080").is_err());
        assert!(parse_authority("[::1]:443").is_err());
        assert!(parse_authority("user@example.com").is_err());
        assert!(parse_authority("example.com:0").is_err());
        assert!(parse_authority(":80").is_err());
        assert!(parse_authority("").is_err());
    }

    #[test]
    fn wildcard_matches_subdomains_only() {
        let patterns = vec!["*.windowsupdate.com".to_owned()];
        assert!(is_allowed(&patterns, "au.download.windowsupdate.com:80"));
        assert!(!is_allowed(&patterns, "windowsupdate.com"));
        assert!(!is_allowed(&patterns, "evilwindowsupdate.com"));
        assert!(!is_allowed(&patterns, "windowsupdate.com.evil.example"));
    }
}
