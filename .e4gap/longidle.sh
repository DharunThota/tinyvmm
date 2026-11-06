#!/usr/bin/env bash
# PROBE (e4-model-gap, round 2): wake intervals of a 10 ms nanosleep loop over
# 3 s in an otherwise idle guest (no console traffic while it runs).
set -euo pipefail
root="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
work="$root/.e4gap/out"
tag=longidle
source "$root/scripts/lib/guest.sh"
mkdir -p "$work"
start li --kernel "$root/guest/cache/vmlinux" --initrd "$root/guest/build/initramfs.cpio"
wait_for "$work/li.log" "$PROMPT"
send 0 "phaseprobe ${PROBE_ARG:-300} > /tmp/iv; echo \"I\"\"V \$(cat /tmp/iv)\""
wait_for "$work/li.log" "IV "
send 0 'reboot -f'
wait "${pids[0]}"
grep -a "^IV" "$work/li.log" | tr ' ' '\n' | grep -v IV | awk '
    { n++; v[n]=$1; if ($1 > 12000) { big++; idx = idx " " n ":" $1 } }
    END { print n " intervals; " big+0 " > 12 ms:" idx }'
