#!/bin/sh
# Non-invasive Tesla VIP + DNS + 443 port-mapping helper for ZTE F50 (OpenWrt 25.12).
# Keeps the primary LAN subnet (e.g. 192.168.77.1/24) and LuCI (port 80/443) 100% untouched!
#
# Usage:
#   dashplay-tesla-net apply        # Attach 100.96.0.2/32 VIP on br-lan, map :443->:18443 & :80->:18080, set dashplay.lan DNS
#   dashplay-tesla-net revert       # Remove VIP and nftables table
#   dashplay-tesla-net wifi-cn      # Optional: switch 5GHz Wi-Fi to CN ch 149 (required by CN Teslas)
#   dashplay-tesla-net wifi-revert  # Restore original Wi-Fi country/channel

VIP="100.96.0.2"
BACKUP_DIR="/opt/dashplay-rust/state/net-backup"

apply_vip() {
  # 1. Attach CGNAT secondary VIP on br-lan (Tesla browser allows 100.64.0.0/10 even when primary LAN is 192.168.x.x)
  ip addr replace "${VIP}/32" dev br-lan 2>/dev/null || true

  # 2. Isolated nftables NAT rules redirecting VIP :443 -> :18443 and :80 -> :18080 (zero conflict with uhttpd/LuCI)
  nft delete table ip dashplay_vip 2>/dev/null || true
  nft -f - <<EOF
table ip dashplay_vip {
    chain prerouting {
        type nat hook prerouting priority dstnat - 5; policy accept;
        ip daddr ${VIP} tcp dport 443 redirect to :18443
        ip daddr ${VIP} tcp dport 80 redirect to :18080
    }
    chain output {
        type nat hook output priority -100; policy accept;
        ip daddr ${VIP} tcp dport 443 redirect to :18443
        ip daddr ${VIP} tcp dport 80 redirect to :18080
    }
}
EOF

  # 3. Map dashplay.lan -> VIP in dnsmasq without disabling global rebind protection
  uci -q del_list dhcp.@dnsmasq[0].rebind_domain='dashplay.lan'
  uci add_list dhcp.@dnsmasq[0].rebind_domain='dashplay.lan'
  uci -q del_list dhcp.@dnsmasq[0].address="/dashplay.lan/${VIP}"
  uci add_list dhcp.@dnsmasq[0].address="/dashplay.lan/${VIP}"
  uci commit dhcp
  /etc/init.d/dnsmasq reload 2>/dev/null || /etc/init.d/dnsmasq restart 2>/dev/null || true

  echo "Tesla VIP active: ${VIP}:443 -> :18443, ${VIP}:80 -> :18080 (primary LAN untouched)"
}

revert_vip() {
  nft delete table ip dashplay_vip 2>/dev/null || true
  ip addr del "${VIP}/32" dev br-lan 2>/dev/null || true
  echo "Tesla VIP ${VIP} removed."
}

apply_wifi_cn() {
  mkdir -p "$BACKUP_DIR"
  if [ ! -f "$BACKUP_DIR/country" ]; then
    uci -q get wireless.radio0.country > "$BACKUP_DIR/country"
    uci -q get wireless.radio0.channel > "$BACKUP_DIR/channel"
    uci -q get wireless.radio0.channels > "$BACKUP_DIR/channels"
  fi
  uci set wireless.radio0.country='CN'
  uci set wireless.radio0.channel='149'
  uci set wireless.radio0.channels='149 153 157 161 165'
  uci commit wireless
  wifi reload
  echo "5GHz Wi-Fi switched to CN channel 149 (backup saved in $BACKUP_DIR)."
}

revert_wifi() {
  if [ ! -f "$BACKUP_DIR/country" ]; then
    echo "No Wi-Fi backup found in $BACKUP_DIR"
    exit 1
  fi
  uci set wireless.radio0.country="$(cat "$BACKUP_DIR/country")"
  uci set wireless.radio0.channel="$(cat "$BACKUP_DIR/channel")"
  uci set wireless.radio0.channels="$(cat "$BACKUP_DIR/channels")"
  uci commit wireless
  wifi reload
  echo "Original 5GHz Wi-Fi settings restored."
}

case "$1" in
  apply) apply_vip ;;
  revert) revert_vip ;;
  wifi-cn) apply_wifi_cn ;;
  wifi-revert) revert_wifi ;;
  *)
    echo "Usage: $0 {apply|revert|wifi-cn|wifi-revert}"
    exit 1
    ;;
esac
