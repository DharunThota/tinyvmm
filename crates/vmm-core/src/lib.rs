//! `vmm-core` — KVM setup, the vCPU loop, guest memory, and (from M1) the Linux
//! boot protocol.
//!
//! Current milestone: see `docs/STATUS.md`.
//!
//! CLAUDE.md, "Engineering standards": correctness over cleverness here. This
//! crate is the part that gets read line by line and defended orally, so every
//! magic constant carries its source — `Documentation/virt/kvm/api.rst`,
//! `Documentation/arch/x86/boot.rst`, or the Intel SDM.

pub mod barrier;
pub mod boot;
pub mod diagnostic;
pub mod error;
pub mod irq;
pub mod m0;
pub mod memory;
pub mod pc;
pub mod vm;
pub mod vmstate;

pub use diagnostic::ExitDiagnostic;
pub use error::Error;
pub use memory::{GuestMemory, PAGE_SIZE};
pub use vm::{
    ExitAction, ExitHandler, Platform, PortWrite, RunOutcome, RunPolicy, RunStats, StopReason, Vm,
    VmConfig, KVM_API_VERSION,
};
