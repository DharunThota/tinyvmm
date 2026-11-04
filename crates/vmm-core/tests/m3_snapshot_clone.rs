//! M3 acceptance test: a VM snapshotted mid-session resumes with its state
//! intact, and N clones run concurrently from one snapshot (SRS §5.1, FR-4).
//!
//! One guest boots, builds up state of three kinds, and snapshots itself:
//!
//! - a shell variable (process memory),
//! - a file in tmpfs (kernel page cache),
//! - a background loop that bumps a counter every 0.1 s, which only advances
//!   if timer interrupts work after restore (this guest ticks on the PIT
//!   through the PIC, so both must be restored).
//!
//! Then:
//!
//! 1. one restore must see all three, with the counter still moving, and the
//!    guest's clock (TSC-based) must resume at the snapshot point and keep
//!    pace with the host's: measured against the host clock, since a guest
//!    whose TSC restarted from zero stalls for as long as it had been up,
//!    which is invisible from inside;
//! 2. `CLONES` restores run at the same time - all at their prompt before any
//!    is given work - each overwrites the tmpfs file with its own id, and each
//!    must read back its own id (copy-on-write isolation) while still seeing
//!    the inherited shell variable;
//! 3. the snapshot file is bit-for-bit unchanged by all of it.
//!
//! Runs unprivileged (C4). Deadlines: see `common/mod.rs`.

mod common;

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::OnceLock;

use common::{guest_artifacts, Guest, PROMPT};

const CLONES: usize = 4;

/// Parse `key=value` pairs from one line of guest output.
fn fields(line: &str) -> HashMap<String, String> {
    line.split_whitespace()
        .filter_map(|kv| kv.split_once('='))
        .map(|(k, v)| (k.to_string(), v.to_string()))
        .collect()
}

/// Wait for a line the guest prints as `TAG k=v ...` and return its fields.
/// Commands spell the tag as `"T""AG"`, so the shell's echo of the typed
/// command line can never be mistaken for the output.
fn read_report(guest: &mut Guest, tag: &str) -> HashMap<String, String> {
    guest.wait_for(&format!("{tag} "));
    fields(&guest.wait_for("\n"))
}

fn sha256(path: &Path) -> String {
    let out = Command::new("sha256sum").arg(path).output().expect("sha256sum");
    assert!(out.status.success());
    String::from_utf8(out.stdout).unwrap().split_whitespace().next().unwrap().to_string()
}

struct Snapshot {
    path: PathBuf,
    /// What the guest reported just before snapshotting.
    at_snapshot: HashMap<String, String>,
}

/// Boot, build state, snapshot. Once per test binary; the tests share it.
fn snapshot() -> &'static Snapshot {
    static SNAP: OnceLock<Snapshot> = OnceLock::new();
    SNAP.get_or_init(|| {
        let (kernel, initrd) = guest_artifacts();
        let dir = PathBuf::from(env!("CARGO_TARGET_TMPDIR")).join("m3");
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("guest.snap");

        let mut guest = Guest::spawn(
            "origin",
            &[
                "--kernel".as_ref(),
                kernel.as_os_str(),
                "--initrd".as_ref(),
                initrd.as_os_str(),
                "--snapshot".as_ref(),
                path.as_os_str(),
            ],
        );
        guest.wait_for(PROMPT);
        guest.send("X=$((1234*2)); echo pre-$X > /tmp/f\n");
        guest.wait_for(PROMPT);
        guest.send("(i=0; while :; do i=$((i+1)); echo $i > /tmp/count; sleep 0.1; done) &\n");
        guest.wait_for(PROMPT);
        // Up for ~3 s before the snapshot, so a lost TSC would stall a
        // restored guest for ~3 s: far outside the tolerance below.
        guest.send("sleep 3; echo \"S\"\"NAP\" count=$(cat /tmp/count) up=$(cut -d' ' -f1 /proc/uptime); snapshot-now\n");
        let at_snapshot = read_report(&mut guest, "SNAP");
        guest.wait_for("TINYVMM:SNAPSHOT-NOW");
        let (status, stderr) = guest.wait_exit();
        assert!(status.success(), "snapshotting VM exited {status:?}; stderr:\n{stderr}");
        assert!(stderr.contains("snapshot written"), "no snapshot reported; stderr:\n{stderr}");
        assert!(path.exists(), "snapshot file missing");
        Snapshot { path, at_snapshot }
    })
}

fn restore(name: &str, snap: &Snapshot) -> Guest {
    let mut guest = Guest::spawn(name, &["--restore".as_ref(), snap.path.as_os_str()]);
    // The restored shell finishes `snapshot-now` and prints its prompt.
    guest.wait_for(PROMPT);
    guest
}

fn reboot(mut guest: Guest) -> String {
    guest.send("reboot -f\n");
    guest.wait_for("reboot: Restarting system");
    let (status, stderr) = guest.wait_exit();
    assert!(status.success(), "[{}] exited {status:?}; stderr:\n{stderr}", guest.name);
    assert!(!guest.console().contains("Kernel panic"), "[{}] panicked:\n{}", guest.name, guest.console());
    stderr
}

#[test]
fn a_restored_vm_resumes_mid_session_with_state_intact() {
    let snap = snapshot();
    let count_at_snap: u64 = snap.at_snapshot["count"].parse().unwrap();
    let up_at_snap: f64 = snap.at_snapshot["up"].parse().unwrap();
    assert!(count_at_snap > 0, "the background loop never ran before the snapshot");

    let mut guest = restore("restore", snap);
    guest.send("sleep 1; echo \"R\"\"ES\" x=$X f=$(cat /tmp/f) count=$(cat /tmp/count) up=$(cut -d' ' -f1 /proc/uptime)\n");
    let after = read_report(&mut guest, "RES");

    assert_eq!(after["x"], "2468", "shell variable lost");
    assert_eq!(after["f"], "pre-2468", "tmpfs file lost");
    let count: u64 = after["count"].parse().unwrap();
    assert!(
        count > count_at_snap,
        "background loop stopped: count {count} after restore, {count_at_snap} at snapshot (timers not restored?)"
    );
    // The guest's clock resumes at the snapshot point: its uptime advanced by
    // about the second slept here, not by however long the file sat on disk.
    let up: f64 = after["up"].parse().unwrap();
    let guest_advance = up - up_at_snap;
    assert!(
        (0.9..5.0).contains(&guest_advance),
        "uptime {up} after restore vs {up_at_snap} at snapshot: the guest clock jumped"
    );
    // ...and it kept pace with the host from the moment of restore. Guest
    // time cannot run ahead of host time; a lag of seconds is a stalled clock.
    let host_elapsed = guest.elapsed().as_secs_f64();
    let lag = host_elapsed - guest_advance;
    eprintln!("restore: guest clock advanced {guest_advance:.3} s in {host_elapsed:.3} s of host time (lag {lag:.3} s)");
    assert!(
        (-0.5..2.0).contains(&lag),
        "guest clock advanced {guest_advance:.2} s in {host_elapsed:.2} s of host time (TSC not restored?)"
    );

    let stderr = reboot(guest);
    assert!(stderr.contains("copy-on-write"), "restore did not report a CoW mapping:\n{stderr}");
}

#[test]
fn clones_run_concurrently_and_stay_isolated() {
    let snap = snapshot();
    let hash_before = sha256(&snap.path);

    // Every clone is up and at its prompt before any is given work, so all
    // CLONES processes are demonstrably running at the same time.
    let mut clones: Vec<Guest> = (0..CLONES).map(|i| restore(&format!("clone{i}"), snap)).collect();

    for (i, clone) in clones.iter_mut().enumerate() {
        clone.send(&format!("echo clone-{i} > /tmp/f; sleep 1; echo \"R\"\"ES\" f=$(cat /tmp/f) x=$X\n"));
    }
    for (i, clone) in clones.iter_mut().enumerate() {
        let report = read_report(clone, "RES");
        assert_eq!(report["f"], format!("clone-{i}"), "[clone{i}] saw another clone's write");
        assert_eq!(report["x"], "2468", "[clone{i}] lost the inherited state");
    }
    for clone in clones {
        reboot(clone);
    }

    assert_eq!(sha256(&snap.path), hash_before, "a clone modified the snapshot file");
}
