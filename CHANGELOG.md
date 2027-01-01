# Changelog

All notable changes to Cache-Meshy are documented here. Versions follow
[Semantic Versioning](https://semver.org/): features bump the minor version,
bug fixes bump the patch version.

## 0.3.0

### Added
- Live speed meters at the top of the panel: current download speed from
  the internet and current serving speed to client PCs, measured from
  in-flight transfers (smoothed over a few seconds) with a small history
  graph. The metrics API exposes `internet_download_bps`,
  `client_serve_bps`, and `live_rate_window_seconds`.
- Configurable panel auto-refresh interval: 1, 2, 5, 10, or 30 seconds
  (default 5), remembered in the browser.

## 0.2.0

### Added
- Monitoring/control panel: live metrics, scrollable activity log with filter
  and search, cache inventory with verify/pin/delete, top hosts, storage and
  disk usage with the app's own share of the disk highlighted.
- First-run setup wizard for new installs and a full settings section in the
  panel (quotas with LRU eviction, unknown-host policy, management token,
  nightly maintenance) with Apply and Apply + Restart.
- Start / Stop / Restart cache controls; stopping keeps the panel reachable
  and downloads pass through to the internet.
- Nightly maintenance (default 03:00 local): configured Microsoft prefetch
  URLs, recent-object revalidation, integrity verification, LRU prune, and
  temp/quarantine cleanup, with a manual run-now button.
- SHA-256 integrity: every cached Microsoft object is hashed when stored and
  verified before every HIT; corrupt objects are quarantined and refetched,
  never served.

### Fixed
- Microsoft CDN redirects now reach the client with their `Location` header.
- Upstream fetch tries every resolved address instead of failing when an
  IPv6 answer comes first on an IPv4-only LAN.

## 0.1.0

- Initial release: transparent Microsoft HTTP cache with allowlisted hosts,
  complete-object storage, Range HITs, coalesced fills, redacted observation
  logs, hash-checked software catalog, one-line Debian/Ubuntu installer, and
  Persian/English documentation.
