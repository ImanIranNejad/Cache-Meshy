# Architecture and status

Cache-Meshy is a single Rust crate with small modules:

- `config`: TOML config, quotas, allowlist and limits.
- `allowlist`: exact and wildcard Microsoft host matching.
- `cache_key`: deterministic key from service, normalized host/path and
  non-sensitive query; optional length/ETag/last-modified identity.
- `store`: complete-object file store with JSON metadata, SHA-256 recorded
  at commit and re-verified before every serve, quarantine of corrupt
  objects, range reads, LRU quota pruning and pinned-object protection.
- `server`: threaded HTTP proxy and management listeners.
- `software`: catalog validation, hash verification and retention.
- `observation`: append-only JSONL request observations with query redaction.
- `metrics`: durable cumulative counters (including integrity totals),
  host totals and the latest 200 events.
- `panel`: embedded FA/EN dark/light control and monitoring page with
  scrollable activity log, searchable cache inventory and cache controls.

## Implemented

- GET/HEAD HTTP proxy, absolute-form and origin-form.
- Unknown-host passthrough/reject policy.
- Complete-object Microsoft caching, Range hits, simultaneous fill coalescing.
- Monitoring/control panel and API (pause/resume, verify, pin, delete,
  prune, clear, reset stats), health/status, software LAN serving, CLI checks.
- Debian/Ubuntu one-command installer with verified-release preference and
  source-build fallback.

## Not yet implemented

- Partial-object streaming while the first download is still filling.
- Sparse/block-map storage.
- Live winget/Chocolatey discovery and scheduled downloading.
- WinSetly discovery.
- Sony/PlayStation support.

## Not yet validated

- Real Windows Update/driver payloads on the shop network.
- OpenWrt or MikroTik steering, fail-open behavior and return path.
- Performance with five simultaneous customer PCs.
- Installer on a clean shop VM.
