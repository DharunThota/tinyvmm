#!/usr/bin/env bash
# exp.sh NAME BASE_CMDS CLONE_CMDS CLONE_MODES...
#   Boot, type BASE_CMDS (lines separated by ';;'), then snapshot-now.
#   For each CLONE_MODE ("bump" or "nobump"), restore a clone and type CLONE_CMDS.
#   Prints the base console's RNG/RESEED/crng/agent lines and each clone's.
# Throwaway E3 investigation helper. Every VM is under both deadlines.
set -uo pipefail
cd "$(dirname "$0")/.."
name="$1"; base_cmds="$2"; clone_cmds="$3"; shift 3
out=.e3/out/$name; mkdir -p "$out"; rm -f "$out"/*
V=./target/release/tinyvmm
feed() {  # feed CMDS: one line per ';;' piece, 0.3 s apart, after a 2 s settle
    sleep 2
    local IFS=$'\n'
    for line in $(printf '%s' "$1" | sed 's/;;/\n/g'); do
        printf '%s\n' "$line"
        case "$line" in sleep*) sleep "${line#sleep }";; *) sleep 0.3;; esac
    done
}
{ feed "$base_cmds"; printf 'snapshot-now\n'; sleep 5; } \
    | timeout 400 $V --kernel guest/cache/vmlinux --initrd guest/build/initramfs.cpio \
        --snapshot "$out/snap" --timeout 380 > "$out/base.log" 2>&1
echo "== base"
grep -aE "crng init|^RNG|^RESEED|genid-agent|written" "$out/base.log" | sed 's/^/   /'
i=0
for mode in "$@"; do
    extra=(); [[ $mode == nobump ]] && extra=(--genid-no-bump)
    { feed "$clone_cmds"; printf 'reboot -f\n'; sleep 3; } \
        | timeout 400 $V --restore "$out/snap" "${extra[@]}" --timeout 380 > "$out/clone$i.log" 2>&1
    echo "== clone$i ($mode)"
    grep -aE "crng init|^RNG|^RESEED|genid-agent" "$out/clone$i.log" | sed 's/^/   /'
    i=$((i + 1))
done
