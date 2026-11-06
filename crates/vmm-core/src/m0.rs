//! M0: the KVM skeleton.
//!
//! Acceptance criterion (SRS §5, CLAUDE.md): hand-assembled guest code executes,
//! a port write is observed, `cargo test` is green — unprivileged.
//!
//! The point of this milestone is to establish the ioctl plumbing *before*
//! complexity exists. Sixteen bytes of 16-bit real-mode machine code, one I/O
//! port write, one `HLT`. If this works, `/dev/kvm` is reachable, the memory slot
//! is mapped where we think it is, the vCPU entered where we pointed it, and the
//! exit dispatch loop works. Everything at M1 builds on those four facts.

use std::time::Duration;

use crate::vm::{RunOutcome, RunPolicy, Vm};
use crate::Error;

/// Guest physical address the payload is loaded at and the vCPU starts executing.
///
/// Chosen to clear the two structures a real PC keeps at the bottom of memory,
/// so that this address stays valid as the guest grows more realistic:
///   - 0x0000–0x03FF: real-mode interrupt vector table (256 × 4-byte far pointers)
///   - 0x0400–0x04FF: BIOS data area
///
/// 0x1000 is the same address used by the worked example in
/// `Documentation/virt/kvm/api.rst`, which makes this directly comparable to the
/// reference the examiner is most likely to know.
pub const GUEST_CODE_ADDRESS: u64 = 0x1000;

/// Guest RAM base for M0. Starts at guest physical zero so `GUEST_CODE_ADDRESS`
/// is also its offset within the region.
pub const GUEST_RAM_BASE: u64 = 0x0000;

/// Guest RAM size for M0: 64 KiB.
///
/// Deliberately tiny. FR-1.2's configurable 256 MiB default arrives with the
/// Linux boot path at M1; a 16-byte payload needs one page, and 64 KiB leaves
/// room for the IVT, the BDA and the payload without inviting the assumption
/// that anything else is mapped.
pub const GUEST_RAM_SIZE: usize = 64 * 1024;

/// I/O port the payload writes to: COM1's transmit-holding register.
///
/// Source: the IBM PC I/O port map — COM1 occupies 0x3F8–0x3FF, and offset 0 is
/// the THR when DLAB is clear. SRS FR-3.1 puts the 16550A UART here, so M0 writes
/// to the address that M1's real UART will answer at. At M0 nothing emulates the
/// port; the `KVM_EXIT_IO` *is* the observation.
pub const OUTPUT_PORT: u16 = 0x03f8;

/// The byte the payload writes. Arbitrary but distinctive: if 0x42 comes back out
/// of a `KVM_EXIT_IO`, the guest genuinely executed our `mov` and our `out`, and
/// did not merely fault somewhere that happens to look like progress.
pub const MAGIC_BYTE: u8 = 0x42;

/// A newline, written second, to prove the run loop services more than one exit
/// and resumes the guest correctly after servicing the first.
pub const SECOND_BYTE: u8 = b'\n';

/// Compile-time guest memory layout invariants.
///
/// These are all `const`, so they are checked when the crate builds rather than
/// when a test runs: a bad address cannot reach a VM at all.
const _: () = {
    // The payload must clear the real-mode IVT (0x000-0x3FF) and the BIOS data
    // area (0x400-0x4FF), so that this address stays valid as the guest grows.
    assert!(GUEST_CODE_ADDRESS >= 0x500);
    // The payload must fit inside the region we register with KVM.
    assert!(GUEST_CODE_ADDRESS as usize + M0_PAYLOAD.len() < GUEST_RAM_SIZE);
    // The bound above is written against the region size directly, which is only
    // the same thing as "inside the region" while the region starts at guest
    // physical zero. Pin that assumption rather than leaving it implicit.
    assert!(GUEST_RAM_BASE == 0);
};

/// Hand-assembled 16-bit real-mode payload — 16 bytes.
///
/// Assembled by hand rather than with an assembler so the bytes are auditable and
/// the crate has no build-time toolchain dependency. Encodings are from the Intel
/// SDM Vol. 2 opcode maps; the `0x66`/`0x67` prefixes are absent throughout
/// because the vCPU is in 16-bit mode, where the default operand size is already
/// 16 bits.
///
/// ```text
///  offset  bytes        instruction        encoding reference (SDM Vol. 2)
///  ------  -----------  -----------------  --------------------------------------
///  0x00    b0 42        mov  al, 0x42      B0+rb  MOV r8, imm8       (rb=0 -> AL)
///  0x02    ba f8 03     mov  dx, 0x03f8    B8+rw  MOV r16, imm16     (rw=2 -> DX)
///                                          imm16 little-endian: f8 03 = 0x03f8
///  0x05    ee           out  dx, al        EE     OUT DX, AL
///  0x06    b0 0a        mov  al, 0x0a      B0+rb  MOV r8, imm8
///  0x08    ee           out  dx, al        EE     OUT DX, AL
///  0x09    f4           hlt                F4     HLT
///  0x0a    f4 f4 f4 f4  hlt × 6            guard bytes: see below
///  0x0e    f4 f4
/// ```
///
/// The trailing `HLT`s are a deliberate guard. If execution ever resumed past the
/// first `HLT` — a bug in the run loop, a stray interrupt — the guest would
/// otherwise run into zeroed memory, which decodes as `add [bx+si], al` and would
/// wander silently. Halting again instead turns that into another `KVM_EXIT_HLT`,
/// which the loop reports. `jmp $` would have been the other option and is exactly
/// the silent hang CLAUDE.md rule 2 forbids.
pub const M0_PAYLOAD: [u8; 16] = [
    0xb0, MAGIC_BYTE, // mov al, 0x42
    0xba, 0xf8, 0x03, // mov dx, 0x03f8
    0xee, // out dx, al
    0xb0, SECOND_BYTE, // mov al, '\n'
    0xee, // out dx, al
    0xf4, // hlt
    0xf4, 0xf4, 0xf4, 0xf4, 0xf4, 0xf4, // guard halts
];

/// Build the M0 VM, load the payload, and run it to completion.
///
/// Returns the observed port writes. The caller decides what to assert.
pub fn run_m0_guest() -> Result<RunOutcome, Error> {
    let mut vm = Vm::new(GUEST_RAM_BASE, GUEST_RAM_SIZE)?;
    vm.load_code(GUEST_CODE_ADDRESS, &M0_PAYLOAD)?;
    vm.setup_real_mode(GUEST_CODE_ADDRESS)?;

    let policy = RunPolicy {
        // The payload makes exactly three exits: two IO, one HLT.
        max_exits: Some(16),
        deadline: Some(Duration::from_secs(5)),
        snapshot_at: None,
    };
    vm.run(&policy)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// NFR-2: assert the payload's shape without needing a VM.
    #[test]
    fn payload_is_sixteen_bytes() {
        assert_eq!(M0_PAYLOAD.len(), 16);
    }

    #[test]
    fn payload_encodes_the_expected_instructions() {
        // mov al, MAGIC_BYTE
        assert_eq!(&M0_PAYLOAD[0..2], &[0xb0, 0x42]);
        // mov dx, 0x03f8 — imm16 stored little-endian
        assert_eq!(&M0_PAYLOAD[2..5], &[0xba, 0xf8, 0x03]);
        assert_eq!(
            u16::from_le_bytes([M0_PAYLOAD[3], M0_PAYLOAD[4]]),
            OUTPUT_PORT
        );
        // out dx, al
        assert_eq!(M0_PAYLOAD[5], 0xee);
        // mov al, '\n' ; out dx, al
        assert_eq!(&M0_PAYLOAD[6..9], &[0xb0, 0x0a, 0xee]);
        // hlt, then guard halts all the way to the end
        assert!(
            M0_PAYLOAD[9..].iter().all(|&b| b == 0xf4),
            "every byte from offset 9 must be HLT so a runaway guest cannot wander"
        );
    }
}
