//! M7 acceptance test: the clone's ready signal is withheld until every
//! watcher acknowledges (SRS §5.1, FR-7). Design:
//! `docs/plans/m7-barrier-design.md`.
//!
//! The main snapshot holds a guest with two registered watchers: the agent
//! (id 1, acknowledges after the kernel reseed) and `ticketd` (id 2, an
//! asynchronous consumer that takes `REFRESH_MS` to rebuild its session-ticket
//! key and nonce pool after a generation change). The test plays the control
//! plane: it waits for each clone's ready line on `--ready-fd`, then sends
//! one request at once, as a load balancer would route traffic.
//!
//! - **strict:** ready only after both acknowledgements, so the request sees
//!   refreshed, per-clone state; the unsafe window is 0.
//! - **off (baseline):** ready at resume, so the request is served from the
//!   snapshot's state, identical in every clone, with an unsafe window of
//!   at least `REFRESH_MS`.
//! - **timeout:** released at the deadline naming the late watcher; the
//!   window is what remained of the refresh.
//! - **a watcher that never acknowledges** holds a strict barrier, which keeps
//!   saying so (rule 2) rather than hanging silently;
//! - **a watcher that exits** deregisters and is not in the snapshot.
//!
//! All barrier times come from tinyvmm (host monotonic clock), not the guest.
//! Runs unprivileged (C4). Deadlines: see `common/mod.rs`.

mod common;

use std::collections::{BTreeSet, HashMap};
use std::path::{Path, PathBuf};
use std::sync::OnceLock;
use std::time::Duration;

use common::{guest_artifacts, Guest, PROMPT};

const CLONES: usize = 3;
const REFRESH_MS: u64 = 300;
const READY_WAIT: Duration = Duration::from_secs(10);

type Fields = HashMap<String, String>;

fn fields(line: &str) -> Fields {
    line.split_whitespace()
        .filter_map(|kv| kv.split_once('='))
        .map(|(k, v)| (k.to_string(), v.to_string()))
        .collect()
}

fn micros(f: &Fields, key: &str) -> u64 {
    f[key].parse().unwrap_or_else(|_| panic!("{key} is not a number: {f:?}"))
}

/// Boot, run `setup` (shell lines; each waits for its marker), snapshot.
fn make_snapshot(dir: &str, setup: &[(&str, &str)]) -> PathBuf {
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
    guest.send("snapshot-now\n");
    guest.wait_for("TINYVMM:SNAPSHOT-NOW");
    let (status, stderr) = guest.wait_exit();
    assert!(status.success(), "snapshotting VM exited {status:?}; stderr:\n{stderr}");
    path
}

/// Agent (watcher 1) and ticketd (watcher 2).
fn snapshot() -> &'static PathBuf {
    static SNAP: OnceLock<PathBuf> = OnceLock::new();
    SNAP.get_or_init(|| {
        make_snapshot(
            "m7",
            &[
                ("genid-agent &", "barrier watcher 1"),
                ("mkfifo /tmp/t", PROMPT),
                (&format!("ticketd --refresh-ms {REFRESH_MS} /tmp/t &"), "ticketd: ready, generation 1, barrier watcher 2"),
            ],
        )
    })
}

fn restore(name: &str, snap: &Path, mode: &str) -> Guest {
    Guest::spawn_with_ready(name, &["--restore".as_ref(), snap.as_os_str(), "--barrier".as_ref(), mode.as_ref()])
}

/// The control plane: wait for ready, then route one request immediately.
fn ticket_at_ready(clone: &mut Guest) -> (Fields, Fields) {
    let ready = fields(&clone.wait_ready("ready ", READY_WAIT));
    clone.send("echo > /tmp/t\n");
    // The reply follows the shell's prompt on the same console line.
    clone.wait_for("ticket key=");
    let ticket = fields(&format!("key={}", clone.wait_for("\n")));
    (ready, ticket)
}

fn reboot(mut guest: Guest) -> String {
    guest.send("reboot -f\n");
    guest.wait_for("reboot: Restarting system");
    let (status, stderr) = guest.wait_exit();
    assert!(status.success(), "[{}] exited {status:?}; stderr:\n{stderr}", guest.name);
    stderr
}

fn distinct(tickets: &[Fields], key: &str) -> usize {
    tickets.iter().map(|t| t[key].clone()).collect::<BTreeSet<_>>().len()
}

#[test]
fn strict_withholds_ready_until_every_watcher_has_acknowledged() {
    let snap = snapshot();
    let mut clones: Vec<Guest> = (0..CLONES).map(|i| restore(&format!("strict{i}"), snap, "strict")).collect();
    let results: Vec<(Fields, Fields)> = clones.iter_mut().map(ticket_at_ready).collect();
    let acks: Vec<Fields> =
        clones.iter_mut().map(|c| fields(&c.wait_ready("acknowledged ", READY_WAIT))).collect();
    clones.into_iter().for_each(|c| drop(reboot(c)));

    for ((ready, ticket), ack) in results.iter().zip(&acks) {
        assert_eq!(ready["release"], "all-acknowledged", "{ready:?}");
        assert_eq!((ready["watchers"].as_str(), ready["missing"].as_str()), ("2", ""), "{ready:?}");
        assert!(micros(ready, "resume_to_ready_us") >= REFRESH_MS * 1000, "released before ticketd could refresh: {ready:?}");
        assert!(micros(ack, "resume_to_last_ack_us") <= micros(ack, "resume_to_ready_us"), "{ack:?}");
        assert_eq!(ack["unsafe_window_us"], "0", "{ack:?}");
        assert_eq!(ticket["state_generation"], "2", "served from stale state: {ticket:?}");
    }
    let tickets: Vec<Fields> = results.into_iter().map(|(_, t)| t).collect();
    assert_eq!(distinct(&tickets, "key"), CLONES, "clones share a ticket key: {tickets:?}");
    assert_eq!(distinct(&tickets, "nonce"), CLONES, "clones share a nonce: {tickets:?}");
}

#[test]
fn without_the_barrier_traffic_at_ready_sees_clone_identical_state() {
    let snap = snapshot();
    let mut clones: Vec<Guest> = (0..CLONES).map(|i| restore(&format!("off{i}"), snap, "off")).collect();
    let results: Vec<(Fields, Fields)> = clones.iter_mut().map(ticket_at_ready).collect();
    let acks: Vec<Fields> =
        clones.iter_mut().map(|c| fields(&c.wait_ready("acknowledged ", READY_WAIT))).collect();
    clones.into_iter().for_each(|c| drop(reboot(c)));

    for ((ready, ticket), ack) in results.iter().zip(&acks) {
        assert_eq!((ready["release"].as_str(), ready["resume_to_ready_us"].as_str()), ("disabled", "0"), "{ready:?}");
        assert_eq!(ready["missing"], "1,2", "{ready:?}");
        assert_eq!(ticket["state_generation"], "1", "the request should have beaten the refresh: {ticket:?}");
        assert!(micros(ack, "unsafe_window_us") >= REFRESH_MS * 1000, "{ack:?}");
    }
    let tickets: Vec<Fields> = results.into_iter().map(|(_, t)| t).collect();
    assert_eq!(distinct(&tickets, "key"), 1, "{tickets:?}");
    assert_eq!(distinct(&tickets, "nonce"), 1, "{tickets:?}");
}

#[test]
fn timeout_releases_at_the_deadline_and_names_the_late_watcher() {
    let mut clone = restore("timeout", snapshot(), "timeout:100");
    let ready = fields(&clone.wait_ready("ready ", READY_WAIT));
    let ack = fields(&clone.wait_ready("acknowledged ", READY_WAIT));
    reboot(clone);

    assert_eq!((ready["release"].as_str(), ready["missing"].as_str()), ("timeout", "2"), "{ready:?}");
    let released = micros(&ready, "resume_to_ready_us");
    assert!((100_000..150_000).contains(&released), "released at {released} us, deadline 100 ms");
    // The window is the rest of ticketd's refresh after the release.
    // (Each figure is rounded to whole microseconds separately: allow 2 us.)
    let window = micros(&ack, "unsafe_window_us");
    let expected = micros(&ack, "resume_to_last_ack_us") - released;
    assert!(window > 0 && window.abs_diff(expected) <= 2, "window {window} us, expected {expected}: {ack:?}");
}

#[test]
fn a_silent_watcher_holds_strict_and_is_reported_and_an_exited_one_does_not() {
    // Agent (1); a ticketd that exits before the snapshot (2, deregisters);
    // then a ticketd that will not finish refreshing for a minute, which gets
    // the freed id 2 - so id 3 appearing anywhere would mean the exit did not
    // deregister.
    let snap = make_snapshot(
        "m7-silent",
        &[
            ("genid-agent &", "barrier watcher 1"),
            ("mkfifo /tmp/a /tmp/b", PROMPT),
            ("ticketd /tmp/a & echo $! > /tmp/a.pid", "barrier watcher 2"),
            // The deregistration itself is logged on tinyvmm's stderr; the
            // clone's watcher count below is what proves it took effect.
            ("kill $(cat /tmp/a.pid); sleep 0.2; echo \"K\"\"ILLED\"", "KILLED"),
            ("ticketd --refresh-ms 60000 /tmp/b &", "barrier watcher 2, refresh 60000 ms"),
        ],
    );
    let mut clone = restore("silent", &snap, "strict");
    clone.wait_for(PROMPT);
    assert_eq!(clone.ready_line_within(Duration::from_millis(2500)), None, "strict released with watcher 2 silent");
    let stderr = reboot(clone);

    assert!(stderr.contains("2 watcher(s) registered in the snapshot"), "the exited watcher was saved:\n{stderr}");
    assert!(stderr.contains("still waiting for watchers [2]"), "strict waited silently:\n{stderr}");
}
