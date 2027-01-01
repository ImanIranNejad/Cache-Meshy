# MeshyGate: Cache-Meshy on OpenWrt (zero setup)

MeshyGate is the OpenWrt companion app. It steers Microsoft download
traffic (TCP/80) from your LAN to the Cache-Meshy server and gives you a
LuCI page at **Services -> Cache-Meshy**. DNS is never taken over: answers
stay unchanged and only populate an nftables set; fw4 DNAT/SNAT steers the
traffic, the same proven model as the manual router setup. If the cache
server goes down, steering is removed automatically (fail-open) and clients
download directly from the internet until it is back.

## From zero

1. Install the cache server on a Linux VM (one line):

   ```bash
   curl -fsSL https://raw.githubusercontent.com/ImanIranNejad/Cache-Meshy/main/install.sh | sudo bash
   ```

   Give the VM a fixed IP (for example `192.168.1.118`) and finish the
   panel setup wizard.

2. Install MeshyGate on the OpenWrt router (one line, SSH):

   ```sh
   wget -qO- https://raw.githubusercontent.com/ImanIranNejad/Cache-Meshy/main/openwrt/install-openwrt.sh | sh
   ```

   Works on OpenWrt 25.12 (`apk`) and 24.10 (`opkg`); it installs
   `dnsmasq-full` (needed for nftset) and the LuCI page. To preset the
   cache IP: `CACHE_IP=192.168.1.118 sh install-openwrt.sh` after
   downloading the script.

3. Open LuCI -> Services -> Cache-Meshy: set the cache server IP, keep the
   default domains (`windowsupdate.com`, `delivery.mp.microsoft.com`),
   press **Test cache connection**, then enable steering and Save & Apply.

4. Verify: run Windows Update on one PC (first fill shows `MISS-STORED` in
   the Cache-Meshy panel), then on a second PC (should show `HIT`).

## LuCI settings

Enable/disable steering, cache IP and ports, steered domains, health-check
interval, failures before fail-open, fail-open toggle, live status
(healthy, steering state, known Microsoft IPs, steered bytes), LAN client
list from DHCP leases, test-connection and restart buttons. Persian
translations ship in `openwrt/luci-app-cache-meshy/po/fa/`.

## Optional heartbeat

If the panel has a management token, put it on the router in
`/etc/cache-meshy/token` (mode `0600`, never in UCI or the browser).
MeshyGate then reports router IP, health, steering state, hostname,
version, uptime and the LAN systems (DHCP hostname/IP/MAC plus
per-client steered packets/bytes from an nft counter set, at most 64
clients) to `POST /api/router/heartbeat`. The panel Server view lists
the systems with steered traffic, last report and last cache activity.
Attribution note: steered requests appear in the activity log under
the router IP (SNAT return path), so per-system share comes from the
router counters, not the log.

## Rollback / uninstall

Disable steering in LuCI (or `/etc/init.d/cache-meshy stop`) and traffic
goes direct again. Full removal commands are printed by the installer.

## Troubleshooting

- No steering: clients must use the router for DNS and gateway; manual DNS
  or DNS-over-HTTPS bypasses the set. Check the LuCI status set size.
- `dnsmasq-full` conflicts with stock `dnsmasq`: let the installer swap it.
- Cache unreachable: check the cache VM IP, panel `http://<cache-ip>:8080/`
  and `/healthz`; fail-open keeps downloads working meanwhile.
- IPv6: steering is IPv4; on IPv6 networks clients may bypass. The cache
  server has an IPv4-only option for networks without IPv6 internet.

Honest limit: script packages (`cache-meshy-router`,
`luci-app-cache-meshy`, `PKGARCH=all`) and SDK Makefiles are included, but
a built `.apk`/`.ipk` has not been verified on a device yet; the one-line
script install is the primary path.
