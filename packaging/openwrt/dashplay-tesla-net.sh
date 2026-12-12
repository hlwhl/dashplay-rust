#!/bin/sh
# Safe helper to switch ZTE F50 Wi-Fi/LAN into Tesla-compatible mode (100.96.0.1/24, CN, 5GHz ch 149)
# Usage:
#   dashplay-tesla-net.sh apply   # Switch to Tesla-compatible CGNAT subnet + CN ch 149 (backs up current UCI)
#   dashplay-tesla-net.sh revert  # Restore original LAN IP & wireless config

BACKUP_DIR=/opt/dashplay-rust/state/net-backup

case "$1" in
  apply)
    mkdir -p "$BACKUP_DIR"
    if [ ! -f "$BACKUP_DIR/lan_ip" ]; then
      uci -q get network.lan.ipaddr > "$BACKUP_DIR/lan_ip"
      uci -q get wireless.radio0.country > "$BACKUP_DIR/country"
      uci -q get wireless.radio0.channel > "$BACKUP_DIR/channel"
      uci -q get wireless.radio0.channels > "$BACKUP_DIR/channels"
    fi
    uci set network.lan.ipaddr='100.96.0.1'
    uci set network.lan.netmask='255.255.255.0'
    uci set wireless.radio0.country='CN'
    uci set wireless.radio0.channel='149'
    uci set wireless.radio0.channels='149 153 157 161 165'
    uci set dhcp.@dnsmasq[0].rebind_protection='0'
    uci add_list dhcp.@dnsmasq[0].address='/dashplay.lan/100.96.0.1'
    uci commit network
    uci commit wireless
    uci commit dhcp
    /etc/init.d/dnsmasq restart
    wifi reload
    /etc/init.d/network reload
    echo "Tesla mode applied: LAN=100.96.0.1/24, 5GHz=CN ch149, dashplay.lan->100.96.0.1"
    ;;
  revert)
    if [ ! -f "$BACKUP_DIR/lan_ip" ]; then
      echo "No backup found in $BACKUP_DIR"
      exit 1
    fi
    uci set network.lan.ipaddr="$(cat "$BACKUP_DIR/lan_ip")"
    uci set wireless.radio0.country="$(cat "$BACKUP_DIR/country")"
    uci set wireless.radio0.channel="$(cat "$BACKUP_DIR/channel")"
    uci set wireless.radio0.channels="$(cat "$BACKUP_DIR/channels")"
    uci commit network
    uci commit wireless
    wifi reload
    /etc/init.d/network reload
    echo "Original F50 network settings restored."
    ;;
  *)
    echo "Usage: $0 {apply|revert}"
    exit 1
    ;;
esac
