//! The C5 exit diagnostic.
//!
//! SRS C5 / CLAUDE.md rule 2: *silent hangs are prohibited*. Every unhandled
//! `KVM_EXIT_*` must abort with the exit reason, guest `RIP`, and the control
//! registers `CR0`/`CR3`/`CR4`/`EFER`.
//!
//! This exists from M0, before it is needed, because the milestone that needs it
//! is M1 (Linux boot) — and at that point a triple fault gives you nothing but
//! this dump to reason from. A diagnostic written during the emergency is a
//! diagnostic that prints the wrong fields.

use std::fmt;

use kvm_ioctls::VcpuFd;

use crate::memory::GuestMemory;

/// A snapshot of vCPU state taken at the moment of an unexpected exit.
///
/// Every field is `Option` because the ioctls that read them can themselves fail
/// — notably after `KVM_EXIT_FAIL_ENTRY`, where guest state may be unreadable.
/// A partial diagnostic is far more useful than a panic inside the panic path.
#[derive(Debug, Clone, Default)]
pub struct ExitDiagnostic {
    /// Human-readable exit reason, e.g. "KVM_EXIT_SHUTDOWN (triple fault?)".
    pub reason: String,
    /// Number of `KVM_RUN` exits handled before this one.
    pub exit_count: u64,

    // --- from KVM_GET_REGS ---
    pub rip: Option<u64>,
    pub rsp: Option<u64>,
    pub rflags: Option<u64>,
    pub rax: Option<u64>,

    // --- from KVM_GET_SREGS: the registers C5 names explicitly ---
    pub cr0: Option<u64>,
    pub cr2: Option<u64>,
    pub cr3: Option<u64>,
    pub cr4: Option<u64>,
    pub efer: Option<u64>,

    /// CS selector and base, which together with RIP give the linear address.
    /// In real mode the linear address is `cs.base + rip`, so RIP alone is
    /// ambiguous — this is exactly the confusion that eats M1 debugging time.
    pub cs_selector: Option<u16>,
    pub cs_base: Option<u64>,

    /// The six 64-bit words at the top of the guest stack, read through the
    /// guest's own page tables (`KVM_TRANSLATE`). When the vCPU is sitting at an
    /// exception handler's first instruction, these are the frame the CPU just
    /// pushed: error code, interrupted RIP, CS, RFLAGS, RSP, SS (Intel SDM
    /// Vol. 3A §6.14.2) - i.e. *where* the fault actually happened.
    pub stack_top: Option<[u64; 6]>,

    /// Errors encountered while capturing, so a blank field is never mistaken
    /// for a zero value.
    pub capture_errors: Vec<String>,
}

impl ExitDiagnostic {
    /// Capture vCPU state for `reason`. Never fails; capture problems are recorded
    /// in `capture_errors` instead.
    pub fn capture(
        vcpu: &VcpuFd,
        mem: &GuestMemory,
        reason: impl Into<String>,
        exit_count: u64,
    ) -> Self {
        let mut diag = ExitDiagnostic {
            reason: reason.into(),
            exit_count,
            ..Default::default()
        };

        match vcpu.get_regs() {
            Ok(regs) => {
                diag.rip = Some(regs.rip);
                diag.rsp = Some(regs.rsp);
                diag.rflags = Some(regs.rflags);
                diag.rax = Some(regs.rax);
            }
            Err(e) => diag.capture_errors.push(format!("KVM_GET_REGS failed: {e}")),
        }

        match vcpu.get_sregs() {
            Ok(sregs) => {
                diag.cr0 = Some(sregs.cr0);
                diag.cr2 = Some(sregs.cr2);
                diag.cr3 = Some(sregs.cr3);
                diag.cr4 = Some(sregs.cr4);
                diag.efer = Some(sregs.efer);
                diag.cs_selector = Some(sregs.cs.selector);
                diag.cs_base = Some(sregs.cs.base);
            }
            Err(e) => diag.capture_errors.push(format!("KVM_GET_SREGS failed: {e}")),
        }

        if let Some(rsp) = diag.rsp {
            diag.stack_top = read_stack_top(vcpu, mem, rsp);
        }

        diag
    }

    /// Linear address of the next instruction, `cs.base + rip`, when both are known.
    ///
    /// In real mode CS has a non-zero base (KVM resets it to 0xFFFF0000), so a
    /// RIP that "looks wrong" is usually a CS base that was never cleared.
    pub fn linear_rip(&self) -> Option<u64> {
        match (self.cs_base, self.rip) {
            (Some(base), Some(rip)) => Some(base.wrapping_add(rip)),
            _ => None,
        }
    }
}

/// Read six u64 words from guest virtual address `rsp`. Each word is
/// translated separately, so a read crossing a page boundary is still right.
/// Returns `None` if any word is unmapped or outside guest RAM.
fn read_stack_top(vcpu: &VcpuFd, mem: &GuestMemory, rsp: u64) -> Option<[u64; 6]> {
    let mut words = [0u64; 6];
    for (i, word) in words.iter_mut().enumerate() {
        let gva = rsp.wrapping_add(8 * i as u64);
        let tr = vcpu.translate_gva(gva).ok()?;
        if tr.valid == 0 {
            return None;
        }
        let offset = tr.physical_address.checked_sub(mem.guest_phys_addr())? as usize;
        let bytes = mem.read_at(offset, 8).ok()?;
        *word = u64::from_le_bytes(bytes.try_into().ok()?);
    }
    Some(words)
}

/// Format a control register, decoding the bits that matter for boot debugging.
fn fmt_reg(f: &mut fmt::Formatter<'_>, name: &str, value: Option<u64>, decoded: &str) -> fmt::Result {
    match value {
        Some(v) if decoded.is_empty() => writeln!(f, "  {name:<8} 0x{v:016x}"),
        Some(v) => writeln!(f, "  {name:<8} 0x{v:016x}  [{decoded}]"),
        None => writeln!(f, "  {name:<8} <unavailable>"),
    }
}

/// Decode the CR0 bits relevant to the boot path.
///
/// Source: Intel SDM Vol. 3A §2.5, "Control Registers".
fn decode_cr0(cr0: u64) -> String {
    let mut bits = Vec::new();
    if cr0 & (1 << 0) != 0 { bits.push("PE"); }  // bit 0: protected mode enable
    if cr0 & (1 << 1) != 0 { bits.push("MP"); }  // bit 1: monitor coprocessor
    if cr0 & (1 << 2) != 0 { bits.push("EM"); }  // bit 2: emulation
    if cr0 & (1 << 4) != 0 { bits.push("ET"); }  // bit 4: extension type
    if cr0 & (1 << 16) != 0 { bits.push("WP"); } // bit 16: write protect
    if cr0 & (1 << 31) != 0 { bits.push("PG"); } // bit 31: paging enable
    if bits.is_empty() { "real mode, no paging".to_string() } else { bits.join("|") }
}

/// Decode the CR4 bits relevant to the boot path.
///
/// Source: Intel SDM Vol. 3A §2.5, "Control Registers".
fn decode_cr4(cr4: u64) -> String {
    let mut bits = Vec::new();
    if cr4 & (1 << 4) != 0 { bits.push("PSE"); }   // bit 4: page size extensions
    if cr4 & (1 << 5) != 0 { bits.push("PAE"); }   // bit 5: physical address extension
    if cr4 & (1 << 7) != 0 { bits.push("PGE"); }   // bit 7: page global enable
    if cr4 & (1 << 18) != 0 { bits.push("OSXSAVE"); } // bit 18
    if bits.is_empty() { "none".to_string() } else { bits.join("|") }
}

/// Decode the EFER bits relevant to the boot path.
///
/// Source: Intel SDM Vol. 3A §2.2.1, "Extended Feature Enable Register".
/// LME set but LMA clear is the classic "long mode requested, paging not yet on"
/// state; both set means the guest really is in long mode.
fn decode_efer(efer: u64) -> String {
    let mut bits = Vec::new();
    if efer & (1 << 0) != 0 { bits.push("SCE"); }  // bit 0:  syscall enable
    if efer & (1 << 8) != 0 { bits.push("LME"); }  // bit 8:  long mode enable
    if efer & (1 << 10) != 0 { bits.push("LMA"); } // bit 10: long mode active
    if efer & (1 << 11) != 0 { bits.push("NXE"); } // bit 11: no-execute enable
    if bits.is_empty() { "none".to_string() } else { bits.join("|") }
}

impl fmt::Display for ExitDiagnostic {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        writeln!(f, "=== tinyvmm: unhandled VM exit (SRS C5 diagnostic) ===")?;
        writeln!(f, "  reason   {}", self.reason)?;
        writeln!(f, "  exits    {} handled before this one", self.exit_count)?;

        fmt_reg(f, "RIP", self.rip, "")?;
        if let Some(linear) = self.linear_rip() {
            writeln!(f, "  linear   0x{linear:016x}  (cs.base + rip)")?;
        }
        match (self.cs_selector, self.cs_base) {
            (Some(sel), Some(base)) => writeln!(f, "  CS       sel=0x{sel:04x} base=0x{base:016x}")?,
            _ => writeln!(f, "  CS       <unavailable>")?,
        }
        fmt_reg(f, "RSP", self.rsp, "")?;
        fmt_reg(f, "RFLAGS", self.rflags, "")?;
        fmt_reg(f, "RAX", self.rax, "")?;

        fmt_reg(f, "CR0", self.cr0, &self.cr0.map(decode_cr0).unwrap_or_default())?;
        fmt_reg(f, "CR2", self.cr2, "faulting linear address")?;
        fmt_reg(f, "CR3", self.cr3, "page table root")?;
        fmt_reg(f, "CR4", self.cr4, &self.cr4.map(decode_cr4).unwrap_or_default())?;
        fmt_reg(f, "EFER", self.efer, &self.efer.map(decode_efer).unwrap_or_default())?;

        if let Some(w) = self.stack_top {
            writeln!(f, "  stack at RSP (if at an exception entry: error code, RIP, CS, RFLAGS, RSP, SS):")?;
            writeln!(f, "           0x{:016x} 0x{:016x} 0x{:016x}", w[0], w[1], w[2])?;
            writeln!(f, "           0x{:016x} 0x{:016x} 0x{:016x}", w[3], w[4], w[5])?;
        }

        for err in &self.capture_errors {
            writeln!(f, "  !! {err}")?;
        }
        write!(f, "=======================================================")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn linear_rip_combines_cs_base_and_rip() {
        let diag = ExitDiagnostic {
            cs_base: Some(0xffff_0000),
            rip: Some(0xfff0),
            ..Default::default()
        };
        // KVM's reset state: cs.base 0xFFFF0000 + rip 0xFFF0 = the 0xFFFFFFF0
        // reset vector. If an M1 dump shows this, the guest never started.
        assert_eq!(diag.linear_rip(), Some(0xffff_fff0));
    }

    #[test]
    fn linear_rip_absent_when_state_unavailable() {
        let diag = ExitDiagnostic { rip: Some(0x1000), ..Default::default() };
        assert_eq!(diag.linear_rip(), None);
    }

    #[test]
    fn display_names_every_c5_register_even_when_unavailable() {
        // C5 requires exit reason, RIP and CR0/CR3/CR4 (plus EFER per CLAUDE.md).
        // Assert they are present in the rendering even on a fully failed capture,
        // so a partial dump is never silently missing a field.
        let diag = ExitDiagnostic {
            reason: "KVM_EXIT_SHUTDOWN".to_string(),
            capture_errors: vec!["KVM_GET_REGS failed: EFAULT".to_string()],
            ..Default::default()
        };
        let text = diag.to_string();
        for field in ["KVM_EXIT_SHUTDOWN", "RIP", "CR0", "CR3", "CR4", "EFER"] {
            assert!(text.contains(field), "diagnostic is missing {field}:\n{text}");
        }
        assert!(text.contains("<unavailable>"));
        assert!(text.contains("KVM_GET_REGS failed"));
    }

    #[test]
    fn decodes_long_mode_control_registers() {
        // The state a successful M1 boot should reach: paging on, long mode active.
        assert_eq!(decode_cr0(0x8000_0011), "PE|ET|PG");
        assert_eq!(decode_cr4(0x0000_0020), "PAE");
        assert_eq!(decode_efer(0x0000_0500), "LME|LMA");
        // The state M0 runs in.
        assert_eq!(decode_cr0(0x0000_0000), "real mode, no paging");
    }
}
