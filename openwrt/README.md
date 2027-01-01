# MeshyGate — Cache-Meshy for OpenWrt

MeshyGate steers Microsoft download traffic (TCP/80) from your LAN to a
Cache-Meshy server, with a LuCI page (Services → Cache-Meshy), health-check
fail-open, and no DNS takeover: DNS answers are unchanged and only populate
an nftables set; fw4 DNAT/SNAT does the steering, exactly like the proven
manual setup.

Packages (script-only, `PKGARCH=all`): `cache-meshy-router` (UCI config,
procd service, rpcd backend) and `luci-app-cache-meshy` (LuCI JS view).

One-line install on the router:

```sh
wget -qO- https://raw.githubusercontent.com/ImanIranNejad/Cache-Meshy/main/openwrt/install-openwrt.sh | sh
```

See `docs/en/openwrt.md` / `docs/fa/openwrt.md` in the repository root.
Honest limit: the `.apk`/`.ipk` SDK package build is provided as Makefiles
and has not been verified on a device yet; the script install above is the
primary, tested-by-design path.
