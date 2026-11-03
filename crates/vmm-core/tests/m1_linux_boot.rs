//! M1 acceptance test: the pinned Linux kernel boots under tinyvmm, prints its
//! messages over the 8250 UART, reaches the initramfs shell, runs a command
//! typed over serial, and stops cleanly on `reboot -f`.
//!
//! Drives the real `tinyvmm` binary, exactly as `scripts/run-guest.sh` does.
//! Runs unprivileged (C4): it needs `/dev/kvm` access, as the M0 tests do.
//!
//! Guest artifacts: `guest/cache/vmlinux` and BusyBox come from
//! `scripts/fetch-guest.sh` (a download, so the test does not do it itself);
//! the initramfs is built here with `make -C guest initramfs`.
//!
//! CLAUDE.md rule 2: the whole session runs under a wall-clock deadline, both
//! inside the VMM (`--timeout`, which ends in the C5 diagnostic) and here (the
//! child is killed if it overruns), so a hung guest fails the test.

use std::io::{Read, Write};
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::sync::mpsc;
use std::thread;
use std::time::{Duration, Instant};

/// Generous: the boot to a prompt takes about 0.2 s of guest time.
const VMM_TIMEOUT_SECS: u64 = 20;
const TEST_TIMEOUT: Duration = Duration::from_secs(30);

/// What /init prints and the prompt it sets (guest/initramfs/init).
const INIT_MARKER: &str = "tinyvmm-init: userspace reached, kernel 5.10.245";
const PROMPT: &str = "tinyvmm:/# ";

fn repo_root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../..")
}

/// Accumulates the guest console and waits for text to appear in it.
struct Console {
    rx: mpsc::Receiver<Vec<u8>>,
    seen: Vec<u8>,
    started: Instant,
}

impl Console {
    fn text(&self) -> String {
        String::from_utf8_lossy(&self.seen).into_owned()
    }

    /// Block until `needle` has appeared after byte offset `from`; return the
    /// offset just past it. Panics, with the console so far, at the deadline.
    fn wait_for(&mut self, child: &mut Child, needle: &str, from: usize) -> usize {
        loop {
            if let Some(pos) = find(&self.seen[from..], needle.as_bytes()) {
                return from + pos + needle.len();
            }
            let left = TEST_TIMEOUT.saturating_sub(self.started.elapsed());
            match self.rx.recv_timeout(left) {
                Ok(chunk) => self.seen.extend_from_slice(&chunk),
                Err(mpsc::RecvTimeoutError::Timeout) => {
                    let _ = child.kill();
                    panic!("timed out after {TEST_TIMEOUT:?} waiting for {needle:?}; console:\n{}", self.text());
                }
                Err(mpsc::RecvTimeoutError::Disconnected) => {
                    let status = child.wait();
                    panic!("tinyvmm exited ({status:?}) before {needle:?} appeared; console:\n{}", self.text());
                }
            }
        }
    }
}

fn find(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    haystack.windows(needle.len()).position(|w| w == needle)
}

#[test]
fn linux_boots_to_a_shell_over_serial_and_reboots_cleanly() {
    let root = repo_root();
    let kernel = root.join("guest/cache/vmlinux");
    assert!(
        kernel.exists(),
        "{} is missing: run ./scripts/fetch-guest.sh (downloads the pinned kernel and BusyBox)",
        kernel.display()
    );
    let make = Command::new("make")
        .args(["-s", "-C"])
        .arg(root.join("guest"))
        .arg("initramfs")
        .status()
        .expect("cannot run make");
    assert!(make.success(), "make -C guest initramfs failed");
    let initrd = root.join("guest/build/initramfs.cpio");

    let mut child = Command::new(env!("CARGO_BIN_EXE_tinyvmm"))
        .arg("--kernel")
        .arg(&kernel)
        .arg("--initrd")
        .arg(&initrd)
        .args(["--timeout", &VMM_TIMEOUT_SECS.to_string()])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("cannot start tinyvmm");

    let mut stdout = child.stdout.take().unwrap();
    let (tx, rx) = mpsc::channel();
    thread::spawn(move || {
        let mut buf = [0u8; 4096];
        while let Ok(n) = stdout.read(&mut buf) {
            if n == 0 || tx.send(buf[..n].to_vec()).is_err() {
                break;
            }
        }
    });
    let mut stderr = child.stderr.take().unwrap();
    let stderr_reader = thread::spawn(move || {
        let mut s = String::new();
        let _ = stderr.read_to_string(&mut s);
        s
    });

    let mut console = Console { rx, seen: Vec::new(), started: Instant::now() };
    let mut stdin = child.stdin.take().unwrap();

    // 1. Kernel messages over the UART.
    let after_banner = console.wait_for(&mut child, "Linux version 5.10.245", 0);
    // 2. The kernel ran /init from the initramfs.
    let after_init = console.wait_for(&mut child, INIT_MARKER, after_banner);
    // 3. The shell prompt.
    let after_prompt = console.wait_for(&mut child, PROMPT, after_init);

    // 4. Serial input reaches the shell and the shell evaluates it: the guest
    //    computes 6*7, so "m1-42" cannot be a mere echo of what was typed.
    stdin.write_all(b"echo m1-$((6*7))\n").unwrap();
    let after_echo = console.wait_for(&mut child, "\nm1-42", after_prompt);
    let after_prompt = console.wait_for(&mut child, PROMPT, after_echo);

    // 5. A guest-initiated reset stops the VMM cleanly.
    stdin.write_all(b"reboot -f\n").unwrap();
    console.wait_for(&mut child, "reboot: Restarting system", after_prompt);

    let deadline = console.started + TEST_TIMEOUT;
    let status = loop {
        if let Some(status) = child.try_wait().unwrap() {
            break status;
        }
        if Instant::now() > deadline {
            let _ = child.kill();
            panic!("tinyvmm did not exit after the guest reset; console:\n{}", console.text());
        }
        thread::sleep(Duration::from_millis(20));
    };
    let stderr = stderr_reader.join().unwrap();
    let text = console.text();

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
