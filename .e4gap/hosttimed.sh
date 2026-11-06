#!/usr/bin/env bash
# PROBE (e4-model-gap, round 2): host-timed snapshot (--snapshot-at, random
# 4000-4999 ms), phaseprobe as the only watcher, strict restore. One line per
# run with the raw probes. PROBE_NO_PIT_FIX=1 in the environment restores the
# PIT unmodified instead of with count 1.
set -euo pipefail
runs="${1:-10}"
root="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
work="$root/.e4gap/out"
tag=hosttimed
source "$root/scripts/lib/guest.sh"
mkdir -p "$work"
out="$root/.e4gap/hosttimed.txt"
: > "$out"
for ((r = 1; r <= runs; r++)); do
    snap="$work/ht.snap"
    at=$((4000 + RANDOM % 1000))
    start base --kernel "$root/guest/cache/vmlinux" --initrd "$root/guest/build/initramfs.cpio" \
        --snapshot "$snap" --snapshot-at "$at"
    wait_for "$work/base.log" "$PROMPT"
    send 0 'phaseprobe &'
    wait_for "$work/base.log" 'phaseprobe: watcher 1'
    wait "${pids[0]}"
    forget_guests
    stop="$(grep -ao 'PROBE stop_tsc=[0-9]*' "$work/base.log")"
    snapt="$(grep -ao 'PROBE snapshot_tsc=[0-9]*' "$work/base.log")"

    start_clone clone "$snap" --barrier strict
    wait_for "$work/clone.ready" "acknowledged "
    wait_for "$work/clone.log" "PHASE "
    send 0 'reboot -f'
    wait "${pids[0]}"
    forget_guests
    {
        echo "RUN $r at=$at $stop $snapt"
        grep -a 'PROBE exits before stop' "$work/base.log"
        grep -ao 'PROBE watchdog_join_us=[0-9]*' "$work/base.log" | head -1
        grep -a 'PROBE restore' "$work/clone.log"
        grep -ao 'PROBE resume_tsc=[0-9]* host_us_since_tsc_set=[0-9]*' "$work/clone.log"
        grep -ao 'PHASE .*' "$work/clone.log" | head -1
        grep -a '^acknowledged ' "$work/clone.ready"
    } >> "$out"
    printf '\r%d/%d' "$r" "$runs" >&2
done
echo >&2
