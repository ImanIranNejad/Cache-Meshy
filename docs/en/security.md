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
  The read-only panel reveals traffic metadata; never expose it to the
  internet or an untrusted customer network. Optional `management_token`
  protects the panel/API/software downloads, while `/healthz` stays open.
- The service runs as a dedicated system user with systemd hardening and only
  the capability needed to bind port 80.
- Router steering must exclude the cache VM itself and fail open when health
  checks fail.
- Keep the VM and router updated. A cache that serves installers is part of
  the shop supply chain and must be treated that way.
