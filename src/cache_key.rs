use sha2::{Digest, Sha256};

const SENSITIVE_QUERY_KEYS: &[&str] = &[
    "access_token",
    "auth",
    "expires",
    "key",
    "policy",
    "sig",
    "signature",
    "token",
];

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ObjectIdentity {
    pub content_length: Option<u64>,
    pub etag: Option<String>,
    pub last_modified: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct CacheKey(pub String);

impl CacheKey {
    pub fn new(
        service: &str,
        host: &str,
        path_and_query: &str,
        identity: Option<&ObjectIdentity>,
    ) -> Self {
        let mut canonical = format!(
            "{}\n{}\n{}",
            service.to_ascii_lowercase(),
            crate::allowlist::normalize_host(host),
            canonical_path_and_query(path_and_query)
        );
        if let Some(identity) = identity {
            if let Some(length) = identity.content_length {
                canonical.push_str(&format!("\nlength={length}"));
            }
            if let Some(etag) = &identity.etag {
                canonical.push_str(&format!("\netag={}", etag.trim()));
            }
            if let Some(modified) = &identity.last_modified {
                canonical.push_str(&format!("\nlast-modified={}", modified.trim()));
            }
        }
        Self(hex(&Sha256::digest(canonical.as_bytes())))
    }

    /// Parse a key supplied by the management API. Only the exact
    /// 64-character lowercase hex form produced by `new` is accepted,
    /// which also makes path traversal through a key impossible.
    pub fn parse(value: &str) -> Option<Self> {
        if value.len() == 64
            && value
                .bytes()
                .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
        {
            Some(Self(value.to_owned()))
        } else {
            None
        }
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

pub fn canonical_path_and_query(input: &str) -> String {
    let (path, query) = input.split_once('?').unwrap_or((input, ""));
    let mut segments: Vec<&str> = Vec::new();
    for segment in path.split('/') {
        match segment {
            "" | "." => {}
            ".." => {
                segments.pop();
            }
            _ => segments.push(segment),
        }
    }
    let mut result = format!("/{}", segments.join("/"));
    if path.ends_with('/') && result != "/" {
        result.push('/');
    }

    let mut pairs: Vec<(String, String)> = query
        .split('&')
        .filter(|pair| !pair.is_empty())
        .filter_map(|pair| {
            let (key, value) = pair.split_once('=').unwrap_or((pair, ""));
            if SENSITIVE_QUERY_KEYS.contains(&key.to_ascii_lowercase().as_str()) {
                None
            } else {
                Some((key.to_owned(), value.to_owned()))
            }
        })
        .collect();
    pairs.sort();
    if !pairs.is_empty() {
        result.push('?');
        result.push_str(
            &pairs
                .iter()
                .map(|(k, v)| format!("{k}={v}"))
                .collect::<Vec<_>>()
                .join("&"),
        );
    }
    result
}

pub fn redacted_path_and_query(input: &str) -> String {
    let (path, query) = input.split_once('?').unwrap_or((input, ""));
    if query.is_empty() {
        return path.to_owned();
    }
    let pairs: Vec<String> = query
        .split('&')
        .filter(|pair| !pair.is_empty())
        .map(|pair| {
            let (key, value) = pair.split_once('=').unwrap_or((pair, ""));
            if SENSITIVE_QUERY_KEYS.contains(&key.to_ascii_lowercase().as_str()) {
                format!("{key}=REDACTED")
            } else {
                format!("{key}={value}")
            }
        })
        .collect();
    format!("{path}?{}", pairs.join("&"))
}

pub fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn key_ignores_host_case_port_and_signed_query() {
        let a = CacheKey::new(
            "microsoft",
            "DL.Delivery.MP.Microsoft.com:80",
            "/filestreamingservice/files/abc?sig=one&b=2&a=1",
            None,
        );
        let b = CacheKey::new(
            "microsoft",
            "dl.delivery.mp.microsoft.com",
            "/filestreamingservice/files/abc?a=1&b=2&sig=two",
            None,
        );
        assert_eq!(a, b);
    }

    #[test]
    fn identity_changes_key_and_logs_redact_tokens() {
        let plain = CacheKey::new("microsoft", "example.com", "/file?token=secret", None);
        let identified = CacheKey::new(
            "microsoft",
            "example.com",
            "/file?token=secret",
            Some(&ObjectIdentity {
                content_length: Some(42),
                etag: Some("\"abc\"".to_owned()),
                last_modified: None,
            }),
        );
        assert_ne!(plain, identified);
        assert_eq!(
            redacted_path_and_query("/file?token=secret&x=1"),
            "/file?token=REDACTED&x=1"
        );
    }
}
