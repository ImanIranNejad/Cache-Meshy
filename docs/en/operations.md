# Operations

## Status and logs

```bash
systemctl status cache-meshy
curl http://127.0.0.1:8080/api/metrics
sudo cache-meshy status
journalctl -u cache-meshy -f
sudo tail -f /var/log/cache-meshy/observations.jsonl
```

The monitoring panel is at `http://<cache-vm-ip>:8080/`; see
[monitoring](monitoring.md) for metric meanings. Cumulative counters survive
restarts in `/var/lib/cache-meshy/metrics.json`. Observation JSONL is the
durable phase-0 record; rotate or archive it before it grows without bound.

## Update

Rerun the installer:

```bash
curl -fsSL https://raw.githubusercontent.com/ImanIranNejad/Cache-Meshy/main/install.sh | sudo bash
```

Existing config, catalog and data are preserved. The service is restarted and
health-checked.

### Versioning policy

Versioning is deliberately conservative: small updates and bug fixes
always bump only the patch number (`0.0.x`), even if that runs to
`0.6.99` and beyond. The minor number moves only for a real feature or
a large piece of work. Version `1.0` is reserved for when the app has
its full set of complementary capabilities working together; that is
far off, and the version number is not inflated before then.

## Uninstall and rollback

```bash
curl -fsSLO https://raw.githubusercontent.com/ImanIranNejad/Cache-Meshy/main/install.sh
chmod +x install.sh
sudo ./install.sh --uninstall          # keep config/data
sudo ./install.sh --uninstall --purge  # remove config/data/logs too
```

For network rollback, first disable router steering so clients go direct.
Then stop or uninstall Cache-Meshy. The software repository stops when the
service stops; no client DNS change should be needed.

## Backup

Back up these paths (adjust for any custom paths in the config):

```text
/etc/cache-meshy/config.toml
/etc/cache-meshy/software.toml
/var/lib/cache-meshy/software/
/var/lib/cache-meshy/metrics.json
/var/lib/cache-meshy/service-state.json
/var/lib/cache-meshy/bin/cache-meshy
/var/lib/cache-meshy/bin/cache-meshy.prev
/var/log/cache-meshy/observations.jsonl
```

`service-state.json` holds the stopped/paused state and nightly status;
the two binaries let you restore the exact running version (the
root-owned CLI copy `/usr/local/bin/cache-meshy` is refreshed by the
installer and does not need separate backup). The Microsoft object
cache under `/var/lib/cache-meshy/cache/` (including `quarantine/`) can
be rebuilt and does not need backup.

## Troubleshooting

- Health fails locally: `journalctl -u cache-meshy -n 100 --no-pager`, then
  `sudo cache-meshy check-config`.
- Health works locally, not from LAN: VM firewall, VLAN separation, wrong IP.
- Panel page loads but data does not: check `/api/metrics`; `401` means the
  optional `management_token` is set and the token is missing or wrong.
- Port 80 already in use: another web/proxy service is listening; stop it or
  change `proxy_listen` and the router steering target together.
- No cache hits: confirm the request reached Cache-Meshy, the host is
  allowlisted, the first response was complete `200` with `Content-Length`,
  and the second request has the same normalized path.
- Unknown hosts rejected: `unknown_host_policy` is `reject`; return to
  `passthrough` for diagnosis.
- Downloads bypass the cache: manual DNS, DNS-over-HTTPS, IPv6, HTTPS payload,
  or the router address-list did not contain the destination.
- Disk filling: check `cached_bytes`, quotas and observation logs; pinned
  objects are skipped by quota pruning.
- Panel update fails or the new version misbehaves: the previous binary
  is kept at `/var/lib/cache-meshy/bin/cache-meshy.prev`. The new version
  health-checks itself after the update restart and rolls back
  automatically if it cannot serve; a binary that crashes before that
  check needs a manual rollback. Never copy over the running binary
  (`cp` fails with "text file busy" or corrupts the running image);
  stop the service and use `install`, or rename over it with `mv`:

  ```bash
  sudo systemctl stop cache-meshy
  sudo install -m 0755 -o cache-meshy -g cache-meshy \
    /var/lib/cache-meshy/bin/cache-meshy.prev \
    /var/lib/cache-meshy/bin/cache-meshy
  sudo systemctl start cache-meshy
  ```

  If the panel says the binary directory is not writable, the install
  still uses the old layout; rerun the one-line installer once to
  migrate.
- Repeated MISS or ERROR in the activity log: use the panel's
  **Download diagnostic log** button (activity view) and send that one
  file; it carries the version, redacted settings, metrics, miss
  reasons and the observation-log tail with upstream error detail.
  `ERROR-PARTIAL` means the client connection broke after headers were
  sent; the bytes already delivered are what the log records.
