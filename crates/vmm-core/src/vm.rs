//! KVM plumbing: open the device, create a VM and one vCPU, register guest RAM,
//! and run the `KVM_RUN` loop (FR-1.1 to FR-1.6).
//!
//! Two platforms share this code:
//!
//! - [`Platform::Bare`] (M0): no interrupt controller and no CPUID setup. A
//!   hand-written real-mode payload needs neither, and with no in-kernel LAPIC,
//!   `HLT` reaches userspace as `KVM_EXIT_HLT`, which is how M0 ends.
//! - [`Platform::Pc`] (M1 onward): the in-kernel PIC, IOAPIC and LAPIC, the 8254
//!   timer, CPUID, LAPIC wiring and FPU state - what a Linux guest needs. Here
//!   `HLT` is handled inside the kernel and never exits to userspace.
//!
//! Constraint C1: exactly one vCPU, everywhere, for the life of the project.

use std::io;
use std::sync::atomic::{AtomicBool, AtomicI32, Ordering};
use std::sync::{Arc, Once};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use kvm_bindings::{kvm_fpu, kvm_msr_entry, kvm_pit_config, kvm_regs, Msrs, KVM_MAX_CPUID_ENTRIES, KVM_PIT_SPEAKER_DUMMY};
use kvm_ioctls::{Cap, Kvm, VcpuExit, VcpuFd, VmFd};

use crate::boot;
use crate::diagnostic::ExitDiagnostic;
use crate::irq::IrqLine;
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
/// diagnostic. `None` means unbounded, for an interactive guest.
#[derive(Debug, Clone)]
pub struct RunPolicy {
    /// Maximum number of VM exits to service before giving up.
    ///
    /// Bounds an exit storm — a guest spinning on an unhandled I/O port would
    /// otherwise exit, be serviced, and re-enter forever while making no progress.
    pub max_exits: Option<u64>,
    /// Wall-clock deadline for the whole loop.
    ///
    /// Checked between exits, and also enforced by a watchdog thread that
    /// interrupts `KVM_RUN` itself. The watchdog matters on [`Platform::Pc`]: an
    /// idle Linux guest blocks inside `KVM_RUN` with no exits at all, so a check
    /// that only runs between exits would never fire.
    pub deadline: Option<Duration>,
    /// Stop with [`StopReason::SnapshotRequested`] once this much wall-clock
    /// time has passed: a snapshot at a moment the host chooses, unrelated
    /// to anything the guest is doing (E4; the console-marker trigger ties
    /// the snapshot to guest output). Enforced by the same watchdog as
    /// `deadline`, so it fires even if the guest makes no exits.
    pub snapshot_at: Option<Duration>,
}

impl Default for RunPolicy {
    fn default() -> Self {
        RunPolicy {
            // The M0 payload produces exactly two I/O exits and one HLT. A budget
            // of 64 is enormous by comparison and still terminates promptly.
            max_exits: Some(64),
            deadline: Some(Duration::from_secs(5)),
            snapshot_at: None,
        }
    }
}

impl RunPolicy {
    /// No limits: run until the guest stops itself. For an interactive guest.
    pub fn unbounded() -> Self {
        RunPolicy { max_exits: None, deadline: None, snapshot_at: None }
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
    /// The guest executed `HLT`. Only reachable on [`Platform::Bare`]; how M0 ends.
    Halted,
    /// The guest asked to reset the machine, e.g. Linux's `reboot` with
    /// `reboot=k`, which pulses the keyboard controller's reset line.
    GuestReset,
    /// The exit handler asked for a snapshot (M3). The vCPU is stopped at an
    /// exit boundary; [`Vm::save_snapshot`] completes that exit before saving.
    SnapshotRequested,
}

/// What a handler wants the loop to do after an exit.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ExitAction {
    Continue,
    Stop(StopReason),
}

/// Device emulation behind the run loop: everything the guest reaches through
/// I/O ports, and MMIO from M6.
pub trait ExitHandler {
    /// The guest executed `IN`. Fill `data` with what the port returns.
    fn io_in(&mut self, port: u16, data: &mut [u8]) -> ExitAction;
    /// The guest executed `OUT` of `data` to `port`.
    fn io_out(&mut self, port: u16, data: &[u8]) -> ExitAction;

    /// The guest read `data.len()` bytes of guest-physical `addr`, which no
    /// memory slot backs. Return `None` if no device lives there: the loop
    /// then stops with the C5 diagnostic, because a guest touching an address
    /// nothing emulates is a bug to see, not a value to make up.
    fn mmio_read(&mut self, _addr: u64, _data: &mut [u8]) -> Option<ExitAction> {
        None
    }
    /// The guest wrote `data` to guest-physical `addr`. `None` as above.
    fn mmio_write(&mut self, _addr: u64, _data: &[u8]) -> Option<ExitAction> {
        None
    }
}

/// What a run produced, whatever the platform.
#[derive(Debug, Clone, Copy)]
pub struct RunStats {
    /// Total exits serviced.
    pub exit_count: u64,
    /// How the loop terminated.
    pub stop_reason: StopReason,
    /// Wall-clock duration of the loop.
    pub elapsed: Duration,
}

/// What an M0 run produced: [`RunStats`] plus every port write, in order.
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

/// M0's handler: no devices, just a record of every port write.
#[derive(Default)]
struct RecordingHandler {
    port_writes: Vec<PortWrite>,
}

impl ExitHandler for RecordingHandler {
    fn io_in(&mut self, _port: u16, data: &mut [u8]) -> ExitAction {
        // No device exists, so return all ones - what reading an unbacked port
        // returns on real hardware - rather than leaving the buffer untouched.
        data.fill(0xff);
        ExitAction::Continue
    }

    fn io_out(&mut self, port: u16, data: &[u8]) -> ExitAction {
        self.port_writes.push(PortWrite { port, data: data.to_vec() });
        ExitAction::Continue
    }
}

/// Which machine to build.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Platform {
    /// A bare CPU and RAM, no interrupt controller. M0.
    Bare,
    /// A minimal PC: in-kernel PIC, IOAPIC, LAPIC and PIT; CPUID; FPU. M1 on.
    Pc,
}

/// What to build.
#[derive(Debug, Clone, Copy)]
pub struct VmConfig {
    pub ram_base: u64,
    pub ram_size: usize,
    pub platform: Platform,
}

// Local APIC register offsets and delivery modes. Intel SDM Vol. 3A §11.5.1,
// "Local Vector Table": LVT LINT0 at 0x350, LINT1 at 0x360; delivery mode in
// bits 10:8, where 0b111 = ExtINT and 0b100 = NMI.
const APIC_LVT_LINT0: usize = 0x350;
const APIC_LVT_LINT1: usize = 0x360;
const APIC_DELIVERY_MODE_MASK: u32 = 0x700;
const APIC_MODE_EXTINT: u32 = 0x7;
const APIC_MODE_NMI: u32 = 0x4;

/// Initial x87 control word after `FNINIT` (SDM Vol. 1 §8.1.5) and MXCSR at
/// reset (SDM Vol. 1 §10.2.3). Firecracker sets the same values.
const FPU_FCW_INIT: u16 = 0x37f;
const MXCSR_INIT: u32 = 0x1f80;

/// IA32_MISC_ENABLE, MSR 0x1a0, and its bit 0, Fast-Strings Enable.
/// SDM Vol. 4, Table 2-2; Linux `arch/x86/include/asm/msr-index.h`
/// (`MSR_IA32_MISC_ENABLE`, `MSR_IA32_MISC_ENABLE_FAST_STRING_BIT` = 0).
const MSR_IA32_MISC_ENABLE: u32 = 0x1a0;
const MSR_IA32_MISC_ENABLE_FAST_STRING: u64 = 1 << 0;

/// A virtual machine: one VM fd, one vCPU, one guest RAM region.
///
/// Field order matters. Rust drops fields in declaration order, and KVM must be
/// finished with the guest memory mapping before `GuestMemory`'s `Drop` unmaps it.
/// `vcpu` closes first, then `vm_fd`, then `kvm`, and `memory` unmaps last.
pub struct Vm {
    pub(crate) vcpu: VcpuFd,
    pub(crate) vm_fd: VmFd,
    pub(crate) kvm: Kvm,
    pub(crate) memory: GuestMemory,
    pub(crate) platform: Platform,
    exit_count: u64,
}

impl Vm {
    /// A [`Platform::Bare`] VM, as M0 uses. `guest_ram_base` and
    /// `guest_ram_size` must both be page-aligned.
    pub fn new(guest_ram_base: u64, guest_ram_size: usize) -> Result<Self, Error> {
        Vm::with_config(VmConfig { ram_base: guest_ram_base, ram_size: guest_ram_size, platform: Platform::Bare })
    }

    /// Open `/dev/kvm`, verify the API version, and create a VM with one vCPU and
    /// one guest RAM region (FR-1.1, FR-1.2), on the requested platform.
    pub fn with_config(config: VmConfig) -> Result<Self, Error> {
        let memory = GuestMemory::new(config.ram_base, config.ram_size)?;
        let vm = Vm::create(config.platform, memory)?;
        if config.platform == Platform::Pc {
            vm.setup_pc_vcpu()?;
        }
        Ok(vm)
    }

    /// Build the VM around `memory`, without any per-vCPU setup. Shared by a
    /// fresh boot ([`Vm::with_config`]) and a snapshot restore, which installs
    /// saved vCPU state instead (see `vmstate.rs`).
    pub(crate) fn create(platform: Platform, mut memory: GuestMemory) -> Result<Self, Error> {
        if platform == Platform::Pc {
            // A slot over the MMIO gap would swallow device accesses: KVM
            // serves them from RAM and the device never sees an exit.
            let ram_end = memory.guest_phys_addr() + memory.size() as u64;
            if ram_end > boot::MMIO_GAP_START {
                return Err(Error::RamOverlapsMmioGap { ram_end, gap_start: boot::MMIO_GAP_START });
            }
        }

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

        if platform == Platform::Pc {
            // FR-1.3. The in-kernel PIC, IOAPIC and LAPIC. KVM refuses this once a
            // vCPU exists (api.rst §4.24 KVM_CREATE_IRQCHIP), so it comes first.
            vm_fd.create_irq_chip().map_err(Error::CreateIrqchip)?;
            // FR-1.3. The in-kernel 8254 PIT, wired to IRQ 0; it needs the irqchip.
            // KVM_PIT_SPEAKER_DUMMY makes KVM also answer port 0x61 (PC speaker
            // gate), which Linux reads while calibrating the TSC against the PIT
            // (api.rst §4.66 KVM_CREATE_PIT2).
            let pit = kvm_pit_config { flags: KVM_PIT_SPEAKER_DUMMY, ..Default::default() };
            vm_fd.create_pit2(pit).map_err(Error::CreatePit)?;
        }

        // FR-1.2: register guest RAM as a memory slot.
        memory.register(&vm_fd, GUEST_RAM_SLOT)?;

        // C1: exactly one vCPU, id 0.
        let vcpu = vm_fd.create_vcpu(0).map_err(Error::CreateVcpu)?;

        Ok(Vm { vcpu, vm_fd, kvm, memory, platform, exit_count: 0 })
    }

    /// Per-vCPU state a PC guest needs: CPUID, LAPIC wiring, FPU.
    fn setup_pc_vcpu(&self) -> Result<(), Error> {
        // FR-1.4: offer the guest the CPU features KVM can virtualize. Linux
        // refuses to boot in long mode without the features CPUID advertises
        // (LM, PAE, ...), and without a CPUID set at all KVM reports none.
        let mut cpuid = self.kvm.get_supported_cpuid(KVM_MAX_CPUID_ENTRIES).map_err(Error::Cpuid)?;
        for entry in cpuid.as_mut_slice() {
            match entry.function {
                // Leaf 1, EBX bits 31:24: initial APIC ID. C1: the only vCPU is 0.
                // (SDM Vol. 2A, CPUID, Table 3-8.)
                0x1 => entry.ebx &= 0x00ff_ffff,
                // Leaves 0xB and 0x1F, EDX: x2APIC ID of this logical processor.
                0xb | 0x1f => entry.edx = 0,
                _ => {}
            }
        }
        self.vcpu.set_cpuid2(&cpuid).map_err(Error::Cpuid)?;

        // Put the local APIC in "virtual wire" mode, as PC firmware does: LINT0
        // passes interrupts from the 8259 PIC straight through (ExtINT), LINT1
        // delivers NMI. Without this, PIC interrupts - the timer above all -
        // never reach the CPU. Same as Firecracker's `set_lint`.
        let mut lapic = self.vcpu.get_lapic().map_err(Error::Lapic)?;
        for (offset, mode) in [(APIC_LVT_LINT0, APIC_MODE_EXTINT), (APIC_LVT_LINT1, APIC_MODE_NMI)] {
            let bytes: Vec<u8> = lapic.regs[offset..offset + 4].iter().map(|&b| b as u8).collect();
            let reg = u32::from_le_bytes(bytes.try_into().unwrap());
            let reg = (reg & !APIC_DELIVERY_MODE_MASK) | (mode << 8);
            for (dst, src) in lapic.regs[offset..offset + 4].iter_mut().zip(reg.to_le_bytes()) {
                *dst = src as std::os::raw::c_char;
            }
        }
        self.vcpu.set_lapic(&lapic).map_err(Error::Lapic)?;

        let fpu = kvm_fpu { fcw: FPU_FCW_INIT, mxcsr: MXCSR_INIT, ..Default::default() };
        self.vcpu.set_fpu(&fpu).map_err(Error::SetFpu)?;

        // IA32_MISC_ENABLE.FastStrings, as PC firmware sets it (Firecracker sets
        // it too, in its boot MSR list). This is not optional for us: with the bit
        // clear, Linux logs "Disabled fast string operations" and clears ERMS,
        // but CPUID still passes the host's FSRM through. 5.10's __memmove then
        // has its "fewer than 32 bytes" check patched out (because of FSRM) but
        // not its `rep movsb` path patched in (that needs ERMS), so a short copy
        // underflows its length and copies through memory until it erases the
        // page tables. Found on M1 with a hardware write watchpoint on the
        // direct-map PDPT entry; the writer was memmove under printk.
        let misc_enable = [kvm_msr_entry { index: MSR_IA32_MISC_ENABLE, data: MSR_IA32_MISC_ENABLE_FAST_STRING, ..Default::default() }];
        let msrs = Msrs::from_entries(&misc_enable).map_err(|_| Error::SetMsrs(None))?;
        let written = self.vcpu.set_msrs(&msrs).map_err(|e| Error::SetMsrs(Some(e)))?;
        if written != misc_enable.len() {
            // KVM_SET_MSRS stops at the first MSR it rejects and returns how many
            // it accepted, rather than failing.
            return Err(Error::SetMsrs(None));
        }
        Ok(())
    }

    /// Hide the hardware random-number instructions, RDRAND and RDSEED, from
    /// the guest's CPUID, as on a host or cloud that does not expose them.
    /// Call before the first run. A snapshot saves the CPUID, so clones
    /// restored from it inherit this.
    ///
    /// Used to reproduce a guest whose kernel CRNG initializes late, from
    /// interrupt and timer entropy only (M6 agent test; a "no hardware RNG"
    /// configuration for E3). CPUID.01H:ECX bit 30 is RDRAND and
    /// CPUID.(EAX=07H,ECX=0):EBX bit 18 is RDSEED (SDM Vol. 2A, CPUID,
    /// Tables 3-10 and 3-8).
    pub fn hide_hw_rng(&self) -> Result<(), Error> {
        const CPUID_1_ECX_RDRAND: u32 = 1 << 30;
        const CPUID_7_EBX_RDSEED: u32 = 1 << 18;
        let mut cpuid = self.vcpu.get_cpuid2(KVM_MAX_CPUID_ENTRIES).map_err(Error::Cpuid)?;
        for entry in cpuid.as_mut_slice() {
            match (entry.function, entry.index) {
                (0x1, _) => entry.ecx &= !CPUID_1_ECX_RDRAND,
                (0x7, 0) => entry.ebx &= !CPUID_7_EBX_RDSEED,
                _ => {}
            }
        }
        // KVM accepts a new CPUID until the vCPU first runs (api.rst,
        // KVM_SET_CPUID2: changing it after KVM_RUN is rejected).
        self.vcpu.set_cpuid2(&cpuid).map_err(Error::Cpuid)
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

    /// An interrupt line into the guest on `gsi`, triggerable from any thread.
    /// Needs [`Platform::Pc`]'s in-kernel irqchip.
    pub fn irq_line(&self, gsi: u32) -> Result<IrqLine, Error> {
        IrqLine::new(&self.vm_fd, gsi)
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

    /// Load a Linux `vmlinux`, optional initramfs and command line, and point
    /// the vCPU at the kernel's 64-bit entry (SRS FR-2). See [`crate::boot`].
    pub fn setup_linux_boot(
        &mut self,
        kernel: &[u8],
        initrd: Option<&[u8]>,
        cmdline: &str,
    ) -> Result<boot::LoadedKernel, Error> {
        let mem = &mut self.memory;
        let kernel_info = boot::load_elf(mem, kernel)?;
        let placement = match initrd {
            Some(image) => Some(boot::load_initrd(mem, image, kernel_info.end)?),
            None => None,
        };
        boot::write_cmdline(mem, cmdline)?;
        boot::write_boot_params(mem, cmdline.len(), placement)?;
        boot::write_page_tables(mem)?;
        boot::write_gdt_idt(mem)?;

        let mut sregs = self.vcpu.get_sregs().map_err(Error::GetSregs)?;
        boot::long_mode_sregs(&mut sregs);
        self.vcpu.set_sregs(&sregs).map_err(Error::SetSregs)?;
        self.vcpu.set_regs(&boot::boot_regs(kernel_info.entry)).map_err(Error::SetRegs)?;
        Ok(kernel_info)
    }

    /// Run M0's payload: no devices, every port write recorded.
    pub fn run(&mut self, policy: &RunPolicy) -> Result<RunOutcome, Error> {
        let mut recorder = RecordingHandler::default();
        let stats = self.run_with(policy, &mut recorder)?;
        Ok(RunOutcome {
            port_writes: recorder.port_writes,
            exit_count: stats.exit_count,
            stop_reason: stats.stop_reason,
            elapsed: stats.elapsed,
        })
    }

    /// Run the vCPU, dispatching exits to `handler`, until the guest stops or a
    /// bound in `policy` is hit (FR-1.5).
    ///
    /// Returns an error carrying the C5 diagnostic on any exit this VMM does not
    /// handle, on exceeding the exit budget, or on exceeding the deadline
    /// (FR-1.6, C5, NFR-4).
    pub fn run_with<H: ExitHandler>(
        &mut self,
        policy: &RunPolicy,
        handler: &mut H,
    ) -> Result<RunStats, Error> {
        let started = Instant::now();
        // Interrupts KVM_RUN at the deadline. Dropped - and so stopped and
        // joined - on every return path below, before this thread can exit.
        // Wakes for whichever comes first: the deadline or a timed snapshot.
        let wake_at = match (policy.deadline, policy.snapshot_at) {
            (Some(d), Some(s)) => Some(d.min(s)),
            (d, s) => d.or(s),
        };
        let _watchdog = match wake_at {
            Some(d) => Some(Watchdog::start(started + d)?),
            None => None,
        };

        loop {
            // A timed snapshot, checked before the deadline: the vCPU is
            // outside KVM_RUN here, at an exit or a watchdog kick, which
            // `save_snapshot` completes before reading state.
            if let Some(at) = policy.snapshot_at {
                if started.elapsed() >= at {
                    return Ok(RunStats {
                        exit_count: self.exit_count,
                        stop_reason: StopReason::SnapshotRequested,
                        elapsed: started.elapsed(),
                    });
                }
            }

            // Deadline check happens before each KVM_RUN, so a guest that keeps
            // exiting quickly cannot spin here past the deadline.
            if let Some(deadline) = policy.deadline {
                if started.elapsed() > deadline {
                    let diag = ExitDiagnostic::capture(
                        &self.vcpu,
                        &self.memory,
                        "wall-clock deadline exceeded",
                        self.exit_count,
                    );
                    return Err(Error::Timeout {
                        elapsed_ms: started.elapsed().as_millis(),
                        diagnostic: Box::new(diag),
                    });
                }
            }

            if let Some(budget) = policy.max_exits {
                if self.exit_count >= budget {
                    let diag =
                        ExitDiagnostic::capture(&self.vcpu, &self.memory, "exit budget exhausted", self.exit_count);
                    return Err(Error::ExitBudgetExhausted {
                        budget,
                        diagnostic: Box::new(diag),
                    });
                }
            }

            let exit = match self.vcpu.run() {
                Ok(exit) => exit,
                // EINTR means a signal interrupted KVM_RUN before the guest made an
                // architectural exit - the watchdog's kick, or any other signal. It
                // is not an error: go round, so the checks above can act.
                Err(e) if e.errno() == libc::EINTR => {
                    self.exit_count += 1;
                    continue;
                }
                Err(e) => {
                    let diag =
                        ExitDiagnostic::capture(&self.vcpu, &self.memory, "KVM_RUN returned an error", self.exit_count);
                    return Err(Error::KvmRun {
                        source: e,
                        diagnostic: Box::new(diag),
                    });
                }
            };

            self.exit_count += 1;

            let action = match exit {
                // KVM_EXIT_IO, both directions: a device behind an I/O port.
                VcpuExit::IoOut(port, data) => handler.io_out(port, data),
                VcpuExit::IoIn(port, data) => handler.io_in(port, data),

                // KVM_EXIT_HLT: the guest executed HLT. Only seen on Platform::Bare;
                // with an in-kernel LAPIC, KVM handles HLT itself.
                VcpuExit::Hlt => ExitAction::Stop(StopReason::Halted),

                // KVM_EXIT_INTR: same meaning as EINTR above.
                VcpuExit::Intr => ExitAction::Continue,

                // KVM_EXIT_MMIO to an address a device claims (M6). An
                // unclaimed address falls through to the C5 diagnostic below.
                VcpuExit::MmioRead(addr, data) => {
                    let len = data.len();
                    match handler.mmio_read(addr, data) {
                        Some(action) => action,
                        None => {
                            let reason = format!("KVM_EXIT_MMIO read at 0x{addr:x} ({len} bytes): no device there");
                            let diag = ExitDiagnostic::capture(&self.vcpu, &self.memory, reason, self.exit_count);
                            return Err(Error::UnhandledExit(Box::new(diag)));
                        }
                    }
                }
                VcpuExit::MmioWrite(addr, data) => match handler.mmio_write(addr, data) {
                    Some(action) => action,
                    None => {
                        let reason = format!("KVM_EXIT_MMIO write at 0x{addr:x} ({} bytes): no device there", data.len());
                        let diag = ExitDiagnostic::capture(&self.vcpu, &self.memory, reason, self.exit_count);
                        return Err(Error::UnhandledExit(Box::new(diag)));
                    }
                },

                // Everything else is unhandled. FR-1.6 / C5: dump state and fail.
                // KVM_EXIT_SHUTDOWN is how a triple fault surfaces; FAIL_ENTRY means
                // the guest state we installed was rejected before it ran.
                other => {
                    let reason = describe_exit(&other);
                    let diag = ExitDiagnostic::capture(&self.vcpu, &self.memory, reason, self.exit_count);
                    return Err(Error::UnhandledExit(Box::new(diag)));
                }
            };

            if let ExitAction::Stop(stop_reason) = action {
                return Ok(RunStats { exit_count: self.exit_count, stop_reason, elapsed: started.elapsed() });
            }
        }
    }

    /// The platform this VM was built as.
    pub fn platform(&self) -> Platform {
        self.platform
    }
}

// --------------------------------------------------------------- watchdog ----

/// Real-time signal used to interrupt `KVM_RUN`. Delivering any signal to the
/// vCPU thread makes the ioctl return `EINTR` (api.rst §4.10 KVM_RUN).
fn kick_signal() -> libc::c_int {
    libc::SIGRTMIN()
}

extern "C" fn on_kick(_signal: libc::c_int) {
    // Intentionally empty: the signal's only job is to interrupt KVM_RUN.
}

/// Install the kick handler, once per process.
fn install_kick_handler() -> Result<(), Error> {
    static INSTALL: Once = Once::new();
    // 0 = installed; otherwise the errno sigaction failed with, captured at the
    // moment of failure (reading errno later could report something else).
    static FAILED_ERRNO: AtomicI32 = AtomicI32::new(0);
    INSTALL.call_once(|| {
        // SAFETY: a zeroed sigaction is a valid starting value. The handler is a
        // plain `extern "C" fn` that touches nothing. sa_flags is 0: no
        // SA_RESTART, so KVM_RUN is not transparently restarted and returns EINTR.
        let ret = unsafe {
            let mut action: libc::sigaction = std::mem::zeroed();
            action.sa_sigaction = on_kick as extern "C" fn(libc::c_int) as libc::sighandler_t;
            action.sa_flags = 0;
            libc::sigemptyset(&mut action.sa_mask);
            libc::sigaction(kick_signal(), &action, std::ptr::null_mut())
        };
        if ret != 0 {
            let errno = io::Error::last_os_error().raw_os_error().unwrap_or(libc::EINVAL);
            FAILED_ERRNO.store(errno, Ordering::Release);
        }
    });
    match FAILED_ERRNO.load(Ordering::Acquire) {
        0 => Ok(()),
        errno => Err(Error::SignalSetup(io::Error::from_raw_os_error(errno))),
    }
}

/// A thread that interrupts the vCPU thread's `KVM_RUN` once a deadline passes.
///
/// After the deadline it keeps re-sending the signal every 20 ms until stopped.
/// A single signal could arrive just before the vCPU thread re-enters
/// `KVM_RUN` and be absorbed by the handler without interrupting anything;
/// repeating it closes that race without needing `KVM_CAP_IMMEDIATE_EXIT`.
///
/// The thread waits with `park_timeout`, never `sleep`, and `Drop` unparks it
/// before joining, so dropping the watchdog returns at once. With `sleep`, the
/// join blocked for the rest of the current 20 ms nap, after `run_with` had
/// stopped the guest and before a snapshot read its TSC - which keeps
/// counting while the vCPU is stopped. Every snapshot then recorded a clock
/// up to 20 ms in the future, and restored clones jumped forward (found
/// investigating E4, 6 Nov; regression test below).
struct Watchdog {
    stop: Arc<AtomicBool>,
    handle: Option<JoinHandle<()>>,
}

impl Watchdog {
    fn start(deadline: Instant) -> Result<Watchdog, Error> {
        install_kick_handler()?;
        // SAFETY: pthread_self has no preconditions.
        let vcpu_thread = unsafe { libc::pthread_self() };
        let stop = Arc::new(AtomicBool::new(false));
        let stop_flag = Arc::clone(&stop);

        let handle = thread::Builder::new()
            .name("vcpu-watchdog".to_string())
            .spawn(move || {
                while !stop_flag.load(Ordering::Acquire) {
                    let now = Instant::now();
                    if now >= deadline {
                        // SAFETY: `vcpu_thread` is still alive: the Watchdog is
                        // owned by a stack frame on that thread, and its Drop
                        // stops and joins this thread before that frame returns.
                        unsafe { libc::pthread_kill(vcpu_thread, kick_signal()) };
                        thread::park_timeout(Duration::from_millis(20));
                    } else {
                        // A spurious wakeup only means one more loop check.
                        thread::park_timeout((deadline - now).min(Duration::from_millis(20)));
                    }
                }
            })
            .map_err(Error::SignalSetup)?;

        Ok(Watchdog { stop, handle: Some(handle) })
    }
}

impl Drop for Watchdog {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        if let Some(handle) = self.handle.take() {
            // Wake it now rather than waiting out its nap (see the type docs).
            handle.thread().unpark();
            let _ = handle.join();
        }
    }
}

#[cfg(test)]
mod watchdog_tests {
    use super::*;

    /// Dropping the watchdog must not wait out its 20 ms nap: that delay sat
    /// between stopping the guest and reading its clock for a snapshot.
    fn drop_takes(deadline: Instant) -> Duration {
        let watchdog = Watchdog::start(deadline).unwrap();
        thread::sleep(Duration::from_millis(5)); // let it settle into a nap
        let started = Instant::now();
        drop(watchdog);
        started.elapsed()
    }

    #[test]
    fn dropping_the_watchdog_is_prompt_before_and_after_its_deadline() {
        // Before the deadline (napping toward it) and after it (kicking every
        // 20 ms; the kick handler is a no-op, so the signals are harmless).
        for deadline in [Instant::now() + Duration::from_secs(10), Instant::now()] {
            let took = drop_takes(deadline);
            assert!(took < Duration::from_millis(5), "drop took {took:?}");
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
