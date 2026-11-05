#!/usr/bin/env bash
#
# forksafety-userspace.sh N - the M6L form of the fork-safety demo, run as
# `scripts/forksafety.sh N --userspace`.
#
# Userspace only, no VMM. Forks a warmed-up process N times and shows that
# every copy emits the same "random" values, then that the generation-aware
# shim makes them diverge. scripts/forksafety.sh without --userspace runs the
# M6 form: N VM clones.
#
# Exits 0 only if all three expectations hold:
#   1. without the shim, every clone's fresh values are identical
#   2. with the shim, every clone's fresh values are distinct
#   3. with the shim but no generation record, clones stay identical
#      (negative control: the fix must come from the generation signal)
# The secret derived before the fork stays identical in every case; that is
# reported, not failed on, because no reseed can retract it.

set -euo pipefail

n="${1:-4}"
root="$(cd "$(dirname "${BASH_SOURCE[0]}")/../.." && pwd)"
build="$root/guest/build"
shim="$build/libgenidshim.so"

if ! [[ "$n" =~ ^[0-9]+$ ]] || (( n < 2 || n > 64 )); then
    echo "usage: forksafety.sh N --userspace   (2 <= N <= 64)" >&2
    exit 2
fi

make -s -C "$root/guest"

# Every run is bounded: rule 2 of CLAUDE.md, no silent hangs.
run() { timeout --kill-after=2 10 "$@"; }

no_shim="$(run "$build/forkdemo" "$n")"
with_shim="$(LD_PRELOAD="$shim" run "$build/forkdemo" "$n")"
no_device="$(LD_PRELOAD="$shim" run "$build/forkdemo" "$n" --no-device)"

# Number of distinct values of field $2 (e.g. "nonce") across the lines in $1.
distinct() { grep -o "$2=[^ ]*" <<<"$1" | sort -u | wc -l; }

ok=1
check() {   # check <label> <output> <field> <expected-distinct-count>
    local got; got="$(distinct "$2" "$3")"
    local mark="ok  "
    if (( got != $4 )); then mark="FAIL"; ok=0; fi
    printf '  [%s] %-30s %-9s %2d distinct of %d (expected %d)\n' "$mark" "$1" "$3" "$got" "$n" "$4"
}

echo "fork-safety demo, $n clones (M6L: userspace, no VMM)"
echo
echo "1. no shim - the vulnerability"
for f in bytes uuid nonce; do check "no shim" "$no_shim" "$f" 1; done
echo
echo "2. generation-aware shim - the fix"
for f in bytes uuid nonce; do check "shim" "$with_shim" "$f" "$n"; done
echo
echo "3. shim without a generation record - negative control"
for f in bytes uuid nonce; do check "shim, no record" "$no_device" "$f" 1; done
echo
printf '  secret derived before the fork: %d distinct of %d with the shim - no reseed can retract it\n' \
    "$(distinct "$with_shim" presecret)" "$n"
echo

if (( ok )); then
    echo "PASS"
else
    echo "FAIL - raw output follows" >&2
    printf '%s\n\n%s\n\n%s\n' "$no_shim" "$with_shim" "$no_device" >&2
    exit 1
fi
