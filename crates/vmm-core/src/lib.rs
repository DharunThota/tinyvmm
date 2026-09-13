//! `vmm-core` — KVM setup, the vCPU loop, guest memory, and (from M1) the Linux
//! boot protocol.
//!
//! Current milestone: **M0**. See `docs/STATUS.md`.
//!
//! CLAUDE.md, "Engineering standards": correctness over cleverness here. This
//! crate is the part that gets read line by line and defended orally, so every
//! magic constant carries its source — `Documentation/virt/kvm/api.rst`,
//! `Documentation/arch/x86/boot.rst`, or the Intel SDM.

pub mod diagnostic;
pub mod error;
pub mod m0;
pub mod memory;
pub mod vm;

pub use diagnostic::ExitDiagnostic;
pub use error::Error;
pub use memory::{GuestMemory, PAGE_SIZE};
pub use vm::{PortWrite, RunOutcome, RunPolicy, StopReason, Vm, KVM_API_VERSION};
