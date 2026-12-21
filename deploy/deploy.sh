#!/bin/bash
# Installs or updates both nodes as systemd user services. No root needed; nothing outside ~/rassberg and
# ~/.config/systemd/user/rassberg.service is touched. Safe to run again: data, identity and settings are kept.
set -euo pipefail
cd "$(dirname "$0")/.."
ALPHA=${ALPHA:-192.168.1.105} BETA=${BETA:-192.168.1.237} RUSER=${RUSER:-rok} KEY=${KEY:-$HOME/.ssh/clipcluster_deploy}
SSH=(ssh -i "$KEY" -o IdentitiesOnly=yes -o BatchMode=yes -o ConnectTimeout=8)
BIN=target/aarch64-unknown-linux-gnu/release/rassberg
[ -x "$BIN" ] || { echo "run deploy/build-arm64.sh first"; exit 1; }
# A failing test stops here, before either Pi is touched.
cargo test --quiet >/dev/null 2>&1 || { echo "tests failed, nothing deployed; run cargo test"; exit 1; }
(cd model && echo "f65d0f325faadc1e121c319e2faa41170d3fa07d8c89abd48ca5358d9a223de2  model.safetensors
e67e803f624fb4d67dea1c730d06e1067e1b14d830e2c2202569e3ef0f70bb50  tokenizer.json" | sha256sum -c --quiet)
SUM=$(sha256sum "$BIN" | cut -d' ' -f1)

node() { # address role peer
  local h=$RUSER@$1 name
  echo "== $2 on $1"
  "${SSH[@]}" "$h" 'mkdir -p ~/rassberg/model ~/.config/systemd/user && chmod 700 ~/rassberg'
  tar cf - -C model model.safetensors tokenizer.json | "${SSH[@]}" "$h" 'tar xf - -C ~/rassberg/model'
  "${SSH[@]}" "$h" 'cat > ~/rassberg/rassberg.new' < "$BIN"
  "${SSH[@]}" "$h" "cd ~/rassberg && echo '$SUM  rassberg.new' | sha256sum -c --quiet && chmod 755 rassberg.new && { [ ! -f rassberg ] || cp rassberg rassberg.previous; } && mv rassberg.new rassberg"
  "${SSH[@]}" "$h" 'cat > ~/.config/systemd/user/rassberg.service' < deploy/rassberg.service
  name=$("${SSH[@]}" "$h" hostname)
  "${SSH[@]}" "$h" "[ -f ~/rassberg/rassberg.toml ] || cat > ~/rassberg/rassberg.toml" <<T
role = "$2"
bind = "0.0.0.0:9443"
peer = "https://$3:9443"
names = ["$name.local", "$name", "$1"]
# Real Binance orders stay impossible while this is false.
live_trading = false
live_max_order = 50.0
temp_pause = 74.0
threads = 3
T
}
node "$ALPHA" alpha "$BETA"
node "$BETA" beta "$ALPHA"

A=$RUSER@$ALPHA B=$RUSER@$BETA
"${SSH[@]}" "$A" 'cd ~/rassberg && { [ -f cluster.json ] || ./rassberg init --dir .; }'
if ! "${SSH[@]}" "$B" '[ -f ~/rassberg/cluster.json ]'; then
  "${SSH[@]}" "$A" '~/rassberg/rassberg export-cluster --dir ~/rassberg' | "${SSH[@]}" "$B" '~/rassberg/rassberg import-cluster --dir ~/rassberg'
fi
if ! "${SSH[@]}" "$A" '[ -f ~/rassberg/rassberg.db ]'; then
  umask 077
  PW=$(head -c 12 /dev/urandom | base64 | tr '+/' 'xy')
  printf 'Rassberg\nhttps://%s:9443\nhttps://%s:9443 (standby)\npassword: %s\nChange it under Accounts, then delete this file.\n' "$ALPHA" "$BETA" "$PW" > "$HOME/rassberg-login.txt"
  printf %s "$PW" | "${SSH[@]}" "$A" '~/rassberg/rassberg set-password --dir ~/rassberg'
  echo "first password written to ~/rassberg-login.txt"
fi
for h in "$A" "$B"; do "${SSH[@]}" "$h" 'systemctl --user daemon-reload && systemctl --user enable -q rassberg && systemctl --user restart rassberg'; done
sleep 6
for ip in "$ALPHA" "$BETA"; do printf '%s ' "$ip"; curl -sk -m 8 "https://$ip:9443/healthz" || echo "no answer"; echo; done
