//! KVM plumbing: open the device, create a VM and one vCPU, register guest RAM,
//! and run the `KVM_RUN` loop (FR-1.1, FR-1.2, FR-1.5, FR-1.6).
//!
//! Scope note: this is the M0 skeleton. FR-1.3's irqchip/PIT and FR-1.4's CPUID
//! filtering are deliberately absent — a 16-bit real-mode payload that writes to
//! an I/O port and halts needs neither, and adding them now would be untested
//! code carried into M1. They land with the Linux boot path.
//!
//! Constraint C1: exactly one vCPU, everywhere, for the life of the project.

use std::time::{Duration, Instant};

use kvm_bindings::kvm_regs;
use kvm_ioctls::{Cap, Kvm, VcpuExit, VcpuFd, VmFd};

use crate::diagnostic::ExitDiagnostic;
use crate::memory::GuestMemory;
use crate::Error;

/// The KVM API version this VMM is written against.
///
/// Source: `Documentation/virt/kvm/api.rst`, §4.1 KVM_GET_API_VERSION —
/// "the only supported version is 12". Anything else means a stable-API break
/// and every ioctl below is suspect, so we refuse to continue.
pub const KVM_API_VERSION: i32 = 12;

/// Guest physical address of the 3-page TSS region KVM needs on Intel hosts.
///
/// Source: `Documentation/virt/kvm/api.rst`, §4.6 KVM_SET_TSS_ADDR — "This ioctl
/// defines the physical address of a three-page region in the guest physical
/// address space. The region must be within the first 4GB of the guest physical
/// address space and must not conflict with any memory slot."
///
/// Required because on Intel CPUs without `unrestricted_guest`, KVM runs real-mode
/// guests inside virtual-8086 mode and needs a real TSS to do it. Modern parts have
/// unrestricted guest and would not need this, but setting it costs one ioctl and
/// removes a whole class of `KVM_EXIT_FAIL_ENTRY` on older hardware.
///
/// 0xFFFB_D000 is KVM's own default (`arch/x86/kvm/x86.c`), chosen to sit just below
/// 4 GiB where no guest RAM slot will ever be placed.
pub const TSS_ADDRESS: usize = 0xfffb_d000;

/// Guest physical address of KVM's identity-mapped page table page.
///
/// Source: `Documentation/virt/kvm/api.rst`, §4.40 KVM_SET_IDENTITY_MAP_ADDR —
/// "This ioctl defines the physical address of a one-page region in the guest
/// physical address space." Used by KVM's real-mode emulation alongside the TSS.
/// Placed one page below the TSS region so the two do not overlap.
pub const IDENTITY_MAP_ADDRESS: u64 = 0xfffb_c000;

/// Memory slot index used for the single guest RAM region at M0.
pub const GUEST_RAM_SLOT: u32 = 0;

/// How the vCPU loop is allowed to terminate.
///
/// NFR-4 / CLAUDE.md rule 2: no blocking operation without a timeout that logs
/// context and aborts. Both bounds below exist to convert "the VM hangs" into a
/// diagnostic.
#[derive(Debug, Clone)]
pub struct RunPolicy {
    /// Maximum number of VM exits to service before giving up.
    ///
    /// Bounds an exit storm — a guest spinning on an unhandled I/O port would
    /// otherwise exit, be serviced, and re-enter forever while making no progress.
    pub max_exits: u64,
    /// Wall-clock deadline for the whole loop, checked between exits.
    pub deadline: Duration,
}

impl Default for RunPolicy {
    fn default() -> Self {
        RunPolicy {
            // The M0 payload produces exactly two I/O exits and one HLT. A budget
            // of 64 is enormous by comparison and still terminates promptly.
            max_exits: 64,
            deadline: Duration::from_secs(5),
        }
    }
}

/// One I/O port write observed from the guest.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PortWrite {
    pub port: u16,
    pub data: Vec<u8>,
}

/// Why the vCPU loop stopped.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StopReason {
    /// The guest executed `HLT`. The expected, clean ending at M0.
    Halted,
}

/// What a run produced.
#[derive(Debug, Clone)]
pub struct RunOutcome {
    /// Every `KVM_EXIT_IO` with direction OUT, in the order the guest issued them.
    pub port_writes: Vec<PortWrite>,
    /// Total exits serviced.
    pub exit_count: u64,
    /// How the loop terminated.
    pub stop_reason: StopReason,
    /// Wall-clock duration of the loop.
    pub elapsed: Duration,
}

/// A virtual machine: one VM fd, one vCPU, one guest RAM region.
///
/// Field order matters. Rust drops fields in declaration order, and KVM must be
/// finished with the guest memory mapping before `GuestMemory`'s `Drop` unmaps it.
/// `vcpu` closes first, then `vm_fd`, then `kvm`, and `memory` unmaps last.
pub struct Vm {
    vcpu: VcpuFd,
    vm_fd: VmFd,
    #[allow(dead_code)] // held to keep the /dev/kvm fd open for the VM's lifetime
    kvm: Kvm,
    memory: GuestMemory,
    exit_count: u64,
}

impl Vm {
    /// Open `/dev/kvm`, verify the API version, and create a VM with one vCPU and
    /// one guest RAM region (FR-1.1, FR-1.2).
    ///
    /// `guest_ram_base` and `guest_ram_size` must both be page-aligned.
    pub fn new(guest_ram_base: u64, guest_ram_size: usize) -> Result<Self, Error> {
        // FR-1.1: open /dev/kvm. Opened O_RDWR|O_CLOEXEC by kvm-ioctls.
        let kvm = Kvm::new().map_err(Error::OpenKvm)?;

        // FR-1.1: verify API version before issuing any other ioctl.
        let api_version = kvm.get_api_version();
        if api_version != KVM_API_VERSION {
            return Err(Error::ApiVersionMismatch {
                found: api_version,
                expected: KVM_API_VERSION,
            });
        }

        // FR-1.1: create the VM.
        let vm_fd = kvm.create_vm().map_err(Error::CreateVm)?;

        // Both of the following must be issued before any vCPU is created:
        // KVM latches them into the VM's arch state at vCPU setup time.
        //
        // Each is gated on its capability because they are x86-only and, on hosts
        // with unrestricted guest, strictly unnecessary. A missing capability is
        // not an error; a *failing* ioctl is.
        if kvm.check_extension(Cap::SetTssAddr) {
            vm_fd
                .set_tss_address(TSS_ADDRESS)
                .map_err(Error::SetTssAddress)?;
        }
        if kvm.check_extension(Cap::SetIdentityMapAddr) {
            vm_fd
                .set_identity_map_address(IDENTITY_MAP_ADDRESS)
                .map_err(Error::SetIdentityMapAddress)?;
        }

        // FR-1.2: allocate guest RAM and register it as a memory slot.
        let mut memory = GuestMemory::new(guest_ram_base, guest_ram_size)?;
        memory.register(&vm_fd, GUEST_RAM_SLOT)?;

        // C1: exactly one vCPU, id 0.
        let vcpu = vm_fd.create_vcpu(0).map_err(Error::CreateVcpu)?;

        Ok(Vm {
            vcpu,
            vm_fd,
            kvm,
            memory,
            exit_count: 0,
        })
    }

    /// Guest RAM, for loading code and inspecting results.
    pub fn memory(&self) -> &GuestMemory {
        &self.memory
    }

    /// Guest RAM, mutably.
    pub fn memory_mut(&mut self) -> &mut GuestMemory {
        &mut self.memory
    }

    /// The VM fd, for device setup in later milestones.
    pub fn vm_fd(&self) -> &VmFd {
        &self.vm_fd
    }

    /// Copy `code` into guest physical address `guest_addr`.
    pub fn load_code(&mut self, guest_addr: u64, code: &[u8]) -> Result<(), Error> {
        let base = self.memory.guest_phys_addr();
        let offset = guest_addr
            .checked_sub(base)
            .ok_or(Error::GuestMemoryOutOfBounds {
                offset: guest_addr as usize,
                len: code.len(),
                size: self.memory.size(),
            })? as usize;
        self.memory.write_at(offset, code)
    }

    /// Put the vCPU into 16-bit real mode with `CS:IP` pointing at `entry_ip`.
    ///
    /// After `KVM_CREATE_VCPU` the vCPU is at the architectural reset state:
    /// `CS.selector = 0xF000`, `CS.base = 0xFFFF0000`, `RIP = 0xFFF0`, i.e. the
    /// 0xFFFFFFF0 reset vector, where a real machine finds firmware. There is no
    /// firmware here, so we relocate CS to the bottom of memory and point RIP at
    /// the loaded payload.
    ///
    /// Only `CS.base` and `CS.selector` are changed; limit, type and the present
    /// bit are left at KVM's real-mode reset values, which are already correct.
    pub fn setup_real_mode(&mut self, entry_ip: u64) -> Result<(), Error> {
        let mut sregs = self.vcpu.get_sregs().map_err(Error::GetSregs)?;

        // In real mode the linear address is `CS.base + IP`. Zeroing CS.base makes
        // RIP a plain guest physical address, which is what `load_code` wrote to.
        //
        // Source: Intel SDM Vol. 3A §20.1.1, "Address Translation in Real-Address
        // Mode"; and the worked example in `Documentation/virt/kvm/api.rst`.
        sregs.cs.base = 0;
        sregs.cs.selector = 0;

        self.vcpu.set_sregs(&sregs).map_err(Error::SetSregs)?;

        let regs = kvm_regs {
            rip: entry_ip,
            // Bit 1 of RFLAGS is reserved and always reads as 1.
            //
            // Source: Intel SDM Vol. 1 §3.4.3, "EFLAGS Register" (bit 1 reserved,
            // always set). Hardware VM entry rejects a guest state with it clear,
            // but KVM never lets that happen: KVM_SET_REGS ORs the bit in
            // (X86_EFLAGS_FIXED in arch/x86/kvm/x86.c), so writing 0 here would be
            // silently corrected to 0x2 — verified on this host. It is set
            // explicitly anyway so the value installed is the value the guest sees.
            rflags: 0x0000_0000_0000_0002,
            // Everything else explicitly zeroed: the payload must not depend on
            // register state it did not set itself (NFR-3, determinism).
            ..Default::default()
        };
        self.vcpu.set_regs(&regs).map_err(Error::SetRegs)?;

        Ok(())
    }

    /// Run the vCPU until it halts, dispatching on exit reason (FR-1.5).
    ///
    /// Returns an error carrying the C5 diagnostic on any exit this milestone does
    /// not handle, on exceeding the exit budget, or on exceeding the deadline
    /// (FR-1.6, C5, NFR-4).
    pub fn run(&mut self, policy: &RunPolicy) -> Result<RunOutcome, Error> {
        let started = Instant::now();
        let mut port_writes = Vec::new();

        loop {
            // Deadline check happens before each KVM_RUN, so a guest that keeps
            // exiting quickly cannot spin here past the deadline.
            if started.elapsed() > policy.deadline {
                let diag = ExitDiagnostic::capture(
                    &self.vcpu,
                    "wall-clock deadline exceeded",
                    self.exit_count,
                );
                return Err(Error::Timeout {
                    elapsed_ms: started.elapsed().as_millis(),
                    diagnostic: Box::new(diag),
                });
            }

            if self.exit_count >= policy.max_exits {
                let diag =
                    ExitDiagnostic::capture(&self.vcpu, "exit budget exhausted", self.exit_count);
                return Err(Error::ExitBudgetExhausted {
                    budget: policy.max_exits,
                    diagnostic: Box::new(diag),
                });
            }

            let exit = match self.vcpu.run() {
                Ok(exit) => exit,
                // EINTR means a signal interrupted KVM_RUN before the guest made an
                // architectural exit. It is not an error: re-enter the guest. The
                // exit budget and deadline above keep this from looping forever.
                Err(e) if e.errno() == libc::EINTR => {
                    self.exit_count += 1;
                    continue;
                }
                Err(e) => {
                    let diag =
                        ExitDiagnostic::capture(&self.vcpu, "KVM_RUN returned an error", self.exit_count);
                    return Err(Error::KvmRun {
                        source: e,
                        diagnostic: Box::new(diag),
                    });
                }
            };

            self.exit_count += 1;

            match exit {
                // KVM_EXIT_IO, direction KVM_EXIT_IO_OUT: the guest executed OUT.
                // At M0 nothing emulates the device; recording the write is the
                // whole point of the milestone. The 8250 UART behind port 0x3F8
                // arrives at M1 (FR-3.1).
                VcpuExit::IoOut(port, data) => {
                    port_writes.push(PortWrite {
                        port,
                        data: data.to_vec(),
                    });
                }

                // KVM_EXIT_IO, direction IN. No device exists yet, so return all
                // ones — the convention for reading an unbacked port on real
                // hardware — rather than leaving the buffer untouched.
                VcpuExit::IoIn(_port, data) => {
                    data.fill(0xff);
                }

                // KVM_EXIT_HLT: the guest executed HLT. The expected clean end.
                VcpuExit::Hlt => {
                    return Ok(RunOutcome {
                        port_writes,
                        exit_count: self.exit_count,
                        stop_reason: StopReason::Halted,
                        elapsed: started.elapsed(),
                    });
                }

                // Everything else is unhandled at M0. FR-1.6 / C5: dump state and
                // fail. Notably KVM_EXIT_SHUTDOWN is how a triple fault surfaces,
                // and KVM_EXIT_FAIL_ENTRY means the guest state we installed was
                // rejected before a single instruction ran.
                other => {
                    let reason = describe_exit(&other);
                    let diag = ExitDiagnostic::capture(&self.vcpu, reason, self.exit_count);
                    return Err(Error::UnhandledExit(Box::new(diag)));
                }
            }
        }
    }
}

/// Render a `VcpuExit` as the `KVM_EXIT_*` name a reader can grep the kernel for.
///
/// Names follow `Documentation/virt/kvm/api.rst`, §5 "The kvm_run structure".
fn describe_exit(exit: &VcpuExit<'_>) -> String {
    match exit {
        VcpuExit::Unknown => "KVM_EXIT_UNKNOWN".to_string(),
        VcpuExit::Exception => "KVM_EXIT_EXCEPTION".to_string(),
        VcpuExit::Hypercall(_) => "KVM_EXIT_HYPERCALL".to_string(),
        VcpuExit::Debug(_) => "KVM_EXIT_DEBUG".to_string(),
        VcpuExit::Hlt => "KVM_EXIT_HLT".to_string(),
        VcpuExit::IrqWindowOpen => "KVM_EXIT_IRQ_WINDOW_OPEN".to_string(),
        // A triple fault reaches userspace as KVM_EXIT_SHUTDOWN. Expect to see
        // this a great deal at M1.
        VcpuExit::Shutdown => "KVM_EXIT_SHUTDOWN (triple fault / guest reset)".to_string(),
        VcpuExit::FailEntry(reason, cpu) => format!(
            "KVM_EXIT_FAIL_ENTRY (hardware_entry_failure_reason=0x{reason:x}, cpu={cpu}) \
             — the guest state we installed was rejected before execution"
        ),
        VcpuExit::Intr => "KVM_EXIT_INTR".to_string(),
        VcpuExit::InternalError => "KVM_EXIT_INTERNAL_ERROR".to_string(),
        VcpuExit::MmioRead(addr, data) => {
            format!("KVM_EXIT_MMIO read at 0x{addr:x} ({} bytes)", data.len())
        }
        VcpuExit::MmioWrite(addr, data) => {
            format!("KVM_EXIT_MMIO write at 0x{addr:x} ({} bytes)", data.len())
        }
        VcpuExit::IoOut(port, data) => {
            format!("KVM_EXIT_IO out port 0x{port:x} ({} bytes)", data.len())
        }
        VcpuExit::IoIn(port, data) => {
            format!("KVM_EXIT_IO in port 0x{port:x} ({} bytes)", data.len())
        }
        VcpuExit::SystemEvent(kind, _) => format!("KVM_EXIT_SYSTEM_EVENT (type={kind})"),
        other => format!("unhandled exit: {other:?}"),
    }
}
