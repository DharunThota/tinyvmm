//! Snapshot capture and restore of KVM state (SRS FR-4.1, FR-4.2, FR-4.5).
//!
//! This module turns a stopped VM into the named sections of a snapshot file
//! and back. The file layout itself belongs to the `snapshot` crate; device
//! state (the UART) is passed in and out as extra sections by the caller,
//! which owns the devices.
//!
//! # What is saved
//!
//! | Section    | KVM ioctl                     | SRS     |
//! |------------|-------------------------------|---------|
//! | `VMCONFIG` | (RAM base and size, platform) | FR-4.4  |
//! | `REGS`     | `KVM_GET_REGS`                | FR-4.1  |
//! | `SREGS`    | `KVM_GET_SREGS`               | FR-4.1  |
//! | `XSAVE`    | `KVM_GET_XSAVE`               | FR-4.1  |
//! | `XCRS`     | `KVM_GET_XCRS`                | FR-4.1  |
//! | `MSRS`     | `KVM_GET_MSRS`                | FR-4.1  |
//! | `LAPIC`    | `KVM_GET_LAPIC`               | FR-4.1  |
//! | `EVENTS`   | `KVM_GET_VCPU_EVENTS`         | FR-4.1  |
//! | `CPUID`    | `KVM_GET_CPUID2`              | FR-4.1  |
//! | `MPSTATE`  | `KVM_GET_MP_STATE`            | FR-4.1  |
//! | `DEBUGREG` | `KVM_GET_DEBUGREGS`           | (extra) |
//! | `PICMSTR`, `PICSLAVE`, `IOAPIC` | `KVM_GET_IRQCHIP` | FR-4.2 |
//! | `PIT2`     | `KVM_GET_PIT2`                | FR-4.2  |
//! | `CLOCK`    | `KVM_GET_CLOCK`               | FR-4.2  |
//!
//! # Encoding
//!
//! KVM state structs are stored as their raw bytes. They are the kernel's
//! fixed userspace ABI (`include/uapi/linux/kvm.h`), and the sizes below are
//! asserted at compile time against values measured with `sizeof` from this
//! host's `/usr/include/linux/kvm.h`. A section whose length does not match
//! is refused on restore. The encoding is therefore tied to x86_64 and to
//! the pinned `kvm-bindings`, which is all format v1 promises.

use std::fs::File;
use std::path::Path;
use std::time::{Duration, Instant};

use kvm_bindings::{
    kvm_clock_data, kvm_cpuid_entry2, kvm_debugregs, kvm_irqchip, kvm_lapic_state, kvm_mp_state,
    kvm_msr_entry, kvm_pit_state2, kvm_regs, kvm_sregs, kvm_vcpu_events, kvm_xcrs, kvm_xsave, CpuId,
    Msrs, KVM_IRQCHIP_IOAPIC, KVM_IRQCHIP_PIC_MASTER, KVM_IRQCHIP_PIC_SLAVE, KVM_MAX_CPUID_ENTRIES,
};
use kvm_ioctls::Cap;
use snapshot::{Metadata, Section, Tag};

use crate::memory::GuestMemory;
use crate::vm::{Platform, Vm};
use crate::Error;

pub const TAG_VMCONFIG: Tag = Tag::new("VMCONFIG");
pub const TAG_REGS: Tag = Tag::new("REGS");
pub const TAG_SREGS: Tag = Tag::new("SREGS");
pub const TAG_XSAVE: Tag = Tag::new("XSAVE");
pub const TAG_XCRS: Tag = Tag::new("XCRS");
pub const TAG_MSRS: Tag = Tag::new("MSRS");
pub const TAG_LAPIC: Tag = Tag::new("LAPIC");
pub const TAG_EVENTS: Tag = Tag::new("EVENTS");
pub const TAG_CPUID: Tag = Tag::new("CPUID");
pub const TAG_MPSTATE: Tag = Tag::new("MPSTATE");
pub const TAG_DEBUGREGS: Tag = Tag::new("DEBUGREG");
pub const TAG_PIC_MASTER: Tag = Tag::new("PICMSTR");
pub const TAG_PIC_SLAVE: Tag = Tag::new("PICSLAVE");
pub const TAG_IOAPIC: Tag = Tag::new("IOAPIC");
pub const TAG_PIT: Tag = Tag::new("PIT2");
pub const TAG_CLOCK: Tag = Tag::new("CLOCK");

/// The `KVM_GET_XSAVE` buffer is 4 KiB. A guest with larger XSAVE state
/// (AMX tiles) needs `KVM_GET_XSAVE2`; refuse rather than save it truncated.
const XSAVE_LEGACY_SIZE: i32 = 4096;

/// IA32_TSC_DEADLINE (SDM Vol. 4, Table 2-2; `msr-index.h`
/// `MSR_IA32_TSC_DEADLINE`). See the restore order in [`Vm::restore_snapshot`].
const MSR_IA32_TSC_DEADLINE: u32 = 0x6e0;

/// The count to save for PIT channel 0 (found investigating E4, 6 Nov).
///
/// `KVM_SET_PIT2` reloads each channel with its saved `count` and starts the
/// countdown from the moment of the ioctl (`kvm_vm_ioctl_set_pit2` →
/// `kvm_pit_load_count` → `create_pit_timer` at now + interval,
/// `arch/x86/kvm/i8254.c`). For a one-shot that restarts the guest's next
/// timer event from scratch: the pinned guest's clockevent device is the PIT
/// in one-shot mode, so a restored clone's first timer interrupt came a full
/// programmed count after the restore - whatever the true remaining time was,
/// and up to 55 ms (a 16-bit count) late.
///
/// The remaining time cannot be saved instead: for channel 0 KVM keeps the
/// countdown in an internal hrtimer and never updates the `count_load_time`
/// that `KVM_GET_PIT2` reports (it is 0 in every snapshot; `pit_load_count`
/// sets it only for channels 1 and 2). So for the one-shot modes KVM
/// implements (0, 1, 4) save a count of 1: the restored guest takes one timer
/// interrupt at once, and a high-resolution-timer kernel answers it by running
/// whatever has expired and programming its true next event from its own
/// timer queue. Periodic modes (2, 3) keep their count (their period; only
/// the phase is lost). `None` means leave the count as it is.
///
/// What the guest could notice: channel 0's reload value reads back as 1.
/// Linux does not read the PIT's count in one-shot clockevent mode; its
/// clocksource here is the TSC.
fn pit_channel0_restore_count(mode: u8) -> Option<u32> {
    matches!(mode, 0 | 1 | 4).then_some(1)
}

/// `VMCONFIG` section: format of this section, RAM base, RAM size, platform.
const VMCONFIG_VERSION: u32 = 1;
const VMCONFIG_LEN: usize = 4 + 8 + 8 + 4;
const PLATFORM_PC: u32 = 1;

/// KVM state structs that can be stored as raw bytes.
///
/// # Safety
///
/// Implement only for `#[repr(C)]` KVM uapi structs built from integers and
/// arrays or unions of integers, with **no implicit padding**: the kernel
/// declares every padding byte as a named field (see
/// `Documentation/process/botching-up-ioctls.rst`, "explicit padding"). Then
/// every byte of a value is initialized and every byte pattern is a valid
/// value, which is what [`pod_bytes`] and [`pod_from_bytes`] rely on.
unsafe trait Pod: Default {
    /// `sizeof(struct ...)` from the uapi header, as measured on this host.
    const UAPI_SIZE: usize;
}

macro_rules! pod {
    ($($t:ty = $size:expr),* $(,)?) => {$(
        // SAFETY: a KVM uapi struct, per the trait's contract; the size check
        // below catches a binding that drifted from the kernel's layout.
        unsafe impl Pod for $t { const UAPI_SIZE: usize = $size; }
        const _: () = assert!(std::mem::size_of::<$t>() == $size, "binding size differs from uapi sizeof");
    )*};
}

// Sizes measured with sizeof() against /usr/include/linux/kvm.h on the M3 host.
pod! {
    kvm_regs = 144,
    kvm_sregs = 312,
    kvm_xsave = 4096, // the flexible `extra` array is zero-length here
    kvm_xcrs = 392,
    kvm_lapic_state = 1024,
    kvm_vcpu_events = 64,
    kvm_mp_state = 4,
    kvm_debugregs = 128,
    kvm_irqchip = 520,
    kvm_pit_state2 = 112,
    kvm_clock_data = 48,
    kvm_msr_entry = 16,
    kvm_cpuid_entry2 = 40,
}

fn pod_bytes<T: Pod>(value: &T) -> Vec<u8> {
    // SAFETY: `T: Pod` has no implicit padding, so all UAPI_SIZE bytes of
    // `*value` are initialized; the slice lives only for this copy.
    unsafe { std::slice::from_raw_parts((value as *const T).cast::<u8>(), T::UAPI_SIZE) }.to_vec()
}

fn pod_from_bytes<T: Pod>(bytes: &[u8], tag: Tag) -> Result<T, Error> {
    if bytes.len() != T::UAPI_SIZE {
        return Err(Error::SnapshotContent(format!(
            "section {tag:?} is {} bytes, expected {}",
            bytes.len(),
            T::UAPI_SIZE
        )));
    }
    let mut value = T::default();
    // SAFETY: `value` is a live, exclusively borrowed T of exactly UAPI_SIZE
    // bytes (asserted at compile time) and `bytes` has that length. Any byte
    // pattern is a valid `T: Pod`, so the result is a valid value.
    unsafe { std::ptr::copy_nonoverlapping(bytes.as_ptr(), (&mut value as *mut T).cast::<u8>(), T::UAPI_SIZE) };
    Ok(value)
}

fn pod_vec_bytes<T: Pod>(values: &[T]) -> Vec<u8> {
    values.iter().flat_map(pod_bytes).collect()
}

fn pod_vec_from_bytes<T: Pod>(bytes: &[u8], tag: Tag) -> Result<Vec<T>, Error> {
    if bytes.len() % T::UAPI_SIZE != 0 {
        return Err(Error::SnapshotContent(format!(
            "section {tag:?} is {} bytes, not a whole number of {}-byte entries",
            bytes.len(),
            T::UAPI_SIZE
        )));
    }
    bytes.chunks_exact(T::UAPI_SIZE).map(|chunk| pod_from_bytes(chunk, tag)).collect()
}

fn state_err(what: &'static str) -> impl FnOnce(kvm_ioctls::Error) -> Error {
    move |source| Error::VmState { what, source }
}

/// Timing of a snapshot write, for the logs and later for E4's baseline.
#[derive(Debug, Clone, Copy)]
pub struct SaveStats {
    /// Completing the pending exit and reading every KVM state.
    pub capture: Duration,
    /// Writing the file, RAM included.
    pub write: Duration,
    pub ram_size: usize,
    pub msr_count: usize,
}

/// Timing of a restore.
#[derive(Debug, Clone, Copy)]
pub struct RestoreStats {
    /// Reading and checking the file's metadata.
    pub read: Duration,
    /// Creating the VM, mapping RAM and installing every saved state.
    pub install: Duration,
}

impl Vm {
    /// Re-enter `KVM_RUN` with `immediate_exit` set, so KVM finishes the exit
    /// the vCPU last stopped on and returns at once without running the guest.
    ///
    /// Required before reading state: for `KVM_EXIT_IO` and `KVM_EXIT_MMIO`,
    /// "the corresponding operations are complete (and guest state is
    /// consistent) only after userspace has re-entered the kernel with
    /// KVM_RUN" (api.rst §5, `kvm_run`; same section, `immediate_exit`).
    fn complete_pending_exit(&mut self) -> Result<(), Error> {
        if !self.kvm.check_extension(Cap::ImmediateExit) {
            return Err(Error::SnapshotContent("host KVM lacks KVM_CAP_IMMEDIATE_EXIT".into()));
        }
        self.vcpu.set_kvm_immediate_exit(1);
        let result = self.vcpu.run().map(|_| ());
        self.vcpu.set_kvm_immediate_exit(0);
        match result {
            Err(e) if e.errno() == libc::EINTR => Ok(()),
            Err(e) => Err(Error::VmState { what: "KVM_RUN (immediate_exit)", source: e }),
            // With immediate_exit set, KVM_RUN never enters the guest, so an
            // architectural exit here would mean the API contract changed.
            Ok(()) => Err(Error::SnapshotContent("KVM_RUN with immediate_exit returned an exit".into())),
        }
    }

    /// Every MSR KVM reports as saveable (`KVM_GET_MSR_INDEX_LIST`), with its
    /// current value. MSRs that KVM lists but will not read for this vCPU are
    /// skipped; they cannot be restored either.
    fn capture_msrs(&self) -> Result<Vec<kvm_msr_entry>, Error> {
        let list = self.kvm.get_msr_index_list().map_err(state_err("KVM_GET_MSR_INDEX_LIST"))?;
        let mut saved = Vec::with_capacity(list.as_slice().len());
        for &index in list.as_slice() {
            let mut one = Msrs::from_entries(&[kvm_msr_entry { index, ..Default::default() }])
                .map_err(|_| Error::SnapshotContent("building an MSR request".into()))?;
            // KVM_GET_MSRS returns how many entries it read: 1, or 0 if refused.
            if self.vcpu.get_msrs(&mut one).map_err(state_err("KVM_GET_MSRS"))? == 1 {
                saved.push(one.as_slice()[0]);
            }
        }
        Ok(saved)
    }

    /// Complete the pending exit, capture every KVM state, and write a
    /// snapshot to `path` together with the caller's `device_sections`.
    ///
    /// Call only after [`Vm::run_with`] returned (the vCPU is not running).
    pub fn save_snapshot(&mut self, path: &Path, device_sections: Vec<Section>) -> Result<SaveStats, Error> {
        if self.platform != Platform::Pc {
            return Err(Error::SnapshotContent("only Platform::Pc VMs can be snapshotted".into()));
        }
        let xsave_size = self.vm_fd.check_extension_int(Cap::Xsave2);
        if xsave_size > XSAVE_LEGACY_SIZE {
            return Err(Error::SnapshotContent(format!(
                "guest XSAVE state is {xsave_size} bytes; KVM_GET_XSAVE holds {XSAVE_LEGACY_SIZE}"
            )));
        }

        let started = Instant::now();
        self.complete_pending_exit()?;

        let vcpu = &self.vcpu;
        let regs = vcpu.get_regs().map_err(state_err("KVM_GET_REGS"))?;
        let sregs = vcpu.get_sregs().map_err(state_err("KVM_GET_SREGS"))?;
        let xsave = vcpu.get_xsave().map_err(state_err("KVM_GET_XSAVE"))?;
        let xcrs = vcpu.get_xcrs().map_err(state_err("KVM_GET_XCRS"))?;
        let msrs = self.capture_msrs()?;
        let lapic = vcpu.get_lapic().map_err(state_err("KVM_GET_LAPIC"))?;
        let events = vcpu.get_vcpu_events().map_err(state_err("KVM_GET_VCPU_EVENTS"))?;
        let cpuid = vcpu.get_cpuid2(KVM_MAX_CPUID_ENTRIES).map_err(state_err("KVM_GET_CPUID2"))?;
        let mp_state = vcpu.get_mp_state().map_err(state_err("KVM_GET_MP_STATE"))?;
        let debugregs = vcpu.get_debug_regs().map_err(state_err("KVM_GET_DEBUGREGS"))?;

        let mut chips = Vec::new();
        for chip_id in [KVM_IRQCHIP_PIC_MASTER, KVM_IRQCHIP_PIC_SLAVE, KVM_IRQCHIP_IOAPIC] {
            let mut chip = kvm_irqchip { chip_id, ..Default::default() };
            self.vm_fd.get_irqchip(&mut chip).map_err(state_err("KVM_GET_IRQCHIP"))?;
            chips.push(chip);
        }
        let mut pit = self.vm_fd.get_pit2().map_err(state_err("KVM_GET_PIT2"))?;
        if let Some(count) = pit_channel0_restore_count(pit.channels[0].mode) {
            pit.channels[0].count = count;
        }
        let clock = self.vm_fd.get_clock().map_err(state_err("KVM_GET_CLOCK"))?;

        let mut vmconfig = Vec::with_capacity(VMCONFIG_LEN);
        vmconfig.extend_from_slice(&VMCONFIG_VERSION.to_le_bytes());
        vmconfig.extend_from_slice(&self.memory.guest_phys_addr().to_le_bytes());
        vmconfig.extend_from_slice(&(self.memory.size() as u64).to_le_bytes());
        vmconfig.extend_from_slice(&PLATFORM_PC.to_le_bytes());

        let msr_count = msrs.len();
        let mut sections = vec![
            Section { tag: TAG_VMCONFIG, data: vmconfig },
            Section { tag: TAG_REGS, data: pod_bytes(&regs) },
            Section { tag: TAG_SREGS, data: pod_bytes(&sregs) },
            Section { tag: TAG_XSAVE, data: pod_bytes(&xsave) },
            Section { tag: TAG_XCRS, data: pod_bytes(&xcrs) },
            Section { tag: TAG_MSRS, data: pod_vec_bytes(&msrs) },
            Section { tag: TAG_LAPIC, data: pod_bytes(&lapic) },
            Section { tag: TAG_EVENTS, data: pod_bytes(&events) },
            Section { tag: TAG_CPUID, data: pod_vec_bytes(cpuid.as_slice()) },
            Section { tag: TAG_MPSTATE, data: pod_bytes(&mp_state) },
            Section { tag: TAG_DEBUGREGS, data: pod_bytes(&debugregs) },
            Section { tag: TAG_PIC_MASTER, data: pod_bytes(&chips[0]) },
            Section { tag: TAG_PIC_SLAVE, data: pod_bytes(&chips[1]) },
            Section { tag: TAG_IOAPIC, data: pod_bytes(&chips[2]) },
            Section { tag: TAG_PIT, data: pod_bytes(&pit) },
            Section { tag: TAG_CLOCK, data: pod_bytes(&clock) },
        ];
        sections.extend(device_sections);
        let capture = started.elapsed();

        let started = Instant::now();
        snapshot::write_file(path, &sections, self.memory.as_slice())?;
        Ok(SaveStats { capture, write: started.elapsed(), ram_size: self.memory.size(), msr_count })
    }

    /// Restore a VM from the snapshot at `path`. Guest RAM is the file's RAM
    /// image mapped copy-on-write (FR-4.6). Returns the VM, ready to run, and
    /// the snapshot's metadata, from which the caller restores its devices.
    pub fn restore_snapshot(path: &Path) -> Result<(Vm, Metadata, RestoreStats), Error> {
        let started = Instant::now();
        let mut file = File::open(path).map_err(|source| Error::OpenSnapshot { path: path.to_owned(), source })?;
        let meta = snapshot::read_metadata(&mut file)?;
        let read = started.elapsed();

        let started = Instant::now();
        let config = meta.require(TAG_VMCONFIG)?;
        if config.len() != VMCONFIG_LEN {
            return Err(Error::SnapshotContent(format!("VMCONFIG is {} bytes, expected {VMCONFIG_LEN}", config.len())));
        }
        let word = |at: usize| u32::from_le_bytes(config[at..at + 4].try_into().unwrap());
        let dword = |at: usize| u64::from_le_bytes(config[at..at + 8].try_into().unwrap());
        if word(0) != VMCONFIG_VERSION {
            return Err(Error::SnapshotContent(format!("VMCONFIG version {}, expected {VMCONFIG_VERSION}", word(0))));
        }
        let (ram_base, ram_size, platform) = (dword(4), dword(12), word(20));
        if platform != PLATFORM_PC {
            return Err(Error::SnapshotContent(format!("platform {platform} is not Platform::Pc")));
        }
        if ram_size != meta.ram_size {
            return Err(Error::SnapshotContent(format!(
                "VMCONFIG says {ram_size} bytes of RAM, the image holds {}",
                meta.ram_size
            )));
        }
        let ram_size = usize::try_from(ram_size)
            .map_err(|_| Error::SnapshotContent("RAM size does not fit this host".into()))?;

        // Decode everything before creating the VM, so a bad section fails
        // before any KVM resource exists.
        let regs: kvm_regs = pod_from_bytes(meta.require(TAG_REGS)?, TAG_REGS)?;
        let sregs: kvm_sregs = pod_from_bytes(meta.require(TAG_SREGS)?, TAG_SREGS)?;
        let xsave: kvm_xsave = pod_from_bytes(meta.require(TAG_XSAVE)?, TAG_XSAVE)?;
        let xcrs: kvm_xcrs = pod_from_bytes(meta.require(TAG_XCRS)?, TAG_XCRS)?;
        let msrs: Vec<kvm_msr_entry> = pod_vec_from_bytes(meta.require(TAG_MSRS)?, TAG_MSRS)?;
        let lapic: kvm_lapic_state = pod_from_bytes(meta.require(TAG_LAPIC)?, TAG_LAPIC)?;
        let events: kvm_vcpu_events = pod_from_bytes(meta.require(TAG_EVENTS)?, TAG_EVENTS)?;
        let cpuid: Vec<kvm_cpuid_entry2> = pod_vec_from_bytes(meta.require(TAG_CPUID)?, TAG_CPUID)?;
        let mp_state: kvm_mp_state = pod_from_bytes(meta.require(TAG_MPSTATE)?, TAG_MPSTATE)?;
        let debugregs: kvm_debugregs = pod_from_bytes(meta.require(TAG_DEBUGREGS)?, TAG_DEBUGREGS)?;
        let mut chips = Vec::new();
        for (tag, chip_id) in [
            (TAG_PIC_MASTER, KVM_IRQCHIP_PIC_MASTER),
            (TAG_PIC_SLAVE, KVM_IRQCHIP_PIC_SLAVE),
            (TAG_IOAPIC, KVM_IRQCHIP_IOAPIC),
        ] {
            let chip: kvm_irqchip = pod_from_bytes(meta.require(tag)?, tag)?;
            if chip.chip_id != chip_id {
                return Err(Error::SnapshotContent(format!("section {tag:?} holds irqchip {}", chip.chip_id)));
            }
            chips.push(chip);
        }
        let pit: kvm_pit_state2 = pod_from_bytes(meta.require(TAG_PIT)?, TAG_PIT)?;
        let mut clock: kvm_clock_data = pod_from_bytes(meta.require(TAG_CLOCK)?, TAG_CLOCK)?;

        // FR-4.5 step 1: memory. Creating the VM also creates the in-kernel
        // irqchip and PIT, whose state is overwritten below.
        let memory = GuestMemory::from_file_private(ram_base, ram_size, &file, meta.ram_offset)?;
        let vm = Vm::create(Platform::Pc, memory)?;

        // VM-wide state (FR-4.2).
        for chip in &chips {
            vm.vm_fd.set_irqchip(chip).map_err(state_err("KVM_SET_IRQCHIP"))?;
        }
        // Restore the clock value only. Of the flags KVM_GET_CLOCK reports
        // (0xe on the M3 host), KVM_CLOCK_REALTIME and KVM_CLOCK_HOST_TSC would
        // ask KVM_SET_CLOCK to advance the clock by the wall time since the
        // snapshot (api.rst, KVM_SET_CLOCK). A clone should resume exactly
        // where the snapshot stopped, consistent with the restored TSC below,
        // however long the file sat.
        //
        // Not exercised by the pinned guest: its clocksource is `tsc`, not
        // kvm-clock, so its time follows the restored TSC MSR (which the M3
        // test does check, against the host clock).
        clock.flags = 0;
        vm.vm_fd.set_clock(&clock).map_err(state_err("KVM_SET_CLOCK"))?;

        // vCPU state, in FR-4.5 order: CPUID, SREGS, REGS, MSRs, LAPIC, events.
        // CPUID comes first because KVM derives what the other states may
        // contain (XSAVE features, valid MSRs) from it.
        let cpuid = CpuId::from_entries(&cpuid)
            .map_err(|_| Error::SnapshotContent(format!("{} CPUID entries is too many", cpuid.len())))?;
        vm.vcpu.set_cpuid2(&cpuid).map_err(state_err("KVM_SET_CPUID2"))?;
        vm.vcpu.set_sregs(&sregs).map_err(state_err("KVM_SET_SREGS"))?;
        vm.vcpu.set_regs(&regs).map_err(state_err("KVM_SET_REGS"))?;
        // SAFETY: `xsave` is a full 4 KiB legacy buffer (size checked when
        // decoded) and the guest's XSAVE state fits it (checked at capture),
        // so KVM_SET_XSAVE reads nothing past the struct.
        unsafe { vm.vcpu.set_xsave(&xsave) }.map_err(state_err("KVM_SET_XSAVE"))?;
        vm.vcpu.set_xcrs(&xcrs).map_err(state_err("KVM_SET_XCRS"))?;
        vm.set_msrs_all(&msrs)?;
        vm.vcpu.set_lapic(&lapic).map_err(state_err("KVM_SET_LAPIC"))?;
        // The TSC-deadline MSR is ignored unless the LAPIC timer is already in
        // TSC-deadline mode (SDM Vol. 3A §11.5.4.1; KVM drops the write in
        // kvm_set_lapic_tscdeadline_msr). Written again now that the LAPIC is
        // restored, or a guest using that timer would never get its next tick.
        //
        // Not exercised by the pinned guest: with no MP table it leaves the
        // LAPIC timer masked and ticks on the PIT through the PIC (LVTT read
        // back from a snapshot as 0x10000). Removing this write changes no
        // test result; it is kept because the rule it follows is KVM's.
        let deadline: Vec<kvm_msr_entry> = msrs.iter().copied().filter(|m| m.index == MSR_IA32_TSC_DEADLINE).collect();
        vm.set_msrs_all(&deadline)?;
        vm.vcpu.set_debug_regs(&debugregs).map_err(state_err("KVM_SET_DEBUGREGS"))?;
        vm.vcpu.set_mp_state(mp_state).map_err(state_err("KVM_SET_MP_STATE"))?;
        vm.vcpu.set_vcpu_events(&events).map_err(state_err("KVM_SET_VCPU_EVENTS"))?;
        // The PIT last: KVM_SET_PIT2 starts channel 0's countdown at once (see
        // `pit_channel0_restore_count`), so arming it as the final step keeps
        // the rest of the restore out of the guest's next timer interval.
        vm.vm_fd.set_pit2(&pit).map_err(state_err("KVM_SET_PIT2"))?;

        Ok((vm, meta, RestoreStats { read, install: started.elapsed() }))
    }

    fn set_msrs_all(&self, msrs: &[kvm_msr_entry]) -> Result<(), Error> {
        if msrs.is_empty() {
            return Ok(());
        }
        let wrapped = Msrs::from_entries(msrs)
            .map_err(|_| Error::SnapshotContent(format!("{} MSRs is too many", msrs.len())))?;
        let accepted = self.vcpu.set_msrs(&wrapped).map_err(state_err("KVM_SET_MSRS"))?;
        if accepted != msrs.len() {
            return Err(Error::RestoreMsrs { accepted, total: msrs.len(), rejected: msrs[accepted].index });
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pod_round_trips_and_checks_length() {
        let regs = kvm_regs { rip: 0x1234_5678, rsp: 0xdead_beef, rflags: 2, ..Default::default() };
        let bytes = pod_bytes(&regs);
        assert_eq!(bytes.len(), 144);
        let back: kvm_regs = pod_from_bytes(&bytes, TAG_REGS).unwrap();
        assert_eq!((back.rip, back.rsp, back.rflags), (0x1234_5678, 0xdead_beef, 2));
        assert!(pod_from_bytes::<kvm_regs>(&bytes[..143], TAG_REGS).is_err());
    }

    #[test]
    fn pod_vectors_round_trip_and_reject_partial_entries() {
        let msrs = [
            kvm_msr_entry { index: 0x10, data: 99, ..Default::default() },
            kvm_msr_entry { index: 0x6e0, data: 7, ..Default::default() },
        ];
        let bytes = pod_vec_bytes(&msrs);
        let back: Vec<kvm_msr_entry> = pod_vec_from_bytes(&bytes, TAG_MSRS).unwrap();
        assert_eq!(back.iter().map(|m| (m.index, m.data)).collect::<Vec<_>>(), vec![(0x10, 99), (0x6e0, 7)]);
        assert!(pod_vec_from_bytes::<kvm_msr_entry>(&bytes[..20], TAG_MSRS).is_err());
    }

    #[test]
    fn irqchip_union_bytes_survive() {
        // kvm_irqchip carries a union; its bytes must round-trip unchanged.
        let mut chip = kvm_irqchip { chip_id: KVM_IRQCHIP_IOAPIC, ..Default::default() };
        let bytes = {
            let mut b = pod_bytes(&chip);
            b[8..520].iter_mut().enumerate().for_each(|(i, x)| *x = i as u8);
            b
        };
        chip = pod_from_bytes(&bytes, TAG_IOAPIC).unwrap();
        assert_eq!(pod_bytes(&chip), bytes);
    }

    #[test]
    fn a_one_shot_channel_0_is_restored_to_fire_at_once() {
        for mode in [0, 1, 4] {
            assert_eq!(pit_channel0_restore_count(mode), Some(1), "mode {mode}");
        }
    }

    #[test]
    fn periodic_and_unknown_modes_are_left_alone() {
        for mode in [2, 3, 5, 0xff] {
            assert_eq!(pit_channel0_restore_count(mode), None, "mode {mode}");
        }
    }
}
