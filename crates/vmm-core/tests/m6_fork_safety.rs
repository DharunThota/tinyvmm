//! M6 acceptance test: N clones of one snapshot print identical "random"
//! output without mitigation and distinct output with it (SRS §5.1, FR-6).
//!
//! The snapshot holds a guest running the agent (genid-agent) and two copies
//! of the vulnerable application (vmdemo): one plain, one under the
//! LD_PRELOAD shim. Both seeded their PRNG and derived a secret before the
//! snapshot. Then:
//!
//! 1. `CLONES` clones, each restored as generation 2 with its own UUID:
//!    - plain application: bytes, UUID, nonce identical in every clone;
//!    - shimmed application: distinct in every clone;
//!    - the secret derived before the snapshot: identical everywhere, with or
//!      without the shim (SRS §1.2 gap 2; asserted so nothing claims otherwise);
//!    - the agent reseeded the kernel pool in every clone.
//! 2. Negative control: 2 clones restored with `--genid-no-bump`, keeping the
//!    parent's generation and UUID. The shimmed application must then stay
//!    identical and the agent must not fire, so the fix in (1) comes from the
//!    generation signal and nothing else.
//!
//! Runs unprivileged (C4). Deadlines: see `common/mod.rs`.

mod common;

use std::collections::{BTreeSet, HashMap};
use std::path::PathBuf;
use std::sync::OnceLock;

use common::{guest_artifacts, Guest, PROMPT};

const CLONES: usize = 4;
const CONTROLS: usize = 2;
const RESEEDED: &str = "kernel pool reseeded";

/// One vmdemo response, as `field -> value`.
type Report = HashMap<String, String>;

fn snapshot() -> &'static PathBuf {
    static SNAP: OnceLock<PathBuf> = OnceLock::new();
    SNAP.get_or_init(|| {
        let (kernel, initrd) = guest_artifacts();
        let dir = PathBuf::from(env!("CARGO_TARGET_TMPDIR")).join("m6");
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
        guest.send("genid-agent &\n");
        guest.wait_for_anywhere("genid-agent: watching generation 1");
        guest.send("mkfifo /tmp/plain /tmp/shim\n");
        guest.send("vmdemo plain /tmp/plain &\n");
        guest.send("LD_PRELOAD=/lib/libgenidshim.so vmdemo shim /tmp/shim &\n");
        guest.wait_for_anywhere("vmdemo: plain ready");
        guest.wait_for_anywhere("vmdemo: shim ready");
        guest.send("snapshot-now\n");
        guest.wait_for("TINYVMM:SNAPSHOT-NOW");
        let (status, stderr) = guest.wait_exit();
        assert!(status.success(), "snapshotting VM exited {status:?}; stderr:\n{stderr}");
        assert!(!guest.console().contains(RESEEDED), "the agent fired before any restore");
        path
    })
}

fn restore(name: &str, extra: &[&str]) -> Guest {
    let mut args: Vec<&std::ffi::OsStr> = vec!["--restore".as_ref(), snapshot().as_os_str()];
    args.extend(extra.iter().map(std::ffi::OsStr::new));
    let mut guest = Guest::spawn(name, &args);
    guest.wait_for(PROMPT);
    guest
}

/// Ask application `app` ("plain" or "shim") for one response.
fn request(guest: &mut Guest, app: &str) -> Report {
    guest.send(&format!("echo > /tmp/{app}\n"));
    guest.wait_for(&format!("demo={app} "));
    guest
        .wait_for("\n")
        .split_whitespace()
        .filter_map(|kv| kv.split_once('='))
        .map(|(k, v)| (k.to_string(), v.to_string()))
        .collect()
}

fn distinct(reports: &[Report], field: &str) -> usize {
    reports.iter().map(|r| r[field].clone()).collect::<BTreeSet<_>>().len()
}

fn reboot(mut guest: Guest) -> String {
    guest.send("reboot -f\n");
    guest.wait_for("reboot: Restarting system");
    let (status, stderr) = guest.wait_exit();
    assert!(status.success(), "[{}] exited {status:?}; stderr:\n{stderr}", guest.name);
    guest.console()
}

#[test]
fn clones_collide_without_mitigation_and_diverge_with_it() {
    // All clones at their prompt before any is asked anything.
    let mut clones: Vec<Guest> = (0..CLONES).map(|i| restore(&format!("clone{i}"), &[])).collect();
    let plain: Vec<Report> = clones.iter_mut().map(|g| request(g, "plain")).collect();
    let shim: Vec<Report> = clones.iter_mut().map(|g| request(g, "shim")).collect();
    for clone in &mut clones {
        clone.wait_for_anywhere(RESEEDED);
    }
    let consoles: Vec<String> = clones.into_iter().map(reboot).collect();

    for field in ["bytes", "uuid", "nonce"] {
        assert_eq!(distinct(&plain, field), 1, "plain application: {field} differs between clones: {plain:?}");
        assert_eq!(distinct(&shim, field), CLONES, "shimmed application: {field} repeats between clones: {shim:?}");
    }
    // The vulnerable and the fixed application really are different processes
    // with different state, not one output read twice.
    assert_ne!(plain[0]["bytes"], shim[0]["bytes"]);
    // No reseed retracts a secret derived before the snapshot.
    assert_eq!(distinct(&plain, "presecret"), 1);
    assert_eq!(distinct(&shim, "presecret"), 1);
    for (i, console) in consoles.iter().enumerate() {
        assert!(
            console.contains("genid-agent: generation 1 -> 2: kernel pool reseeded"),
            "[clone{i}] agent did not reseed the kernel pool:\n{console}"
        );
    }
}

#[test]
fn without_a_generation_bump_the_shim_and_agent_do_nothing() {
    let mut controls: Vec<Guest> =
        (0..CONTROLS).map(|i| restore(&format!("control{i}"), &["--genid-no-bump"])).collect();
    let shim: Vec<Report> = controls.iter_mut().map(|g| request(g, "shim")).collect();
    // Give the agent ten of its 10 ms poll intervals to (wrongly) react.
    for g in &mut controls {
        g.send("sleep 0.1; echo \"C\"\"TRL-END\"\n");
        g.wait_for("CTRL-END");
    }
    let consoles: Vec<String> = controls.into_iter().map(reboot).collect();

    for field in ["bytes", "uuid", "nonce"] {
        assert_eq!(distinct(&shim, field), 1, "control clones diverged on {field}: {shim:?}");
    }
    for (i, console) in consoles.iter().enumerate() {
        assert!(!console.contains(RESEEDED), "[control{i}] agent reseeded without a generation change:\n{console}");
    }
}
