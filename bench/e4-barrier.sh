#!/usr/bin/env bash
#
# e4-barrier.sh [RUNS] - E4: what the readiness barrier costs (SRS §6, FR-7.5).
#
# Sweep: watchers {1,2,4,8} x barrier mode {strict, timeout:5, off} x guest
# RAM {256,128,64} MiB, RUNS runs each (default 10; FR-8.3 requires >= 10).
#
# Per (watchers, RAM, run): boot a fresh guest, register the watchers, take a
# snapshot. Then restore it once per mode, one restore at a time, and record
# what tinyvmm reports on --ready-fd. A fresh snapshot per run matters: a
# restored guest resumes its watchers' poll sleeps exactly where the snapshot
# froze them, so reusing one snapshot would measure one phase ten times.
#
# The snapshot is taken by the host at a random moment (tinyvmm
# --snapshot-at, 4.0-5.0 s after start, after every watcher has registered),
# not by the guest. Two earlier sweeps were discarded (docs/STATUS.md, E4):
# one took every snapshot at the same script-determined poll phase; the
# other let the guest trigger its own snapshot by printing a console marker,
# and in most runs that left the watchers overdue at the snapshot. Restores
# also keep the PIT's remaining countdown (vmstate.rs, pit_remaining_count).
#
# Model to compare against: k watchers, each noticing the change at its next
# poll, a uniform wait in [0, POLL_MS); the barrier waits for the last. The
# median of that maximum is POLL_MS * 0.5^(1/k) (its mean, POLL_MS*k/(k+1)),
# plus each watcher's handling time on the single vCPU.
#
# Watchers: the agent (always watcher 1), plus watchers-1 ticketd instances
# with --refresh-ms 0. A zero refresh isolates the barrier mechanism itself:
# noticing the change (the 10 ms poll interval) plus one acknowledgement round
# trip - the fixed cost SRS §6 asks about.
#
# Output (CSV only, FR-8): bench/results/e4_barrier_raw.csv, one row per
# restore; bench/results/e4_barrier_meta.csv records the configuration.
# All times come from tinyvmm, on the host's monotonic clock.

set -euo pipefail

runs="${1:-10}"
[[ "$runs" =~ ^[0-9]+$ ]] && (( runs >= 1 )) || { echo "usage: e4-barrier.sh [RUNS]" >&2; exit 2; }

root="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
work="$root/target/e4"
tag=e4
WATCHERS=(${E4_WATCHERS:-1 2 4 8})
MODES=(strict timeout:5 off)
MEMS=(${E4_MEMS:-256 128 64})
POLL_MS=10        # the agent's and ticketd's default poll interval
REFRESH_MS=0
# shellcheck source=../scripts/lib/guest.sh
source "$root/scripts/lib/guest.sh"
prepare_guest

out="$root/bench/results/e4_barrier_raw.csv"
meta="$root/bench/results/e4_barrier_meta.csv"
tmp="$out.partial"
echo "watchers,mem_mib,run,mode,release,restore_us,resume_to_ready_us,resume_to_last_ack_us,unsafe_window_us" > "$tmp"
{
    echo "key,value"
    echo "date,$(date -u +%Y-%m-%dT%H:%M:%SZ)"
    echo "git_commit,$(git -C "$root" rev-parse --short HEAD)$(git -C "$root" diff --quiet || echo -dirty)"
    echo "host_kernel,$(uname -r)"
    echo "guest_kernel,5.10.245 (scripts/fetch-guest.sh)"
    echo "runs,$runs"
    echo "poll_ms,$POLL_MS"
    echo "refresh_ms,$REFRESH_MS"
    echo "timeout_mode_ms,5"
    echo "snapshot_trigger,host --snapshot-at 4000-4999 ms (uniform)"
    echo "pit_restore,remaining count (pit_remaining_count)"
} > "$meta"

# field LINE KEY: value of KEY=... in LINE.
field() { grep -o "$2=[^ ]*" <<<"$1" | head -1 | cut -d= -f2; }

total=$(( ${#WATCHERS[@]} * ${#MEMS[@]} * runs ))
done_count=0
for mem in "${MEMS[@]}"; do
    for w in "${WATCHERS[@]}"; do
        for ((run = 1; run <= runs; run++)); do
            snap="$work/base.snap"
            snapshot_at=$((4000 + RANDOM % 1000))   # ms after start: a random poll phase
            start base --kernel "$root/guest/cache/vmlinux" --initrd "$root/guest/build/initramfs.cpio" \
                --mem "$mem" --snapshot "$snap" --snapshot-at "$snapshot_at"
            wait_for "$work/base.log" "$PROMPT"
            send 0 'genid-agent &'
            wait_for "$work/base.log" 'barrier watcher 1'
            for ((j = 2; j <= w; j++)); do
                send 0 "mkfifo /tmp/t$j; ticketd --refresh-ms $REFRESH_MS /tmp/t$j &"
                wait_for "$work/base.log" "barrier watcher $j, refresh $REFRESH_MS ms"
            done
            # The host takes the snapshot at $snapshot_at ms (see the header).
            wait "${pids[0]}" || { echo "$tag: base VM failed:" >&2; tail -n 20 "$work/base.log" >&2; exit 1; }
            grep -q "snapshot written" "$work/base.log" \
                || { echo "$tag: base VM exited without a snapshot:" >&2; tail -n 20 "$work/base.log" >&2; exit 1; }
            forget_guests

            for mode in "${MODES[@]}"; do
                start_clone clone "$snap" --barrier "$mode"
                wait_for "$work/clone.ready" "acknowledged "
                ready="$(grep -a '^ready ' "$work/clone.ready")"
                ack="$(grep -a '^acknowledged ' "$work/clone.ready")"
                [[ "$(field "$ready" watchers)" == "$w" ]] \
                    || { echo "$tag: expected $w watchers: $ready" >&2; exit 1; }
                send 0 'reboot -f'
                wait "${pids[0]}" || { echo "$tag: clone failed:" >&2; tail -n 20 "$work/clone.log" >&2; exit 1; }
                forget_guests
                printf '%s,%s,%s,%s,%s,%s,%s,%s,%s\n' "$w" "$mem" "$run" "$mode" \
                    "$(field "$ready" release)" "$(field "$ready" restore_us)" \
                    "$(field "$ready" resume_to_ready_us)" "$(field "$ack" resume_to_last_ack_us)" \
                    "$(field "$ack" unsafe_window_us)" >> "$tmp"
            done
            done_count=$((done_count + 1))
            printf '\r%s: %d/%d snapshots (RAM %s MiB, %s watchers, run %s)   ' \
                "$tag" "$done_count" "$total" "$mem" "$w" "$run" >&2
        done
    done
done
mv "$tmp" "$out"
echo >&2
echo "$tag: wrote $out ($(( $(wc -l < "$out") - 1 )) rows) and $meta" >&2
