//! Interrupt lines into the guest, built on `KVM_IRQFD`.
//!
//! An irqfd ties an eventfd to a guest interrupt (GSI): writing to the eventfd
//! makes KVM inject that interrupt as an edge, from any thread, without a VM
//! exit. That suits the UART, whose interrupt can be raised either by the vCPU
//! thread (handling a register access) or by the thread reading host stdin.
//!
//! The alternative, `KVM_IRQ_LINE`, needs the VM file descriptor in every
//! thread that raises an interrupt. An `IrqLine` holds only the eventfd, so no
//! other thread can keep the VM - and the guest memory the VM refers to -
//! alive past the `Vm` that owns it (see `memory.rs`).
//!
//! `kvm-ioctls` offers `VmFd::register_irqfd`, but it takes `vmm-sys-util`'s
//! `EventFd`, which would be a new direct dependency. The ioctl is small enough
//! to issue directly over `libc`, which the crate already uses.

use std::io;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};

use kvm_bindings::kvm_irqfd;
use kvm_ioctls::VmFd;

use crate::Error;

/// `KVM_IRQFD` = `_IOW(KVMIO, 0x76, struct kvm_irqfd)` from
/// `include/uapi/linux/kvm.h`. Checked against the installed
/// `/usr/include/linux/kvm.h`, which gives 0x4020ae76.
const KVM_IRQFD: libc::c_ulong = 0x4020_ae76;

const _: () = assert!(std::mem::size_of::<kvm_irqfd>() == 32, "the 0x20 in KVM_IRQFD is this size");

/// One guest interrupt line. Cheap to trigger, safe to move to another thread.
#[derive(Debug)]
pub struct IrqLine {
    eventfd: OwnedFd,
    gsi: u32,
}

impl IrqLine {
    /// Create an eventfd and register it with the VM as global system
    /// interrupt `gsi`. Requires an in-kernel irqchip (`KVM_CREATE_IRQCHIP`).
    pub fn new(vm_fd: &VmFd, gsi: u32) -> Result<IrqLine, Error> {
        // SAFETY: eventfd(2) with no pointer arguments. A non-negative return is
        // a new file descriptor we exclusively own, wrapped immediately below.
        let raw = unsafe { libc::eventfd(0, libc::EFD_CLOEXEC | libc::EFD_NONBLOCK) };
        if raw < 0 {
            return Err(Error::Irqfd(io::Error::last_os_error()));
        }
        // SAFETY: `raw` is a valid, open fd that nothing else owns.
        let eventfd = unsafe { OwnedFd::from_raw_fd(raw) };

        let irqfd = kvm_irqfd {
            fd: eventfd.as_raw_fd() as u32,
            gsi,
            flags: 0, // 0 = assign (not KVM_IRQFD_FLAG_DEASSIGN), no resample fd
            ..Default::default()
        };
        // SAFETY: KVM_IRQFD reads a `struct kvm_irqfd` from the pointer. `irqfd`
        // is that struct (size checked above), alive for the call, and the
        // kernel does not keep the pointer. The fds it names are valid.
        let ret = unsafe { libc::ioctl(vm_fd.as_raw_fd(), KVM_IRQFD, &irqfd) };
        if ret < 0 {
            return Err(Error::Irqfd(io::Error::last_os_error()));
        }
        Ok(IrqLine { eventfd, gsi })
    }

    /// Raise the interrupt: an edge on the line. Callable from any thread.
    pub fn trigger(&self) {
        let one: u64 = 1;
        // SAFETY: writes 8 bytes from a live u64 to an eventfd we own, which is
        // exactly what eventfd(2) expects. The only possible failure is EAGAIN
        // when the counter is about to overflow at 2^64-1, which cannot happen
        // while KVM keeps consuming it; a missed edge there would show up as a
        // stalled console, not memory unsafety.
        unsafe {
            libc::write(self.eventfd.as_raw_fd(), (&one as *const u64).cast(), 8);
        }
    }

    /// The interrupt number this line drives.
    pub fn gsi(&self) -> u32 {
        self.gsi
    }
}
