#!/bin/sh
# MeshyGate one-line install for OpenWrt (25.12 apk / 24.10 opkg).
#   wget -qO- https://raw.githubusercontent.com/ImanIranNejad/Cache-Meshy/main/openwrt/install-openwrt.sh | sh
# Optional: CACHE_IP=192.168.1.118 sh install-openwrt.sh
set -e
BASE="https://raw.githubusercontent.com/ImanIranNejad/Cache-Meshy/main/openwrt"
echo "MeshyGate installer"
if command -v apk >/dev/null 2>&1; then
	apk update
	apk add dnsmasq-full wget-ssl ca-certificates || apk add dnsmasq-full
elif command -v opkg >/dev/null 2>&1; then
	opkg update
	opkg install dnsmasq-full wget-ssl ca-certificates || opkg install dnsmasq-full
fi
tmp=$(mktemp -d); cd "$tmp"
for f in \
	cache-meshy-router/files/etc/config/cache-meshy \
	cache-meshy-router/files/etc/init.d/cache-meshy \
	cache-meshy-router/files/usr/libexec/cache-meshy/apply \
	cache-meshy-router/files/usr/libexec/cache-meshy/healthcheck \
	cache-meshy-router/files/usr/libexec/cache-meshy/common.sh \
	cache-meshy-router/files/usr/libexec/rpcd/cache-meshy \
	luci-app-cache-meshy/htdocs/luci-static/resources/view/cache-meshy/settings.js \
	luci-app-cache-meshy/root/usr/share/luci/menu.d/luci-app-cache-meshy.json \
	luci-app-cache-meshy/root/usr/share/rpcd/acl.d/luci-app-cache-meshy.json
do
	mkdir -p "$(dirname "$f")"
	wget -q -O "$f" "$BASE/$f" || { echo "download failed: $f"; exit 1; }
done
[ -f /etc/config/cache-meshy ] || cp cache-meshy-router/files/etc/config/cache-meshy /etc/config/cache-meshy
cp cache-meshy-router/files/etc/init.d/cache-meshy /etc/init.d/cache-meshy
mkdir -p /usr/libexec/cache-meshy /usr/libexec/rpcd /www/luci-static/resources/view/cache-meshy /usr/share/luci/menu.d /usr/share/rpcd/acl.d
cp cache-meshy-router/files/usr/libexec/cache-meshy/* /usr/libexec/cache-meshy/
cp cache-meshy-router/files/usr/libexec/rpcd/cache-meshy /usr/libexec/rpcd/cache-meshy
cp luci-app-cache-meshy/htdocs/luci-static/resources/view/cache-meshy/settings.js /www/luci-static/resources/view/cache-meshy/
cp luci-app-cache-meshy/root/usr/share/luci/menu.d/luci-app-cache-meshy.json /usr/share/luci/menu.d/
cp luci-app-cache-meshy/root/usr/share/rpcd/acl.d/luci-app-cache-meshy.json /usr/share/rpcd/acl.d/
chmod +x /etc/init.d/cache-meshy /usr/libexec/cache-meshy/apply /usr/libexec/cache-meshy/healthcheck /usr/libexec/rpcd/cache-meshy
mkdir -p /etc/cache-meshy; chmod 700 /etc/cache-meshy
if [ -n "$CACHE_IP" ]; then uci set cache-meshy.main.cache_ip="$CACHE_IP"; uci commit cache-meshy; fi
/etc/init.d/cache-meshy enable
/etc/init.d/rpcd restart
rm -rf /tmp/luci-indexcache* 2>/dev/null || true
echo "MeshyGate installed. Open LuCI -> Services -> Cache-Meshy, set the cache IP, enable steering."
echo "Uninstall: /etc/init.d/cache-meshy stop; /etc/init.d/cache-meshy disable; rm -rf /usr/libexec/cache-meshy /usr/libexec/rpcd/cache-meshy /www/luci-static/resources/view/cache-meshy /usr/share/luci/menu.d/luci-app-cache-meshy.json /usr/share/rpcd/acl.d/luci-app-cache-meshy.json /etc/nftables.d/30-cache-meshy.nft /etc/dnsmasq.d/cache-meshy.conf"
