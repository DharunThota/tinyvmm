//! `tinyvmm-m0` — the M0 demo command.
//!
//! CLAUDE.md rule 1: every milestone ends with a passing test *and* a demoable
//! command. This is M0's.
//!
//!     cargo run --release --bin tinyvmm-m0
//!
//! Exits non-zero on any failure, printing the C5 diagnostic (FR-1.6).

use std::process::ExitCode;

use vmm_core::m0::{self, MAGIC_BYTE, OUTPUT_PORT};
use vmm_core::vm::StopReason;

fn main() -> ExitCode {
    println!("tinyvmm M0 — KVM skeleton");
    println!(
        "  guest RAM   0x{:x} .. 0x{:x}",
        m0::GUEST_RAM_BASE,
        m0::GUEST_RAM_BASE + m0::GUEST_RAM_SIZE as u64
    );
    println!("  entry point 0x{:x} (16-bit real mode)", m0::GUEST_CODE_ADDRESS);
    println!("  payload     {} bytes: {:02x?}", m0::M0_PAYLOAD.len(), m0::M0_PAYLOAD);
    println!(
        "  expecting   0x{MAGIC_BYTE:02x} on port 0x{OUTPUT_PORT:04x}, then HLT"
    );
    println!();

    let outcome = match m0::run_m0_guest() {
        Ok(outcome) => outcome,
        Err(e) => {
            // FR-1.6: the diagnostic is part of the error's Display.
            eprintln!("tinyvmm: {e}");
            return ExitCode::FAILURE;
        }
    };

    for (i, write) in outcome.port_writes.iter().enumerate() {
        println!(
            "  exit {i}: KVM_EXIT_IO out port 0x{:04x} <- {:02x?}",
            write.port, write.data
        );
    }
    println!(
        "  stopped: {:?} after {} exits in {:.3} ms",
        outcome.stop_reason,
        outcome.exit_count,
        outcome.elapsed.as_secs_f64() * 1000.0
    );

    // Verify the acceptance criterion here too, so the demo command fails loudly
    // rather than printing plausible-looking output that nobody checked.
    let wrote_magic = outcome
        .port_writes
        .first()
        .is_some_and(|w| w.port == OUTPUT_PORT && w.data == [MAGIC_BYTE]);

    if wrote_magic && outcome.stop_reason == StopReason::Halted {
        println!("\nM0 acceptance criterion met.");
        ExitCode::SUCCESS
    } else {
        eprintln!("\ntinyvmm: M0 acceptance criterion NOT met");
        ExitCode::FAILURE
    }
}
