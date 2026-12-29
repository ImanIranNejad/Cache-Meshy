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
    }
}
