# Operations

## Status and logs

```bash
systemctl status cache-meshy
curl http://127.0.0.1:8080/status
sudo cache-meshy status
journalctl -u cache-meshy -f
sudo tail -f /var/log/cache-meshy/observations.jsonl
```

`status` counters reset when the service restarts. Observation JSONL is the
durable phase-0 record; rotate or archive it before it grows without bound.

## Update

Rerun the installer:

```bash
curl -fsSL https://raw.githubusercontent.com/ImanIranNejad/Cache-Meshy/main/install.sh | sudo bash
```

Existing config, catalog and data are preserved. The service is restarted and
health-checked.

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

Back up these paths:

```text
/etc/cache-meshy/config.toml
/etc/cache-meshy/software.toml
/var/lib/cache-meshy/software/
```

The Microsoft object cache under `/var/lib/cache-meshy/cache/` can be rebuilt
and does not need backup. Observation logs are worth keeping during phase 0.

## Troubleshooting

- Health fails locally: `journalctl -u cache-meshy -n 100 --no-pager`, then
  `sudo cache-meshy check-config`.
- Health works locally, not from LAN: VM firewall, VLAN separation, wrong IP.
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
