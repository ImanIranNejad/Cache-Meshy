# Changelog

All notable changes to Cache-Meshy are documented here.

Versioning is deliberately conservative: small updates and bug fixes
always bump only the patch number (`0.0.x`), even if that runs to
`0.6.99` and beyond. The minor number moves only for a real feature or
a large piece of work. Version `1.0` is reserved for when the app has
its full set of complementary capabilities working together; that is
far off, and the version number is not inflated before then.

## 0.7.1

### Added
- MeshyGate now reports destination systems to the cache: the heartbeat
  carries DHCP clients (hostname, IP, MAC), per-client steered
  packets/bytes from an nft dynamic counter set, router hostname,
  version and uptime (bounded to 64 clients, token-protected, LAN
  only). The panel Server view lists network systems with steered
  traffic, last report and last cache activity. Honest attribution:
  steered requests appear in the activity log under the router IP
  (SNAT), so per-system share comes from router counters.

## 0.7.0

### Added
- MeshyGate, the OpenWrt companion app in `openwrt/`: script-only
  `cache-meshy-router` + `luci-app-cache-meshy` packages (PKGARCH=all,
  SDK Makefiles), UCI config, procd service, LuCI page (enable/disable,
  cache IP/ports, domains, health settings, live status, LAN clients,
  test/restart, Persian translations), dnsmasq-full nftset + fw4
  DNAT/SNAT steering with no DNS takeover, health-check fail-open with
  hysteresis, and a one-line installer for OpenWrt 25.12 (apk) and
  24.10 (opkg). Optional token heartbeat to the cache panel
  (`POST /api/router/heartbeat`, shown in the Server view). Docs:
  `docs/en/openwrt.md`, `docs/fa/openwrt.md`. Honest limit: built
  .apk/.ipk not yet verified on a device; script install is primary.

## 0.6.6

### Fixed
- The dashboard disk card now shows live disk I/O speed (total
  read+write, with read and write separately) instead of filesystem
  usage; the usage percentage stays as small secondary text.

## 0.6.5

### Added
- CPU, RAM and disk usage cards on the main dashboard home too, not
  only in the Server view: live percentage, usage bar with
  warning/critical colors, used/total for RAM and disk, updating
  with the panel refresh; clicking a card opens the Server view.

## 0.6.4

### Added
- GitHub project link at the bottom of the panel sidebar, with the
  GitHub logo and a short Persian/English description. It opens the
  repository in a new tab; on mobile it shrinks to an icon in the
  bottom navigation bar.

## 0.6.3

### Added
- Server resource monitoring: a dedicated Server view in the panel
  (health strip with hostname/OS/kernel/uptime/load average and
  temperature when a sensor exists; CPU with user/system/iowait and
  per-core bars; RAM and swap with a used/cache/free composition
  bar; live disk and network I/O charts; top-15 processes by CPU
  with search and pause-on-hover; Cache-Meshy's own CPU/RAM).
  Backed by `GET /api/system` reading `/proc` directly, no new
  dependencies, same management-token protection.

## 0.6.2

### Fixed
- Log numbering is now a persistent monotonic sequence: every new
  event gets the next number, so newer logs always have higher
  numbers (the newest event is at the top of the panel with the
  largest number), instead of the newest event being line 1. The
  same `seq` appears in the panel activity log, each
  `observations.jsonl` line and the diagnostic download. Numbering
  survives restarts and stats resets; legacy lines without `seq`
  are numbered by their position in the file and numbering
  continues after them.

## 0.6.1

### Added
- Log line counter: the panel activity log has a Line column
  (newest event is line 1; numbers stay attached to their event
  under result filter and search), and the diagnostic download
  numbers its observation-log lines.

## 0.6.0

### Added
- Diagnostic log download: a panel button beside the activity log and
  `GET /api/diagnostics/download` (same management-token auth) return
  one bounded text file with the version, effective settings with
  secrets redacted, metrics and the last 500 observation-log lines
  (`?lines=` up to 5000). A missing log is a clear section inside the
  file, and the token value never appears in the output.
- IPv4-only mode (`[network] ipv4_only`, panel settings and setup
  wizard toggle, default off): for shop internet with no IPv6,
  upstream connects use IPv4 addresses only and never attempt AAAA
  answers.

### Documentation
- README and EN/FA docs updated for the diagnostic download, IPv4-only
  mode, and recent behaviour (download-shard cache keys, validator and
  freshness handling, miss reasons, upstream error detail, CSRF gate).

## 0.5.9

### Fixed
- Upstream connect tries IPv4 addresses first with a short per-address
  cap and falls back to canonical Delivery Optimization host addresses;
  an unreachable IPv6 answer no longer masks the real error or stalls
  fills. Observation log and panel events now carry the upstream
  failure detail for every ERROR.

## 0.5.8

### Fixed
- Windows Update files no longer redownload from the start: download
  shards (`download.*`, `au.download.*`, `2.au.download.*`, ...) now
  share one cache key per path, and objects stored under older shard
  keys (complete or partial) are rekeyed and merged automatically.
- Validator handling no longer wipes coverage when a shard drops or
  reformats ETag/Last-Modified: a missing validator, or one
  conflicting validator with the other matching, keeps partial
  coverage; only a length change or both validators conflicting on a
  mutable URL starts a new generation, and one incompatible chunk
  never deletes a complete object. Immutable payload URLs
  (hash/UUID/versioned Defender paths) plus the same length are
  identity enough.
- Stale objects revalidate with a conditional HEAD (and a compatible
  upstream chunk extends freshness) instead of looping
  stale -> fetch -> discard -> stale. Nightly refresh keeps objects
  with missing validators and removes only on length change or a
  real both-validator conflict.
- Freshness honors `Age`/`Date`; immutable payloads get at least
  thirty days instead of a short upstream `max-age` forcing constant
  revalidation. `no-store`/`private`/`Set-Cookie` and the mutable
  metadata cap are unchanged.
- Misses record a reason and coverage percent in the observation
  log, activity events, and metrics `miss_reasons` counters.

## 0.5.7

### Fixed
- The server timezone can now be set: a new `timezone` config option
  (IANA name such as `Asia/Tehran`) in the panel settings and setup
  wizard, with common zones suggested and free text validated on both
  sides. The nightly schedule, next/last run display and panel
  timestamps follow it, applied without a restart. Leaving it empty
  keeps the previous behaviour (the server's system local time), so
  existing configs are unchanged. The installer now ensures `tzdata`
  is present.

## 0.5.6

### Fixed
- Installer: the candidate binary and config are validated before
  anything changes, downgrades are refused, and binaries are replaced
  atomically with the previous version kept as `.prev`. A failed
  health check after an update rolls back to the previous binary
  automatically. A release checksum mismatch (or missing
  `SHA256SUMS`) is a hard failure; only a 404 falls back to a source
  build, pinned to the release tag (Rust >= 1.85 required).
  `--ref`/`--repo` are honored for both release assets and source
  clones, conflicting flags are rejected, `--purge` alone does
  nothing, symlinked managed paths are refused instead of followed,
  existing directory modes are preserved, and custom config
  paths/ports are honored in the systemd unit, firewall, health
  check and purge. `/usr/local/bin/cache-meshy` is now a root-owned
  CLI copy updated only by the installer, not a symlink to the
  service-user-owned binary.
- Panel update: the target must be the actually running binary, the
  downloaded version must match exactly (no prefix match), downloads
  have stall/total timeouts, in-flight proxy transfers drain before
  the restart, the new binary is validated against the real config
  before restarting, and it health-checks itself after the restart
  with automatic rollback to the fsynced `.prev` if it cannot serve.
  Temp files are unique per operation.
- Settings/state persistence: concurrent saves are serialized with
  unique temp files, and a pending Microsoft-host allowlist change is
  no longer clobbered by a later save.
- Nightly: a run missed while the VM was off catches up later that
  day, the date is marked done only after success (failures retry
  after an hour), pause/stop is rechecked between phases, prefetch
  outcomes distinguish stored / already-cached / not-stored / errors,
  tmp cleanup never removes an active fill, quarantine cleanup ages
  from the quarantine timestamp, and verify-all continues past
  per-object errors.
- Quotas/metrics: Microsoft fills are admitted with in-flight
  reservations against the Microsoft quota limited by the total quota
  minus software; a single software installer larger than the
  software quota is refused and over-quota state is flagged in the
  panel/API. HEAD requests, upstream 4xx/5xx and 416 range errors no
  longer pollute hit rate or byte totals, prefetch bytes count as
  fetched from the internet, and live-rate sampling re-seeds after
  idle instead of diluting over the gap.
- Docs: architecture describes sparse Range-chunk storage as
  implemented, the example config matches the real fields, the backup
  list is complete, and rollback instructions use stop + `install`
  instead of copying over a running binary.

## 0.5.5

### Fixed
- Panel token prompt: concurrent 401 responses now share one masked
  (password) prompt instead of stacked plain-text browser prompts; a
  cancelled prompt is not re-shown on every auto-refresh, and a rejected
  token is forgotten.
- Panel settings: fractional GiB quotas and rate limits are shown and
  kept exactly (untouched fields round-trip byte-for-byte instead of
  being silently rounded), values are validated before sending (quota
  order, ranges, nightly time, prefetch hosts), and Apply stays
  disabled until settings have loaded.
- Panel refresh: each section loads independently, so one failing
  endpoint no longer blanks the whole panel; stale data is marked,
  requests time out instead of hanging, an action invalidates an
  in-flight refresh (which then reruns), and buttons show a consistent
  busy/disabled state. Hidden views are not re-rendered, focus and
  text selection survive auto-refresh, and searching resets the list
  scroll position.
- Panel numbers and labels: the cache-share ring excludes pass-through
  traffic from its denominator, disk breakdowns are per disk, a
  disabled nightly schedule no longer shows a next run, the storage
  card shows the integrity and path details its title promises, prune
  asks for confirmation, the clear confirmation states whether pinned
  files are kept, and the footer matches the auto-refresh setting.
  Persian labels for refresh, nightly statistics and request kinds are
  corrected/localized.
- Panel layout: toggle knob and flow animation follow the text
  direction in both RTL and LTR, sparkline strokes are not distorted,
  mobile grids cannot overflow, toasts fit small screens and are
  announced to assistive technology, primary buttons keep contrast in
  every palette, touch targets are at least 40px, and icon/search
  controls have localized labels.

## 0.5.4

### Fixed
- Chunk commits verify every existing interval before merging or
  splitting it, so a corrupt interval is dropped instead of being
  laundered into a merged interval with a fresh hash; completing an
  object re-verifies all intervals.
- Generation identity compares both ETag and Last-Modified: a changed
  or missing validator (or no validator at all) invalidates partial
  reuse instead of mixing intervals from different generations.
- Freshness headers are honored: `Cache-Control: no-store`/`private`/
  `no-cache`, `Set-Cookie`, uncaptured `Vary`, and credentialed
  requests are never stored; `max-age`/`Expires` bound how long a HIT
  serves without revalidation, and mutable metadata (XML/JSON/text)
  gets a five-minute TTL.
- Software downloads verify size and SHA-256 before serving, and the
  filename is percent-decoded safely (encoded separators/NUL are
  rejected, so no path traversal).
- Verify/serve races: a per-key read guard is held while verified
  bytes are served, writers take the write side, and metadata writes
  and quarantine recheck the generation first, so a commit cannot
  overwrite a partial object mid-serve or be quarantined by a stale
  check.
- Nightly refresh filters candidates (pinned, redacted, not
  allowlisted) before applying the limit, never refreshes or removes
  pinned objects, updates validators only on a 200, and revalidates
  complete objects longest-unrevalidated first.
- Corrupt metadata is validated, quarantined as a pair, and treated
  as a miss so the request falls back upstream; orphan halves are
  swept and vanished files no longer fail listing.
- Prune/clear recheck pinned status and size under the lock at delete
  time; fill locks use a normalized range key and are cleaned up
  instead of accumulating forever.

## 0.5.3

### Fixed
- Proxy self-recursion: requests that would fetch from this cache itself
  (loopback/own address on a listen port, or carrying this cache's `Via`
  hop marker, which upstream requests now send) are rejected with 508
  instead of looping, including unknown-host pass-through.
- Management CSRF: state-changing API calls now require a custom
  `X-Cache-Meshy-Request` header and `Content-Type: application/json`,
  and a present `Origin` must match `Host`. The panel sends the header.
- A set management token no longer locks the user out of the panel page
  itself: the static panel HTML is served without a token so it can
  prompt for one; metrics, control API and software downloads stay
  protected.
- Request and upstream response headers are read with a per-line limit,
  a total size cap and an overall deadline on both listeners, so a
  slow or endless header cannot grow memory or hold a thread forever.
- The config file (which can hold the management token) is written
  `0600` and fsynced including its directory; the systemd unit sets
  `UMask=0077`.
- Errors after response headers were sent no longer append a second
  `502` response; they are logged as `ERROR-PARTIAL` with the bytes
  actually sent. A cache commit failure after delivery is non-fatal.
- Encoded upstream bodies keep their `Content-Encoding` header, and a
  chunked response no longer forwards a conflicting `Content-Length`
  (the dechunked body is framed by connection close). No-body statuses
  (1xx/204/304) no longer wait for a body.
- A full disk or other temp-file failure while filling the cache no
  longer fails the client request: the body keeps streaming uncached.
- Multi-range requests are answered `200` with the full body (Range
  ignored, as HTTP allows) instead of one wrong range or a `416`.
- A non-80 port in the request target or `Host` header is rejected
  instead of silently fetching port 80.

## 0.5.2

### Fixed
- Disk usage bar legend swatch reused the layout class name and stretched
  vertically; renamed so the bar and legend stay in their box.

## 0.5.1

### Fixed
- Disk usage bar in the new panel could stretch vertically; it is now
  fixed at its intended height.

## 0.5.0

### Added
- New panel design with logo, favicon, color palettes, sidebar navigation
  and command palette; project logo/banner assets and README banners.

## 0.4.1

### Fixed
- Windows Update / Delivery Optimization downloads are fetched as many
  `206` Range chunks (256 KiB–1 MiB, varying boundaries) from host
  variants (`tlu.dl.*`, `msedge.b.tlu.dl.*`, `dl.*`) with per-client
  signed `P1`–`P4` query parameters. Those chunks were never stored and
  the same file keyed differently per client, so a second PC
  re-downloaded everything. Chunks are now stored into a sparse object
  with per-interval SHA-256 (verified before every HIT; corrupt
  intervals are dropped and refetched), the cache key canonicalizes
  the delivery host and strips `P1`–`P4` (also redacted in logs and
  metadata), and complete objects stored by older versions are found
  through a legacy-key index and rekeyed on first use, so existing
  cache content is not wasted. Partial objects count toward quota and
  disk usage by covered bytes and show coverage in the inventory.

## 0.4.0

### Added
- Panel self-update: the panel shows the current version, checks GitHub
  for the latest release (once on panel load, cached, plus a manual
  button), and installs a newer release with one click — SHA-256
  verified against the release `SHA256SUMS`, sanity-run before swapping,
  previous binary kept as `cache-meshy.prev`, then the service restarts.
- The installer now places the runnable binary at
  `/var/lib/cache-meshy/bin/cache-meshy` (owned by the service user) and
  makes `/usr/local/bin/cache-meshy` a symlink to it. One installer
  rerun migrates an existing install; after that, updates happen from
  the panel. Release assets must be attached for panel updates to work.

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
