//! M6L acceptance test: forked copies of a warmed-up process print identical
//! "random" output, and the generation-aware shim makes them distinct.
//!
//! Userspace only, no VMM (SRS §5.3). Builds the guest-side C components with
//! `make -C guest`, then runs `forkdemo` three ways:
//!
//! 1. without the shim: the vulnerability;
//! 2. with the shim: the fix;
//! 3. with the shim but no generation record: the negative control. Without it
//!    this suite could not tell "the generation signal works" apart from "the
//!    shim scrambles output somehow", for instance by reading the PID.
//!
//! Runs unprivileged (C4). Every subprocess runs under a wall-clock timeout
//! (CLAUDE.md rule 2) and is killed if it overruns, so a wedged child fails the
//! test instead of hanging it.

use std::collections::{BTreeSet, HashMap};
use std::path::PathBuf;
use std::process::{Command, Output, Stdio};
use std::sync::{mpsc, OnceLock};
use std::thread;
use std::time::Duration;

const TIMEOUT: Duration = Duration::from_secs(30);
const CLONES: usize = 4;

fn repo_root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../..")
}

/// Run a command to completion under `TIMEOUT`; kill it and panic if it overruns.
fn run(mut cmd: Command) -> Output {
    let shown = format!("{cmd:?}");
    let child = cmd
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap_or_else(|e| panic!("cannot spawn {shown}: {e}"));
    let pid = child.id();

    let (tx, rx) = mpsc::channel();
    thread::spawn(move || {
        let _ = tx.send(child.wait_with_output());
    });

    match rx.recv_timeout(TIMEOUT) {
        Ok(result) => result.unwrap_or_else(|e| panic!("waiting on {shown}: {e}")),
        Err(_) => {
            // The child moved into the waiter thread, so kill it by PID.
            let _ = Command::new("kill").args(["-9", &pid.to_string()]).status();
            panic!("{shown} did not finish within {TIMEOUT:?}; killed it");
        }
    }
}

/// Build the guest-side components exactly once per test binary.
///
/// The tests below run in parallel. If each ran `make` itself, a clean tree
/// would see several makes racing to write the same binaries, possibly while
/// another test is executing them: a flaky failure that depends on timing.
fn build_guest_components() {
    static BUILT: OnceLock<Result<(), String>> = OnceLock::new();
    let result = BUILT.get_or_init(|| {
        let mut make = Command::new("make");
        make.arg("-s").arg("-C").arg(repo_root().join("guest"));
        let out = run(make);
        if out.status.success() {
            Ok(())
        } else {
            Err(String::from_utf8_lossy(&out.stderr).into_owned())
        }
    });
    if let Err(stderr) = result {
        panic!("make -C guest failed:\n{stderr}");
    }
}

/// One line of forkdemo output, as field name -> value.
type Clone = HashMap<String, String>;

fn forkdemo(with_shim: bool, with_device: bool) -> Vec<Clone> {
    let build = repo_root().join("guest/build");
    let mut cmd = Command::new(build.join("forkdemo"));
    cmd.arg(CLONES.to_string());
    if !with_device {
        cmd.arg("--no-device");
    }
    // Start clean whatever the caller's environment holds, then add the shim on request.
    cmd.env_remove("LD_PRELOAD");
    if with_shim {
        cmd.env("LD_PRELOAD", build.join("libgenidshim.so"));
    }

    let out = run(cmd);
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(
        out.status.success(),
        "forkdemo failed ({}):\n{stdout}\n{}",
        out.status,
        String::from_utf8_lossy(&out.stderr)
    );

    let clones: Vec<Clone> = stdout
        .lines()
        .map(|line| {
            line.split_whitespace()
                .filter_map(|kv| kv.split_once('='))
                .map(|(k, v)| (k.to_string(), v.to_string()))
                .collect()
        })
        .collect();
    assert_eq!(clones.len(), CLONES, "expected {CLONES} clone lines, got:\n{stdout}");
    clones
}

fn distinct(clones: &[Clone], field: &str) -> usize {
    clones
        .iter()
        .map(|c| c.get(field).unwrap_or_else(|| panic!("line missing {field}: {c:?}")).as_str())
        .collect::<BTreeSet<_>>()
        .len()
}

/// Values drawn after the fork; these are what the shim is meant to fix.
const FRESH: [&str; 3] = ["bytes", "uuid", "nonce"];

#[test]
fn clones_are_separate_processes() {
    build_guest_components();
    // Guards against a broken harness that runs the workload N times in one
    // process, which would make every other assertion here meaningless.
    assert_eq!(distinct(&forkdemo(false, true), "pid"), CLONES);
}

#[test]
fn without_the_shim_every_clone_emits_identical_values() {
    build_guest_components();
    let clones = forkdemo(false, true);
    for f in FRESH {
        assert_eq!(distinct(&clones, f), 1, "clones should collide on {f}: {clones:?}");
    }
}

#[test]
fn with_the_shim_every_clone_emits_distinct_values() {
    build_guest_components();
    let clones = forkdemo(true, true);
    for f in FRESH {
        assert_eq!(distinct(&clones, f), CLONES, "clones should all differ on {f}: {clones:?}");
    }
}

#[test]
fn without_a_generation_record_the_shim_cannot_help() {
    build_guest_components();
    let clones = forkdemo(true, false);
    for f in FRESH {
        assert_eq!(
            distinct(&clones, f),
            1,
            "with no generation record the shim has no signal, so clones must still \
             collide on {f}; if they differ, the shim is reseeding from something \
             other than the generation (e.g. the PID): {clones:?}"
        );
    }
}

#[test]
fn a_secret_derived_before_the_fork_survives_the_shim() {
    build_guest_components();
    // SRS §1.2, gap 2: reseeding changes future draws only. This asserts the
    // limitation explicitly so a later change cannot quietly claim otherwise.
    assert_eq!(distinct(&forkdemo(true, true), "presecret"), 1);
}
