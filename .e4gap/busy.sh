#!/usr/bin/env bash
# PROBE (e4-model-gap): do a watcher's 10 ms wakes stretch while the shell runs
# a snapshot-now-like command (same script shape, different marker)? Also: how
# long does that command take in the guest?
set -euo pipefail
root="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
work="$root/.e4gap/out"
tag=busy
source "$root/scripts/lib/guest.sh"
mkdir -p "$work"
start busy --kernel "$root/guest/cache/vmlinux" --initrd "$root/guest/build/initramfs.cpio"
wait_for "$work/busy.log" "$PROMPT"
# A script with the same shape as /bin/snapshot-now, printing a non-marker.
send 0 "printf '#!/bin/sh\nprintf \"%%s:%%s\\\\n\" TINYVMM NOT-NOW\n' > /tmp/sn; chmod +x /tmp/sn"
sleep 0.3
send 0 '(phaseprobe 40 > /tmp/iv) & sleep 0.1; for i in 1 2 3 4 5 6; do /tmp/sn; sleep 0.03; done; sleep 0.3; echo "I""V $(cat /tmp/iv)"'
wait_for "$work/busy.log" "IV "
send 0 's=$(cut -d" " -f1 /proc/uptime); for i in 1 2 3 4 5 6 7 8 9 10; do /tmp/sn > /dev/null; done; e=$(cut -d" " -f1 /proc/uptime); echo "T""EN $s $e"'
wait_for "$work/busy.log" "TEN "
send 0 'reboot -f'
wait "${pids[0]}"
grep -aE "^IV|^TEN" "$work/busy.log"
