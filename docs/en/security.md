# Security boundaries

- Cache-Meshy is for a trusted LAN. Never expose TCP 80 or 8080 to the public
  internet; an exposed proxy can be abused.
- Only allowlisted Microsoft hosts are stored. Unknown HTTP hosts are never
  cached; they pass through or are rejected by config.
- No HTTPS interception, MITM, custom CA or DNS takeover.
- Signed query values are excluded from cache keys and redacted in logs.
- Software files are served only when listed in the catalog. Verify SHA-256
  and size before adding a version, and verify again on the client before
  silent installation.
- Restrict management TCP 8080 to trusted LAN/admin addresses where possible.
  The panel reveals traffic metadata and can pause, prune, verify and clear
  the cache; never expose it to the internet or an untrusted customer
  network. Set `management_token` so metrics, the control API and
  software downloads require it, while `/healthz` and the static panel
  page stay open (the panel prompts for the token; it holds no data by
  itself). Control calls accept only small JSON bodies and exact 64-hex
  object keys, and state-changing calls require a custom header plus a
  JSON content type, with `Origin` checked against `Host` when present,
  so a cross-site form cannot drive the API.
- The service runs as a dedicated system user with systemd hardening and only
  the capability needed to bind port 80.
- Router steering must exclude the cache VM itself and fail open when health
  checks fail.
- Keep the VM and router updated. A cache that serves installers is part of
  the shop supply chain and must be treated that way.

The diagnostic-log download (`GET /api/diagnostics/download`) needs the
same management token, redacts secrets from the settings it contains,
reads only the configured observation-log path and caps its output size.
State-changing management requests additionally require a custom header
and JSON body, and a matching Origin when present, so a random website
open on a LAN PC cannot drive the panel.
