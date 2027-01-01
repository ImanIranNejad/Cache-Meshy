# Architecture and status

Cache-Meshy is a single Rust crate with small modules:

- `config`: TOML config, quotas, allowlist and limits.
- `allowlist`: exact and wildcard Microsoft host matching.
- `cache_key`: deterministic key from service, normalized host/path and
  non-sensitive query; optional length/ETag/last-modified identity.
- `store`: complete-object and sparse partial-object file store with JSON
  metadata. Delivery Optimization `206` Range chunks land in a sparse file
  with per-interval SHA-256; coverage counts toward quota/disk, a covered
  range is served after interval verification, and a completed object
  becomes a normal complete object. SHA-256 is recorded at commit and
  re-verified before every serve; corrupt objects/intervals are
  quarantined or dropped and refetched. Range reads, LRU quota pruning
  and pinned-object protection included.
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
- Complete-object and sparse Range-chunk Microsoft caching (canonical
  host/query identity, legacy-key migration), Range hits, simultaneous
  fill coalescing per object/range, quota admission with in-flight
  reservations.
- Monitoring/control panel and API (pause/resume, verify, pin, delete,
  prune, clear, reset stats), health/status, software LAN serving, CLI checks.
- Debian/Ubuntu one-command installer with verified-release preference and
  source-build fallback.

## Not yet implemented

- Partial-object streaming while the first download is still filling
  (followers of the same object/range wait for the fill; already-covered
  ranges of a partial object do serve).
- Live winget/Chocolatey discovery and scheduled downloading.
- WinSetly discovery.
- Sony/PlayStation support.

## Not yet validated

- Real Windows Update/driver payloads on the shop network.
- OpenWrt or MikroTik steering, fail-open behavior and return path.
- Performance with five simultaneous customer PCs.
- Installer on a clean shop VM.
