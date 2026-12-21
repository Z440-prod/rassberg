#!/bin/bash
# Pulls FLASH and Rassberg data from both Pis to this computer and checks that every database opens.
set -euo pipefail
KEY=${KEY:-$HOME/.ssh/clipcluster_deploy}; SSH=(ssh -i "$KEY" -o IdentitiesOnly=yes -o BatchMode=yes)
OUT=$HOME/Backups/rassberg/$(date +%Y%m%d-%H%M); umask 077; mkdir -p "$OUT"
for h in "${@:-192.168.1.105 192.168.1.237}"; do for ip in $h; do
  n=$("${SSH[@]}" "rok@$ip" hostname); mkdir -p "$OUT/$n"; echo "== $n"
  # Live databases are copied through SQLite's own snapshot command, not file by file.
  "${SSH[@]}" "rok@$ip" 'T=$(mktemp -d); trap "rm -rf $T" EXIT
    python3 - "$T" <<"P"
import glob,os,sqlite3,sys
for p in glob.glob("/var/lib/flash/*.db")+[os.path.expanduser("~/rassberg/rassberg.db")]:
    if os.path.exists(p):
        s=sqlite3.connect(f"file:{p}?mode=ro",uri=True); d=sqlite3.connect(os.path.join(sys.argv[1],os.path.basename(p))); s.backup(d); d.close(); s.close()
P
    cp ~/rassberg/cluster.json ~/rassberg/rassberg.toml "$T"/ 2>/dev/null; cp -r /var/lib/flash/reports /var/lib/flash/health.json "$T"/ 2>/dev/null; tar cf - -C "$T" .' | tar xf - -C "$OUT/$n"
  for d in "$OUT/$n"/*.db; do printf '%s: ' "$(basename "$d")"; sqlite3 "$d" 'pragma integrity_check' | head -1; done
done; done
(cd "$OUT" && find . -type f ! -name SHA256SUMS -exec sha256sum {} + > SHA256SUMS); du -sh "$OUT"
