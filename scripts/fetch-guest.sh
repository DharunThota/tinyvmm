#!/usr/bin/env bash
#
# fetch-guest.sh - download the pinned guest kernel and BusyBox into guest/cache/.
#
# SRS NFR-5 (reproducibility) pins the guest kernel. It is pinned here by URL
# and SHA-256 instead of being committed: the kernel is 39 MB, and git keeps
# every version of a binary forever. A file whose hash does not match is
# deleted and the script fails; nothing unverified is ever used.
#
# Idempotent: files already present with the right hash are not re-downloaded.

set -euo pipefail

root="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
cache="$root/guest/cache"
mkdir -p "$cache"

# name | sha256 | url
artifacts=(
  # Firecracker's CI guest kernel, built without ACPI (SRS C2). Linux 5.10.245.
  "vmlinux|f0a51f71683c1e7f96663678fea541297d9f2ba55235a6091fb1b5e022c636fc|https://s3.amazonaws.com/spec.ccfc.min/firecracker-ci/v1.15/x86_64/vmlinux-5.10.245-no-acpi"
  # The kernel's build configuration, kept so the options M1 relies on can be checked.
  "vmlinux.config|4367dfe47523bfc53cc0318de50b21a75ef15ed303b11b9f21905ef14d932b93|https://s3.amazonaws.com/spec.ccfc.min/firecracker-ci/v1.15/x86_64/vmlinux-5.10.245-no-acpi.config"
  # Statically linked BusyBox 1.35.0 (musl): the initramfs shell and tools.
  # It only ever runs inside the guest, never on the host.
  "busybox|6e123e7f3202a8c1e9b1f94d8941580a25135382b99e8d3e34fb858bba311348|https://busybox.net/downloads/binaries/1.35.0-x86_64-linux-musl/busybox"
)

for entry in "${artifacts[@]}"; do
    IFS='|' read -r name sha url <<<"$entry"
    dest="$cache/$name"

    if [[ -f "$dest" ]] && echo "$sha  $dest" | sha256sum --check --status; then
        echo "ok        $name (cached, hash verified)"
        continue
    fi

    echo "fetching  $name"
    curl --fail --silent --show-error --location --max-time 300 -o "$dest.part" "$url"
    if ! echo "$sha  $dest.part" | sha256sum --check --status; then
        rm -f "$dest.part"
        echo "FAIL      $name: SHA-256 mismatch, file deleted. Expected $sha" >&2
        exit 1
    fi
    mv "$dest.part" "$dest"
    echo "ok        $name (downloaded, hash verified)"
done
