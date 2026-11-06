#!/usr/bin/env bash
# PROBE (e4-model-gap): do wakes stretch when a command line is TYPED over the
# serial console while the probe runs (as the harness types snapshot-now)?
set -euo pipefail
root="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
work="$root/.e4gap/out"
tag=typed
source "$root/scripts/lib/guest.sh"
mkdir -p "$work"
start typed --kernel "$root/guest/cache/vmlinux" --initrd "$root/guest/build/initramfs.cpio"
wait_for "$work/typed.log" "$PROMPT"
send 0 "printf '#!/bin/sh\nprintf \"%%s:%%s\\\\n\" TINYVMM NOT-NOW\n' > /tmp/sn; chmod +x /tmp/sn"
sleep 0.3
send 0 '(phaseprobe 150 > /tmp/iv) &'
for i in 1 2 3 4 5; do
    sleep "0.$(printf '%03d' $((RANDOM % 1000)))"
    send 0 '/tmp/sn'
done
sleep 1.5
send 0 'echo "I""V $(cat /tmp/iv)"'
wait_for "$work/typed.log" "IV "
send 0 'reboot -f'
wait "${pids[0]}"
grep -a "^IV" "$work/typed.log" | tr ' ' '\n' | grep -v IV | awk '$1 > 12000 {big++; print "long interval: " $1 " us"} END {print NR " intervals, " big+0 " longer than 12 ms"}'
