# Router guide

> Router commands below are examples to adapt, not copy-paste production
> rules. They have not been live-tested on the shop network. Back up the router
> config first and test with one PC.

## Current starting point: ADSL modem as DHCP server

What works now:

- Install Cache-Meshy on a VM and give it a DHCP reservation, or a fixed IP
  outside the modem DHCP pool. Do not guess which modem is DHCP; check the
  modem that actually hands out leases.
- Software-repository downloads from `http://<cache-vm>:8080/software/...`.
- Health/status from the LAN.
- Explicit HTTP proxy tests from one PC.
- Phase-0 observation logs in explicit proxy mode.

What a basic ADSL modem usually cannot do safely:

- Build a destination address-list from Microsoft DNS answers.
- Steer only TCP/80 to selected Microsoft destinations.
- Exclude the cache VM from its own steering rule.
- Put the cache on a separate subnet/VLAN with a correct NAT return path.
- Health-check the cache and fail open automatically.

Do not promise transparent Microsoft caching on the modem alone. Do not change
the modem DNS to Cache-Meshy; Cache-Meshy is not a DNS server.

## Required transparent design

1. Clients use the router for DNS so the router can learn Microsoft
   destination addresses. Manual DNS and DNS-over-HTTPS can bypass steering.
2. Only TCP/80 to allowlisted Microsoft destinations is steered to the cache.
3. Traffic originating from the cache VM is excluded, or it will loop.
4. The cache sits on a separate subnet/VLAN, or another proven return-path
   design is used. Simple DNAT to a cache IP on the same client subnet can
   break replies because the client expects the Microsoft source IP.
5. IPv6 must be handled or disabled for the relevant clients; otherwise
   dual-stack clients may bypass IPv4 steering.
6. A health check disables steering when Cache-Meshy is down. In-progress
   downloads may break once and reconnect directly.
7. Management TCP 8080 stays LAN-only and preferably admin-only.

## OpenWrt on an old PC: concept

OpenWrt can use dnsmasq `nftset` to place resolved Microsoft addresses into an
nftables set, then a dstnat rule redirects TCP/80 for that set to the cache
subnet. Exact syntax depends on the OpenWrt release and firewall layout.

Conceptual pieces to adapt:

```text
# dnsmasq: populate an nftables set for selected domains
nftset=/windowsupdate.com/4#inet#fw4#cache_dst
nftset=/delivery.mp.microsoft.com/4#inet#fw4#cache_dst

# nftables/firewall: redirect only TCP/80, excluding the cache itself
# tcp dport 80, ip daddr @cache_dst, ip saddr != <cache-ip>
# -> dnat to <cache-ip>:80
```

Verify the generated rules with `nft list ruleset`, test one client, and add a
health-check script that removes/disables only the steering rule when
`http://<cache-ip>:8080/healthz` fails.

## MikroTik RouterOS: concept

RouterOS 7 can add DNS answers for selected names to a firewall address-list.
Example shape, to adapt:

```routeros
/ip dns static
add name=windowsupdate.com type=FWD match-subdomain=yes address-list=cache-dst
add name=delivery.mp.microsoft.com type=FWD match-subdomain=yes address-list=cache-dst

/ip firewall nat
add chain=dstnat protocol=tcp dst-port=80 dst-address-list=cache-dst \
    src-address=!10.20.0.2 action=dst-nat to-addresses=10.20.0.2 to-ports=80 \
    comment="Cache-Meshy Microsoft HTTP"
```

Replace `10.20.0.2` with the cache address on its separate subnet. Clients
must use the MikroTik as DNS. Add Netwatch or an equivalent health check that
disables only this NAT rule when the cache health endpoint fails, and enables
it again after recovery.

## Verification

1. General websites, DNS and HTTPS work with steering enabled.
2. First Windows Update/driver download logs `MISS` or `MISS-STORED`.
3. A second PC downloading the same payload logs `HIT` and is visibly faster.
4. Stopping Cache-Meshy makes new downloads go direct after fail-open.
5. Card reader, shop PCs and guest Wi-Fi are unaffected.

## Rollback

Disable/remove only the steering NAT rule and address-list population. Leave
client DNS and gateway settings as they were. Cache-Meshy can keep running for
the software repository, or stop it with `sudo systemctl stop cache-meshy`.
