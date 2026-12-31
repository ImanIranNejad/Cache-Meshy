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

The cache stores only complete `200` GET responses with a known
`Content-Length` from allowlisted hosts. Signed query values are excluded
from the cache key and redacted in logs. A later request for the same object,
including a Range request, is served from disk with `X-Cache: HIT`.

Simultaneous requests for the same complete object are coalesced: one fill
downloads upstream and followers wait, then read the completed object.
Streaming from a partially filled object is not implemented yet.

## Integrity

Objects live under `cache_dir/objects/<shard>/<key>.bin` with a `<key>.json`
metadata sidecar; downloads land in `cache_dir/tmp/*.part` first. A complete
download is SHA-256 hashed before commit and the digest is stored in the
metadata. Every HIT re-verifies length and SHA-256 of the whole object before
serving (Range included); a mismatch quarantines the object under
`cache_dir/quarantine/` and refetches upstream, so corrupt bytes are never
served. Legacy objects without a digest are hashed and backfilled on first
use. Windows also verifies signed update/driver packages itself.

## Limits

- GET and HEAD only; request bodies and CONNECT/HTTPS interception are rejected.
- Partial Range misses are forwarded, not stored as partial objects.
- Upstream redirects are forwarded with their `Location` header and are
  never stored; the client then requests the target directly.
- Chunked or encoded responses can pass through but are not stored.
- Windows Update metadata and many Microsoft services use HTTPS and are not
  intercepted. Only eligible HTTP payloads can be cached.
- Real shop behavior still needs phase-0 validation.
