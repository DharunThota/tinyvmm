//! E3 coverage, the cells that are deterministic (SRS §6). The full table,
//! with 10 runs per cell, comes from `bench/e3-coverage.sh`; this test pins
//! the per-consumer pattern so a regression shows up in `cargo test`.
//!
//! One guest process, `e3probe`, initializes every consumer before the
//! snapshot. Two clones of each snapshot are sampled once:
//!
//! - **No mitigation** (no agent, no shim): every consumer is identical in
//!   both clones, kernel ones included. That needs the kernel CRNG's
//!   self-heal window (docs/STATUS.md, "Finding for E3"): the snapshot is
//!   taken right after a forced reseed at about 6 s of uptime, so the window
//!   is at least 3 s, and the test checks that each read fell inside it
//!   rather than assuming it did.
//! - **Kernel reseed** (agent): getrandom and arc4random diverge; OpenSSL's
//!   DRBG, the startup-seeded PRNG and the derived secret do not.
//! - **Kernel reseed + shim**: as above, plus the PRNG diverges; OpenSSL and
//!   the derived secret still do not.
//! - The guest's vDSO has no getrandom (Linux 5.10), so that row is n/a.
//!
//! Runs unprivileged (C4). Deadlines: see `common/mod.rs`.

mod common;

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::OnceLock;

use common::{guest_artifacts, Guest, PROMPT};

type Sample = HashMap<String, String>;

fn fields(line: &str) -> Sample {
    line.split_whitespace()
        .filter_map(|kv| kv.split_once('='))
        .map(|(k, v)| (k.to_string(), v.to_string()))
        .collect()
}

struct Snap {
    path: PathBuf,
    /// Guest uptime of the forced reseed: the CRNG seed's birth.
    reseed_up: f64,
}

/// Boot, run `setup` (shell line, marker it waits for), then force a CRNG
/// reseed and snapshot in the same shell line.
fn make_snapshot(dir: &str, setup: &[(&str, &str)]) -> Snap {
    let (kernel, initrd) = guest_artifacts();
    let dir = PathBuf::from(env!("CARGO_TARGET_TMPDIR")).join(dir);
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
    for (line, marker) in setup {
        guest.send(&format!("{line}\n"));
        guest.wait_for_anywhere(marker);
    }
    // Uptime ~6 s at the reseed, so the self-heal window is max(1, 6/2) = 3 s.
    guest.send("sleep 6; genid-agent --reseed-now && snapshot-now\n");
    guest.wait_for("reseed-now done at uptime ");
    let reseed_up: f64 = guest.wait_for("\n").trim().parse().expect("reseed uptime");
    guest.wait_for("TINYVMM:SNAPSHOT-NOW");
    let (status, stderr) = guest.wait_exit();
    assert!(status.success(), "snapshotting VM exited {status:?}; stderr:\n{stderr}");
    assert!(guest.console().contains("vdso_getrandom=0"), "expected no vDSO getrandom on 5.10:\n{}", guest.console());
    Snap { path, reseed_up }
}

fn sample(clone: &mut Guest, label: &str, fifo: &str) -> Sample {
    clone.send(&format!("echo > {fifo}\n"));
    clone.wait_for(&format!("E3 label={label} "));
    fields(&clone.wait_for("\n"))
}

fn finish(mut guest: Guest) {
    guest.send("reboot -f\n");
    guest.wait_for("reboot: Restarting system");
    let (status, stderr) = guest.wait_exit();
    assert!(status.success(), "[{}] exited {status:?}; stderr:\n{stderr}", guest.name);
}

fn same(a: &Sample, b: &Sample, key: &str) -> bool {
    a[key] == b[key]
}

#[test]
fn without_mitigation_every_consumer_collides() {
    static SNAP: OnceLock<Snap> = OnceLock::new();
    let snap = SNAP.get_or_init(|| make_snapshot("e3-none", &[("mkfifo /tmp/p; e3probe plain /tmp/p &", "e3probe: plain ready")]));

    let mut clones: Vec<Guest> =
        (0..2).map(|i| Guest::spawn(&format!("none{i}"), &["--restore".as_ref(), snap.path.as_os_str()])).collect();
    clones.iter_mut().for_each(|c| drop(c.wait_for(PROMPT)));
    let s: Vec<Sample> = clones.iter_mut().map(|c| sample(c, "plain", "/tmp/p")).collect();
    clones.into_iter().for_each(finish);

    // Precondition for the kernel rows: both reads inside the self-heal window.
    for x in &s {
        let up: f64 = x["up"].parse().unwrap();
        let window = if up < 120.0 { (up / 2.0).max(1.0) } else { 60.0 };
        assert!(up - snap.reseed_up < window, "read at {up} s, seed born at {} s: outside the window", snap.reseed_up);
    }
    for key in ["getrandom", "arc4random", "openssl", "prng", "presecret"] {
        assert!(same(&s[0], &s[1], key), "{key} differs between clones with no mitigation: {s:?}");
    }
}

#[test]
fn kernel_reseed_reaches_kernel_consumers_and_the_shim_only_the_prng() {
    static SNAP: OnceLock<Snap> = OnceLock::new();
    let snap = SNAP.get_or_init(|| {
        make_snapshot(
            "e3-agent",
            &[
                ("genid-agent &", "genid-agent: watching generation 1"),
                ("mkfifo /tmp/p /tmp/s; e3probe plain /tmp/p &", "e3probe: plain ready"),
                ("LD_PRELOAD=/lib/libgenidshim.so e3probe shim /tmp/s &", "e3probe: shim ready"),
            ],
        )
    });

    let mut clones: Vec<Guest> =
        (0..2).map(|i| Guest::spawn(&format!("agent{i}"), &["--restore".as_ref(), snap.path.as_os_str()])).collect();
    for c in &mut clones {
        c.wait_for(PROMPT);
        c.wait_for_anywhere("kernel pool reseeded");
    }
    let plain: Vec<Sample> = clones.iter_mut().map(|c| sample(c, "plain", "/tmp/p")).collect();
    let shim: Vec<Sample> = clones.iter_mut().map(|c| sample(c, "shim", "/tmp/s")).collect();
    clones.into_iter().for_each(finish);

    // Kernel reseed (plain process).
    for key in ["getrandom", "arc4random"] {
        assert!(!same(&plain[0], &plain[1], key), "{key} still identical after the kernel reseed: {plain:?}");
    }
    for key in ["openssl", "prng", "presecret"] {
        assert!(same(&plain[0], &plain[1], key), "{key} diverged with the kernel reseed alone: {plain:?}");
    }
    // Kernel reseed + shim (shimmed process): the PRNG diverges too.
    for key in ["getrandom", "arc4random", "prng"] {
        assert!(!same(&shim[0], &shim[1], key), "{key} still identical with the shim: {shim:?}");
    }
    for key in ["openssl", "presecret"] {
        assert!(same(&shim[0], &shim[1], key), "{key} diverged, which the shim does not reach: {shim:?}");
    }
}
