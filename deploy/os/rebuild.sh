#!/bin/bash
# Turns a Raspberry Pi 5 running Raspberry Pi OS into a dedicated Rassberg node. Run on the Pi as root.
#   rebuild.sh list                                   show what would change
#   rebuild.sh apply [--retire-old] [--retire-flash]  do it (stops and disables, never deletes data)
set -uo pipefail
[ "$(id -u)" = 0 ] || { echo "run with sudo"; exit 1; }
grep -q 'Raspberry Pi 5' /proc/device-tree/model || { echo "this is not a Raspberry Pi 5"; exit 1; }
MODE=${1:-list}; shift || true
OLD=0 FLASH=0; for a in "$@"; do case $a in --retire-old) OLD=1;; --retire-flash) FLASH=1;; *) echo "unknown option $a"; exit 2;; esac; done
[ "$MODE" = apply ] || [ "$MODE" = list ] || { echo "list or apply"; exit 2; }
U=${SUDO_USER:-rok} CFG=/boot/firmware/config.txt
run() { if [ "$MODE" = apply ]; then echo "+ $*"; "$@" || echo "  (failed, continuing)"; else echo "would run: $*"; fi; }
put() { if [ "$MODE" = apply ]; then echo "+ write $1"; cat > "$1"; else echo "would write: $1"; sed 's/^/    /'; fi; }
cfg() { grep -qxF "$1" "$CFG" || if [ "$MODE" = apply ]; then echo "+ $CFG: $1"; echo "$1" >> "$CFG"; else echo "would add to $CFG: $1"; fi; }

echo "== services a terminal does not need"
for s in bluetooth hciuart ModemManager cups cups-browsed triggerhappy wayvnc; do
  systemctl is-enabled -q "$s" 2>/dev/null && run systemctl disable --now "$s"
done
if ip -4 addr show eth0 2>/dev/null | grep -q inet; then run nmcli radio wifi off; fi

echo "== kernel and storage tuned for a constantly writing database"
put /etc/sysctl.d/90-rassberg.conf <<'S'
vm.swappiness=10
vm.dirty_background_ratio=3
vm.dirty_ratio=10
vm.dirty_writeback_centisecs=1500
net.core.somaxconn=1024
S
run sysctl -q --system
run mkdir -p /etc/systemd/journald.conf.d
put /etc/systemd/journald.conf.d/rassberg.conf <<'S'
[Journal]
SystemMaxUse=100M
S
run systemctl restart systemd-journald
run systemctl enable --now fstrim.timer

echo "== hardware watchdog: a hung Pi reboots itself"
run mkdir -p /etc/systemd/system.conf.d
put /etc/systemd/system.conf.d/rassberg.conf <<'S'
[Manager]
RuntimeWatchdogSec=15
RebootWatchdogSec=2min
S

echo "== quiet fan (fixed at a low speed; Rassberg slows its search to stay cool) (used from the next reboot)"
[ -f "$CFG.before-rassberg" ] || run cp "$CFG" "$CFG.before-rassberg"
cfg "[all]"
for l in dtparam=fan_temp0=50000 dtparam=fan_temp0_speed=50 dtparam=fan_temp1=58000 dtparam=fan_temp1_speed=50 \
         dtparam=fan_temp2=65000 dtparam=fan_temp2_speed=50 dtparam=fan_temp3=72000 dtparam=fan_temp3_speed=50 \
         dtoverlay=disable-bt dtparam=cooling_fan=on; do cfg "$l"; done

echo "== automatic security updates"
run apt-get -qq update
run apt-get -y -qq install unattended-upgrades nftables
put /etc/apt/apt.conf.d/20auto-upgrades <<'S'
APT::Periodic::Update-Package-Lists "1";
APT::Periodic::Unattended-Upgrade "1";
S

echo "== firewall: only the local network and Tailscale may connect"
put /etc/nftables.conf <<'S'
#!/usr/sbin/nft -f
flush ruleset
table inet rassberg {
  set lan4 { type ipv4_addr; flags interval; elements = { 10.0.0.0/8, 172.16.0.0/12, 192.168.0.0/16, 100.64.0.0/10, 169.254.0.0/16 } }
  chain input {
    type filter hook input priority 0; policy drop;
    ct state established,related accept
    iif lo accept
    meta l4proto { icmp, ipv6-icmp } accept
    ip saddr @lan4 tcp dport { 22, 7788, 8443, 9443 } accept
    ip6 saddr { fe80::/10, fc00::/7 } tcp dport { 22, 7788, 8443, 9443 } accept
    udp dport { 68, 546, 5353, 41641 } accept
  }
}
S
run nft -c -f /etc/nftables.conf
run systemctl enable --now nftables

run loginctl enable-linger "$U"
as() { sudo -u "$U" XDG_RUNTIME_DIR="/run/user/$(id -u "$U")" systemctl --user "$@"; }
if [ $OLD = 1 ]; then
  echo "== retire the old clip cluster (files stay)"
  for s in clip-agent clip-channel clip-chat; do as cat "$s" >/dev/null 2>&1 && run sudo -u "$U" XDG_RUNTIME_DIR="/run/user/$(id -u "$U")" systemctl --user disable --now "$s"; done
fi
if [ $FLASH = 1 ]; then
  echo "== retire FLASH (its data in /var/lib/flash stays)"
  for s in flash flash-site flash-sync-serve; do systemctl cat "$s" >/dev/null 2>&1 && run systemctl disable --now "$s"; done
fi
echo; [ "$MODE" = apply ] && echo "Done. Reboot when convenient: sudo reboot" || echo "Nothing was changed. Use 'apply' to do it."
