//! Errors raised by the VMM core.
//!
//! Deliberately one variant per failure site rather than a stringly-typed error:
//! when `KVM_SET_USER_MEMORY_REGION` fails at 2am, "SetUserMemoryRegion { slot: 0,
//! source: EINVAL }" points at one ioctl, and `EINVAL` from that ioctl has a short
//! list of causes.

use std::fmt;

use crate::diagnostic::ExitDiagnostic;

#[derive(Debug)]
pub enum Error {
    /// `/dev/kvm` could not be opened. Almost always a group-membership problem.
    OpenKvm(kvm_ioctls::Error),

    /// `KVM_GET_API_VERSION` returned something other than the expected 12.
    ApiVersionMismatch { found: i32, expected: i32 },

    /// `KVM_CREATE_VM` failed.
    CreateVm(kvm_ioctls::Error),

    /// `KVM_CREATE_VCPU` failed.
    CreateVcpu(kvm_ioctls::Error),

    /// `KVM_SET_TSS_ADDR` failed.
    SetTssAddress(kvm_ioctls::Error),

    /// `KVM_SET_IDENTITY_MAP_ADDR` failed.
    SetIdentityMapAddress(kvm_ioctls::Error),

    /// The host `mmap` backing guest RAM failed.
    MmapGuestMemory(std::io::Error),

    /// Requested guest memory size is zero or not a multiple of the page size.
    MemorySizeNotPageAligned { size: usize },

    /// Requested guest physical base address is not page-aligned.
    GuestAddressNotPageAligned { addr: u64 },

    /// The host reports a page size other than the 4 KiB assumed throughout.
    UnexpectedHostPageSize { found: libc::c_long },

    /// `KVM_SET_USER_MEMORY_REGION` failed for the given slot.
    SetUserMemoryRegion { slot: u32, source: kvm_ioctls::Error },

    /// Guest RAM would reach into the MMIO gap where devices live.
    RamOverlapsMmioGap { ram_end: u64, gap_start: u64 },

    /// A guest memory access would fall outside the region.
    GuestMemoryOutOfBounds { offset: usize, len: usize, size: usize },

    /// `KVM_GET_SREGS` / `KVM_SET_SREGS` failed.
    GetSregs(kvm_ioctls::Error),
    SetSregs(kvm_ioctls::Error),

    /// `KVM_GET_REGS` / `KVM_SET_REGS` failed.
    GetRegs(kvm_ioctls::Error),
    SetRegs(kvm_ioctls::Error),

    /// `KVM_CREATE_IRQCHIP` failed (in-kernel PIC, IOAPIC and LAPIC).
    CreateIrqchip(kvm_ioctls::Error),

    /// `KVM_CREATE_PIT2` failed (in-kernel 8254 timer).
    CreatePit(kvm_ioctls::Error),

    /// `KVM_GET_SUPPORTED_CPUID` or `KVM_SET_CPUID2` failed.
    Cpuid(kvm_ioctls::Error),

    /// `KVM_GET_LAPIC` or `KVM_SET_LAPIC` failed.
    Lapic(kvm_ioctls::Error),

    /// `KVM_SET_FPU` failed.
    SetFpu(kvm_ioctls::Error),

    /// A KVM ioctl reading or writing VM state for a snapshot failed. `what`
    /// names the ioctl.
    VmState { what: &'static str, source: kvm_ioctls::Error },

    /// `KVM_SET_MSRS` on restore accepted only the first `accepted` of the
    /// saved MSRs; `rejected` is the index of the first one refused.
    RestoreMsrs { accepted: usize, total: usize, rejected: u32 },

    /// The snapshot file could not be written, read, or failed validation.
    Snapshot(snapshot::Error),

    /// The snapshot file to restore could not be opened.
    OpenSnapshot { path: std::path::PathBuf, source: std::io::Error },

    /// The snapshot file is well-formed but its content cannot be restored
    /// here; the string says why.
    SnapshotContent(String),

    /// Mapping the snapshot's RAM image from its file failed.
    MmapSnapshot(std::io::Error),

    /// `KVM_SET_MSRS` failed (`Some`), or KVM accepted fewer MSRs than given
    /// (`None`).
    SetMsrs(Option<kvm_ioctls::Error>),

    /// Creating an eventfd or registering it with `KVM_IRQFD` failed.
    Irqfd(std::io::Error),

    /// Installing the signal handler the watchdog uses to interrupt `KVM_RUN`.
    SignalSetup(std::io::Error),

    /// The kernel image is not a loadable x86-64 `vmlinux`.
    InvalidKernel(String),

    /// The kernel's segments extend past the end of guest RAM.
    KernelTooLarge { needed: u64, ram: u64 },

    /// The initramfs does not fit between the kernel and the end of guest RAM.
    InitrdTooLarge { size: u64, ram: u64, kernel_end: u64 },

    /// The kernel command line exceeds `COMMAND_LINE_SIZE`, or contains a NUL.
    CmdlineTooLong { len: usize, max: usize },

    /// `KVM_RUN` itself returned an error.
    KvmRun { source: kvm_ioctls::Error, diagnostic: Box<ExitDiagnostic> },

    /// An exit this milestone does not handle. Carries the C5 diagnostic (FR-1.6).
    UnhandledExit(Box<ExitDiagnostic>),

    /// The vCPU loop hit its iteration cap without the guest halting.
    ///
    /// This is the NFR-4 backstop: an exit storm must surface as a loud error,
    /// never as a VMM that appears to be working.
    ExitBudgetExhausted { budget: u64, diagnostic: Box<ExitDiagnostic> },

    /// The vCPU loop exceeded its wall-clock deadline.
    Timeout { elapsed_ms: u128, diagnostic: Box<ExitDiagnostic> },
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Error::OpenKvm(e) => write!(
                f,
                "could not open /dev/kvm: {e}\n\
                 hint: is your user in the 'kvm' group? run ./scripts/probe-env.sh"
            ),
            Error::ApiVersionMismatch { found, expected } => write!(
                f,
                "KVM API version mismatch: host reports {found}, this VMM targets {expected}"
            ),
            Error::CreateVm(e) => write!(f, "KVM_CREATE_VM failed: {e}"),
            Error::CreateVcpu(e) => write!(f, "KVM_CREATE_VCPU failed: {e}"),
            Error::SetTssAddress(e) => write!(f, "KVM_SET_TSS_ADDR failed: {e}"),
            Error::SetIdentityMapAddress(e) => write!(f, "KVM_SET_IDENTITY_MAP_ADDR failed: {e}"),
            Error::MmapGuestMemory(e) => write!(f, "mmap of guest memory failed: {e}"),
            Error::MemorySizeNotPageAligned { size } => write!(
                f,
                "guest memory size {size} is zero or not a multiple of 4096"
            ),
            Error::GuestAddressNotPageAligned { addr } => write!(
                f,
                "guest physical address 0x{addr:x} is not page-aligned"
            ),
            Error::UnexpectedHostPageSize { found } => write!(
                f,
                "host page size is {found}, expected 4096; alignment assumptions do not hold"
            ),
            Error::SetUserMemoryRegion { slot, source } => write!(
                f,
                "KVM_SET_USER_MEMORY_REGION failed for slot {slot}: {source}"
            ),
            Error::GuestMemoryOutOfBounds { offset, len, size } => write!(
                f,
                "guest memory access [0x{offset:x}, +0x{len:x}) falls outside region of 0x{size:x} bytes"
            ),
            Error::GetSregs(e) => write!(f, "KVM_GET_SREGS failed: {e}"),
            Error::SetSregs(e) => write!(f, "KVM_SET_SREGS failed: {e}"),
            Error::GetRegs(e) => write!(f, "KVM_GET_REGS failed: {e}"),
            Error::SetRegs(e) => write!(f, "KVM_SET_REGS failed: {e}"),
            Error::CreateIrqchip(e) => write!(f, "KVM_CREATE_IRQCHIP failed: {e}"),
            Error::CreatePit(e) => write!(f, "KVM_CREATE_PIT2 failed: {e}"),
            Error::Cpuid(e) => write!(f, "configuring guest CPUID failed: {e}"),
            Error::Lapic(e) => write!(f, "configuring the local APIC failed: {e}"),
            Error::SetFpu(e) => write!(f, "KVM_SET_FPU failed: {e}"),
            Error::RamOverlapsMmioGap { ram_end, gap_start } => write!(
                f,
                "guest RAM would end at 0x{ram_end:x}, inside the MMIO gap at 0x{gap_start:x}; use at most {} MiB",
                gap_start >> 20
            ),
            Error::VmState { what, source } => write!(f, "{what} failed: {source}"),
            Error::RestoreMsrs { accepted, total, rejected } => write!(
                f,
                "KVM_SET_MSRS accepted {accepted} of {total} saved MSRs; MSR {rejected:#x} was refused"
            ),
            Error::Snapshot(e) => write!(f, "{e}"),
            Error::OpenSnapshot { path, source } => write!(f, "cannot open snapshot {}: {source}", path.display()),
            Error::SnapshotContent(why) => write!(f, "cannot restore this snapshot: {why}"),
            Error::MmapSnapshot(e) => write!(f, "mapping the snapshot's RAM image failed: {e}"),
            Error::SetMsrs(Some(e)) => write!(f, "KVM_SET_MSRS failed: {e}"),
            Error::SetMsrs(None) => write!(f, "KVM_SET_MSRS did not accept every boot MSR"),
            Error::Irqfd(e) => write!(f, "setting up an irqfd interrupt line failed: {e}"),
            Error::SignalSetup(e) => write!(f, "installing the vCPU kick signal handler failed: {e}"),
            Error::InvalidKernel(why) => write!(f, "cannot load the kernel image: {why}"),
            Error::KernelTooLarge { needed, ram } => write!(
                f,
                "kernel needs guest memory up to 0x{needed:x}, but RAM ends at 0x{ram:x}; give the VM more memory"
            ),
            Error::InitrdTooLarge { size, ram, kernel_end } => write!(
                f,
                "initramfs of {size} bytes does not fit between the kernel (ends 0x{kernel_end:x}) and the end of RAM (0x{ram:x})"
            ),
            Error::CmdlineTooLong { len, max } => write!(
                f,
                "kernel command line is {len} bytes (or contains a NUL); the limit is {max}"
            ),
            Error::KvmRun { source, diagnostic } => {
                write!(f, "KVM_RUN failed: {source}\n{diagnostic}")
            }
            Error::UnhandledExit(diagnostic) => write!(f, "unhandled VM exit\n{diagnostic}"),
            Error::ExitBudgetExhausted { budget, diagnostic } => write!(
                f,
                "vCPU exceeded its budget of {budget} exits without halting\n{diagnostic}"
            ),
            Error::Timeout { elapsed_ms, diagnostic } => write!(
                f,
                "vCPU loop exceeded its wall-clock deadline after {elapsed_ms} ms\n{diagnostic}"
            ),
        }
    }
}

impl std::error::Error for Error {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Error::MmapGuestMemory(e) | Error::Irqfd(e) | Error::SignalSetup(e) | Error::MmapSnapshot(e) => Some(e),
            Error::VmState { source, .. } => Some(source),
            Error::Snapshot(e) => Some(e),
            Error::OpenSnapshot { source, .. } => Some(source),
            Error::CreateIrqchip(e) | Error::CreatePit(e) | Error::Cpuid(e) | Error::Lapic(e) | Error::SetFpu(e) => Some(e),
            Error::SetMsrs(Some(e)) => Some(e),
            Error::SetMsrs(None) => None,
            Error::OpenKvm(e)
            | Error::CreateVm(e)
            | Error::CreateVcpu(e)
            | Error::SetTssAddress(e)
            | Error::SetIdentityMapAddress(e)
            | Error::GetSregs(e)
            | Error::SetSregs(e)
            | Error::GetRegs(e)
            | Error::SetRegs(e) => Some(e),
            Error::SetUserMemoryRegion { source, .. } => Some(source),
            Error::KvmRun { source, .. } => Some(source),
            _ => None,
        }
    }
}

impl From<snapshot::Error> for Error {
    fn from(e: snapshot::Error) -> Self {
        Error::Snapshot(e)
    }
}
