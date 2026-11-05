#!/usr/bin/env bash
#
# forksafety.sh N [--userspace] - the fork-safety demo (SRS §8 item 6).
#
# M6 form (default): N VM clones from one snapshot.
#
#   1. Boot the guest. Inside it start the agent (genid-agent) and two copies
#      of the vulnerable application (vmdemo): one plain, one under the
#      LD_PRELOAD shim. Both seed their PRNG and derive a secret. Snapshot.
#   2. Restore N clones at once. Each gets generation 2 with its own UUID.
#      Ask both applications in every clone for fresh random values.
#   3. Negative control: restore 2 more clones with --genid-no-bump (they keep
#      the parent's generation and UUID) and ask the shimmed application.
#
# Exits 0 only if all of these hold:
#   a. plain application: bytes, UUID and nonce identical in all N clones
#   b. shimmed application: bytes, UUID and nonce distinct in all N clones
#   c. control: shimmed application identical in both control clones
#      (so the fix comes from the generation signal, nothing else)
#   d. the agent reseeded the kernel pool in every clone, and in no control clone
# The secret derived before the snapshot stays identical everywhere; that is
# reported, not failed on, because no reseed can retract it (SRS §1.2 gap 2).
#
# --userspace runs the M6L form instead: fork() as the clone, no VMM.

set -euo pipefail

usage() { echo "usage: forksafety.sh N [--userspace]   (2 <= N <= 32)" >&2; exit 2; }
[[ $# -ge 1 ]] || usage
n="$1"; shift
root="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
if [[ "${1:-}" == --userspace ]]; then
    exec "$root/scripts/lib/forksafety-userspace.sh" "$n"
fi
[[ $# -eq 0 ]] || usage
[[ "$n" =~ ^[0-9]+$ ]] && (( n >= 2 && n <= 32 )) || usage

work="$root/target/forksafety"
tag=forksafety
base="$work/base.snap"
CONTROLS=2
# shellcheck source=lib/guest.sh
source "$root/scripts/lib/guest.sh"
prepare_guest

echo "fork-safety demo, $n VM clones (M6: generation device, agent, shim)"
echo
echo "1. boot, start the agent and both applications, snapshot"
start base --kernel "$root/guest/cache/vmlinux" --initrd "$root/guest/build/initramfs.cpio" --snapshot "$base"
wait_for "$work/base.log" "$PROMPT"
send 0 'genid-agent &'
wait_for "$work/base.log" 'genid-agent: watching generation 1'
send 0 'mkfifo /tmp/plain /tmp/shim'
send 0 'vmdemo plain /tmp/plain &'
send 0 'LD_PRELOAD=/lib/libgenidshim.so vmdemo shim /tmp/shim &'
wait_for "$work/base.log" 'vmdemo: plain ready'
wait_for "$work/base.log" 'vmdemo: shim ready'
send 0 'snapshot-now'
if ! wait "${pids[0]}"; then
    echo "$tag: the base VM failed:" >&2; tail -n 30 "$work/base.log" >&2; exit 1
fi
grep -h "snapshot written" "$work/base.log" | sed 's/^/   /'
forget_guests

echo "2. restore $n clones, plus $CONTROLS negative-control clones (--genid-no-bump)"
for ((i = 0; i < n; i++)); do start "clone$i" --restore "$base"; done
for ((i = 0; i < CONTROLS; i++)); do start "control$i" --restore "$base" --genid-no-bump; done
total=$((n + CONTROLS))
names=()
for ((i = 0; i < n; i++)); do names+=("clone$i"); done
for ((i = 0; i < CONTROLS; i++)); do names+=("control$i"); done
for ((s = 0; s < total; s++)); do wait_for "$work/${names[s]}.log" "$PROMPT"; done

# Requests: both applications in the clones, the shimmed one in the controls.
for ((s = 0; s < total; s++)); do
    if (( s < n )); then send "$s" 'echo > /tmp/plain'; fi
    send "$s" 'echo > /tmp/shim'
done
for ((s = 0; s < total; s++)); do
    if (( s < n )); then wait_for "$work/${names[s]}.log" "demo=plain "; fi
    wait_for "$work/${names[s]}.log" "demo=shim "
done
# A clone's agent logs its reseed within one poll interval of the restore.
for ((s = 0; s < n; s++)); do wait_for "$work/${names[s]}.log" "kernel pool reseeded"; done
for ((s = 0; s < total; s++)); do send "$s" 'reboot -f'; done
for ((s = 0; s < total; s++)); do
    if ! wait "${pids[s]}"; then
        echo "$tag: ${names[s]} exited non-zero:" >&2; tail -n 20 "$work/${names[s]}.log" >&2; exit 1
    fi
done
pids=()

# field APP FIELD NAMES...: that field of that application's line, one per guest.
field() {
    local app="$1" f="$2"; shift 2
    local name
    for name in "$@"; do
        grep -ao "demo=$app bytes=[^ ]* uuid=[^ ]* nonce=[^ ]* presecret=[0-9a-f]*" "$work/$name.log" \
            | head -1 | grep -o "$f=[^ ]*"
    done
}
distinct() { sort -u | wc -l; }

clones=("${names[@]:0:n}")
controls=("${names[@]:n}")
ok=1
check() {   # check LABEL APP FIELD EXPECTED NAMES...
    local label="$1" app="$2" f="$3" want="$4"; shift 4
    local got; got="$(field "$app" "$f" "$@" | distinct)"
    local mark="ok  "
    if (( got != want )); then mark="FAIL"; ok=0; fi
    printf '  [%s] %-34s %-6s %2d distinct of %d (expected %d)\n' "$mark" "$label" "$f" "$got" "$#" "$want"
}

echo
echo "a. no mitigation - the vulnerability"
for f in bytes uuid nonce; do check "plain application, $n clones" plain "$f" 1 "${clones[@]}"; done
echo
echo "b. generation device + agent + shim - the fix"
for f in bytes uuid nonce; do check "shimmed application, $n clones" shim "$f" "$n" "${clones[@]}"; done
echo
echo "c. negative control - generation not bumped"
for f in bytes uuid nonce; do check "shimmed application, $CONTROLS controls" shim "$f" 1 "${controls[@]}"; done
echo
echo "d. kernel pool"
reseeded=0
for name in "${clones[@]}"; do grep -qa "kernel pool reseeded" "$work/$name.log" && reseeded=$((reseeded + 1)); done
mark="ok  "; (( reseeded == n )) || { mark="FAIL"; ok=0; }
printf '  [%s] agent reseeded the kernel pool in %d of %d clones\n' "$mark" "$reseeded" "$n"
falsely=0
for name in "${controls[@]}"; do grep -qa "kernel pool reseeded" "$work/$name.log" && falsely=$((falsely + 1)); done
mark="ok  "; (( falsely == 0 )) || { mark="FAIL"; ok=0; }
printf '  [%s] agent reseeded in %d of %d control clones (expected 0)\n' "$mark" "$falsely" "$CONTROLS"
grep -aho "reseeded in [0-9]* us" "$work"/clone*.log | awk '{print $3}' | sort -n \
    | awk '{a[NR]=$1} END {if (NR) printf "         reseed took %d-%d us (median %d)\n", a[1], a[NR], a[int((NR+1)/2)]}'
echo
printf '  secret derived before the snapshot: %d distinct of %d with the shim - no reseed can retract it\n' \
    "$(field shim presecret "${clones[@]}" | distinct)" "$n"
echo "  (logs in $work)"
echo

if (( ok )); then
    echo "PASS"
else
    echo "FAIL" >&2
    exit 1
fi
