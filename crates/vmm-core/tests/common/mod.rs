//! Shared harness for the tests that drive the real `tinyvmm` binary with the
//! pinned Linux guest (M1, M3).
//!
//! CLAUDE.md rule 2: every guest runs under two deadlines. tinyvmm's own
//! `--timeout` ends in the C5 diagnostic; the harness's `TEST_TIMEOUT` kills
//! the process if even that fails. A waiting call panics with the console
//! captured so far, so a stuck guest is a readable failure, never a hang.

#![allow(dead_code)] // each test binary uses a different subset

use std::io::{BufRead, BufReader, Read, Write};
use std::os::fd::{FromRawFd, OwnedFd};
use std::os::unix::process::CommandExt;
use std::path::PathBuf;
use std::process::{Child, ChildStdin, Command, ExitStatus, Stdio};
use std::sync::mpsc;
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

/// tinyvmm's own deadline. Generous: a boot to the prompt takes ~0.2 s of
/// guest time and a restore ~3 ms.
pub const VMM_TIMEOUT_SECS: u64 = 20;
/// The harness's deadline per guest, which outlasts the VMM's.
pub const TEST_TIMEOUT: Duration = Duration::from_secs(30);

/// What /init prints and the prompt it sets (guest/initramfs/init).
pub const INIT_MARKER: &str = "tinyvmm-init: userspace reached, kernel 5.10.245";
pub const PROMPT: &str = "tinyvmm:/# ";

pub fn repo_root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../..")
}

/// The pinned kernel and a freshly built initramfs.
pub fn guest_artifacts() -> (PathBuf, PathBuf) {
    let root = repo_root();
    let kernel = root.join("guest/cache/vmlinux");
    assert!(
        kernel.exists(),
        "{} is missing: run ./scripts/fetch-guest.sh (downloads the pinned kernel and BusyBox)",
        kernel.display()
    );
    // make is idempotent, so concurrent test binaries at worst rebuild the
    // same bytes; the M1 and M3 tests are separate binaries run one at a time.
    let make = Command::new("make")
        .args(["-s", "-C"])
        .arg(root.join("guest"))
        .arg("initramfs")
        .status()
        .expect("cannot run make");
    assert!(make.success(), "make -C guest initramfs failed");
    (kernel, root.join("guest/build/initramfs.cpio"))
}

/// One running `tinyvmm` with its console captured.
pub struct Guest {
    pub name: String,
    child: Child,
    stdin: Option<ChildStdin>,
    rx: mpsc::Receiver<Vec<u8>>,
    seen: Vec<u8>,
    /// Console offset after the last successful wait.
    cursor: usize,
    stderr: Option<JoinHandle<String>>,
    started: Instant,
    /// Lines tinyvmm wrote to `--ready-fd 3`, if spawned with one.
    ready: Option<mpsc::Receiver<String>>,
}

impl Guest {
    /// Start `tinyvmm` with `args`, plus `--timeout`.
    pub fn spawn(name: &str, args: &[&std::ffi::OsStr]) -> Guest {
        Guest::spawn_inner(name, args, false)
    }

    /// As [`Guest::spawn`], plus `--ready-fd 3` connected to a pipe whose
    /// lines [`Guest::wait_ready`] returns: the control plane's view (M7).
    pub fn spawn_with_ready(name: &str, args: &[&std::ffi::OsStr]) -> Guest {
        Guest::spawn_inner(name, args, true)
    }

    fn spawn_inner(name: &str, args: &[&std::ffi::OsStr], with_ready: bool) -> Guest {
        let mut command = Command::new(env!("CARGO_BIN_EXE_tinyvmm"));
        command.args(args).args(["--timeout", &VMM_TIMEOUT_SECS.to_string()]);
        let mut ready_read = None;
        if with_ready {
            let mut fds = [0; 2];
            // SAFETY: pipe2 writes two descriptors into `fds`, which we then
            // own; O_CLOEXEC keeps them out of every other child.
            assert_eq!(unsafe { libc::pipe2(fds.as_mut_ptr(), libc::O_CLOEXEC) }, 0, "pipe2");
            // SAFETY: both are fresh descriptors from pipe2, owned only here.
            let (read, write) = unsafe { (OwnedFd::from_raw_fd(fds[0]), OwnedFd::from_raw_fd(fds[1])) };
            let write_fd = fds[1];
            // SAFETY: runs in the child between fork and exec, where only
            // async-signal-safe calls are allowed; dup2 is one. It installs
            // the pipe's write end as fd 3, without O_CLOEXEC, for tinyvmm.
            unsafe {
                command.pre_exec(move || {
                    if libc::dup2(write_fd, 3) < 0 {
                        return Err(std::io::Error::last_os_error());
                    }
                    Ok(())
                });
            }
            command.args(["--ready-fd", "3"]);
            ready_read = Some((read, write));
        }
        let mut child = command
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
        let stderr = thread::spawn(move || {
            let mut s = String::new();
            let _ = stderr.read_to_string(&mut s);
            s
        });
        let stdin = child.stdin.take();
        let ready = ready_read.map(|(read, write)| {
            drop(write); // the child has its copy; ours would keep the pipe open
            let (tx, rx) = mpsc::channel();
            thread::spawn(move || {
                for line in BufReader::new(std::fs::File::from(read)).lines().map_while(Result::ok) {
                    if tx.send(line).is_err() {
                        break;
                    }
                }
            });
            rx
        });
        Guest {
            name: name.to_string(),
            child,
            stdin,
            rx,
            seen: Vec::new(),
            cursor: 0,
            stderr: Some(stderr),
            started: Instant::now(),
            ready,
        }
    }

    /// The next line tinyvmm writes to the ready pipe, which must start with
    /// `prefix` ("ready", "acknowledged", ...). Panics on a different line,
    /// or after `within`.
    pub fn wait_ready(&mut self, prefix: &str, within: Duration) -> String {
        let rx = self.ready.as_ref().expect("spawned without spawn_with_ready");
        match rx.recv_timeout(within) {
            Ok(line) if line.starts_with(prefix) => line,
            Ok(line) => panic!("[{}] expected a '{prefix}' line on the ready pipe, got: {line}", self.name),
            Err(_) => panic!(
                "[{}] no '{prefix}' line on the ready pipe within {within:?}; console:\n{}",
                self.name,
                self.console()
            ),
        }
    }

    /// Whether a ready-pipe line arrives within `within` (it is consumed).
    pub fn ready_line_within(&mut self, within: Duration) -> Option<String> {
        self.ready.as_ref().expect("spawned without spawn_with_ready").recv_timeout(within).ok()
    }

    /// Host time since this guest's process was started.
    pub fn elapsed(&self) -> Duration {
        self.started.elapsed()
    }

    pub fn console(&self) -> String {
        String::from_utf8_lossy(&self.seen).into_owned()
    }

    /// Block until `needle` appears after the previous match; return the
    /// console text between the previous match and the end of this one.
    pub fn wait_for(&mut self, needle: &str) -> String {
        let from = self.cursor;
        let end = self.wait_from(from, needle);
        let between = String::from_utf8_lossy(&self.seen[from..end]).into_owned();
        self.cursor = end;
        between
    }

    /// Block until `needle` appears anywhere in the console so far, for
    /// output whose position relative to other output is not fixed (another
    /// process writing to the same console). Does not move the cursor.
    pub fn wait_for_anywhere(&mut self, needle: &str) {
        self.wait_from(0, needle);
    }

    /// Offset just past the first `needle` at or after `from`, waiting for it.
    fn wait_from(&mut self, from: usize, needle: &str) -> usize {
        loop {
            if let Some(pos) = find(&self.seen[from..], needle.as_bytes()) {
                return from + pos + needle.len();
            }
            let left = TEST_TIMEOUT.saturating_sub(self.started.elapsed());
            match self.rx.recv_timeout(left) {
                Ok(chunk) => self.seen.extend_from_slice(&chunk),
                Err(mpsc::RecvTimeoutError::Timeout) => {
                    let _ = self.child.kill();
                    panic!(
                        "[{}] timed out after {TEST_TIMEOUT:?} waiting for {needle:?}; console:\n{}",
                        self.name,
                        self.console()
                    );
                }
                Err(mpsc::RecvTimeoutError::Disconnected) => {
                    let status = self.child.wait();
                    let stderr = self.stderr.take().map(|h| h.join().unwrap()).unwrap_or_default();
                    panic!(
                        "[{}] tinyvmm exited ({status:?}) before {needle:?} appeared; stderr:\n{stderr}\nconsole:\n{}",
                        self.name,
                        self.console()
                    );
                }
            }
        }
    }

    /// Type `line` into the guest console.
    pub fn send(&mut self, line: &str) {
        self.stdin.as_mut().expect("stdin open").write_all(line.as_bytes()).unwrap();
    }

    /// Wait for the process to exit. Returns its status and stderr; the
    /// console stays available through [`Guest::console`].
    pub fn wait_exit(&mut self) -> (ExitStatus, String) {
        drop(self.stdin.take());
        let deadline = self.started + TEST_TIMEOUT;
        let status = loop {
            if let Some(status) = self.child.try_wait().unwrap() {
                break status;
            }
            if Instant::now() > deadline {
                let _ = self.child.kill();
                panic!("[{}] tinyvmm did not exit in time; console:\n{}", self.name, self.console());
            }
            thread::sleep(Duration::from_millis(20));
        };
        // Drain whatever console output is still in flight.
        while let Ok(chunk) = self.rx.recv_timeout(Duration::from_millis(200)) {
            self.seen.extend_from_slice(&chunk);
        }
        let stderr = self.stderr.take().map(|h| h.join().unwrap()).unwrap_or_default();
        (status, stderr)
    }
}

impl Drop for Guest {
    fn drop(&mut self) {
        // A failed assertion must not leave a VM running behind the test.
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn find(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    haystack.windows(needle.len()).position(|w| w == needle)
}
