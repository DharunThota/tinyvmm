#!/usr/bin/env bash
#
# forksafety.sh N [--userspace] - the fork-safety demo (SRS §8 item 6).
#
# Default form (M6 + M7): VM clones from one snapshot.
#
#   1. Boot the guest. Inside it start the agent (genid-agent), two copies of
#      the vulnerable application (vmdemo), one plain and one under the
#      LD_PRELOAD shim, and ticketd, a server holding a session-ticket key and
#      nonce pool that it refreshes asynchronously (500 ms) after a generation
#      change. The agent and ticketd register with the readiness barrier.
#      Snapshot.
#   2. Restore N clones with the barrier off and N with it strict. Acting as
#      the control plane, wait for each clone's ready signal and send ticketd a
#      request at once. Ask both vmdemo copies too (barrier-off clones).
#   3. Negative control: restore 2 more clones with --genid-no-bump (they keep
#      the parent's generation and UUID) and ask the shimmed application.
#
# Exits 0 only if all of these hold:
#   a. plain application: bytes, UUID and nonce identical in all N clones
#   b. shimmed application: bytes, UUID and nonce distinct in all N clones
#   c. control: shimmed application identical in both control clones
#      (so the fix comes from the generation signal, nothing else)
#   d. the agent reseeded the kernel pool in every clone, and in no control clone
#   e. barrier off: ticketd's reply at ready is identical in all N clones
#      (served from the snapshot's state), with a measured unsafe window
#   f. barrier strict: ticketd's reply at ready is distinct in all N clones
#      (refreshed first), with an unsafe window of 0
# The secret derived before the snapshot stays identical everywhere; that is
# reported, not failed on, because no reseed can retract it (SRS §1.2 gap 2).
#
# --userspace runs the M6L form instead: fork() as the clone, no VMM.

set -euo pipefail

usage() { echo "usage: forksafety.sh N [--userspace]   (2 <= N <= 16)" >&2; exit 2; }
[[ $# -ge 1 ]] || usage
n="$1"; shift
root="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
if [[ "${1:-}" == --userspace ]]; then
    exec "$root/scripts/lib/forksafety-userspace.sh" "$n"
fi
[[ $# -eq 0 ]] || usage
[[ "$n" =~ ^[0-9]+$ ]] && (( n >= 2 && n <= 16 )) || usage

work="$root/target/forksafety"
tag=forksafety
base="$work/base.snap"
CONTROLS=2
# shellcheck source=lib/guest.sh
source "$root/scripts/lib/guest.sh"
prepare_guest

echo "fork-safety demo, VM clones from one snapshot (M6: generation device, agent, shim; M7: readiness barrier)"
echo
echo "1. boot; start the agent, both vmdemo copies and ticketd; snapshot"
start base --kernel "$root/guest/cache/vmlinux" --initrd "$root/guest/build/initramfs.cpio" --snapshot "$base"
wait_for "$work/base.log" "$PROMPT"
send 0 'genid-agent &'
wait_for "$work/base.log" 'genid-agent: watching generation 1'
send 0 'mkfifo /tmp/plain /tmp/shim'
send 0 'vmdemo plain /tmp/plain &'
send 0 'LD_PRELOAD=/lib/libgenidshim.so vmdemo shim /tmp/shim &'
wait_for "$work/base.log" 'vmdemo: plain ready'
wait_for "$work/base.log" 'vmdemo: shim ready'
send 0 'mkfifo /tmp/t; ticketd --refresh-ms 500 /tmp/t &'
wait_for "$work/base.log" 'ticketd: ready, generation 1, barrier watcher 2'
send 0 'snapshot-now'
if ! wait "${pids[0]}"; then
    echo "$tag: the base VM failed:" >&2; tail -n 30 "$work/base.log" >&2; exit 1
fi
grep -h "snapshot written" "$work/base.log" | sed 's/^/   /'
forget_guests

echo "2. restore $n clones with the barrier off, $n with it strict, plus $CONTROLS negative-control clones"
for ((i = 0; i < n; i++)); do start_clone "clone$i" "$base" --barrier off; done
for ((i = 0; i < n; i++)); do start_clone "strict$i" "$base" --barrier strict; done
for ((i = 0; i < CONTROLS; i++)); do start_clone "control$i" "$base" --genid-no-bump; done
names=()
for ((i = 0; i < n; i++)); do names+=("clone$i"); done
for ((i = 0; i < n; i++)); do names+=("strict$i"); done
for ((i = 0; i < CONTROLS; i++)); do names+=("control$i"); done
total=${#names[@]}

# The control plane: as soon as a clone signals ready, route it a request.
for ((s = 0; s < 2 * n; s++)); do
    wait_for "$work/${names[s]}.ready" "ready "
    send "$s" 'echo > /tmp/t'
done
for ((s = 0; s < total; s++)); do wait_for "$work/${names[s]}.log" "$PROMPT"; done

# Requests to vmdemo: both copies in the barrier-off clones, the shimmed one in the controls.
for ((s = 0; s < total; s++)); do
    if (( s < n )); then send "$s" 'echo > /tmp/plain'; send "$s" 'echo > /tmp/shim'; fi
    if (( s >= 2 * n )); then send "$s" 'echo > /tmp/shim'; fi
done
for ((s = 0; s < total; s++)); do
    if (( s < n )); then wait_for "$work/${names[s]}.log" "demo=plain "; wait_for "$work/${names[s]}.log" "demo=shim "; fi
    if (( s < 2 * n )); then wait_for "$work/${names[s]}.log" "ticket key="; wait_for "$work/${names[s]}.ready" "acknowledged "; fi
    if (( s >= 2 * n )); then wait_for "$work/${names[s]}.log" "demo=shim "; fi
done
# A clone's agent logs its reseed within one poll interval of the restore.
for ((s = 0; s < 2 * n; s++)); do wait_for "$work/${names[s]}.log" "kernel pool reseeded"; done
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
stricts=("${names[@]:n:n}")
controls=("${names[@]:2*n}")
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
for name in "${clones[@]}" "${stricts[@]}"; do grep -qa "kernel pool reseeded" "$work/$name.log" && reseeded=$((reseeded + 1)); done
mark="ok  "; (( reseeded == 2 * n )) || { mark="FAIL"; ok=0; }
printf '  [%s] agent reseeded the kernel pool in %d of %d clones\n' "$mark" "$reseeded" "$((2 * n))"
falsely=0
for name in "${controls[@]}"; do grep -qa "kernel pool reseeded" "$work/$name.log" && falsely=$((falsely + 1)); done
mark="ok  "; (( falsely == 0 )) || { mark="FAIL"; ok=0; }
printf '  [%s] agent reseeded in %d of %d control clones (expected 0)\n' "$mark" "$falsely" "$CONTROLS"
grep -aho "reseeded in [0-9]* us" "$work"/clone*.log "$work"/strict*.log | awk '{print $3}' | sort -n \
    | awk '{a[NR]=$1} END {if (NR) printf "         reseed took %d-%d us (median %d)\n", a[1], a[NR], a[int((NR+1)/2)]}'

# ticket FIELD NAMES...: that field of ticketd's first reply, one per guest.
ticket() {
    local f="$1"; shift
    local name
    for name in "$@"; do
        grep -ao "ticket key=[0-9a-f]* nonce=[0-9a-f]* state_generation=[0-9]*" "$work/$name.log" \
            | head -1 | grep -o "$f=[^ ]*"
    done
}
# readyfield LINE FIELD NAMES...: a field of each guest's ready/acknowledged line.
readyfield() {
    local kind="$1" f="$2"; shift 2
    local name
    for name in "$@"; do grep -a "^$kind " "$work/$name.ready" | head -1 | grep -o "$f=[^ ]*" | cut -d= -f2; done
}
median_ms() { sort -n | awk '{a[NR]=$1} END {if (NR) printf "%.1f", a[int((NR+1)/2)] / 1000}'; }
check_ticket() {   # check_ticket LABEL FIELD EXPECTED NAMES...
    local label="$1" f="$2" want="$3"; shift 3
    local got; got="$(ticket "$f" "$@" | distinct)"
    local mark="ok  "
    if (( got != want )); then mark="FAIL"; ok=0; fi
    printf '  [%s] %-34s %-6s %2d distinct of %d (expected %d)\n' "$mark" "$label" "$f" "$got" "$#" "$want"
}
check_all() {      # check_all LABEL EXPECTED-VALUE VALUES... : every value equals EXPECTED
    local label="$1" want="$2"; shift 2
    local v bad=0
    for v in "$@"; do [[ "$v" == "$want" ]] || bad=1; done
    local mark="ok  "
    if (( bad )); then mark="FAIL"; ok=0; fi
    printf '  [%s] %-34s %s (expected %s in all %d)\n' "$mark" "$label" "$(printf '%s\n' "$@" | sort -u | tr '\n' ' ')" "$want" "$#"
}

echo
echo "e. readiness barrier off - traffic at ready meets the snapshot's state"
check_ticket "ticketd reply at ready, $n clones" key 1 "${clones[@]}"
check_ticket "ticketd reply at ready, $n clones" nonce 1 "${clones[@]}"
mapfile -t gens < <(ticket state_generation "${clones[@]}" | cut -d= -f2)
check_all "state generation served" 1 "${gens[@]}"
printf '         ready %s ms after resume; residual unsafe window %s ms (median)\n' \
    "$(readyfield ready resume_to_ready_us "${clones[@]}" | median_ms)" \
    "$(readyfield acknowledged unsafe_window_us "${clones[@]}" | median_ms)"
echo
echo "f. readiness barrier strict - ready only after every watcher acknowledged"
check_ticket "ticketd reply at ready, $n clones" key "$n" "${stricts[@]}"
check_ticket "ticketd reply at ready, $n clones" nonce "$n" "${stricts[@]}"
mapfile -t gens < <(ticket state_generation "${stricts[@]}" | cut -d= -f2)
check_all "state generation served" 2 "${gens[@]}"
mapfile -t windows < <(readyfield acknowledged unsafe_window_us "${stricts[@]}")
check_all "residual unsafe window (us)" 0 "${windows[@]}"
printf '         ready %s ms after resume (the barrier'"'"'s added delay, median); restore took %s ms\n' \
    "$(readyfield ready resume_to_ready_us "${stricts[@]}" | median_ms)" \
    "$(readyfield ready restore_us "${stricts[@]}" | median_ms)"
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
