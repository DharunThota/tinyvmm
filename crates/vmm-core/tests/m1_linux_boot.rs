//! M1 acceptance test: the pinned Linux kernel boots under tinyvmm, prints its
//! messages over the 8250 UART, reaches the initramfs shell, runs a command
//! typed over serial, and stops cleanly on `reboot -f`.
//!
//! Drives the real `tinyvmm` binary, exactly as `scripts/run-guest.sh` does.
//! Runs unprivileged (C4): it needs `/dev/kvm` access, as the M0 tests do.
//! Deadlines and artifact handling: see `common/mod.rs`.

mod common;

use common::{guest_artifacts, Guest, INIT_MARKER, PROMPT};

#[test]
fn linux_boots_to_a_shell_over_serial_and_reboots_cleanly() {
    let (kernel, initrd) = guest_artifacts();
    let mut guest = Guest::spawn("boot", &["--kernel".as_ref(), kernel.as_os_str(), "--initrd".as_ref(), initrd.as_os_str()]);

    // 1. Kernel messages over the UART.
    guest.wait_for("Linux version 5.10.245");
    // 2. The kernel ran /init from the initramfs.
    guest.wait_for(INIT_MARKER);
    // 3. The shell prompt.
    guest.wait_for(PROMPT);

    // 4. Serial input reaches the shell and the shell evaluates it: the guest
    //    computes 6*7, so "m1-42" cannot be a mere echo of what was typed.
    guest.send("echo m1-$((6*7))\n");
    guest.wait_for("\nm1-42");
    guest.wait_for(PROMPT);

    // 5. A guest-initiated reset stops the VMM cleanly.
    guest.send("reboot -f\n");
    guest.wait_for("reboot: Restarting system");
    let (status, stderr) = guest.wait_exit();
    let text = guest.console();

    assert!(status.success(), "tinyvmm exited with {status:?}; stderr:\n{stderr}\nconsole:\n{text}");
    assert!(stderr.contains("guest requested reset"), "unexpected stop reason; stderr:\n{stderr}");
    assert!(!text.contains("Kernel panic"), "guest panicked; console:\n{text}");
    // Regression check for the M1 boot hang: without IA32_MISC_ENABLE's
    // fast-string bit the guest logs this, and its memmove corrupts memory
    // (see `setup_pc_vcpu` in vm.rs).
    assert!(
        !text.contains("Disabled fast string operations"),
        "guest saw fast strings disabled; console:\n{text}"
    );
}
