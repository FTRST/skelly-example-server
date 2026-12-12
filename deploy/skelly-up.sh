#!/bin/bash
# Boot-time bring-up for the Pi: radio, Wi-Fi, services, and (if bonded) the box.
# Runs as root from skelly-up.service. Everything is logged to /var/log/skelly-up.log.
set -u
LOG=/var/log/skelly-up.log
exec >>"$LOG" 2>&1
echo "=== skelly-up $(date)"

# --- Bluetooth: unblock rfkill and power the onboard dual-mode radio ---
RF="$(command -v rfkill || echo /usr/sbin/rfkill)"
if [ -x "$RF" ]; then "$RF" unblock bluetooth || true; fi
bluetoothctl power on || true

# --- Wi-Fi: enable the radio and join the first available configured network ---
nmcli radio wifi on || true
CONF=/etc/skelly-wifi.conf
if [ -f "$CONF" ]; then
  while IFS='|' read -r ssid psk; do
    [ -n "$ssid" ] || continue
    case "$ssid" in \#*) continue ;; esac
    if ! nmcli -t -f NAME connection show | grep -Fxq "$ssid"; then
      nmcli connection add type wifi con-name "$ssid" ssid "$ssid" \
        wifi-sec.key-mgmt wpa-psk wifi-sec.psk "$psk" autoconnect yes || true
    fi
    if nmcli connection up "$ssid" >/dev/null 2>&1; then
      echo "wifi joined: $ssid"
      break
    fi
  done <"$CONF"
fi

# Fallback: try any existing autoconnect Wi-Fi profile.
if ! ip -4 addr show wlan0 2>/dev/null | grep -q 'inet '; then
  for c in $(nmcli -t -f NAME,TYPE,AUTOCONNECT connection show | awk -F: '$2=="wifi" && $3=="yes" {print $1}'); do
    nmcli connection up "$c" >/dev/null 2>&1 && break
  done
fi

# Give DHCP up to 60 s to land an address.
for _ in $(seq 1 30); do
  ip -4 addr show wlan0 2>/dev/null | grep -q 'inet ' && break
  sleep 2
done

# --- Services: they are enabled at boot; restart so they see the fresh network ---
systemctl restart skelly-backend.service || true
systemctl restart skelly-web.service || true

# --- Optional auto-attach: only if the box is bonded and currently advertising ---
if bluetoothctl info E8:70:07:EA:CE:87 2>/dev/null | grep -q 'Paired: yes'; then
  if curl -s -m 8 http://127.0.0.1:3102/scan 2>/dev/null | grep -q 'Animated Skelly'; then
    curl -s -m 70 -X POST -H 'Content-Type: application/json' \
      -d '{"fresh_pair":false}' http://127.0.0.1:3102/setup >/dev/null 2>&1 || true
  fi
fi

echo "wifi ip: $(ip -4 addr show wlan0 2>/dev/null | awk '/inet /{print $2}')"
echo "status: $(curl -s -m 8 http://127.0.0.1:3102/status 2>/dev/null | head -c 400)"
echo "=== skelly-up done"
