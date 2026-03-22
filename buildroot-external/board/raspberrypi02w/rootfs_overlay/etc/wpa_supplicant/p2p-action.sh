#!/bin/sh
# WPA supplicant action script for WiFi Direct P2P events.
# Called by: wpa_cli -i wlan0 -a /etc/wpa_supplicant/p2p-action.sh -B
#
# When a phone taps "Connect" in WiFi Direct settings, it sends a
# P2P Provision Discovery PBC request. The GO must respond with wps_pbc
# on the P2P group interface to complete the WPS handshake.

P2P_STATE="/tmp/p2p-group-iface"
LOGFILE="/tmp/p2p-events.log"

log() {
    echo "$(date '+%H:%M:%S') p2p-action: $*" >> "$LOGFILE"
    echo "p2p-action: $*"
}

get_p2p_iface() {
    if [ -f "$P2P_STATE" ]; then
        cat "$P2P_STATE"
    else
        ip -o link show 2>/dev/null | grep -o 'p2p-[^ :@]*' | head -1
    fi
}

# $1 = interface, $2 = event string
IFACE="$1"
EVENT="$2"

case "$EVENT" in
    P2P-PROV-DISC-PBC-REQ*)
        # Phone requested PBC connection — auto-accept
        MAC=$(echo "$EVENT" | awk '{print $2}')
        log "PBC request from $MAC on $IFACE"
        P2P_IF=$(get_p2p_iface)
        if [ -n "$P2P_IF" ]; then
            wpa_cli -i "$P2P_IF" wps_pbc
            log "WPS PBC authorized on $P2P_IF"
        else
            log "ERROR: no P2P group interface found, cannot accept PBC"
        fi
        ;;
    P2P-PROV-DISC-SHOW-PIN*)
        # Phone wants PIN — respond with PBC instead
        MAC=$(echo "$EVENT" | awk '{print $2}')
        log "PIN request from $MAC — responding with PBC"
        P2P_IF=$(get_p2p_iface)
        if [ -n "$P2P_IF" ]; then
            wpa_cli -i "$P2P_IF" wps_pbc
            log "WPS PBC authorized (override PIN) on $P2P_IF"
        fi
        ;;
    P2P-PROV-DISC-PBC-RESP*)
        log "PBC response received: $EVENT"
        ;;
    AP-STA-CONNECTED*)
        MAC=$(echo "$EVENT" | awk '{print $2}')
        log "Client connected: $MAC on $IFACE"
        ;;
    AP-STA-DISCONNECTED*)
        MAC=$(echo "$EVENT" | awk '{print $2}')
        log "Client disconnected: $MAC on $IFACE"
        ;;
    P2P-GROUP-STARTED*)
        log "P2P group started: $EVENT"
        # Auto-activate WPS PBC on new group
        sleep 1
        P2P_IF=$(get_p2p_iface)
        if [ -n "$P2P_IF" ]; then
            wpa_cli -i "$P2P_IF" wps_pbc
            log "Initial WPS PBC activated on $P2P_IF"
        fi
        ;;
    P2P-GROUP-REMOVED*)
        log "P2P group removed: $EVENT"
        ;;
    WPS-SUCCESS*)
        log "WPS handshake succeeded on $IFACE"
        ;;
    WPS-FAIL*)
        log "WPS handshake failed: $EVENT"
        ;;
    WPS-TIMEOUT*)
        log "WPS timeout — re-activating PBC"
        P2P_IF=$(get_p2p_iface)
        if [ -n "$P2P_IF" ]; then
            wpa_cli -i "$P2P_IF" wps_pbc
            log "WPS PBC re-activated on $P2P_IF"
        fi
        ;;
esac
