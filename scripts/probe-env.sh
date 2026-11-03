#!/usr/bin/env bash
#
# probe-env.sh — verify this host can run tinyvmm before any code is written.
#
# Checks, in order:
#   1. /dev/kvm exists and is openable read-write WITHOUT sudo   (SRS 2.2, C4)
#   2. Host kernel version is recorded and meets the >= 6.1 baseline (SRS 2.2, A3)
#   3. vm.unprivileged_userfaultfd = 1                            (SRS 2.2, FR-5.1)
#   4. Rust toolchain (cargo/rustc) present and usable
#   5. Pinned guest vmlinux present                               (SRS A1) - M1+, informational
#
# Exit status: 0 if every REQUIRED check passes, 1 otherwise.
# Checks marked INFO never fail the script; they report readiness for later milestones.

set -u

pass_count=0
fail_count=0
warn_count=0

ok()   { printf '  \033[32m[ OK ]\033[0m %s\n' "$*"; pass_count=$((pass_count + 1)); }
bad()  { printf '  \033[31m[FAIL]\033[0m %s\n' "$*"; fail_count=$((fail_count + 1)); }
warn() { printf '  \033[33m[INFO]\033[0m %s\n' "$*"; warn_count=$((warn_count + 1)); }
note() { printf '         %s\n' "$*"; }
hdr()  { printf '\n\033[1m%s\033[0m\n' "$*"; }

printf '\033[1mtinyvmm environment probe\033[0m\n'
printf 'host: %s   date: %s\n' "$(hostname 2>/dev/null || echo unknown)" "$(date -Is)"

# ---------------------------------------------------------------------------
# 1. /dev/kvm, unprivileged
# ---------------------------------------------------------------------------
hdr '1. KVM device'

if [[ ! -e /dev/kvm ]]; then
    bad "/dev/kvm does not exist"
    note "Hardware virtualization may be disabled in firmware, or the kvm_intel/kvm_amd"
    note "module is not loaded. Check: lsmod | grep kvm"
else
    ok "/dev/kvm exists"
    note "$(ls -l /dev/kvm)"

    # The real question is not the permission bits but whether THIS user can open it
    # read-write. C4 forbids sudo anywhere in the test path, so probe it as ourselves.
    if [[ -r /dev/kvm && -w /dev/kvm ]]; then
        ok "/dev/kvm is readable and writable by $(id -un)"
    else
        bad "/dev/kvm is not read-write for $(id -un)"
        note "Add yourself to the 'kvm' group: sudo usermod -aG kvm $(id -un)"
        note "then log out and back in (or: newgrp kvm)."
    fi

    # Actually open it. Permission bits can lie (ACLs, LSM policy, container seccomp).
    if exec 9<>/dev/kvm 2>/dev/null; then
        exec 9>&-
        ok "/dev/kvm opened O_RDWR successfully without sudo"
    else
        bad "/dev/kvm could not be opened O_RDWR as $(id -un)"
    fi
fi

# CPU virtualization extensions - not strictly required to open /dev/kvm, but if
# these are absent then KVM_CREATE_VM will fail later with a confusing ENODEV.
if grep -qE '^flags.*\b(vmx|svm)\b' /proc/cpuinfo; then
    if grep -qE '^flags.*\bvmx\b' /proc/cpuinfo; then
        ok "CPU reports Intel VT-x (vmx)"
    else
        ok "CPU reports AMD-V (svm)"
    fi
else
    bad "CPU reports neither vmx nor svm in /proc/cpuinfo"
    note "Hardware virtualization is disabled in BIOS/UEFI, or this is a nested guest"
    note "without exposed virtualization extensions."
fi

# ---------------------------------------------------------------------------
# 2. Host kernel version
# ---------------------------------------------------------------------------
hdr '2. Host kernel'

kernel_release="$(uname -r)"
ok "kernel release: ${kernel_release}"
note "$(uname -srmo)"

# SRS 2.2 requires >= 6.1. Parse only the leading major.minor; Arch appends
# -arch1-N and similar suffixes that must not confuse the comparison.
kver_major="$(printf '%s' "$kernel_release" | cut -d. -f1)"
kver_minor="$(printf '%s' "$kernel_release" | cut -d. -f2 | tr -cd '0-9')"

if [[ -n "$kver_major" && -n "$kver_minor" ]]; then
    if (( kver_major > 6 || (kver_major == 6 && kver_minor >= 1) )); then
        ok "kernel ${kver_major}.${kver_minor} meets the >= 6.1 baseline (SRS 2.2)"
    else
        bad "kernel ${kver_major}.${kver_minor} is below the required 6.1 baseline"
    fi
else
    warn "could not parse kernel version from '${kernel_release}'"
fi

# SRS A3: the baseline must be recorded and held fixed. Emit a line the README
# can copy verbatim, so a mid-project Arch upgrade is visible rather than silent.
note "record for README (SRS A3): host kernel ${kernel_release}"

# ---------------------------------------------------------------------------
# 3. userfaultfd availability
# ---------------------------------------------------------------------------
hdr '3. userfaultfd (needed from M4; checked now so it cannot surprise us later)'

uffd_sysctl=/proc/sys/vm/unprivileged_userfaultfd
if [[ -r "$uffd_sysctl" ]]; then
    uffd_value="$(cat "$uffd_sysctl")"
    if [[ "$uffd_value" == "1" ]]; then
        ok "vm.unprivileged_userfaultfd = 1"
    else
        # M4 is far away; this is not a blocker for M0, but it IS a blocker for FR-5
        # and the fix requires root, so the user should know now rather than in October.
        warn "vm.unprivileged_userfaultfd = ${uffd_value} (SRS 2.2 requires 1, needed at M4)"
        note "Temporary:  sudo sysctl vm.unprivileged_userfaultfd=1"
        note "Persistent: echo 'vm.unprivileged_userfaultfd = 1' | sudo tee /etc/sysctl.d/99-tinyvmm.conf"
    fi
else
    warn "${uffd_sysctl} not present"
    note "Kernel may lack CONFIG_USERFAULTFD, or the sysctl is unavailable on this build."
fi

# ---------------------------------------------------------------------------
# 4. Rust toolchain
# ---------------------------------------------------------------------------
hdr '4. Rust toolchain'

if command -v cargo >/dev/null 2>&1; then
    ok "cargo: $(cargo --version)"
else
    bad "cargo not found in PATH"
    note "Install via rustup: https://rustup.rs"
fi

if command -v rustc >/dev/null 2>&1; then
    ok "rustc: $(rustc --version)"
    host_triple="$(rustc -vV | awk '/^host:/ {print $2}')"
    if [[ "$host_triple" == x86_64-* ]]; then
        ok "host triple: ${host_triple}"
    else
        bad "host triple is ${host_triple}; tinyvmm targets x86_64 only (SRS 2.2)"
    fi
else
    bad "rustc not found in PATH"
fi

if command -v cargo-clippy >/dev/null 2>&1 || cargo clippy --version >/dev/null 2>&1; then
    ok "clippy: $(cargo clippy --version 2>/dev/null || echo present)"
else
    warn "clippy not installed (CLAUDE.md lints with 'cargo clippy -- -D warnings')"
    note "Install: rustup component add clippy"
fi

# ---------------------------------------------------------------------------
# 5. Pinned guest kernel  (M1+; informational at M0)
# ---------------------------------------------------------------------------
hdr '5. Guest kernel image (M1+, informational)'

if [[ -f guest/vmlinux ]]; then
    ok "guest/vmlinux present ($(stat -c %s guest/vmlinux) bytes)"
else
    warn "guest/vmlinux not present - required from M1, not from M0"
fi

# ---------------------------------------------------------------------------
# Summary
# ---------------------------------------------------------------------------
hdr 'Summary'
printf '  passed: %d   failed: %d   informational: %d\n\n' \
    "$pass_count" "$fail_count" "$warn_count"

if (( fail_count > 0 )); then
    printf '\033[31mEnvironment is NOT ready. Resolve the FAIL items above before building.\033[0m\n'
    exit 1
fi

printf '\033[32mEnvironment is ready for M0.\033[0m\n'
exit 0
