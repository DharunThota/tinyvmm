#!/usr/bin/env bash
# PROBE (e4-model-gap): wake intervals of nanosleep(10 ms) in a booted guest,
# idle, then with a busy shell loop running alongside.
set -euo pipefail
root="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
work="$root/.e4gap/out"
tag=intervals
source "$root/scripts/lib/guest.sh"
mkdir -p "$work"
start iv --kernel "$root/guest/cache/vmlinux" --initrd "$root/guest/build/initramfs.cpio"
wait_for "$work/iv.log" "$PROMPT"
send 0 'echo "I""DLE $(phaseprobe 60)"'
wait_for "$work/iv.log" "IDLE "
send 0 'cat /sys/devices/system/clockevents/clockevent0/current_device; grep -m3 -E "mode|next_event|max_delta_ns|min_delta_ns" /proc/timer_list'
sleep 0.5
send 0 'reboot -f'
wait "${pids[0]}"
grep -aE "^IDLE|pit|mode|next_event|delta" "$work/iv.log" | tail -8
