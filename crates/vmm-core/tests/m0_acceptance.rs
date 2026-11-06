//! M0 acceptance test: hand-assembled guest code executes and the expected byte
//! reaches the expected I/O port.
//!
//! Runs unprivileged (C4). It needs `/dev/kvm` to be openable by the invoking
//! user, which `./scripts/probe-env.sh` verifies; if it is not, the test fails
//! with that instruction rather than silently passing.
//!
//! CLAUDE.md rule 2: "Every guest-facing test harness runs under a wall-clock
//! timeout." The VM runs on a worker thread and the test waits on a channel with
//! a deadline, so a `KVM_RUN` that blocks forever inside the kernel — which the
//! in-loop deadline cannot catch, because control never returns to the loop —
//! still fails the test in bounded time instead of hanging CI.

use std::sync::mpsc;
use std::thread;
use std::time::Duration;

use vmm_core::m0::{self, MAGIC_BYTE, OUTPUT_PORT, SECOND_BYTE};
use vmm_core::vm::{RunOutcome, StopReason};
use vmm_core::Error;

/// Wall-clock budget for the whole guest run. The payload completes in well under
/// a millisecond; 10 seconds is a hang detector, not a performance bound.
const HARNESS_TIMEOUT: Duration = Duration::from_secs(10);

/// Run the M0 guest on a worker thread under a wall-clock timeout.
fn run_m0_under_timeout() -> Result<RunOutcome, Error> {
    let (tx, rx) = mpsc::channel();

    // The worker is detached deliberately: if it is wedged inside KVM_RUN we must
    // not join it, or the join would hang exactly where the timeout is meant to
    // save us. The test process exiting reaps it.
    thread::Builder::new()
        .name("m0-guest".to_string())
        .spawn(move || {
            let _ = tx.send(m0::run_m0_guest());
        })
        .expect("spawn guest thread");

    match rx.recv_timeout(HARNESS_TIMEOUT) {
        Ok(result) => result,
        Err(mpsc::RecvTimeoutError::Timeout) => panic!(
            "M0 guest did not finish within {:?}. The vCPU is stuck inside KVM_RUN. \
             Do not guess at a fix: add tracing and reproduce (CLAUDE.md rule 2).",
            HARNESS_TIMEOUT
        ),
        Err(mpsc::RecvTimeoutError::Disconnected) => {
            panic!("M0 guest thread panicked before reporting a result")
        }
    }
}

/// Turn the error into the operator-facing message the failure actually warrants.
fn explain(err: Error) -> String {
    match err {
        Error::OpenKvm(_) => format!(
            "{err}\n\n\
             This test requires /dev/kvm to be openable by the current user, with no sudo \
             (SRS C4). Run ./scripts/probe-env.sh to diagnose."
        ),
        other => format!("{other}"),
    }
}

/// The milestone itself: the guest wrote the expected byte to the expected port.
#[test]
fn guest_writes_magic_byte_to_expected_port() {
    let outcome = run_m0_under_timeout().unwrap_or_else(|e| panic!("{}", explain(e)));

    assert!(
        !outcome.port_writes.is_empty(),
        "guest produced no I/O port writes at all; it did not reach the OUT instruction"
    );

    let first = &outcome.port_writes[0];
    assert_eq!(
        first.port, OUTPUT_PORT,
        "guest wrote to port 0x{:04x}, expected COM1 at 0x{OUTPUT_PORT:04x}",
        first.port
    );
    assert_eq!(
        first.data,
        vec![MAGIC_BYTE],
        "guest wrote {:02x?} to port 0x{OUTPUT_PORT:04x}, expected [{MAGIC_BYTE:02x}]",
        first.data
    );
}

/// The run loop services more than one exit and correctly resumes the guest.
///
/// A VMM that mishandles re-entry can still produce a correct *first* port write,
/// so one write is not enough evidence that the loop works.
#[test]
fn guest_resumes_after_first_exit_and_writes_again() {
    let outcome = run_m0_under_timeout().unwrap_or_else(|e| panic!("{}", explain(e)));

    assert_eq!(
        outcome.port_writes.len(),
        2,
        "expected exactly two port writes, got {:?}",
        outcome.port_writes
    );
    assert_eq!(outcome.port_writes[1].port, OUTPUT_PORT);
    assert_eq!(outcome.port_writes[1].data, vec![SECOND_BYTE]);
}

/// The guest terminated by halting, not by faulting, and not by exhausting a bound.
#[test]
fn guest_halts_cleanly() {
    let outcome = run_m0_under_timeout().unwrap_or_else(|e| panic!("{}", explain(e)));

    assert_eq!(outcome.stop_reason, StopReason::Halted);
    // Two IO exits plus the HLT. An exit count above this means something exited
    // for a reason the payload does not explain.
    assert_eq!(
        outcome.exit_count, 3,
        "expected 3 exits (IO, IO, HLT), got {}",
        outcome.exit_count
    );
}

/// NFR-3 (determinism): the same payload produces the same observable result.
#[test]
fn run_is_repeatable() {
    let first = run_m0_under_timeout().unwrap_or_else(|e| panic!("{}", explain(e)));
    let second = run_m0_under_timeout().unwrap_or_else(|e| panic!("{}", explain(e)));

    assert_eq!(first.port_writes, second.port_writes);
    assert_eq!(first.exit_count, second.exit_count);
    assert_eq!(first.stop_reason, second.stop_reason);
}

/// The C5 diagnostic fires on an unhandled exit, rather than the VMM hanging.
///
/// This is the negative control for the whole milestone. Without it the suite
/// only demonstrates that the happy path passes, which is also what a VMM that
/// cannot detect failure would show.
///
/// The payload below reads guest physical 0xE0000, which is outside the 64 KiB
/// region registered with KVM. An access to unmapped guest memory leaves KVM as
/// `KVM_EXIT_MMIO`, which M0 does not handle, so FR-1.6 requires a diagnostic and
/// a non-zero result.
#[test]
fn unhandled_exit_produces_a_c5_diagnostic() {
    use vmm_core::vm::{RunPolicy, Vm};

    /// ```text
    ///  offset  bytes        instruction      encoding (Intel SDM Vol. 2)
    ///  0x00    b8 00 e0     mov ax, 0xe000   B8+rw MOV r16, imm16
    ///  0x03    8e d8        mov ds, ax       8E /r MOV Sreg, r/m16
    ///  0x05    a0 00 00     mov al, [0x0000] A0 MOV AL, moffs8
    ///                                        -> linear DS.base + 0 = 0xE0000
    ///  0x08    f4           hlt              never reached
    /// ```
    const FAULTING_PAYLOAD: [u8; 9] =
        [0xb8, 0x00, 0xe0, 0x8e, 0xd8, 0xa0, 0x00, 0x00, 0xf4];

    let (tx, rx) = mpsc::channel();
    thread::Builder::new()
        .name("m0-faulting-guest".to_string())
        .spawn(move || {
            let result = (|| {
                let mut vm = Vm::new(m0::GUEST_RAM_BASE, m0::GUEST_RAM_SIZE)?;
                vm.load_code(m0::GUEST_CODE_ADDRESS, &FAULTING_PAYLOAD)?;
                vm.setup_real_mode(m0::GUEST_CODE_ADDRESS)?;
                vm.run(&RunPolicy {
                    max_exits: Some(16),
                    deadline: Some(Duration::from_secs(5)),
                    snapshot_at: None,
                })
            })();
            let _ = tx.send(result);
        })
        .expect("spawn faulting guest thread");

    let result = match rx.recv_timeout(HARNESS_TIMEOUT) {
        Ok(r) => r,
        Err(mpsc::RecvTimeoutError::Timeout) => panic!(
            "faulting guest hung for {HARNESS_TIMEOUT:?}. An unhandled exit must abort \
             with a diagnostic, never hang (CLAUDE.md rule 2)."
        ),
        Err(mpsc::RecvTimeoutError::Disconnected) => panic!("faulting guest thread panicked"),
    };

    let err = match result {
        Err(e) => e,
        Ok(outcome) => panic!(
            "expected an unhandled exit, but the guest completed: {outcome:?}. \
             If this starts passing, the test's assumption that 0xE0000 is unmapped \
             no longer holds."
        ),
    };

    let Error::UnhandledExit(diag) = &err else {
        panic!("expected Error::UnhandledExit, got: {err}");
    };

    // C5 requires exit reason, RIP, and CR0/CR3/CR4 (CLAUDE.md adds EFER).
    let rendered = diag.to_string();
    for field in ["RIP", "CR0", "CR3", "CR4", "EFER"] {
        assert!(
            rendered.contains(field),
            "C5 diagnostic is missing {field}:\n{rendered}"
        );
    }
    assert!(
        rendered.contains("KVM_EXIT_MMIO"),
        "diagnostic should name the exit reason:\n{rendered}"
    );

    // The guest really did execute: RIP has advanced past the faulting instruction's
    // start, and CR0 shows it was still in real mode.
    assert!(diag.rip.is_some(), "RIP must be captured:\n{rendered}");
    assert_eq!(
        diag.cr0.map(|c| c & 1),
        Some(0),
        "guest should still be in real mode (CR0.PE clear):\n{rendered}"
    );
}
