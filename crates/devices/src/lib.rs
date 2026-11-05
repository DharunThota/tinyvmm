//! Device models. Pure state machines with no KVM dependency, so their
//! register behaviour is unit-tested without a VM (SRS NFR-2).
//!
//! - [`serial`]: 16550A UART at COM1 (FR-3.1), from M1.
//! - [`genid`]: the generation-ID MMIO register page (FR-6.1), from M6.
//!
//! virtio-MMIO, the virtqueue and the virtio console, rng and block devices
//! are future work (SRS §1.3).

pub mod genid;
pub mod serial;
