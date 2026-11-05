# guest.sh - helpers for scripts that drive tinyvmm guests over their serial
# console. Source it after setting:
#
#   root  repository root
#   work  directory for FIFOs and logs
#   tag   prefix for error messages
#
# Every wait is bounded (CLAUDE.md rule 2); a timeout prints the tail of the
# guest's log and exits 1. Guests still running when the script exits are
# killed.

vmm="$root/target/release/tinyvmm"
PROMPT='tinyvmm:/# '
WAIT_SECS=${WAIT_SECS:-30}      # per wait for guest output
VMM_TIMEOUT=${VMM_TIMEOUT:-60}  # tinyvmm's own deadline per VM

# Fetch and build everything a guest run needs.
prepare_guest() {
    if [[ ! -f "$root/guest/cache/vmlinux" || ! -f "$root/guest/cache/busybox" ]]; then
        "$root/scripts/fetch-guest.sh"
    fi
    make -s -C "$root/guest" initramfs
    cargo build --release --quiet --manifest-path "$root/Cargo.toml" --bin tinyvmm
    mkdir -p "$work"
}

pids=()
slot=0
_kill_guests() {
    for pid in "${pids[@]}"; do kill "$pid" 2>/dev/null || true; done
}
trap _kill_guests EXIT

# wait_for FILE TEXT: until TEXT appears in FILE, or fail after WAIT_SECS.
wait_for() {
    local file="$1" text="$2" deadline=$((SECONDS + WAIT_SECS))
    until grep -qaF -- "$text" "$file" 2>/dev/null; do
        if (( SECONDS >= deadline )); then
            echo "$tag: timed out after ${WAIT_SECS}s waiting for '$text' in $file:" >&2
            tail -n 20 "$file" >&2
            exit 1
        fi
        sleep 0.05
    done
}

# start NAME ARGS...: run tinyvmm ARGS with stdin from a FIFO and console and
# messages in $work/NAME.log. Prints nothing; the guest's slot number (for
# send) is its start order, from 0, and its PID is ${pids[slot]}.
start() {
    local name="$1"; shift
    rm -f "$work/$name.in" "$work/$name.log"
    mkfifo "$work/$name.in"
    "$vmm" "$@" --timeout "$VMM_TIMEOUT" < "$work/$name.in" > "$work/$name.log" 2>&1 &
    pids+=("$!")
    # Keep the FIFO's write end open on fd 10+slot, so the guest's stdin
    # stays open between sends.
    eval "exec $((10 + slot))>\"\$work/\$name.in\""
    slot=$((slot + 1))
}

# start_clone NAME SNAPSHOT [ARGS...]: start NAME restored from SNAPSHOT, with
# its barrier ready lines (--ready-fd) going to $work/NAME.ready.
start_clone() {
    local name="$1" snap="$2"; shift 2
    rm -f "$work/$name.ready"
    : > "$work/$name.ready"
    start "$name" --restore "$snap" --ready-fd 3 "$@" 3>"$work/$name.ready"
}

# send SLOT LINE: type LINE into that guest's console.
send() { local fd=$((10 + $1)); printf '%s\n' "$2" >&"$fd"; }

# forget_guests: after every started guest has exited, close their FIFOs and
# start slot numbering again from 0.
forget_guests() {
    local i
    for ((i = 0; i < slot; i++)); do eval "exec $((10 + i))>&-"; done
    pids=(); slot=0
}
