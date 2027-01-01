#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ByteRange {
    pub start: u64,
    pub end_inclusive: u64,
}

impl ByteRange {
    pub fn len(&self) -> u64 {
        self.end_inclusive - self.start + 1
    }

    pub fn is_empty(&self) -> bool {
        false
    }
}

/// A multi-range request (`bytes=0-1,3-4`) asks for a multipart
/// response. Callers ignore the Range header and answer 200 with the
/// full body, which HTTP allows, instead of serving one wrong range.
pub fn is_multi_range(header: &str) -> bool {
    header
        .trim()
        .strip_prefix("bytes=")
        .is_some_and(|value| value.contains(','))
}

pub fn parse_range(header: &str, total: u64) -> Result<Option<ByteRange>, String> {
    let Some(value) = header.trim().strip_prefix("bytes=") else {
        return Err("only byte ranges are supported".to_owned());
    };
    if value.contains(',') {
        return Err("multiple ranges are not supported".to_owned());
    }
    let (start, end) = value
        .split_once('-')
        .ok_or_else(|| "invalid range".to_owned())?;
    if total == 0 {
        return Err("range not satisfiable".to_owned());
    }
    let range = if start.is_empty() {
        let suffix: u64 = end.parse().map_err(|_| "invalid range".to_owned())?;
        if suffix == 0 {
            return Err("range not satisfiable".to_owned());
        }
        ByteRange {
            start: total.saturating_sub(suffix),
            end_inclusive: total - 1,
        }
    } else {
        let start: u64 = start.parse().map_err(|_| "invalid range".to_owned())?;
        if start >= total {
            return Err("range not satisfiable".to_owned());
        }
        let end = if end.is_empty() {
            total - 1
        } else {
            end.parse::<u64>()
                .map_err(|_| "invalid range".to_owned())?
                .min(total - 1)
        };
        if end < start {
            return Err("range not satisfiable".to_owned());
        }
        ByteRange {
            start,
            end_inclusive: end,
        }
    };
    Ok(Some(range))
}

/// Parse a `Content-Range: bytes <start>-<end>/<total>` response header.
/// Returns None for a missing/unknown total (`*`) or anything malformed,
/// in which case the chunk must not be stored.
pub fn parse_content_range(header: &str) -> Option<(ByteRange, u64)> {
    let value = header.trim().strip_prefix("bytes ")?;
    let (range, total) = value.split_once('/')?;
    let total: u64 = total.trim().parse().ok()?;
    let (start, end) = range.split_once('-')?;
    let start: u64 = start.trim().parse().ok()?;
    let end: u64 = end.trim().parse().ok()?;
    if total == 0 || start > end || end >= total {
        return None;
    }
    Some((
        ByteRange {
            start,
            end_inclusive: end,
        },
        total,
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_open_closed_and_suffix_ranges() {
        assert_eq!(
            parse_range("bytes=2-5", 10).unwrap().unwrap(),
            ByteRange {
                start: 2,
                end_inclusive: 5
            }
        );
        assert_eq!(parse_range("bytes=8-", 10).unwrap().unwrap().len(), 2);
        assert_eq!(parse_range("bytes=-3", 10).unwrap().unwrap().start, 7);
        assert!(parse_range("bytes=10-", 10).is_err());
        assert!(parse_range("bytes=0-1,3-4", 10).is_err());
        assert!(is_multi_range("bytes=0-1,3-4"));
        assert!(!is_multi_range("bytes=0-1"));
        assert!(!is_multi_range("items=0-1,3-4"));
    }

    #[test]
    fn parses_content_range() {
        let (range, total) = parse_content_range("bytes 262144-524287/1048576").unwrap();
        assert_eq!(range.start, 262144);
        assert_eq!(range.len(), 262144);
        assert_eq!(total, 1048576);
        assert!(parse_content_range("bytes 0-9/*").is_none());
        assert!(parse_content_range("bytes 9-0/10").is_none());
        assert!(parse_content_range("bytes 0-10/10").is_none());
        assert!(parse_content_range("garbage").is_none());
    }
}
