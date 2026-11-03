#!/usr/bin/env bash
#
# run-guest.sh [tinyvmm options...] - boot the pinned Linux guest to its
# initramfs shell, with the serial console on this terminal (M1).
#
# Fetches the pinned guest artifacts if they are missing (scripts/fetch-guest.sh,
# checksum-verified), builds the initramfs and the VMM, then runs tinyvmm.
# Extra arguments go to tinyvmm, e.g. --timeout 60 or --mem 512.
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

"$root/target/release/tinyvmm" \
    --kernel "$root/guest/cache/vmlinux" \
    --initrd "$root/guest/build/initramfs.cpio" \
    "$@"
