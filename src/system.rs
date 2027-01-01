//! Server resource monitoring from /proc, no dependencies.
//! Rates are computed from deltas between samples; the sampler is
//! cached so panel polling at 1s does not rescan /proc excessively.

use std::collections::HashMap;
use std::fs;
use std::sync::{Mutex, OnceLock};
use std::time::Instant;

#[derive(Clone, Default)]
pub(crate) struct CpuTicks {
    user: u64,
    nice: u64,
    system: u64,
    idle: u64,
    iowait: u64,
    irq: u64,
    softirq: u64,
    steal: u64,
}
impl CpuTicks {
    fn total(&self) -> u64 {
        self.user
            + self.nice
            + self.system
            + self.idle
            + self.iowait
            + self.irq
            + self.softirq
            + self.steal
    }
    fn busy(&self) -> u64 {
        self.total().saturating_sub(self.idle + self.iowait)
    }
}

#[derive(Default)]
struct Prev {
    at: Option<Instant>,
    cpu: Option<CpuTicks>,
    cores: Vec<CpuTicks>,
    net_rx: u64,
    net_tx: u64,
    disk_read: u64,
    disk_write: u64,
    proc_ticks: HashMap<u32, u64>,
    cached_json: Option<(Instant, serde_json::Value)>,
}

fn sampler() -> &'static Mutex<Prev> {
    static S: OnceLock<Mutex<Prev>> = OnceLock::new();
    S.get_or_init(|| Mutex::new(Prev::default()))
}

pub(crate) fn parse_cpu_line(line: &str) -> Option<CpuTicks> {
    let mut it = line.split_whitespace();
    let _name = it.next()?;
    let v: Vec<u64> = it.filter_map(|x| x.parse().ok()).collect();
    if v.len() < 8 {
        return None;
    }
    Some(CpuTicks {
        user: v[0],
        nice: v[1],
        system: v[2],
        idle: v[3],
        iowait: v[4],
        irq: v[5],
        softirq: v[6],
        steal: v[7],
    })
}

pub(crate) fn parse_meminfo(text: &str) -> HashMap<String, u64> {
    let mut map = HashMap::new();
    for line in text.lines() {
        if let Some((k, rest)) = line.split_once(':') {
            if let Some(n) = rest
                .split_whitespace()
                .next()
                .and_then(|x| x.parse::<u64>().ok())
            {
                map.insert(k.to_owned(), n * 1024); // kB
            }
        }
    }
    map
}

pub(crate) fn parse_net_dev(text: &str) -> (u64, u64) {
    let (mut rx, mut tx) = (0u64, 0u64);
    for line in text.lines().skip(2) {
        let Some((iface, rest)) = line.split_once(':') else {
            continue;
        };
        if iface.trim() == "lo" {
            continue;
        }
        let v: Vec<u64> = rest
            .split_whitespace()
            .filter_map(|x| x.parse().ok())
            .collect();
        if v.len() >= 16 {
            rx += v[0];
            tx += v[8];
        }
    }
    (rx, tx)
}

pub(crate) fn parse_diskstats(text: &str) -> (u64, u64) {
    let (mut read, mut write) = (0u64, 0u64);
    for line in text.lines() {
        let f: Vec<&str> = line.split_whitespace().collect();
        if f.len() < 14 {
            continue;
        }
        let name = f[2];
        // Whole disks only: skip partitions, loop, ram, device-mapper.
        let whole = (name.starts_with("sd") || name.starts_with("vd") || name.starts_with("xvd"))
            && name.chars().last().is_some_and(|c| c.is_ascii_alphabetic())
            || (name.starts_with("nvme") && name.contains('n') && !name.contains('p'))
            || (name.starts_with("mmcblk") && !name.contains('p'));
        if !whole {
            continue;
        }
        if let (Ok(r), Ok(w)) = (f[5].parse::<u64>(), f[9].parse::<u64>()) {
            read += r * 512;
            write += w * 512;
        }
    }
    (read, write)
}

pub(crate) fn parse_proc_stat(text: &str) -> Option<(String, char, u64, u64)> {
    // pid (comm) state ppid ... utime(14) stime(15) ... rss(24, pages)
    let open = text.find('(')?;
    let close = text.rfind(')')?;
    let comm = text[open + 1..close].to_owned();
    let rest: Vec<&str> = text[close + 2..].split_whitespace().collect();
    if rest.len() < 22 {
        return None;
    }
    let state = rest[0].chars().next()?;
    let utime: u64 = rest[11].parse().ok()?;
    let stime: u64 = rest[12].parse().ok()?;
    let rss_pages: i64 = rest[21].parse().ok()?;
    Some((comm, state, utime + stime, rss_pages.max(0) as u64 * 4096))
}

fn pct(part: u64, total: u64) -> f64 {
    if total == 0 {
        0.0
    } else {
        part as f64 * 100.0 / total as f64
    }
}

fn cpu_json(prev: Option<&CpuTicks>, now: &CpuTicks) -> serde_json::Value {
    let Some(p) = prev else {
        return serde_json::json!({"percent": null, "user": null, "system": null, "iowait": null});
    };
    let dt = now.total().saturating_sub(p.total());
    serde_json::json!({
        "percent": pct(now.busy().saturating_sub(p.busy()), dt),
        "user": pct((now.user + now.nice).saturating_sub(p.user + p.nice), dt),
        "system": pct((now.system + now.irq + now.softirq).saturating_sub(p.system + p.irq + p.softirq), dt),
        "iowait": pct(now.iowait.saturating_sub(p.iowait), dt),
    })
}

fn read_trim(path: &str) -> Option<String> {
    fs::read_to_string(path)
        .ok()
        .map(|s| s.trim().to_owned())
        .filter(|s| !s.is_empty())
}

fn thermal_c() -> Option<f64> {
    let mut best: Option<f64> = None;
    if let Ok(entries) = fs::read_dir("/sys/class/thermal") {
        for e in entries.flatten().take(32) {
            if e.file_name().to_string_lossy().starts_with("thermal_zone") {
                if let Some(v) = read_trim(&e.path().join("temp").to_string_lossy())
                    .and_then(|s| s.parse::<f64>().ok())
                {
                    let c = if v > 1000.0 { v / 1000.0 } else { v };
                    if (0.0..150.0).contains(&c) {
                        best = Some(best.map_or(c, |b: f64| b.max(c)));
                    }
                }
            }
        }
    }
    best
}

fn usernames() -> HashMap<u32, String> {
    let mut map = HashMap::new();
    if let Ok(text) = fs::read_to_string("/etc/passwd") {
        for line in text.lines().take(4096) {
            let f: Vec<&str> = line.split(':').collect();
            if f.len() >= 3 {
                if let Ok(uid) = f[2].parse() {
                    map.insert(uid, f[0].to_owned());
                }
            }
        }
    }
    map
}

pub fn system_json() -> serde_json::Value {
    let mut prev = sampler().lock().unwrap_or_else(|e| e.into_inner());
    if let Some((at, json)) = &prev.cached_json {
        if at.elapsed().as_millis() < 900 {
            return json.clone();
        }
    }
    let now = Instant::now();
    let elapsed = prev
        .at
        .map(|at| now.duration_since(at).as_secs_f64())
        .filter(|s| *s > 0.05);

    // CPU
    let stat = fs::read_to_string("/proc/stat").unwrap_or_default();
    let mut cpu = CpuTicks::default();
    let mut cores: Vec<CpuTicks> = Vec::new();
    for line in stat.lines() {
        if line.starts_with("cpu ") {
            cpu = parse_cpu_line(line).unwrap_or_default();
        } else if line.starts_with("cpu")
            && line.as_bytes().get(3).is_some_and(|b| b.is_ascii_digit())
        {
            if let Some(c) = parse_cpu_line(line) {
                cores.push(c);
            }
        }
    }
    let core_json: Vec<serde_json::Value> = cores
        .iter()
        .enumerate()
        .map(|(i, c)| {
            let p = prev.cores.get(i);
            serde_json::json!({"core": i, "percent": p.map(|p| pct(c.busy().saturating_sub(p.busy()), c.total().saturating_sub(p.total())))})
        })
        .collect();
    let cpu_out = cpu_json(prev.cpu.as_ref(), &cpu);

    // Memory
    let mem = parse_meminfo(&fs::read_to_string("/proc/meminfo").unwrap_or_default());
    let g = |k: &str| mem.get(k).copied().unwrap_or(0);
    let (total, avail, free, buffers, cached) = (
        g("MemTotal"),
        g("MemAvailable"),
        g("MemFree"),
        g("Buffers"),
        g("Cached") + g("SReclaimable"),
    );
    let used = total.saturating_sub(avail);
    let (swap_total, swap_free) = (g("SwapTotal"), g("SwapFree"));

    // Load / uptime
    let load: Vec<f64> = read_trim("/proc/loadavg")
        .map(|s| {
            s.split_whitespace()
                .take(3)
                .filter_map(|x| x.parse().ok())
                .collect()
        })
        .unwrap_or_default();
    let uptime = read_trim("/proc/uptime")
        .and_then(|s| {
            s.split_whitespace()
                .next()
                .and_then(|x| x.parse::<f64>().ok())
        })
        .unwrap_or(0.0);

    // Network / disk rates
    let (rx, tx) = parse_net_dev(&fs::read_to_string("/proc/net/dev").unwrap_or_default());
    let (dread, dwrite) =
        parse_diskstats(&fs::read_to_string("/proc/diskstats").unwrap_or_default());
    let rate = |now_v: u64, prev_v: u64| -> Option<f64> {
        elapsed.map(|s| now_v.saturating_sub(prev_v) as f64 / s)
    };

    // Processes
    let users = usernames();
    let total_dt = prev
        .cpu
        .as_ref()
        .map(|p| cpu.total().saturating_sub(p.total()))
        .unwrap_or(0);
    let ncpu = cores.len().max(1) as f64;
    let mut procs: Vec<serde_json::Value> = Vec::new();
    let mut new_ticks: HashMap<u32, u64> = HashMap::new();
    let own_pid = std::process::id();
    let mut own = serde_json::json!({"pid": own_pid, "cpu_percent": null, "rss_bytes": null});
    if let Ok(entries) = fs::read_dir("/proc") {
        for e in entries.flatten().take(8192) {
            let name = e.file_name().to_string_lossy().into_owned();
            let Ok(pid) = name.parse::<u32>() else {
                continue;
            };
            let Ok(text) = fs::read_to_string(format!("/proc/{pid}/stat")) else {
                continue;
            };
            let Some((comm, state, ticks, rss)) = parse_proc_stat(&text) else {
                continue;
            };
            new_ticks.insert(pid, ticks);
            let cpu_pct = prev.proc_ticks.get(&pid).and_then(|p| {
                if total_dt > 0 {
                    Some(ticks.saturating_sub(*p) as f64 * 100.0 * ncpu / total_dt as f64)
                } else {
                    None
                }
            });
            if pid == own_pid {
                own = serde_json::json!({"pid": pid, "cpu_percent": cpu_pct, "rss_bytes": rss});
            }
            let uid = fs::read_to_string(format!("/proc/{pid}/status"))
                .ok()
                .and_then(|s| {
                    s.lines().find(|l| l.starts_with("Uid:")).and_then(|l| {
                        l.split_whitespace()
                            .nth(1)
                            .and_then(|x| x.parse::<u32>().ok())
                    })
                });
            procs.push(serde_json::json!({
                "pid": pid, "name": comm, "state": state.to_string(),
                "user": uid.and_then(|u| users.get(&u).cloned()).unwrap_or_else(|| uid.map(|u| u.to_string()).unwrap_or_default()),
                "cpu_percent": cpu_pct, "rss_bytes": rss,
            }));
        }
    }
    procs.sort_by(|a, b| {
        let ka = a["cpu_percent"].as_f64().unwrap_or(-1.0);
        let kb = b["cpu_percent"].as_f64().unwrap_or(-1.0);
        kb.partial_cmp(&ka)
            .unwrap_or(std::cmp::Ordering::Equal)
            .then(
                b["rss_bytes"]
                    .as_u64()
                    .unwrap_or(0)
                    .cmp(&a["rss_bytes"].as_u64().unwrap_or(0)),
            )
    });
    procs.truncate(15);

    let os = fs::read_to_string("/etc/os-release").ok().and_then(|s| {
        s.lines().find(|l| l.starts_with("PRETTY_NAME=")).map(|l| {
            l.trim_start_matches("PRETTY_NAME=")
                .trim_matches('"')
                .to_owned()
        })
    });

    let json = serde_json::json!({
        "hostname": read_trim("/proc/sys/kernel/hostname"),
        "os": os,
        "kernel": read_trim("/proc/sys/kernel/osrelease"),
        "uptime_seconds": uptime,
        "load": {"one": load.first(), "five": load.get(1), "fifteen": load.get(2)},
        "thermal_c": thermal_c(),
        "cpu": cpu_out,
        "cores": core_json,
        "memory": {
            "total_bytes": total, "used_bytes": used, "available_bytes": avail,
            "free_bytes": free, "buffers_bytes": buffers, "cached_bytes": cached,
            "percent": pct(used, total),
            "swap_total_bytes": swap_total, "swap_used_bytes": swap_total.saturating_sub(swap_free),
        },
        "network": {"rx_bps": rate(rx, prev.net_rx), "tx_bps": rate(tx, prev.net_tx), "rx_bytes": rx, "tx_bytes": tx},
        "disk_io": {"read_bps": rate(dread, prev.disk_read), "write_bps": rate(dwrite, prev.disk_write)},
        "own_process": own,
        "processes": procs,
        "sample_seconds": elapsed,
    });

    prev.at = Some(now);
    prev.cpu = Some(cpu);
    prev.cores = cores;
    prev.net_rx = rx;
    prev.net_tx = tx;
    prev.disk_read = dread;
    prev.disk_write = dwrite;
    prev.proc_ticks = new_ticks;
    prev.cached_json = Some((now, json.clone()));
    json
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parsers() {
        let c = parse_cpu_line("cpu  100 0 50 800 20 0 10 0 0 0").unwrap();
        assert_eq!(c.total(), 980);
        assert_eq!(c.busy(), 160);
        let m = parse_meminfo("MemTotal:       16384000 kB\nMemAvailable:   8192000 kB\n");
        assert_eq!(m["MemTotal"], 16384000 * 1024);
        let (rx, tx) = parse_net_dev("h\n h\n lo: 100 0 0 0 0 0 0 0 100 0 0 0 0 0 0 0\n eth0: 1000 0 0 0 0 0 0 0 2000 0 0 0 0 0 0 0\n");
        assert_eq!((rx, tx), (1000, 2000));
        let (r, w) = parse_diskstats("8 0 sda 1 0 200 0 1 0 400 0 0 0 0\n8 1 sda1 1 0 999 0 1 0 999 0 0 0 0\n7 0 loop0 1 0 999 0 1 0 999 0 0 0 0\n259 0 nvme0n1 1 0 100 0 1 0 100 0 0 0 0\n259 1 nvme0n1p1 1 0 999 0 1 0 999 0 0 0 0\n");
        assert_eq!((r, w), (300 * 512, 500 * 512));
        let (comm, state, ticks, rss) = parse_proc_stat(
            "123 (my proc) S 1 2 3 4 5 6 7 8 9 10 30 12 0 0 20 0 1 0 100 1000000 250",
        )
        .unwrap();
        assert_eq!(comm, "my proc");
        assert_eq!(state, 'S');
        assert_eq!(ticks, 42);
        assert_eq!(rss, 250 * 4096);
    }

    #[test]
    fn live_sample_has_shape() {
        let j = system_json();
        assert!(j["memory"]["total_bytes"].as_u64().unwrap_or(0) > 0);
        assert!(j["cores"].is_array());
        assert!(j["processes"].is_array());
        assert!(j["own_process"]["pid"].as_u64().is_some());
    }
}
