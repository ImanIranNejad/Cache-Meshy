use sha2::{Digest, Sha256};

const SENSITIVE_QUERY_KEYS: &[&str] = &[
    // Delivery Optimization signed-URL parameters: they differ per
    // client/session for the same file, so they must neither split the
    // cache key nor leak into logs/metadata.
    "p1",
    "p2",
    "p3",
    "p4",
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
        Self::build(service, host, path_and_query, identity, true)
    }

    /// Key as computed before 0.4.1 (host variant kept, P1-P4 kept).
    /// Used only as a read fallback so complete objects stored by older
    /// versions keep serving instead of being wasted.
    pub fn legacy_new(
        service: &str,
        host: &str,
        path_and_query: &str,
        identity: Option<&ObjectIdentity>,
    ) -> Self {
        Self::build(service, host, path_and_query, identity, false)
    }

    fn build(
        service: &str,
        host: &str,
        path_and_query: &str,
        identity: Option<&ObjectIdentity>,
        canonical: bool,
    ) -> Self {
        let host = if canonical {
            canonical_host(host)
        } else {
            crate::allowlist::normalize_host(host)
        };
        let mut canonical = format!(
            "{}\n{}\n{}",
            service.to_ascii_lowercase(),
            host,
            canonical_path_and_query_with(path_and_query, canonical)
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

/// Microsoft serves the same Delivery Optimization file from several
/// host variants (dl.*, tlu.dl.*, msedge.b.tlu.dl.*, ...). For cache-key
/// purposes they are one host; the allowlist still checks the original.
pub fn canonical_host(host: &str) -> String {
    let host = crate::allowlist::normalize_host(host);
    if host == "dl.delivery.mp.microsoft.com" || host.ends_with(".dl.delivery.mp.microsoft.com") {
        "dl.delivery.mp.microsoft.com".to_owned()
    } else {
        host
    }
}

pub fn canonical_path_and_query(input: &str) -> String {
    canonical_path_and_query_with(input, true)
}

fn canonical_path_and_query_with(input: &str, strip_signed: bool) -> String {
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
            let lowered = key.to_ascii_lowercase();
            if SENSITIVE_QUERY_KEYS.contains(&lowered.as_str())
                && (strip_signed || !matches!(lowered.as_str(), "p1" | "p2" | "p3" | "p4"))
            {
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
    fn delivery_variants_and_signed_params_share_one_key() {
        let a = CacheKey::new(
            "microsoft",
            "tlu.dl.delivery.mp.microsoft.com",
            "/filestreamingservice/files/abc?P1=111&P2=404&P3=2&P4=aaa%3d",
            None,
        );
        let b = CacheKey::new(
            "microsoft",
            "msedge.b.tlu.dl.delivery.mp.microsoft.com",
            "/filestreamingservice/files/abc?p4=bbb&p1=222&P3=2&p2=404",
            None,
        );
        let c = CacheKey::new(
            "microsoft",
            "dl.delivery.mp.microsoft.com",
            "/filestreamingservice/files/abc",
            None,
        );
        assert_eq!(a, b);
        assert_eq!(a, c);
        assert_eq!(
            canonical_host("TLU.DL.Delivery.MP.Microsoft.com:80"),
            "dl.delivery.mp.microsoft.com"
        );
        assert_eq!(
            canonical_host("download.windowsupdate.com"),
            "download.windowsupdate.com"
        );
        // Legacy keys differ, which is why the read fallback exists.
        assert_ne!(
            a,
            CacheKey::legacy_new(
                "microsoft",
                "tlu.dl.delivery.mp.microsoft.com",
                "/filestreamingservice/files/abc?P1=111&P2=404&P3=2&P4=aaa%3d",
                None,
            )
        );
        let redacted = redacted_path_and_query("/f?P1=1&P4=secret&x=2");
        assert_eq!(redacted, "/f?P1=REDACTED&P4=REDACTED&x=2");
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
