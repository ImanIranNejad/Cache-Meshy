use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FilesystemInfo {
    pub filesystem: String,
    pub mount_point: String,
    pub total_bytes: u64,
    pub used_bytes: u64,
    pub available_bytes: u64,
}

/// Parse one `df -kP <path>` output. POSIX format keeps one line per
/// filesystem even when the device name is long.
pub fn parse_df_kp(output: &str) -> Option<FilesystemInfo> {
    let line = output.lines().nth(1)?;
    let fields: Vec<&str> = line.split_whitespace().collect();
    if fields.len() < 6 {
        return None;
    }
    let total_kib: u64 = fields[1].parse().ok()?;
    let used_kib: u64 = fields[2].parse().ok()?;
    let available_kib: u64 = fields[3].parse().ok()?;
    Some(FilesystemInfo {
        filesystem: fields[0].to_owned(),
        // Mount points may contain spaces; everything after capacity is it.
        mount_point: fields[5..].join(" "),
        total_bytes: total_kib.saturating_mul(1024),
        used_bytes: used_kib.saturating_mul(1024),
        available_bytes: available_kib.saturating_mul(1024),
    })
}

fn existing_ancestor(path: &Path) -> PathBuf {
    let mut current = if path.is_absolute() {
        path.to_path_buf()
    } else {
        std::env::current_dir()
            .unwrap_or_else(|_| PathBuf::from("/"))
            .join(path)
    };
    loop {
        if current.exists() {
            return current;
        }
        if !current.pop() {
            return PathBuf::from("/");
        }
    }
}

pub fn filesystem_for(path: &Path) -> Option<FilesystemInfo> {
    let target = existing_ancestor(path);
    let output = Command::new("df").arg("-kP").arg(&target).output().ok()?;
    if !output.status.success() {
        return None;
    }
    parse_df_kp(&String::from_utf8_lossy(&output.stdout))
}

/// Bounded recursive size: enough for cache/software trees, but a pathological
/// directory can never make the 5-second panel refresh walk forever.
pub fn dir_size_bounded(root: &Path, max_entries: usize) -> u64 {
    let mut total = 0_u64;
    let mut seen = 0_usize;
    let mut stack = vec![root.to_path_buf()];
    while let Some(path) = stack.pop() {
        let Ok(metadata) = fs::symlink_metadata(&path) else {
            continue;
        };
        seen += 1;
        if seen > max_entries {
            break;
        }
        if metadata.is_dir() {
            if let Ok(entries) = fs::read_dir(&path) {
                for entry in entries.flatten() {
                    stack.push(entry.path());
                }
            }
        } else if metadata.is_file() {
            // Partial cache objects are sparse files: count allocated
            // blocks, not the apparent length with its holes.
            #[cfg(unix)]
            let size = {
                use std::os::unix::fs::MetadataExt;
                metadata.len().min(metadata.blocks().saturating_mul(512))
            };
            #[cfg(not(unix))]
            let size = metadata.len();
            total = total.saturating_add(size);
        }
    }
    total
}

pub fn file_size(path: &Path) -> u64 {
    fs::metadata(path).map(|m| m.len()).unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_df_kp() {
        let output = "Filesystem     1024-blocks    Used Available Capacity Mounted on\n\
                      /dev/sda1        314572800 52428800 262144000      17% /var/lib/cache-meshy\n";
        let info = parse_df_kp(output).unwrap();
        assert_eq!(info.filesystem, "/dev/sda1");
        assert_eq!(info.mount_point, "/var/lib/cache-meshy");
        assert_eq!(info.total_bytes, 314_572_800 * 1024);
        assert_eq!(info.used_bytes, 52_428_800 * 1024);
        assert_eq!(info.available_bytes, 262_144_000 * 1024);
        assert!(parse_df_kp("garbage").is_none());
    }

    #[test]
    fn bounded_dir_size_sums_files() {
        let root = std::env::temp_dir().join(format!("cache-meshy-disk-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(root.join("a")).unwrap();
        fs::write(root.join("a/one.bin"), b"12345").unwrap();
        fs::write(root.join("two.bin"), b"123").unwrap();
        assert_eq!(dir_size_bounded(&root, 100), 8);
        fs::remove_dir_all(root).unwrap();
    }
}
