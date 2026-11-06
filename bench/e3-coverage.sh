#!/usr/bin/env bash
#
# e3-coverage.sh [RUNS] - E3: what today's mitigations reach, consumer by
# consumer (SRS §6). Two clones (N = 2) of one snapshot; every cell is
# "identical" or "distinct" between the two.
#
# Consumers (rows), all in one guest process, e3probe, initialized BEFORE the
# snapshot: getrandom(2), glibc arc4random, OpenSSL RAND_bytes, a PRNG seeded
# once at startup (random()), a secret derived before the snapshot, and the
# vDSO getrandom (reported, not sampled: see e3probe.c).
#
# Mitigations (columns):
#   none         no agent, no shim;
#   kernel       genid-agent running (it reseeds the kernel CRNG on restore);
#   kernel+shim  the agent, plus the LD_PRELOAD shim on the consumer process.
#
# Per run, two fresh snapshots: "none" (e3probe alone) and "agent" (the agent,
# e3probe plain and e3probe under the shim). Each is restored twice,
# concurrently, and every consumer sampled once per clone.
#
# Kernel rows need a controlled setup (docs/STATUS.md, "Finding for E3"):
# this kernel's CRNG reseeds itself once its seed is older than
# max(1 s, uptime/2) under 120 s of uptime (60 s after), and every clone's
# self-reseed draws different entropy. So: RDRAND stays visible; the harness
# forces a reseed (genid-agent --reseed-now) immediately before the snapshot,
# which fixes the CRNG's birth; and each clone reads at once after restore.
# Every read records its guest uptime, so the summary can show it fell inside
# the window.
#
# In the "agent" snapshot the clones are sampled only after their agent has
# logged its reseed: the column means "the agent has acted".
#
# Output (CSV only, FR-8): bench/results/e3_coverage_raw.csv (one row per
# clone and consumer process) and e3_coverage_meta.csv. bench/summarize_e3.py
# turns them into the summary CSV and the markdown table.

set -euo pipefail

runs="${1:-10}"
[[ "$runs" =~ ^[0-9]+$ ]] && (( runs >= 1 )) || { echo "usage: e3-coverage.sh [RUNS]" >&2; exit 2; }

root="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
work="$root/target/e3"
tag=e3
# shellcheck source=../scripts/lib/guest.sh
source "$root/scripts/lib/guest.sh"
prepare_guest

out="$root/bench/results/e3_coverage_raw.csv"
meta="$root/bench/results/e3_coverage_meta.csv"
tmp="$out.partial"
echo "run,mitigation,clone,reseed_up,read_up,getrandom,arc4random,openssl,prng,presecret,vdso_getrandom" > "$tmp"
{
    echo "key,value"
    echo "date,$(date -u +%Y-%m-%dT%H:%M:%SZ)"
    echo "git_commit,$(git -C "$root" rev-parse --short HEAD)$(git -C "$root" diff --quiet || echo -dirty)"
    echo "host_kernel,$(uname -r)"
    echo "guest_kernel,5.10.245 (scripts/fetch-guest.sh)"
    echo "guest_glibc,$(pacman -Q glibc 2>/dev/null | cut -d' ' -f2)"
    echo "guest_openssl,$(pacman -Q openssl 2>/dev/null | cut -d' ' -f2)"
    echo "runs,$runs"
    echo "clones_per_snapshot,2"
} > "$meta"

# field TEXT KEY: value of KEY=... in TEXT.
field() { grep -o "$2=[^ ]*" <<<"$1" | head -1 | cut -d= -f2; }

# snapshot KIND PATH: boot, set up the consumers for KIND (none|agent), force
# a CRNG reseed and snapshot straight after it. Prints the reseed uptime.
snapshot() {
    local kind="$1" snap="$2"
    start base --kernel "$root/guest/cache/vmlinux" --initrd "$root/guest/build/initramfs.cpio" --snapshot "$snap"
    wait_for "$work/base.log" "$PROMPT"
    if [[ $kind == agent ]]; then
        send 0 'genid-agent &'
        wait_for "$work/base.log" 'genid-agent: watching generation 1'
    fi
    send 0 'mkfifo /tmp/p /tmp/s; e3probe plain /tmp/p &'
    wait_for "$work/base.log" 'e3probe: plain ready'
    if [[ $kind == agent ]]; then
        send 0 'LD_PRELOAD=/lib/libgenidshim.so e3probe shim /tmp/s &'
        wait_for "$work/base.log" 'e3probe: shim ready'
    fi
    # One shell line: the snapshot follows the reseed with nothing in between.
    send 0 'genid-agent --reseed-now && snapshot-now'
    if ! wait "${pids[0]}"; then
        echo "$tag: base VM failed:" >&2; tail -n 20 "$work/base.log" >&2; exit 1
    fi
    forget_guests
    grep -ao 'reseed-now done at uptime [0-9.]*' "$work/base.log" | awk '{print $NF}'
}

# sample RUN KIND SNAP RESEED_UP: two concurrent clones, one sample per
# consumer process, appended to the CSV.
sample() {
    local run="$1" kind="$2" snap="$3" reseed_up="$4" c
    for c in 0 1; do start_clone "c$c" "$snap"; done
    for c in 0 1; do
        if [[ $kind == agent ]]; then wait_for "$work/c$c.log" 'kernel pool reseeded'; fi
        send "$c" 'echo > /tmp/p'
        wait_for "$work/c$c.log" 'E3 label=plain '
        if [[ $kind == agent ]]; then
            send "$c" 'echo > /tmp/s'
            wait_for "$work/c$c.log" 'E3 label=shim '
        fi
    done
    for c in 0 1; do send "$c" 'reboot -f'; done
    for c in 0 1; do
        wait "${pids[c]}" || { echo "$tag: clone c$c failed:" >&2; tail -n 20 "$work/c$c.log" >&2; exit 1; }
    done
    forget_guests
    local vdso line label mitigation
    for c in 0 1; do
        vdso="$(grep -ao 'vdso_getrandom=-\?[0-9]' "$work/base.log" | head -1 | cut -d= -f2)"
        while read -r line; do
            label="$(field "$line" label)"
            case "$kind/$label" in
                none/plain) mitigation=none ;;
                agent/plain) mitigation=kernel ;;
                agent/shim) mitigation=kernel+shim ;;
            esac
            printf '%s,%s,%s,%s,%s,%s,%s,%s,%s,%s,%s\n' "$run" "$mitigation" "$c" "$reseed_up" \
                "$(field "$line" up)" "$(field "$line" getrandom)" "$(field "$line" arc4random)" \
                "$(field "$line" openssl)" "$(field "$line" prng)" "$(field "$line" presecret)" "$vdso" >> "$tmp"
        done < <(grep -ao 'E3 label=[a-z]* up=[0-9.]* getrandom=[0-9a-f]* arc4random=[0-9a-f]* openssl=[0-9a-f]* prng=[0-9a-f]* presecret=[0-9a-f]*' "$work/c$c.log")
    done
}

for ((run = 1; run <= runs; run++)); do
    for kind in none agent; do
        snap="$work/$kind.snap"
        reseed_up="$(snapshot "$kind" "$snap")"
        [[ -n "$reseed_up" ]] || { echo "$tag: no reseed-now line in the base log" >&2; exit 1; }
        sample "$run" "$kind" "$snap" "$reseed_up"
    done
    printf '\r%s: %d/%d runs   ' "$tag" "$run" "$runs" >&2
done
mv "$tmp" "$out"
echo >&2
echo "$tag: wrote $out ($(( $(wc -l < "$out") - 1 )) rows) and $meta" >&2
