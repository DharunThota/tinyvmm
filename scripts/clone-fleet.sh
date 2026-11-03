#!/usr/bin/env bash
#
# clone-fleet.sh N [--fresh] - start N concurrent clones of one snapshot (M3).
#
# 1. If there is no base snapshot yet (or --fresh), boot the pinned guest, set
#    a shell variable from inside the guest, and snapshot it mid-session.
# 2. Restore N clones of that snapshot at the same time, each its own tinyvmm
#    process with guest RAM mapped copy-on-write from the one snapshot file.
# 3. Once every clone is at its prompt, each writes its own id to tmpfs and
#    reports it back with the inherited variable; then all reboot.
#
# Prints one row per clone: restore time, what it reported, RSS and PSS. PSS
# splits shared pages between the processes sharing them, so total PSS well
# below total RSS is the copy-on-write sharing at work.
#
# Exits 0 only if every clone reported its own id and the inherited value,
# and exited cleanly. Every wait is bounded (CLAUDE.md rule 2).

set -euo pipefail

usage() { echo "usage: clone-fleet.sh N [--fresh]   (1 <= N <= 64)" >&2; exit 2; }
[[ $# -ge 1 ]] || usage
n="$1"; shift
fresh=0
for arg in "$@"; do
    case "$arg" in
        --fresh) fresh=1 ;;
        *) usage ;;
    esac
done
[[ "$n" =~ ^[0-9]+$ ]] && (( n >= 1 && n <= 64 )) || usage

root="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
work="$root/target/clone-fleet"
base="$work/base.snap"
vmm="$root/target/release/tinyvmm"
PROMPT='tinyvmm:/# '
WAIT_SECS=30      # per wait for guest output
VMM_TIMEOUT=60    # tinyvmm's own deadline per VM

if [[ ! -f "$root/guest/cache/vmlinux" || ! -f "$root/guest/cache/busybox" ]]; then
    "$root/scripts/fetch-guest.sh"
fi
make -s -C "$root/guest" initramfs
cargo build --release --quiet --manifest-path "$root/Cargo.toml" --bin tinyvmm
mkdir -p "$work"

pids=()
cleanup() {
    for pid in "${pids[@]}"; do kill "$pid" 2>/dev/null || true; done
}
trap cleanup EXIT

# wait_for FILE TEXT: until TEXT appears in FILE, or fail after WAIT_SECS.
wait_for() {
    local file="$1" text="$2" deadline=$((SECONDS + WAIT_SECS))
    until grep -qF -- "$text" "$file" 2>/dev/null; do
        if (( SECONDS >= deadline )); then
            echo "clone-fleet: timed out after ${WAIT_SECS}s waiting for '$text' in $file:" >&2
            tail -n 20 "$file" >&2
            exit 1
        fi
        sleep 0.05
    done
}

# start NAME ARGS...: run tinyvmm with stdin from a FIFO (left open on fd
# 10+slot) and console + messages in $work/NAME.log.
slot=0
start() {
    local name="$1"; shift
    rm -f "$work/$name.in" "$work/$name.log"
    mkfifo "$work/$name.in"
    "$vmm" "$@" --timeout "$VMM_TIMEOUT" < "$work/$name.in" > "$work/$name.log" 2>&1 &
    pids+=("$!")
    eval "exec $((10 + slot))>\"\$work/\$name.in\""
    slot=$((slot + 1))
}
send() { local fd=$((10 + $1)); printf '%s\n' "$2" >&"$fd"; }

if (( fresh )) || [[ ! -f "$base" ]]; then
    echo "clone-fleet: booting the base VM and snapshotting it mid-session"
    start base --kernel "$root/guest/cache/vmlinux" --initrd "$root/guest/build/initramfs.cpio" --snapshot "$base"
    wait_for "$work/base.log" "$PROMPT"
    send 0 'X=base-$((6*7)); snapshot-now'
    if ! wait "${pids[0]}"; then
        echo "clone-fleet: the base VM failed:" >&2; tail -n 30 "$work/base.log" >&2; exit 1
    fi
    grep -h "snapshot written" "$work/base.log" | sed 's/^/  /'
    eval "exec 10>&-"
    pids=(); slot=0
fi

echo "clone-fleet: restoring $n clones of $base"
for ((i = 0; i < n; i++)); do
    start "clone$i" --restore "$base"
done
# Every clone at its prompt: all N are running at once.
for ((i = 0; i < n; i++)); do wait_for "$work/clone$i.log" "$PROMPT"; done

# Memory while all N are alive. PSS needs /proc/PID/smaps_rollup (own processes).
declare -a rss pss
for ((i = 0; i < n; i++)); do
    rss[i]=$(awk '/^Rss:/ {print $2}' "/proc/${pids[i]}/smaps_rollup")
    pss[i]=$(awk '/^Pss:/ {print $2}' "/proc/${pids[i]}/smaps_rollup")
done

for ((i = 0; i < n; i++)); do
    # "CLONE""-REPORT": the shell's echo of this line cannot match the grep.
    send "$i" "echo clone-$i > /tmp/f; echo \"CLONE\"\"-REPORT\" id=\$(cat /tmp/f) x=\$X"
done
for ((i = 0; i < n; i++)); do wait_for "$work/clone$i.log" "CLONE-REPORT"; done
for ((i = 0; i < n; i++)); do send "$i" "reboot -f"; done

failed=0
printf '\n%-8s %10s  %-28s %8s %8s  %s\n' clone restore report "RSS MiB" "PSS MiB" exit
tot_rss=0; tot_pss=0
for ((i = 0; i < n; i++)); do
    status=0; wait "${pids[i]}" || status=$?
    log="$work/clone$i.log"
    ms=$(grep -o 'in [0-9.]* ms (metadata' "$log" | awk '{print $2}')
    report=$(grep -a '^CLONE-REPORT' "$log" | head -1 | tr -d '\r' | cut -d' ' -f2-)
    printf '%-8s %8s ms  %-28s %8.1f %8.1f  %s\n' "clone$i" "${ms:-?}" "$report" \
        "$(awk "BEGIN { print ${rss[i]} / 1024 }")" "$(awk "BEGIN { print ${pss[i]} / 1024 }")" "$status"
    tot_rss=$((tot_rss + rss[i])); tot_pss=$((tot_pss + pss[i]))
    if [[ "$report" != "id=clone-$i x=base-42" || $status -ne 0 ]]; then
        failed=1
    fi
done
pids=()
printf '%-8s %10s  %-28s %8.1f %8.1f\n' total "" "" "$(awk "BEGIN { print $tot_rss / 1024 }")" "$(awk "BEGIN { print $tot_pss / 1024 }")"
echo "  (snapshot RAM: $(( $(stat -c %s "$base") >> 20 )) MiB per clone, mapped copy-on-write; logs in $work)"

if (( failed )); then
    echo "clone-fleet: FAILED: a clone reported the wrong state or exited non-zero" >&2
    exit 1
fi
echo "clone-fleet: OK: $n clones ran concurrently, each isolated, each with the inherited state"
