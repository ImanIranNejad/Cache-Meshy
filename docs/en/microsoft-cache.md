# Microsoft cache modes

## Explicit proxy mode

A test PC can be pointed at the VM as an HTTP proxy. Cache-Meshy accepts
absolute-form requests such as `GET http://host/path` and origin-form requests
with a `Host` header. This is useful for phase 0 and controlled tests. It is
not the final zero-setup shop mode.

## Transparent mode

In the intended shop design, customer PCs have no proxy setting. A capable
router steers only TCP/80 traffic destined for allowlisted Microsoft hosts to
the cache VM. HTTPS, general DNS and all other traffic stay untouched.

The cache stores complete `200` GET responses and `206` Range chunks
(Delivery Optimization downloads Windows updates as many chunks) from
allowlisted hosts. Chunks land in a sparse object keyed by the canonical
file identity: delivery host variants (`dl.*`, `tlu.dl.*`,
`msedge.b.tlu.dl.*`) collapse to one host and signed query values
(including `P1`–`P4`) are excluded from the cache key and redacted in
logs and metadata. A later request whose range is fully covered —
whatever its boundaries, host variant, or signed query — is served from
disk with `X-Cache: HIT`; stored chunks log `MISS-STORED`. When coverage
completes, the object becomes a normal complete object. Complete objects
stored by versions before 0.4.1 are found through a legacy-key index and
rekeyed on first use, so existing cache content keeps serving.

Simultaneous requests for the same object/range are coalesced: one fill
downloads upstream and followers wait, then read from cache. Distinct
ranges download in parallel.

## Integrity

Objects live under `cache_dir/objects/<shard>/<key>.bin` with a `<key>.json`
metadata sidecar; downloads land in `cache_dir/tmp/*.part` first. A complete
download is SHA-256 hashed before commit and the digest is stored in the
metadata. Every HIT re-verifies SHA-256 before serving: the whole object for
complete objects, the covering intervals for partial ones. A mismatch
quarantines a complete object under `cache_dir/quarantine/` (or drops the
corrupt intervals of a partial one) and refetches upstream, so corrupt
bytes are never served. Partial objects count toward quota and disk
usage by covered bytes; the inventory shows their coverage. Legacy objects without a digest are hashed and backfilled on first
use. Windows also verifies signed update/driver packages itself.

## Limits

- GET and HEAD only; request bodies and CONNECT/HTTPS interception are rejected.
- A Range miss whose response has no valid `Content-Range` total is
  forwarded, not stored.
- Upstream redirects are forwarded with their `Location` header and are
  never stored; the client then requests the target directly.
- Chunked or encoded responses can pass through but are not stored.
- Windows Update metadata and many Microsoft services use HTTPS and are not
  intercepted. Only eligible HTTP payloads can be cached.
- Real shop behavior still needs phase-0 validation.
