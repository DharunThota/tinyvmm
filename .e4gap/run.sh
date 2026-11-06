#!/usr/bin/env bash
# PROBE (e4-model-gap): N runs of {boot, phaseprobe as the only watcher,
# random pause, snapshot, strict restore}; one CSV row of raw probes per run.
set -euo pipefail
runs="${1:-20}"
root="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
work="$root/.e4gap/out"
tag=e4gap
source "$root/scripts/lib/guest.sh"
mkdir -p "$work"
out="$root/.e4gap/phase.csv"
echo "run,snapshot_tsc,resume_tsc,host_us_since_tsc_set,w_tsc,ring,resume_to_ready_us,resume_to_last_ack_us" > "$out"
field() { grep -ao "$2=[0-9]*" <<<"$1" | head -1 | cut -d= -f2; }
for ((r = 1; r <= runs; r++)); do
    snap="$work/base.snap"
    if [[ "${TRIGGER:-}" == builtin ]]; then
        start base --kernel "$root/guest/cache/vmlinux" --initrd "$root/guest/build/initramfs.cpio" --snapshot "$snap" --snapshot-on FAKE:SNAP-NOW
    else
        start base --kernel "$root/guest/cache/vmlinux" --initrd "$root/guest/build/initramfs.cpio" --snapshot "$snap"
    fi
    wait_for "$work/base.log" "$PROMPT"
    send 0 'phaseprobe &'
    wait_for "$work/base.log" 'phaseprobe: watcher 1'
    sleep "0.$(printf '%03d' $((RANDOM % 1000)))"
    if [[ "${TRIGGER:-}" == builtin ]]; then
        send 0 "printf '%s:%s\\n' FAKE SNAP-NOW"
    else
        send 0 'snapshot-now'
    fi
    wait "${pids[0]}"
    forget_guests
    stsc="$(field "$(grep -a 'PROBE snapshot_tsc' "$work/base.log")" snapshot_tsc)"
    echo "stop_tsc=$(field "$(grep -a 'PROBE stop_tsc' "$work/base.log")" stop_tsc) snapshot_tsc=$stsc" >> "$root/.e4gap/stop.txt"

    start_clone clone "$snap" --barrier strict
    wait_for "$work/clone.ready" "acknowledged "
    wait_for "$work/clone.log" "PHASE "
    send 0 'reboot -f'
    wait "${pids[0]}"
    forget_guests
    probe="$(grep -a 'PROBE resume_tsc' "$work/clone.log")"
    phase="$(grep -ao 'PHASE .*' "$work/clone.log" | head -1)"
    ready="$(grep -a '^ready ' "$work/clone.ready")"
    ack="$(grep -a '^acknowledged ' "$work/clone.ready")"
    ring="$(grep -o 'ring=[0-9:]*' <<<"$phase" | cut -d= -f2)"
    echo "$r,$stsc,$(field "$probe" resume_tsc),$(field "$probe" host_us_since_tsc_set),$(field "$phase" w_tsc),$ring,$(field "$ready" resume_to_ready_us),$(field "$ack" resume_to_last_ack_us)" >> "$out"
    printf '\r%d/%d' "$r" "$runs" >&2
done
echo >&2
