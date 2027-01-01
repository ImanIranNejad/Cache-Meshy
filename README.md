<p align="center">
  <picture>
    <source media="(prefers-color-scheme: dark)" srcset="docs/assets/banner-dark.webp">
    <img src="docs/assets/banner-light.webp" alt="Cache-Meshy" width="720">
  </picture>
</p>

# Cache-Meshy

[فارسی](README.fa.md) · [English documentation](docs/en/index.md)

Cache-Meshy is a small LAN cache for a computer shop. Version 1 focuses on:

- Microsoft Windows Update and driver payloads delivered over HTTP.
- A verified local repository for selected software installers.
- No DNS takeover, no HTTPS interception, and no custom CA on customer PCs.

Sony/PlayStation caching is intentionally deferred.

## One-command install

On a Debian or Ubuntu VM:

```bash
curl -fsSL https://raw.githubusercontent.com/ImanIranNejad/Cache-Meshy/main/install.sh | sudo bash
```

The installer is safe to rerun. It creates the `cache-meshy` system user,
installs the binary and `systemd` service, creates config/data/log
directories, and preserves existing config, catalog and cache data. It first
tries a checksum-verified release binary; until a release exists, it builds
from the GitHub source automatically.

After installation:

```bash
systemctl status cache-meshy
curl http://127.0.0.1:8080/healthz
curl http://127.0.0.1:8080/api/metrics
```

Control panel: `http://<cache-vm-ip>:8080/` — live use, HIT/MISS, bytes
cached/served/fetched, storage and integrity status, top hosts, a scrollable
server resource monitoring (CPU/RAM usage and live disk read/write speed cards on the dashboard home, plus a Server view with CPU cores, RAM/swap, disk and network I/O, top processes), activity log with sequential event numbers (newer events have higher numbers) and a one-click diagnostic-log download (version, redacted
settings, metrics and the observation-log tail in one text file), a
searchable cached-files table and cache controls
(pause/resume, verify, pin, delete, prune, clear) in Persian or English, dark
or light. Settings also cover the server timezone and an IPv4-only mode
for shop internet with no IPv6. The bottom of the sidebar links to
the [GitHub project](https://github.com/ImanIranNejad/Cache-Meshy)
(source, releases, issues). See [monitoring](docs/en/monitoring.md). Keep port 8080 on a
trusted LAN only and set `management_token`.

Config: `/etc/cache-meshy/config.toml`  
Software catalog: `/etc/cache-meshy/software.toml`  
Data: `/var/lib/cache-meshy`  
Logs: `journalctl -u cache-meshy -f`

## Important network reality

The software repository and explicit LAN downloads work on a normal flat LAN,
including when an ADSL modem is the DHCP server. Give the cache VM a DHCP
reservation or a fixed IP outside the modem DHCP pool.

Transparent Microsoft caching needs more than the VM: a capable router must
steer only selected Microsoft TCP/80 traffic to Cache-Meshy with a correct
return path and fail-open health check. A basic ADSL modem usually cannot do
that safely. See [the router guide](docs/en/router.md) and
[phase-0 test](docs/en/phase0.md).

## Current status

Implemented and tested locally:

- HTTP forward/transparent-style proxy handling for GET/HEAD.
- Microsoft host allowlist; unknown hosts pass through or are rejected by config.
- Complete and sparse (partial Range-chunk) cache storage with metadata,
  range reads, quota admission/pruning and SHA-256 integrity: hashed at
  commit, re-verified before every HIT, corrupt objects quarantined and
  refetched instead of ever being served. Delivery Optimization chunks
  from host variants with signed queries key to one canonical object.
- Simultaneous fill coalescing per object/range: one upstream fill,
  followers wait and then read from cache.
- Observation JSONL logs with signed-query redaction, miss reasons and
  upstream error detail; one-click diagnostic bundle download from the
  panel (`GET /api/diagnostics/download`, token-protected, secrets
  redacted, bounded size, log lines prefixed with their sequential event number).
- Windows Update download shards share one cache key per path, validator
  changes no longer wipe partial coverage, stale objects revalidate
  instead of redownloading, and upstream connects try IPv4 first
  (IPv4-only mode available for networks without IPv6).
- Software catalog schema, SHA-256/size verification, current+previous
  retention logic and LAN file serving.
- Embedded FA/EN dark/light control/monitoring panel, durable metrics API,
  health/status endpoints and CLI checks.
- Idempotent Debian/Ubuntu installer with source-build fallback.

Not yet implemented or not yet validated:

- Live winget/Chocolatey discovery/downloading.
- Streaming a partially filled object to followers.
- WinSetly discovery.
- Real Windows Update/driver behavior on the shop router and PCs.
- Sony/PlayStation caching.

## Versioning

Versioning is deliberately conservative: small updates and bug fixes
always bump only the patch number (`0.0.x`), even if that runs to
`0.6.99` and beyond. The minor number moves only for a real feature or
a large piece of work. Version `1.0` is reserved for when the app has
its full set of complementary capabilities working together; that is
far off, and the version number is not inflated before then.

See [architecture and status](docs/en/architecture.md).

## MeshyGate (OpenWrt)

Steer Microsoft downloads to the cache from your OpenWrt router with a LuCI page, health-check fail-open and no DNS takeover:

```sh
wget -qO- https://raw.githubusercontent.com/ImanIranNejad/Cache-Meshy/main/openwrt/install-openwrt.sh | sh
```

With the optional token heartbeat, MeshyGate also reports each LAN system (hostname, IP, MAC) and its steered traffic to the panel Server view. Then LuCI -> Services -> Cache-Meshy. Full guide: [docs/en/openwrt.md](docs/en/openwrt.md).
