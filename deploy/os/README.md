# Rebuilding the operating system

Rassberg already runs on the current system without root. This kit is for turning both Pis into dedicated terminals.
Route A was applied to both nodes on 2026-12-21, together with all pending package updates.
Do one Pi at a time: the other one keeps the terminal running and holds a full copy of the data.

## Route A: strip and tune in place (about 10 minutes per Pi, keeps the card in)

    scp -i ~/.ssh/clipcluster_deploy rebuild.sh rok@192.168.1.237:
    ssh -t -i ~/.ssh/clipcluster_deploy rok@192.168.1.237 'sudo bash rebuild.sh list'     # changes nothing
    ssh -t -i ~/.ssh/clipcluster_deploy rok@192.168.1.237 'sudo bash rebuild.sh apply'

Add `--retire-old` to also stop the old clip-cluster services, and `--retire-flash` to stop FLASH. Retiring stops and
disables services; it deletes nothing.

## Route B: fresh image from zero (needs the SD card in this computer)

**This erases the card.** FLASH data on that Pi (about 600 MB each) exists nowhere else unless you back it up:

    ./backup.sh            # copies FLASH and Rassberg data from both Pis to ~/Backups/rassberg and verifies it

1. Write *Raspberry Pi OS Lite (64-bit)* with Raspberry Pi Imager. In its settings use the same hostname
   (`clip-scout` or `clip-pulse`), user `rok`, and paste the public key of `clipcluster_deploy`.
2. Boot, then on that Pi: `sudo loginctl enable-linger rok`
3. Run Route A's `rebuild.sh apply`, then `deploy/deploy.sh` from this repository.
4. Rebuild pulse first. If you rebuild scout, copy `cluster.json` from pulse to scout's `~/rassberg/` before
   `deploy.sh`. It holds the shared key; without it the nodes cannot talk or read your stored account keys.
   The data then flows back by itself.

## Hardware that would make a real difference

- An NVMe drive for clip-scout. The database writes all day and SD cards wear out.
