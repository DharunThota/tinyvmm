#!/usr/bin/env bash
#
# run-guest.sh [tinyvmm options...] - boot the pinned Linux guest to its
# initramfs shell, with the serial console on this terminal (M1).
# run-guest.sh --restore SNAPSHOT [options...] - resume a snapshot instead (M3).
#
# Fetches the pinned guest artifacts if they are missing (scripts/fetch-guest.sh,
# checksum-verified), builds the initramfs and the VMM, then runs tinyvmm.
# Extra arguments go to tinyvmm, e.g. --timeout 60, --mem 512, or
# --snapshot PATH (then type `snapshot-now` in the guest to take it).
#
# In the guest shell, `reboot -f` stops the VM cleanly (exit status 0).
# Ctrl-C kills the VMM from the host side.

set -euo pipefail

root="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"

if [[ ! -f "$root/guest/cache/vmlinux" || ! -f "$root/guest/cache/busybox" ]]; then
    "$root/scripts/fetch-guest.sh"
fi
make -s -C "$root/guest" initramfs
cargo build --release --quiet --manifest-path "$root/Cargo.toml" --bin tinyvmm

# The guest shell echoes what it receives, so turn off the terminal's own echo
# and line buffering (keeping Ctrl-C as a signal), and restore them on exit.
if [[ -t 0 ]]; then
    saved="$(stty -g)"
    trap 'stty "$saved"' EXIT
    stty -echo -icanon min 1
fi

# A restore takes kernel, initramfs and RAM size from the snapshot itself.
boot_args=(--kernel "$root/guest/cache/vmlinux" --initrd "$root/guest/build/initramfs.cpio")
for arg in "$@"; do
    if [[ "$arg" == --restore ]]; then
        boot_args=()
    fi
done

"$root/target/release/tinyvmm" "${boot_args[@]}" "$@"
