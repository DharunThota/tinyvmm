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

    /// A guest memory access would fall outside the region.
    GuestMemoryOutOfBounds { offset: usize, len: usize, size: usize },

    /// `KVM_GET_SREGS` / `KVM_SET_SREGS` failed.
    GetSregs(kvm_ioctls::Error),
    SetSregs(kvm_ioctls::Error),

    /// `KVM_GET_REGS` / `KVM_SET_REGS` failed.
    GetRegs(kvm_ioctls::Error),
    SetRegs(kvm_ioctls::Error),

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
            Error::MmapGuestMemory(e) => Some(e),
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
