//! Guest RAM: an anonymous host mapping registered with KVM as a memory slot.
//!
//! At M0 this backs ~64 KiB of low guest memory holding hand-assembled real-mode
//! code. The same type grows to serve FR-1.2 (default 256 MiB) and, from M4, will
//! be the region a `userfaultfd` is registered over (FR-5.1).
//!
//! All `unsafe` in this file is confined to the mmap/munmap lifecycle and to
//! copies into the mapping, as required by CLAUDE.md ("Unsafe Rust: confined to
//! vmm-core and uffd-restore").

use std::ptr;

use kvm_bindings::kvm_userspace_memory_region;
use kvm_ioctls::VmFd;

use crate::Error;

/// Host page size assumed throughout. x86_64 base pages are 4 KiB.
///
/// Source: Intel SDM Vol. 3A §4.1 (paging), and Linux `PAGE_SIZE` on x86_64.
/// Verified against `sysconf(_SC_PAGESIZE)` in `GuestMemory::new`.
pub const PAGE_SIZE: usize = 4096;

/// A contiguous region of guest physical memory backed by an anonymous host mapping.
///
/// The mapping is owned: `Drop` unmaps it. KVM holds a reference to the host
/// virtual address for as long as the memory slot is registered, so a `GuestMemory`
/// must outlive the `VmFd` it was registered with.
#[derive(Debug)]
pub struct GuestMemory {
    /// Host virtual address returned by `mmap`. Page-aligned, never null.
    host_addr: *mut u8,
    /// Length of the mapping in bytes. A multiple of `PAGE_SIZE`.
    size: usize,
    /// Guest physical address this region begins at.
    guest_phys_addr: u64,
    /// KVM memory slot index this region was registered under, once registered.
    slot: Option<u32>,
}

impl GuestMemory {
    /// Allocate `size` bytes of guest RAM to appear at `guest_phys_addr`.
    ///
    /// `size` must be a non-zero multiple of `PAGE_SIZE`; KVM rejects memory
    /// regions whose size or userspace address is not page-aligned
    /// (`Documentation/virt/kvm/api.rst`, KVM_SET_USER_MEMORY_REGION).
    pub fn new(guest_phys_addr: u64, size: usize) -> Result<Self, Error> {
        if size == 0 || size % PAGE_SIZE != 0 {
            return Err(Error::MemorySizeNotPageAligned { size });
        }
        if guest_phys_addr % PAGE_SIZE as u64 != 0 {
            return Err(Error::GuestAddressNotPageAligned { addr: guest_phys_addr });
        }

        // Confirm the compile-time PAGE_SIZE matches this host. If a host ever
        // reports something else, every alignment assumption below is wrong and
        // we must fail loudly rather than hand KVM a bad region (NFR-4).
        //
        // SAFETY: `sysconf` is a pure query with no memory effects.
        let host_page_size = unsafe { libc::sysconf(libc::_SC_PAGESIZE) };
        if host_page_size != PAGE_SIZE as libc::c_long {
            return Err(Error::UnexpectedHostPageSize { found: host_page_size });
        }

        // SAFETY: a fresh anonymous mapping. `addr` is null so the kernel chooses
        // the address; `fd` is -1 and `offset` 0 as required for MAP_ANONYMOUS.
        // The returned pointer is either MAP_FAILED (checked immediately below)
        // or a valid, writable, page-aligned mapping of exactly `size` bytes that
        // this struct then owns for its whole lifetime.
        let host_addr = unsafe {
            libc::mmap(
                ptr::null_mut(),
                size,
                libc::PROT_READ | libc::PROT_WRITE,
                // MAP_PRIVATE|MAP_ANONYMOUS: zero-filled, not backed by a file.
                // MAP_NORESERVE: do not commit swap up front. Guest RAM is large
                // and mostly untouched; this matters from M3 when N clones run.
                libc::MAP_PRIVATE | libc::MAP_ANONYMOUS | libc::MAP_NORESERVE,
                -1,
                0,
            )
        };

        if host_addr == libc::MAP_FAILED {
            return Err(Error::MmapGuestMemory(std::io::Error::last_os_error()));
        }

        Ok(GuestMemory {
            host_addr: host_addr.cast::<u8>(),
            size,
            guest_phys_addr,
            slot: None,
        })
    }

    /// Map `size` bytes of `file`, starting at `file_offset`, as guest RAM at
    /// `guest_phys_addr`, copy-on-write (SRS FR-4.6).
    ///
    /// `MAP_PRIVATE` makes the mapping start out as the file's pages in the host
    /// page cache, shared by every process that maps the same file. The first
    /// write to a page, by the guest or by the VMM, gives this process its own
    /// anonymous copy of that page; the file is never modified. That is what
    /// lets N clones of one snapshot run without N copies of their RAM.
    pub fn from_file_private(
        guest_phys_addr: u64,
        size: usize,
        file: &std::fs::File,
        file_offset: u64,
    ) -> Result<Self, Error> {
        use std::os::fd::AsRawFd;

        if size == 0 || size % PAGE_SIZE != 0 {
            return Err(Error::MemorySizeNotPageAligned { size });
        }
        if guest_phys_addr % PAGE_SIZE as u64 != 0 {
            return Err(Error::GuestAddressNotPageAligned { addr: guest_phys_addr });
        }
        // mmap(2): the offset "must be a multiple of the page size". The
        // snapshot format guarantees it; checked anyway since a bad value here
        // would otherwise surface as a bare EINVAL.
        if file_offset % PAGE_SIZE as u64 != 0 {
            return Err(Error::MmapSnapshot(std::io::Error::other(format!(
                "RAM image offset {file_offset:#x} is not page-aligned"
            ))));
        }
        let offset = libc::off_t::try_from(file_offset)
            .map_err(|_| Error::MmapSnapshot(std::io::Error::other("RAM image offset too large")))?;

        // SAFETY: the kernel chooses the address (null hint). `file` is an open
        // descriptor for the duration of the call; the mapping holds its own
        // reference to the file afterwards, so the File may be closed. The
        // result is MAP_FAILED (checked below) or a page-aligned, readable and
        // writable mapping of exactly `size` bytes that this struct then owns.
        // MAP_PRIVATE means no write through it can reach the file, so the
        // snapshot stays intact for other clones. If the file is shorter than
        // offset + size, touching the tail would raise SIGBUS; the caller
        // checks the file length first (snapshot::read_metadata does).
        let host_addr = unsafe {
            libc::mmap(
                ptr::null_mut(),
                size,
                libc::PROT_READ | libc::PROT_WRITE,
                libc::MAP_PRIVATE | libc::MAP_NORESERVE,
                file.as_raw_fd(),
                offset,
            )
        };
        if host_addr == libc::MAP_FAILED {
            return Err(Error::MmapSnapshot(std::io::Error::last_os_error()));
        }
        Ok(GuestMemory { host_addr: host_addr.cast::<u8>(), size, guest_phys_addr, slot: None })
    }

    /// The whole region as a byte slice, for writing a snapshot.
    ///
    /// Only meaningful while the vCPU is stopped. The borrow enforces that
    /// within this crate: running the vCPU needs `&mut Vm`, which cannot
    /// coexist with this `&` borrow of its memory.
    pub fn as_slice(&self) -> &[u8] {
        // SAFETY: `host_addr` points to `size` readable bytes owned by this
        // struct for as long as `self` lives, and the returned slice borrows
        // `self`. Nothing writes the mapping during the borrow: the VMM's own
        // writers need `&mut self`, and the guest (with KVM on its behalf)
        // writes only while the vCPU runs, which needs `&mut Vm`. Every byte
        // is initialized, being either zero-fill or file content.
        unsafe { std::slice::from_raw_parts(self.host_addr, self.size) }
    }

    /// Register this region with the VM as memory slot `slot` (FR-1.2).
    pub fn register(&mut self, vm: &VmFd, slot: u32) -> Result<(), Error> {
        let region = kvm_userspace_memory_region {
            slot,
            // flags 0: writable, no dirty-page logging. KVM_MEM_LOG_DIRTY_PAGES
            // arrives at M3 for snapshotting; KVM_MEM_READONLY is the M4 fallback
            // path only (SRS §7 risk table).
            flags: 0,
            guest_phys_addr: self.guest_phys_addr,
            memory_size: self.size as u64,
            userspace_addr: self.host_addr as u64,
        };

        // SAFETY: KVM_SET_USER_MEMORY_REGION is unsafe because the kernel will
        // read and write the host range [userspace_addr, +memory_size) on the
        // guest's behalf. That range is exactly the mapping this struct owns and
        // keeps alive until Drop, it is page-aligned, readable and writable, and
        // no Rust reference aliases it while the guest runs.
        unsafe { vm.set_user_memory_region(region) }
            .map_err(|e| Error::SetUserMemoryRegion { slot, source: e })?;

        self.slot = Some(slot);
        Ok(())
    }

    /// Copy `data` into guest memory at `offset` bytes from the start of the region.
    pub fn write_at(&mut self, offset: usize, data: &[u8]) -> Result<(), Error> {
        let end = offset
            .checked_add(data.len())
            .ok_or(Error::GuestMemoryOutOfBounds { offset, len: data.len(), size: self.size })?;
        if end > self.size {
            return Err(Error::GuestMemoryOutOfBounds { offset, len: data.len(), size: self.size });
        }

        // SAFETY: bounds checked directly above, so [offset, offset+len) lies
        // inside the mapping. The mapping is writable and is not aliased by any
        // live Rust reference; `&mut self` excludes concurrent access from our
        // side, and the guest is not running while the VMM holds &mut.
        unsafe {
            ptr::copy_nonoverlapping(data.as_ptr(), self.host_addr.add(offset), data.len());
        }
        Ok(())
    }

    /// Read `len` bytes out of guest memory at `offset`.
    ///
    /// Used by tests and, from M3, by snapshot capture.
    pub fn read_at(&self, offset: usize, len: usize) -> Result<Vec<u8>, Error> {
        let end = offset
            .checked_add(len)
            .ok_or(Error::GuestMemoryOutOfBounds { offset, len, size: self.size })?;
        if end > self.size {
            return Err(Error::GuestMemoryOutOfBounds { offset, len, size: self.size });
        }

        let mut out = vec![0u8; len];
        // SAFETY: bounds checked above; source is inside the owned mapping and
        // the destination is a freshly allocated Vec of exactly `len` bytes.
        unsafe {
            ptr::copy_nonoverlapping(self.host_addr.add(offset), out.as_mut_ptr(), len);
        }
        Ok(out)
    }

    /// Guest physical address of the first byte of this region.
    pub fn guest_phys_addr(&self) -> u64 {
        self.guest_phys_addr
    }

    /// Size of the region in bytes.
    pub fn size(&self) -> usize {
        self.size
    }

    /// Host virtual address of the mapping. For diagnostics and, later, uffd registration.
    pub fn host_addr(&self) -> *mut u8 {
        self.host_addr
    }
}

impl Drop for GuestMemory {
    fn drop(&mut self) {
        // SAFETY: `host_addr`/`size` are exactly the values returned by the
        // successful `mmap` in `new`, unmapped exactly once because `Drop` runs
        // once and the struct is not Copy.
        //
        // Note: if a VmFd still has this slot registered, the VmFd's own fd must
        // be closed first. Field declaration order in `Vm` guarantees that.
        let ret = unsafe { libc::munmap(self.host_addr.cast::<libc::c_void>(), self.size) };
        debug_assert_eq!(ret, 0, "munmap of guest memory failed");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rejects_non_page_aligned_size() {
        assert!(matches!(
            GuestMemory::new(0, 100),
            Err(Error::MemorySizeNotPageAligned { .. })
        ));
        assert!(matches!(
            GuestMemory::new(0, 0),
            Err(Error::MemorySizeNotPageAligned { .. })
        ));
    }

    #[test]
    fn rejects_non_page_aligned_guest_address() {
        assert!(matches!(
            GuestMemory::new(0x1001, PAGE_SIZE),
            Err(Error::GuestAddressNotPageAligned { .. })
        ));
    }

    #[test]
    fn write_then_read_round_trips() {
        let mut mem = GuestMemory::new(0, 2 * PAGE_SIZE).expect("mmap guest memory");
        mem.write_at(0x100, &[0xde, 0xad, 0xbe, 0xef]).expect("write");
        assert_eq!(mem.read_at(0x100, 4).expect("read"), vec![0xde, 0xad, 0xbe, 0xef]);
        // Fresh anonymous memory is zero-filled.
        assert_eq!(mem.read_at(0x200, 4).expect("read"), vec![0, 0, 0, 0]);
    }

    #[test]
    fn write_past_end_is_rejected_not_wrapped() {
        let mut mem = GuestMemory::new(0, PAGE_SIZE).expect("mmap guest memory");
        assert!(matches!(
            mem.write_at(PAGE_SIZE - 2, &[1, 2, 3, 4]),
            Err(Error::GuestMemoryOutOfBounds { .. })
        ));
        assert!(matches!(
            mem.write_at(usize::MAX, &[1]),
            Err(Error::GuestMemoryOutOfBounds { .. })
        ));
    }
}
