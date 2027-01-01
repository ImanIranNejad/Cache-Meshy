# Monitoring panel

Open the panel from a trusted LAN computer:

```text
http://<cache-vm-ip>:8080/
```

`/panel` is an alias. The panel is embedded in Cache-Meshy; there is no
separate web server or frontend build. It auto-refreshes every 1, 2, 5, 10, or 30 seconds (selectable at the
top, default 5, remembered in the browser) and has Persian/English and
dark/light toggles. The JSON API used by the panel is:

```bash
curl http://<cache-vm-ip>:8080/api/metrics
# /status returns the same JSON for compatibility
curl http://<cache-vm-ip>:8080/status
```

## What the numbers mean

- **Live speeds (top of the panel):** current download speed from the
  internet and current serving speed to client PCs, measured from
  in-flight transfers and smoothed over the last few seconds, with a
  small history graph. A cache HIT or software download counts only as
  serving; a MISS fill or pass-through counts as both downloading and
  serving; nightly prefetch counts only as downloading. The API fields
  are `internet_download_bps`, `client_serve_bps` (bytes/sec), and
  `live_rate_window_seconds`. The version shown in the panel is the
  running release version.

- **Active requests:** proxy and management connections being handled now.
  A non-zero proxy count means the cache is in use at this moment.
- **Total requests / cache candidates:** completed proxy and software-download
  events; candidates are requests to allowlisted Microsoft hosts. Panel and
  health-check polling are not counted as cache use.
- **HIT / MISS / hit rate:** HIT bytes came from the local cache. MISS means an
  allowlisted Microsoft request had to go upstream; `MISS-STORED` also saved
  the object or Range chunk for later. HEAD requests, upstream 4xx/5xx
  answers and 416 range errors are counted separately
  (`head_requests`, `upstream_error_requests`, `range_error_requests`)
  and never pollute the hit rate or the byte totals as downloads.
- **Served from cache:** bytes sent to clients from stored Microsoft objects.
  This is also the estimated internet saving, because those bytes did not need
  to be downloaded again.
- **Fetched from internet:** bytes downloaded from upstream, including
  pass-through traffic and nightly prefetch downloads
  (`prefetch_bytes_from_upstream`; prefetch is not a client request and
  does not count in total requests).
- **Pass-through / rejected / errors:** unknown hosts forwarded without
  caching, requests refused by policy, and upstream/proxy failures.
- **Stored in cache:** current Microsoft object bytes and object count on disk,
  compared with the configured Microsoft quota.
- **Software repository:** catalog apps/versions, installer files actually
  present, their stored bytes, completed software downloads and bytes served.
- **Total served locally:** Microsoft cache HIT bytes plus software-repository
  bytes.
- **Top hosts and recent activity:** aggregate host traffic and the latest
  redacted events. Signed query values are never shown.

Live speeds are session-only. Cumulative counters, host totals and the latest 200 events are stored in
`metrics_path` (default `/var/lib/cache-meshy/metrics.json`) and survive service
restarts. Uptime and active-request counts are session-only. Stored cache and
software totals are read from disk/catalog each time the API is called.

## Controls

The panel is also the control surface. The activity log shows about six rows
and scrolls for the rest, with result filtering and text search. The cached
files table is searchable and scrollable and shows size, age, pin state and
hash status per object.

Available controls (all on the management listener, all token-protected when
`management_token` is set):

- **Pause / resume caching:** while paused, allowlisted Microsoft traffic
  passes straight upstream; nothing is served from or written to the cache.
- **Verify all / verify one:** re-check length and SHA-256 of stored objects.
- **Pin / unpin:** pinned objects survive quota pruning (and cache clearing
  when "keep pinned" is selected).
- **Delete one, prune to quota, clear cache:** clearing asks for confirmation
  in the panel and requires `confirm:true` in the API.
- **Reset stats:** zeroes counters and the activity log; cached files stay.
- **Server resources:** the dashboard home shows live CPU and RAM usage cards (percentage, bar, used/total) and a disk I/O card with live read/write speed (filesystem usage percentage as secondary text); clicking a card opens the Server view, and the Server view shows hostname/OS/kernel,
  uptime, load average and temperature (when a sensor exists), CPU
  overall (user/system/iowait) and per-core bars, RAM/swap with a
  used/cache/free bar, live disk and network I/O charts, the top 15
  processes by CPU (searchable; hovering pauses the table), and
  Cache-Meshy's own CPU/RAM. Data comes from `GET /api/system`,
  read from `/proc` with no extra agent; rates are deltas between
  samples, so the first sample after opening shows `…`.
- **GitHub link:** the bottom of the sidebar links to the
  [GitHub project](https://github.com/ImanIranNejad/Cache-Meshy)
  (source code, releases and issue reports) and opens in a new tab;
  on mobile it shrinks to an icon in the bottom navigation bar.
- **Download diagnostic log:** button beside the activity log downloads
  one text file (`cache-meshy-diagnostics-<timestamp>.txt`) with the
  version, effective settings with secrets redacted, the metrics JSON
  and the last 500 observation-log lines (`?lines=` up to 5000),
  each prefixed with its sequential event number (`seq`). Every new
  event gets the next number, so newer logs always have higher
  numbers; the activity log's Seq column shows the newest event at
  the top with the largest number, and a row keeps its number under
  the result filter and search. Numbering is persistent: it
  survives restarts and stats resets, legacy log lines without
  `seq` are numbered by their position in the file, and numbering
  continues after them.
  Same token auth as the other APIs; a missing log becomes a clear
  section inside the file, and the bundle is size-capped. This is the
  file to send when reporting a MISS/ERROR problem — no shell needed.

API equivalents: `GET /api/diagnostics/download`, `GET /api/cache`, `POST /api/cache/pause|resume|verify-all|prune|clear`,
`POST /api/cache/<key>/verify|pin`, `DELETE /api/cache/<key>`,
`POST /api/metrics/reset`. Keys are the 64-character hex object keys shown in
the inventory; anything else is rejected.

## Where files live and how integrity is guaranteed

Default layout on the VM:

```text
/var/lib/cache-meshy/cache/objects/<first-2-key-chars>/<key>.bin   object bytes
/var/lib/cache-meshy/cache/objects/<first-2-key-chars>/<key>.json  metadata
/var/lib/cache-meshy/cache/tmp/*.part                              in-progress downloads
/var/lib/cache-meshy/cache/quarantine/                             corrupt objects removed from service
/var/lib/cache-meshy/software/                                     software repository
/var/lib/cache-meshy/metrics.json                                  counters and recent events
/var/log/cache-meshy/observations.jsonl                            redacted request log
```

A download is written to a `.part` file first and only becomes a cache object
after the complete body arrived with the exact expected length. Before it is
committed, its SHA-256 is computed (streaming, constant memory) and stored in
the `.json` metadata with a verification timestamp.

Before **every** HIT — including Range responses — the served bytes are
re-verified against their recorded SHA-256 (whole object when complete,
covering intervals for a partial Delivery Optimization object), and the
verified file handle is what gets served. If verification fails, a complete
object is moved to `quarantine/` and corrupt partial intervals are dropped;
either way corrupt bytes are never served and the request is fetched fresh
from Microsoft. Partial objects show stored/total bytes and coverage in the
inventory and count toward quota/disk by covered bytes.
Objects stored by older versions without a hash are hashed and backfilled on
first use. Windows additionally verifies the signature/hash of update and
driver packages itself, so there are two independent integrity layers.

## Security

The panel can now change cache state, and it reveals client addresses, hosts, paths with
signed values redacted, and traffic volumes. Keep TCP 8080 on a trusted
admin/shop LAN only. Never port-forward it to the internet and do not expose
it to an untrusted customer network.

For an extra layer, set `management_token` in
`/etc/cache-meshy/config.toml`, restart the service, and enter the token when
the panel asks. The token also protects `/api/metrics`, `/status`, the control API and software
downloads; `/healthz` stays open for router/installer health checks. API
clients can send `X-Cache-Meshy-Token: <token>` or
`Authorization: Bearer <token>`.

## If the panel does not load

1. On the VM, check `systemctl status cache-meshy` and
   `curl http://127.0.0.1:8080/healthz`.
2. From the LAN computer, confirm the VM IP and test
   `curl http://<cache-vm-ip>:8080/healthz`.
3. Check VM firewall/UFW, VLAN separation and whether the browser is using a
   proxy. Allow TCP 8080 only from trusted LAN addresses.
4. If the page loads but data does not, open `/api/metrics` directly. A `401`
   means `management_token` is set and the entered token is missing/wrong.
5. Check `journalctl -u cache-meshy -n 100 --no-pager` and
   `sudo cache-meshy check-config`.

## Setup wizard, settings and service buttons

A brand-new install writes `setup_completed = false`, so the first panel
visit opens the setup wizard: maximum total/Microsoft/software cache size
(LRU eviction of least-recently-used unpinned files when full), unknown-host
policy, optional management token, and nightly maintenance. Existing
configs without the flag are treated as already set up and are never forced
into the wizard. The wizard can be reopened any time from Settings.

The Settings section edits the same values. **Apply** validates, atomically
rewrites `/etc/cache-meshy/config.toml` (comments are not preserved) and
activates quotas, policy, token, background limits and nightly settings
immediately. **Apply + restart** also restarts the process. Listener, path
and Microsoft-host changes made by hand in the file need a restart.

**Stop cache** stops serving/storing cache objects; allowlisted downloads
pass straight through to the internet so updates keep working, and the panel
stays reachable. **Start cache** resumes. The stopped state survives a
restart. **Restart service** exits the process after responding; the
systemd unit uses `Restart=always`, so it comes back in a few seconds.
Outside systemd, restart simply exits the process.

## Nightly maintenance

At the configured local time (default 03:00) Cache-Meshy prefetches the
explicit allowlisted Microsoft HTTP URLs in `nightly.prefetch_urls`,
revalidates recent objects with HEAD (stale ones are removed so the next
client refetches), verifies SHA-256 for all objects, prunes LRU to quota,
and cleans stale `tmp/` and old `quarantine/` files. A run missed while
the VM was off catches up when it returns that day; only a successful
run marks the date done (a failed run retries after an hour), and
pausing/stopping the cache stops the remaining phases. Prefetch
outcomes are reported as stored / already-cached / not-stored / errors.
The panel shows last/next run and the result, with a **Run now** button.

Honest limit: a Linux cache cannot run the Windows Update client or know
each PC's future KB/driver payload URLs. Those are still filled by the
first PC that downloads them; every other PC then gets a HIT. Prefetch is
only for stable URLs you configure explicitly — the default list is empty.
The storage section also shows the underlying disk (total, used and free) with a stacked bar highlighting how much of the disk Cache-Meshy itself occupies, split into Microsoft cache, software repository, and quarantine/temp/other app data. If cache and software live on different filesystems, both disks are shown.

## Program update

The update section shows the running version, the latest GitHub release
with its date and notes, and **Check for updates** / **Update now**
buttons. Checking happens once when the panel loads (cached for an hour
server-side; disable with `updates.check_on_panel_load`) and on demand.
Updating downloads only this repository's release asset for the machine
architecture, verifies SHA-256 against the release `SHA256SUMS`,
validates the new binary against the real config, drains in-flight
proxy transfers, and restarts into the new version; the previous binary
stays as `/var/lib/cache-meshy/bin/cache-meshy.prev`. The new version
health-checks itself after the restart and rolls back automatically if
it cannot serve. The root-owned CLI copy `/usr/local/bin/cache-meshy`
is not changed by panel updates; rerun the installer to refresh it.

MeshyGate heartbeat data (router status and LAN systems with per-client steered traffic) appears in the Server view; see [OpenWrt / MeshyGate](openwrt.md).
