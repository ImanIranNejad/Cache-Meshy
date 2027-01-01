# Shared helpers. Sourced, not executed.
CM_STATE=/tmp/cache-meshy.state
cm_cfg() { uci -q get "cache-meshy.main.$1" || echo "$2"; }
cm_domains() { uci -q get cache-meshy.main.domain 2>/dev/null || echo "windowsupdate.com delivery.mp.microsoft.com"; }
cm_valid_ip() { case "$1" in *[!0-9.]*) return 1;; esac; echo "$1" | awk -F. 'NF==4{for(i=1;i<=4;i++)if($i<0||$i>255)exit 1;exit 0}{exit 1}'; }
cm_valid_domain() { case "$1" in *[!a-zA-Z0-9.-]*|.*|*..*|*-.*|*.-*) return 1;; *.*) return 0;; *) return 1;; esac; }
cm_lan_ip() { uci -q get network.lan.ipaddr | cut -d/ -f1; }
cm_healthy() { # cache_ip panel_port
	wget -q -T 3 -O /dev/null "http://$1:$2/healthz" 2>/dev/null
}
cm_state_get() { [ -f "$CM_STATE" ] && sed -n "s/^$1=//p" "$CM_STATE" | head -1; }
cm_state_set() { # key value
	touch "$CM_STATE"; grep -v "^$1=" "$CM_STATE" > "$CM_STATE.tmp" 2>/dev/null; echo "$1=$2" >> "$CM_STATE.tmp"; mv "$CM_STATE.tmp" "$CM_STATE"
}

CM_VERSION=0.7.1
# JSON array of LAN clients: DHCP leases merged with per-client steering
# counters from the nft dynamic set. Bounded to 64 clients.
cm_clients_json() {
	counters=$(nft list set inet fw4 cache_meshy_clients 2>/dev/null)
	printf '['; first=1; count=0
	while read -r expiry mac ip host rest; do
		[ -n "$ip" ] || continue
		[ $count -lt 64 ] || break
		count=$((count+1))
		line=$(echo "$counters" | grep -o "$ip counter packets [0-9]* bytes [0-9]*" | head -1)
		pkts=$(echo "$line" | awk '{print $4}'); byts=$(echo "$line" | awk '{print $6}')
		[ $first = 1 ] || printf ','; first=0
		printf '{"ip":"%s","mac":"%s","hostname":"%s","steered_packets":%s,"steered_bytes":%s}' \
			"$ip" "$mac" "$(echo "$host" | tr -d '"\\' | cut -c1-64)" "${pkts:-0}" "${byts:-0}"
	done < /tmp/dhcp.leases 2>/dev/null
	printf ']'
}
