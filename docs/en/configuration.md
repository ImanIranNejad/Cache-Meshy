# Configuration

Main config: `/etc/cache-meshy/config.toml`  
Software catalog: `/etc/cache-meshy/software.toml`

Edit with any editor, validate, then restart:

```bash
sudo nano /etc/cache-meshy/config.toml
sudo cache-meshy check-config
sudo systemctl restart cache-meshy
curl http://127.0.0.1:8080/healthz
```

Important fields:

- `proxy_listen`: HTTP proxy listener, normally `0.0.0.0:80`.
- `management_listen`: panel/health/metrics/software listener, normally `0.0.0.0:8080`.
- `cache_dir`: Microsoft object store.
- `software_dir`: installer files, arranged as `<app>/<version>/<filename>`.
- `catalog_path`: selected-software catalog.
- `observation_log`: JSONL phase-0/proxy observations.
- `metrics_path`: durable cumulative counters, host totals and recent events.
  `service-state.json` (paused state, nightly status) lives next to it.
- `binary_path`: runnable service binary the panel self-update replaces,
  owned by the service user. `/usr/local/bin/cache-meshy` is a separate
  root-owned CLI copy refreshed only by the installer.
- `upstream_port`: normally `80`; other values are for local tests only.
- `management_token`: optional token for the panel, metrics API and software
  downloads. `/healthz` remains open. Keep 8080 LAN-only even with a token.
- `microsoft_hosts`: exact hosts or `*.suffix` wildcard patterns. A wildcard
  matches subdomains only, not the apex.
- `unknown_host_policy`: `passthrough` forwards and logs unknown HTTP hosts
  without caching; `reject` returns 403. Start with `passthrough` during
  phase 0 unless the router is proven to steer only intended destinations.
- `quotas`: Microsoft, software and total byte limits. Microsoft fills
  are admitted with in-flight reservations against `microsoft_bytes`,
  further limited so Microsoft + software stay within `total_bytes`;
  over-quota fills stream uncached and LRU pruning makes room. A single
  software installer larger than `software_bytes` is refused (507);
  manually placed software files are never deleted by enforcement, the
  panel flags the repository over-quota instead.
- `background_downloads`: reserved limits for the future downloader. They do
  not throttle client cache reads.

Do not add general web domains to `microsoft_hosts`. Cache-Meshy is not a
general web proxy and must not become an open proxy. Keep both listeners off
the public internet.

- `setup_completed`: `false` opens the first-run web setup wizard. The
  installer writes `false` only for a brand-new config; a missing flag in an
  older config means setup is already done.
- `timezone`: optional IANA name (e.g. `Asia/Tehran`) for the nightly
  schedule and panel timestamps; settable in the panel settings and
  setup wizard, applied without a restart. Omit it (the default, and
  what older configs get) to keep the server's system local time.
  Invalid names are rejected when saving.
- `[network] ipv4_only`: default `false` (upstream connects try IPv4
  first, then IPv6). Set `true` — or the panel/settings and wizard
  toggle "IPv4 only" — when the shop internet has no IPv6 at all:
  upstream connects then use IPv4 addresses only and never attempt
  AAAA answers, so no unreachable-IPv6 timeouts or masked errors.
  Applied without a restart.
- `[nightly]`: `enabled`, `time` (`HH:MM` in `timezone`), explicit allowlisted
  Microsoft HTTP `prefetch_urls` (empty by default), `refresh_recent` +
  `refresh_limit`, `verify_all`, `prune_to_quota`,
  `cleanup_tmp_after_hours`, `cleanup_quarantine_after_days`. A run
  missed while the VM was off catches up later that day; the date is
  marked done only after a successful run (failures retry after an
  hour), and pausing/stopping the cache stops later phases. It cannot
  discover future KB/driver URLs; see the monitoring doc.
- Settings saved from the panel rewrite this file atomically without
  comments. The service user owns the file (`0600`) because it may contain
  `management_token`; the settings API never returns the token value.
