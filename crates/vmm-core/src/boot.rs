//! Linux x86-64 boot: load an uncompressed `vmlinux`, describe the machine in
//! a `boot_params` "zero page", and enter the kernel's 64-bit entry point
//! directly, with no firmware and no real-mode setup code (SRS FR-2).
//!
//! The contract is `Documentation/arch/x86/boot.rst`, section "64-bit Boot
//! Protocol". At entry the kernel requires:
//!
//! - the CPU in 64-bit mode with paging enabled;
//! - identity mappings covering the kernel, the zero page and the command line;
//! - a GDT with 4 GiB flat descriptors at selectors `__BOOT_CS` (0x10,
//!   execute/read) and `__BOOT_DS` (0x18, read/write), with CS = `__BOOT_CS` and
//!   DS = ES = SS = `__BOOT_DS`;
//! - interrupts disabled;
//! - `%rsi` holding the zero page's address.
//!
//! Everything below exists to meet that list. The functions that write guest
//! memory or compute register state are pure, so their layouts are unit-tested
//! without a VM (NFR-2); only `Vm::setup_linux_boot` touches the vCPU.
//!
//! Guest physical memory map:
//!
//! ```text
//!   0x0000_0500  GDT
//!   0x0000_0530  IDT (one null entry)
//!   0x0000_7000  zero page (struct boot_params, 4 KiB)
//!   0x0000_8ff0  initial stack pointer (stack grows down, below the page tables)
//!   0x0000_9000  PML4
//!   0x0000_a000  PDPT
//!   0x0000_b000  PD: 512 x 2 MiB pages = first 1 GiB identity-mapped
//!   0x0002_0000  kernel command line
//!   0x0009_fc00  end of low RAM in the e820 map (EBDA, VGA, BIOS ROM follow)
//!   0x0010_0000  high RAM begins
//!   0x0100_0000  kernel, at the physical addresses in its ELF headers
//!   top of RAM   initramfs, page-aligned
//!   0xd000_0000  MMIO gap begins; RAM must end below it (M6)
//!   0xd000_0000  generation-ID device, one page (`pc::GENID_MMIO_BASE`)
//!   0xfec0_0000  IOAPIC, 0xfee0_0000 LAPIC (in-kernel, KVM handles them)
//! ```
//!
//! The low-memory addresses are Firecracker's (`arch/src/x86_64/layout.rs`),
//! chosen so tinyvmm's layout can be compared with a known-good VMM. The one
//! difference is the IDT, see `BOOT_IDT_ADDR`.

use kvm_bindings::{kvm_dtable, kvm_regs, kvm_segment, kvm_sregs};

use crate::memory::GuestMemory;
use crate::Error;

// ---------------------------------------------------------------- layout ----

/// GDT location. Low memory, clear of the real-mode IVT (0x0-0x3ff) and BDA
/// (0x400-0x4ff).
pub const BOOT_GDT_ADDR: u64 = 0x500;
/// IDT location, after the GDT. The GDT has 5 entries (0x500..0x528), one more
/// than Firecracker's, to keep `__BOOT_CS` at selector 0x10, so the IDT sits at
/// 0x530 rather than Firecracker's 0x520. Checked at compile time below.
pub const BOOT_IDT_ADDR: u64 = 0x530;
/// The zero page: `struct boot_params`, exactly 4 KiB.
pub const ZERO_PAGE_ADDR: u64 = 0x7000;
/// Initial `%rsp`. The kernel switches to its own stack almost immediately;
/// this one only has to exist and not overlap anything above.
pub const BOOT_STACK_POINTER: u64 = 0x8ff0;
/// The three page-table pages that identity-map the first 1 GiB.
pub const PML4_ADDR: u64 = 0x9000;
pub const PDPT_ADDR: u64 = 0xa000;
pub const PD_ADDR: u64 = 0xb000;
/// The kernel command line, NUL-terminated.
pub const CMDLINE_ADDR: u64 = 0x2_0000;
/// Largest command line accepted, including the NUL. x86 `COMMAND_LINE_SIZE`
/// (`arch/x86/include/asm/setup.h`).
pub const CMDLINE_MAX: usize = 2048;
/// Start of the Extended BIOS Data Area. Low RAM in the e820 map stops here;
/// 0x9fc00-0xfffff is EBDA, VGA memory and BIOS ROM on a PC.
pub const EBDA_START: u64 = 0x9_fc00;
/// Start of "high" memory. Kernel segments must load at or above this.
pub const HIMEM_START: u64 = 0x10_0000;

/// Start of the 32-bit MMIO gap: the top 768 MiB below 4 GiB, which holds no
/// RAM so devices can sit there. Same split as Firecracker
/// (`arch/src/x86_64/layout.rs`, `MMIO_MEM_START` = 4 GiB - 768 MiB). The
/// IOAPIC (0xfec0_0000) and LAPIC (0xfee0_0000) are at their architectural
/// addresses inside it. tinyvmm has one RAM region, so RAM must end here.
pub const MMIO_GAP_START: u64 = 0xd000_0000;

/// GDT selectors the 64-bit boot protocol requires (boot.rst): index 2 and 3.
pub const BOOT_CS: u16 = 0x10;
pub const BOOT_DS: u16 = 0x18;
/// Index 4: a task-state segment. The kernel never uses it, but VMX refuses to
/// enter a guest whose TR is not a busy TSS (Intel SDM Vol. 3C §27.3.1.2).
pub const BOOT_TSS: u16 = 0x20;

/// Default kernel command line (SRS FR-2.6). The first three are the SRS's.
/// `pci=off`: there is no PCI bus to probe (C2). The `i8042.*` options stop
/// the keyboard-controller driver probing hardware that isn't there; they and
/// `nomodules` are Firecracker's defaults for the same reason.
pub const DEFAULT_CMDLINE: &str = "console=ttyS0 reboot=k panic=1 pci=off nomodules \
     i8042.noaux i8042.nomux i8042.nopnp i8042.dumbkbd";

// ------------------------------------------------------------ boot_params ----
//
// Offsets into `struct boot_params`. Source: Documentation/arch/x86/zero-page.rst
// and boot.rst. Each was checked with offsetof() against the kernel's own
// /usr/include/asm/bootparam.h on 3 Nov 2026.

const BP_E820_ENTRIES: u64 = 0x1e8; // u8
const BP_E820_TABLE: u64 = 0x2d0; // [boot_e820_entry; 128], 20 bytes each
const BP_E820_MAX: usize = 128; // E820_MAX_ENTRIES_ZEROPAGE
const BP_HDR_BOOT_FLAG: u64 = 0x1fe; // u16
const BP_HDR_HEADER: u64 = 0x202; // u32
const BP_HDR_TYPE_OF_LOADER: u64 = 0x210; // u8
const BP_HDR_RAMDISK_IMAGE: u64 = 0x218; // u32
const BP_HDR_RAMDISK_SIZE: u64 = 0x21c; // u32
const BP_HDR_CMD_LINE_PTR: u64 = 0x228; // u32
const BP_HDR_KERNEL_ALIGNMENT: u64 = 0x230; // u32
const BP_HDR_CMDLINE_SIZE: u64 = 0x238; // u32
const BOOT_PARAMS_SIZE: usize = 0x1000;

/// `boot_flag` must be 0xAA55 (boot.rst, setup header table).
const BOOT_FLAG_MAGIC: u16 = 0xaa55;
/// `header` must be "HdrS" read as a little-endian u32 (boot.rst).
const HDRS_MAGIC: u32 = 0x5372_6448;
/// `type_of_loader`: 0xFF means "undefined boot loader" (boot.rst, loader IDs).
/// Firecracker uses the same value.
const LOADER_UNDEFINED: u8 = 0xff;
/// The kernel's preferred alignment: `CONFIG_PHYSICAL_ALIGN`, 16 MiB here.
const KERNEL_ALIGNMENT: u32 = 0x100_0000;

/// e820 entry type for usable RAM (arch/x86/include/asm/e820/types.h).
const E820_RAM: u32 = 1;

// ---------------------------------------------------------- page tables ----

// Page-table entry bits. Intel SDM Vol. 3A §4.5, Tables 4-15 (PML4E),
// 4-17 (PDPTE pointing to a PD) and 4-18 (PDE mapping a 2 MiB page).
const PTE_PRESENT: u64 = 1 << 0;
const PTE_WRITABLE: u64 = 1 << 1;
const PTE_PAGE_SIZE: u64 = 1 << 7; // in a PDE: this entry maps a 2 MiB page
const HUGE_PAGE_SIZE: u64 = 2 << 20;
const ENTRIES_PER_TABLE: u64 = 512;

// --------------------------------------------------------- control regs ----

// Intel SDM Vol. 3A §2.5 (CR0, CR4) and §2.2.1 (EFER).
const CR0_PE: u64 = 1 << 0; // protected mode
const CR0_PG: u64 = 1 << 31; // paging
const CR4_PAE: u64 = 1 << 5; // physical address extension, required for long mode
const EFER_LME: u64 = 1 << 8; // long mode enable
const EFER_LMA: u64 = 1 << 10; // long mode active

/// RFLAGS at entry: only reserved bit 1 set, so IF = 0 and interrupts are
/// disabled as boot.rst requires (SDM Vol. 1 §3.4.3).
const BOOT_RFLAGS: u64 = 0x2;

// ------------------------------------------------------------------ GDT ----

/// A segment descriptor, held as its fields so it can be written both as an
/// 8-byte GDT entry (for the guest) and as a `kvm_segment` (for KVM).
/// Intel SDM Vol. 3A §3.4.5, Figure 3-8.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Descriptor {
    /// Access byte: P (bit 7), DPL (bits 6:5), S (bit 4), type (bits 3:0).
    pub access: u8,
    /// Flags nibble: G (bit 3), D/B (bit 2), L (bit 1), AVL (bit 0).
    pub flags: u8,
    pub base: u32,
    /// 20-bit limit, in 4 KiB units when G = 1.
    pub limit: u32,
}

impl Descriptor {
    /// 64-bit code: present, DPL 0, code type 0xB (execute/read, accessed),
    /// G = 1, L = 1 (D must be 0 when L is set).
    pub const CODE64: Descriptor = Descriptor { access: 0x9b, flags: 0xa, base: 0, limit: 0xf_ffff };
    /// Flat data: present, DPL 0, data type 0x3 (read/write, accessed), G = 1, D/B = 1.
    pub const DATA: Descriptor = Descriptor { access: 0x93, flags: 0xc, base: 0, limit: 0xf_ffff };
    /// TSS: present, system segment (S = 0), type 0xB (busy 64-bit TSS), G = 1.
    pub const TSS: Descriptor = Descriptor { access: 0x8b, flags: 0x8, base: 0, limit: 0xf_ffff };
    pub const NULL: Descriptor = Descriptor { access: 0, flags: 0, base: 0, limit: 0 };

    /// The 8-byte GDT encoding (SDM Vol. 3A Figure 3-8).
    pub fn encode(self) -> u64 {
        let base = u64::from(self.base);
        let limit = u64::from(self.limit);
        (limit & 0xffff)
            | ((base & 0xff_ffff) << 16)
            | (u64::from(self.access) << 40)
            | (((limit >> 16) & 0xf) << 48)
            | (u64::from(self.flags & 0xf) << 52)
            | (((base >> 24) & 0xff) << 56)
    }

    /// The same descriptor as KVM's `kvm_segment`, loaded at `selector`. KVM
    /// wants the limit in bytes, so a page-granular limit is expanded.
    pub fn to_kvm_segment(self, selector: u16) -> kvm_segment {
        let g = (self.flags >> 3) & 1;
        let limit = if g == 1 { (self.limit << 12) | 0xfff } else { self.limit };
        kvm_segment {
            base: u64::from(self.base),
            limit,
            selector,
            type_: self.access & 0xf,
            present: (self.access >> 7) & 1,
            dpl: (self.access >> 5) & 3,
            db: (self.flags >> 2) & 1,
            s: (self.access >> 4) & 1,
            l: (self.flags >> 1) & 1,
            g,
            avl: self.flags & 1,
            unusable: 0,
            padding: 0,
        }
    }
}

/// The boot GDT, indexed by selector / 8.
pub const BOOT_GDT: [Descriptor; 5] = [
    Descriptor::NULL,   // 0x00: required null descriptor
    Descriptor::NULL,   // 0x08: unused, keeps __BOOT_CS at 0x10 as boot.rst requires
    Descriptor::CODE64, // 0x10: __BOOT_CS
    Descriptor::DATA,   // 0x18: __BOOT_DS
    Descriptor::TSS,    // 0x20: TR
];

const _: () = {
    // The GDT must end before the IDT begins.
    assert!(BOOT_GDT_ADDR + (BOOT_GDT.len() as u64) * 8 <= BOOT_IDT_ADDR);
    // Selectors match their GDT slots.
    assert!(BOOT_CS as usize / 8 == 2 && BOOT_DS as usize / 8 == 3 && BOOT_TSS as usize / 8 == 4);
    // Stack lies below the page tables, and the page tables below the command line.
    assert!(BOOT_STACK_POINTER < PML4_ADDR && PD_ADDR + 0x1000 <= CMDLINE_ADDR);
    // The zero page lies below the stack.
    assert!(ZERO_PAGE_ADDR + BOOT_PARAMS_SIZE as u64 <= BOOT_STACK_POINTER);
    // The command line fits below the end of low RAM.
    assert!(CMDLINE_ADDR + CMDLINE_MAX as u64 <= EBDA_START);
};

// --------------------------------------------------------- memory access ----

fn write(mem: &mut GuestMemory, gpa: u64, bytes: &[u8]) -> Result<(), Error> {
    mem.write_at(gpa as usize, bytes)
}

fn write_u8(mem: &mut GuestMemory, gpa: u64, v: u8) -> Result<(), Error> {
    write(mem, gpa, &[v])
}
fn write_u16(mem: &mut GuestMemory, gpa: u64, v: u16) -> Result<(), Error> {
    write(mem, gpa, &v.to_le_bytes())
}
fn write_u32(mem: &mut GuestMemory, gpa: u64, v: u32) -> Result<(), Error> {
    write(mem, gpa, &v.to_le_bytes())
}
fn write_u64(mem: &mut GuestMemory, gpa: u64, v: u64) -> Result<(), Error> {
    write(mem, gpa, &v.to_le_bytes())
}

// ------------------------------------------------------------------- ELF ----

// ELF64 layout: System V gABI, checked with offsetof() against /usr/include/elf.h.
const EI_MAG: [u8; 4] = [0x7f, b'E', b'L', b'F'];
const EI_CLASS: usize = 4; // byte: ELFCLASS64 = 2
const EI_DATA: usize = 5; // byte: ELFDATA2LSB = 1
const ELFCLASS64: u8 = 2;
const ELFDATA2LSB: u8 = 1;
const E_TYPE: usize = 0x10; // u16: ET_EXEC = 2
const E_MACHINE: usize = 0x12; // u16: EM_X86_64 = 62
const E_ENTRY: usize = 0x18; // u64
const E_PHOFF: usize = 0x20; // u64
const E_PHENTSIZE: usize = 0x36; // u16
const E_PHNUM: usize = 0x38; // u16
const EHDR_SIZE: usize = 0x40;
const ET_EXEC: u16 = 2;
const EM_X86_64: u16 = 62;
const P_TYPE: usize = 0x00; // u32: PT_LOAD = 1
const P_OFFSET: usize = 0x08; // u64
const P_PADDR: usize = 0x18; // u64
const P_FILESZ: usize = 0x20; // u64
const P_MEMSZ: usize = 0x28; // u64
const PHDR_SIZE: usize = 0x38;
const PT_LOAD: u32 = 1;

fn rd_u16(b: &[u8], off: usize) -> Option<u16> {
    Some(u16::from_le_bytes(b.get(off..off + 2)?.try_into().ok()?))
}
fn rd_u32(b: &[u8], off: usize) -> Option<u32> {
    Some(u32::from_le_bytes(b.get(off..off + 4)?.try_into().ok()?))
}
fn rd_u64(b: &[u8], off: usize) -> Option<u64> {
    Some(u64::from_le_bytes(b.get(off..off + 8)?.try_into().ok()?))
}

/// What loading the kernel produced.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LoadedKernel {
    /// Physical address of the 64-bit entry point (`startup_64`).
    pub entry: u64,
    /// One past the highest physical address any segment occupies.
    pub end: u64,
}

/// Load every `PT_LOAD` segment of a `vmlinux` at its physical address
/// (SRS FR-2.1). For x86-64 `vmlinux`, `e_entry` is `startup_64`'s physical
/// address (`ENTRY(phys_startup_64)` in `arch/x86/kernel/vmlinux.lds.S`).
pub fn load_elf(mem: &mut GuestMemory, image: &[u8]) -> Result<LoadedKernel, Error> {
    let bad = |why: &str| Error::InvalidKernel(why.to_string());

    if image.len() < EHDR_SIZE || image[..4] != EI_MAG {
        return Err(bad("not an ELF file (bad magic)"));
    }
    if image[EI_CLASS] != ELFCLASS64 || image[EI_DATA] != ELFDATA2LSB {
        return Err(bad("not a 64-bit little-endian ELF"));
    }
    if rd_u16(image, E_MACHINE) != Some(EM_X86_64) {
        return Err(bad("not an x86-64 ELF"));
    }
    if rd_u16(image, E_TYPE) != Some(ET_EXEC) {
        return Err(bad("not an executable (ET_EXEC) ELF"));
    }
    let entry = rd_u64(image, E_ENTRY).ok_or_else(|| bad("truncated header"))?;
    let phoff = rd_u64(image, E_PHOFF).ok_or_else(|| bad("truncated header"))? as usize;
    let phentsize = rd_u16(image, E_PHENTSIZE).ok_or_else(|| bad("truncated header"))? as usize;
    let phnum = rd_u16(image, E_PHNUM).ok_or_else(|| bad("truncated header"))? as usize;
    if phentsize != PHDR_SIZE {
        return Err(bad("unexpected program header size"));
    }

    let ram_end = mem.guest_phys_addr() + mem.size() as u64;
    let mut end = 0u64;
    let mut entry_loaded = false;
    let mut segments = 0;

    for i in 0..phnum {
        let ph = phoff
            .checked_add(i * PHDR_SIZE)
            .and_then(|o| image.get(o..o + PHDR_SIZE))
            .ok_or_else(|| bad("program header table out of bounds"))?;
        if rd_u32(ph, P_TYPE) != Some(PT_LOAD) {
            continue;
        }
        let offset = rd_u64(ph, P_OFFSET).unwrap() as usize;
        let paddr = rd_u64(ph, P_PADDR).unwrap();
        let filesz = rd_u64(ph, P_FILESZ).unwrap() as usize;
        let memsz = rd_u64(ph, P_MEMSZ).unwrap();

        if memsz < filesz as u64 {
            return Err(bad("segment memsz smaller than filesz"));
        }
        if paddr < HIMEM_START {
            return Err(bad("segment loads below 1 MiB, over the boot structures"));
        }
        let seg_end = paddr.checked_add(memsz).ok_or_else(|| bad("segment address overflow"))?;
        if seg_end > ram_end {
            return Err(Error::KernelTooLarge { needed: seg_end, ram: ram_end });
        }
        let data = offset
            .checked_add(filesz)
            .and_then(|e| image.get(offset..e))
            .ok_or_else(|| bad("segment data out of bounds"))?;

        write(mem, paddr, data)?;
        // The rest of the segment (.bss) must read as zero. Fresh anonymous
        // memory already is, but the loader should not depend on that.
        let bss = (memsz - filesz as u64) as usize;
        if bss > 0 {
            write(mem, paddr + filesz as u64, &vec![0u8; bss])?;
        }

        if (paddr..seg_end).contains(&entry) {
            entry_loaded = true;
        }
        end = end.max(seg_end);
        segments += 1;
    }

    if segments == 0 {
        return Err(bad("no PT_LOAD segments"));
    }
    if !entry_loaded {
        return Err(bad("entry point is not inside any loaded segment"));
    }
    Ok(LoadedKernel { entry, end })
}

// --------------------------------------------------- the rest of boot ----

/// Where the initramfs went.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct InitrdPlacement {
    pub addr: u64,
    pub size: u64,
}

/// Copy the initramfs to the top of RAM, page-aligned (SRS FR-2.4), as
/// Firecracker does. It must not overlap the kernel.
pub fn load_initrd(
    mem: &mut GuestMemory,
    initrd: &[u8],
    kernel_end: u64,
) -> Result<InitrdPlacement, Error> {
    let ram_end = mem.guest_phys_addr() + mem.size() as u64;
    let size = initrd.len() as u64;
    let addr = ram_end
        .checked_sub(size)
        .map(|a| a & !0xfff)
        .filter(|&a| a >= kernel_end)
        .ok_or(Error::InitrdTooLarge { size, ram: ram_end, kernel_end })?;
    // ramdisk_image is a 32-bit field; this layout never needs ext_ramdisk_image.
    if addr + size > u64::from(u32::MAX) {
        return Err(Error::InitrdTooLarge { size, ram: ram_end, kernel_end });
    }
    write(mem, addr, initrd)?;
    Ok(InitrdPlacement { addr, size })
}

/// Write the NUL-terminated command line (SRS FR-2.6).
pub fn write_cmdline(mem: &mut GuestMemory, cmdline: &str) -> Result<(), Error> {
    if cmdline.len() + 1 > CMDLINE_MAX || cmdline.as_bytes().contains(&0) {
        return Err(Error::CmdlineTooLong { len: cmdline.len(), max: CMDLINE_MAX - 1 });
    }
    let mut bytes = cmdline.as_bytes().to_vec();
    bytes.push(0);
    write(mem, CMDLINE_ADDR, &bytes)
}

/// The e820 map (SRS FR-2.3): low RAM up to the EBDA, then everything from
/// 1 MiB to the end of guest RAM. The hole between is EBDA, VGA and BIOS ROM.
pub fn e820_map(ram_size: u64) -> Vec<(u64, u64, u32)> {
    vec![(0, EBDA_START, E820_RAM), (HIMEM_START, ram_size - HIMEM_START, E820_RAM)]
}

/// Build the zero page (SRS FR-2.2, FR-2.3).
pub fn write_boot_params(
    mem: &mut GuestMemory,
    cmdline_len: usize,
    initrd: Option<InitrdPlacement>,
) -> Result<(), Error> {
    let zp = ZERO_PAGE_ADDR;
    // Start from zeroes: every field not set below means "not provided".
    write(mem, zp, &[0u8; BOOT_PARAMS_SIZE])?;

    write_u16(mem, zp + BP_HDR_BOOT_FLAG, BOOT_FLAG_MAGIC)?;
    write_u32(mem, zp + BP_HDR_HEADER, HDRS_MAGIC)?;
    write_u8(mem, zp + BP_HDR_TYPE_OF_LOADER, LOADER_UNDEFINED)?;
    write_u32(mem, zp + BP_HDR_CMD_LINE_PTR, CMDLINE_ADDR as u32)?;
    write_u32(mem, zp + BP_HDR_CMDLINE_SIZE, (cmdline_len + 1) as u32)?;
    write_u32(mem, zp + BP_HDR_KERNEL_ALIGNMENT, KERNEL_ALIGNMENT)?;
    if let Some(rd) = initrd {
        write_u32(mem, zp + BP_HDR_RAMDISK_IMAGE, rd.addr as u32)?;
        write_u32(mem, zp + BP_HDR_RAMDISK_SIZE, rd.size as u32)?;
    }

    let map = e820_map(mem.size() as u64);
    assert!(map.len() <= BP_E820_MAX);
    write_u8(mem, zp + BP_E820_ENTRIES, map.len() as u8)?;
    for (i, (addr, size, kind)) in map.into_iter().enumerate() {
        let e = zp + BP_E820_TABLE + (i as u64) * 20; // struct boot_e820_entry: 20 bytes
        write_u64(mem, e, addr)?;
        write_u64(mem, e + 8, size)?;
        write_u32(mem, e + 16, kind)?;
    }
    Ok(())
}

/// Identity-map the first 1 GiB with 2 MiB pages (SRS FR-2.5). That covers
/// the kernel, zero page and command line, which is all boot.rst requires.
pub fn write_page_tables(mem: &mut GuestMemory) -> Result<(), Error> {
    write_u64(mem, PML4_ADDR, PDPT_ADDR | PTE_PRESENT | PTE_WRITABLE)?;
    write_u64(mem, PDPT_ADDR, PD_ADDR | PTE_PRESENT | PTE_WRITABLE)?;
    for i in 0..ENTRIES_PER_TABLE {
        let entry = (i * HUGE_PAGE_SIZE) | PTE_PRESENT | PTE_WRITABLE | PTE_PAGE_SIZE;
        write_u64(mem, PD_ADDR + i * 8, entry)?;
    }
    Ok(())
}

/// Write the GDT and an IDT holding one null entry. The kernel installs its
/// own of both within its first instructions; these only need to be valid
/// until then. With interrupts disabled, the null IDT is never consulted.
pub fn write_gdt_idt(mem: &mut GuestMemory) -> Result<(), Error> {
    for (i, d) in BOOT_GDT.iter().enumerate() {
        write_u64(mem, BOOT_GDT_ADDR + (i as u64) * 8, d.encode())?;
    }
    write_u64(mem, BOOT_IDT_ADDR, 0)
}

/// Turn KVM's reset-state `sregs` into the long-mode state boot.rst requires.
pub fn long_mode_sregs(sregs: &mut kvm_sregs) {
    sregs.gdt = kvm_dtable {
        base: BOOT_GDT_ADDR,
        limit: (BOOT_GDT.len() * 8 - 1) as u16,
        ..Default::default()
    };
    sregs.idt = kvm_dtable { base: BOOT_IDT_ADDR, limit: 7, ..Default::default() };

    sregs.cs = Descriptor::CODE64.to_kvm_segment(BOOT_CS);
    let data = Descriptor::DATA.to_kvm_segment(BOOT_DS);
    sregs.ds = data;
    sregs.es = data;
    sregs.fs = data;
    sregs.gs = data;
    sregs.ss = data;
    sregs.tr = Descriptor::TSS.to_kvm_segment(BOOT_TSS);

    sregs.cr3 = PML4_ADDR;
    sregs.cr4 |= CR4_PAE;
    sregs.cr0 |= CR0_PE | CR0_PG;
    sregs.efer |= EFER_LME | EFER_LMA;
}

/// General-purpose registers at the 64-bit entry point.
pub fn boot_regs(entry: u64) -> kvm_regs {
    kvm_regs {
        rip: entry,
        rsp: BOOT_STACK_POINTER,
        rbp: BOOT_STACK_POINTER,
        rsi: ZERO_PAGE_ADDR, // boot.rst: %rsi = base address of struct boot_params
        rflags: BOOT_RFLAGS,
        ..Default::default()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const MIB: usize = 1 << 20;

    fn ram(size: usize) -> GuestMemory {
        GuestMemory::new(0, size).expect("mmap guest RAM")
    }

    fn rd(mem: &GuestMemory, gpa: u64, n: usize) -> Vec<u8> {
        mem.read_at(gpa as usize, n).unwrap()
    }
    fn rd32(mem: &GuestMemory, gpa: u64) -> u32 {
        u32::from_le_bytes(rd(mem, gpa, 4).try_into().unwrap())
    }
    fn rd64(mem: &GuestMemory, gpa: u64) -> u64 {
        u64::from_le_bytes(rd(mem, gpa, 8).try_into().unwrap())
    }

    #[test]
    fn descriptors_encode_to_the_well_known_values() {
        // The same encodings Linux's own GDT uses for __KERNEL_CS / __KERNEL_DS.
        assert_eq!(Descriptor::CODE64.encode(), 0x00af_9b00_0000_ffff);
        assert_eq!(Descriptor::DATA.encode(), 0x00cf_9300_0000_ffff);
        assert_eq!(Descriptor::TSS.encode(), 0x008f_8b00_0000_ffff);
        assert_eq!(Descriptor::NULL.encode(), 0);
    }

    #[test]
    fn kvm_segments_match_the_descriptors() {
        let cs = Descriptor::CODE64.to_kvm_segment(BOOT_CS);
        assert_eq!((cs.selector, cs.type_, cs.l, cs.db, cs.g, cs.s, cs.present), (0x10, 0xb, 1, 0, 1, 1, 1));
        assert_eq!(cs.limit, 0xffff_ffff, "page-granular limit expanded to bytes");
        let ds = Descriptor::DATA.to_kvm_segment(BOOT_DS);
        assert_eq!((ds.selector, ds.type_, ds.l, ds.db), (0x18, 0x3, 0, 1));
        let tr = Descriptor::TSS.to_kvm_segment(BOOT_TSS);
        assert_eq!((tr.type_, tr.s, tr.present), (0xb, 0, 1), "busy TSS, system segment");
    }

    #[test]
    fn long_mode_state_meets_the_boot_protocol() {
        let mut s = kvm_sregs::default();
        long_mode_sregs(&mut s);
        assert_eq!(s.cs.selector, 0x10, "CS = __BOOT_CS");
        for seg in [s.ds, s.es, s.ss] {
            assert_eq!(seg.selector, 0x18, "DS/ES/SS = __BOOT_DS");
        }
        assert_eq!(s.cr0 & (CR0_PE | CR0_PG), CR0_PE | CR0_PG);
        assert_eq!(s.cr4 & CR4_PAE, CR4_PAE);
        assert_eq!(s.efer & (EFER_LME | EFER_LMA), EFER_LME | EFER_LMA);
        assert_eq!(s.cr3, PML4_ADDR);
        assert_eq!(s.gdt.limit as usize, BOOT_GDT.len() * 8 - 1);

        let r = boot_regs(0x100_0000);
        assert_eq!(r.rsi, ZERO_PAGE_ADDR, "%rsi = zero page");
        assert_eq!(r.rflags & (1 << 9), 0, "IF clear: interrupts disabled");
    }

    #[test]
    fn page_tables_identity_map_the_first_gib() {
        let mut m = ram(MIB);
        write_page_tables(&mut m).unwrap();
        assert_eq!(rd64(&m, PML4_ADDR), PDPT_ADDR | 0x3);
        assert_eq!(rd64(&m, PDPT_ADDR), PD_ADDR | 0x3);
        assert_eq!(rd64(&m, PD_ADDR), 0x83, "first 2 MiB page at 0");
        assert_eq!(rd64(&m, PD_ADDR + 8 * 8), (8 * HUGE_PAGE_SIZE) | 0x83, "16 MiB: the kernel");
        assert_eq!(rd64(&m, PD_ADDR + 511 * 8), (511 * HUGE_PAGE_SIZE) | 0x83, "last page below 1 GiB");
    }

    #[test]
    fn zero_page_fields_land_at_the_documented_offsets() {
        let mut m = ram(256 * MIB);
        let placement = InitrdPlacement { addr: 0xf00_0000, size: 0x1234 };
        write_boot_params(&mut m, 40, Some(placement)).unwrap();
        let zp = ZERO_PAGE_ADDR;
        assert_eq!(rd32(&m, zp + 0x1fe) & 0xffff, 0xaa55, "boot_flag");
        assert_eq!(rd32(&m, zp + 0x202), u32::from_le_bytes(*b"HdrS"), "header");
        assert_eq!(rd(&m, zp + 0x210, 1)[0], 0xff, "type_of_loader");
        assert_eq!(rd32(&m, zp + 0x218), 0xf00_0000, "ramdisk_image");
        assert_eq!(rd32(&m, zp + 0x21c), 0x1234, "ramdisk_size");
        assert_eq!(rd32(&m, zp + 0x228), CMDLINE_ADDR as u32, "cmd_line_ptr");
        assert_eq!(rd32(&m, zp + 0x238), 41, "cmdline_size includes the NUL");
    }

    #[test]
    fn e820_describes_ram_with_the_legacy_hole() {
        let mut m = ram(256 * MIB);
        write_boot_params(&mut m, 0, None).unwrap();
        let zp = ZERO_PAGE_ADDR;
        assert_eq!(rd(&m, zp + 0x1e8, 1)[0], 2, "two entries");
        let e0 = zp + 0x2d0;
        assert_eq!((rd64(&m, e0), rd64(&m, e0 + 8), rd32(&m, e0 + 16)), (0, EBDA_START, 1));
        let e1 = e0 + 20;
        assert_eq!(
            (rd64(&m, e1), rd64(&m, e1 + 8), rd32(&m, e1 + 16)),
            (HIMEM_START, (256 * MIB) as u64 - HIMEM_START, 1)
        );
    }

    /// Build a minimal valid x86-64 ET_EXEC with one PT_LOAD segment.
    fn tiny_elf(paddr: u64, entry: u64, code: &[u8], bss: u64) -> Vec<u8> {
        let mut e = vec![0u8; EHDR_SIZE + PHDR_SIZE];
        e[..4].copy_from_slice(&EI_MAG);
        e[EI_CLASS] = ELFCLASS64;
        e[EI_DATA] = ELFDATA2LSB;
        e[E_TYPE..E_TYPE + 2].copy_from_slice(&ET_EXEC.to_le_bytes());
        e[E_MACHINE..E_MACHINE + 2].copy_from_slice(&EM_X86_64.to_le_bytes());
        e[E_ENTRY..E_ENTRY + 8].copy_from_slice(&entry.to_le_bytes());
        e[E_PHOFF..E_PHOFF + 8].copy_from_slice(&(EHDR_SIZE as u64).to_le_bytes());
        e[E_PHENTSIZE..E_PHENTSIZE + 2].copy_from_slice(&(PHDR_SIZE as u16).to_le_bytes());
        e[E_PHNUM..E_PHNUM + 2].copy_from_slice(&1u16.to_le_bytes());
        let ph = EHDR_SIZE;
        let data_off = (EHDR_SIZE + PHDR_SIZE) as u64;
        e[ph + P_TYPE..ph + P_TYPE + 4].copy_from_slice(&PT_LOAD.to_le_bytes());
        e[ph + P_OFFSET..ph + P_OFFSET + 8].copy_from_slice(&data_off.to_le_bytes());
        e[ph + P_PADDR..ph + P_PADDR + 8].copy_from_slice(&paddr.to_le_bytes());
        e[ph + P_FILESZ..ph + P_FILESZ + 8].copy_from_slice(&(code.len() as u64).to_le_bytes());
        e[ph + P_MEMSZ..ph + P_MEMSZ + 8].copy_from_slice(&(code.len() as u64 + bss).to_le_bytes());
        e.extend_from_slice(code);
        e
    }

    #[test]
    fn elf_segments_load_at_their_physical_address_with_bss_zeroed() {
        let mut m = ram(4 * MIB);
        // Pre-dirty the bss area to prove the loader zeroes it.
        m.write_at(0x20_0004, &[0xff; 8]).unwrap();
        let k = load_elf(&mut m, &tiny_elf(0x20_0000, 0x20_0000, &[1, 2, 3, 4], 8)).unwrap();
        assert_eq!(k, LoadedKernel { entry: 0x20_0000, end: 0x20_000c });
        assert_eq!(rd(&m, 0x20_0000, 4), vec![1, 2, 3, 4]);
        assert_eq!(rd(&m, 0x20_0004, 8), vec![0; 8], ".bss zeroed");
    }

    #[test]
    fn elf_loader_rejects_what_it_cannot_boot() {
        let mut m = ram(4 * MIB);
        assert!(matches!(load_elf(&mut m, b"not an elf at all, just text........................................"), Err(Error::InvalidKernel(_))));
        let mut wrong_arch = tiny_elf(0x20_0000, 0x20_0000, &[0], 0);
        wrong_arch[E_MACHINE] = 0x28; // ARM
        assert!(matches!(load_elf(&mut m, &wrong_arch), Err(Error::InvalidKernel(_))));
        assert!(matches!(load_elf(&mut m, &tiny_elf(0x1000, 0x1000, &[0], 0)), Err(Error::InvalidKernel(_))), "below 1 MiB");
        assert!(matches!(load_elf(&mut m, &tiny_elf(0x3f_fffe, 0x3f_fffe, &[0; 4], 0)), Err(Error::KernelTooLarge { .. })), "past end of RAM");
        assert!(matches!(load_elf(&mut m, &tiny_elf(0x20_0000, 0x30_0000, &[0], 0)), Err(Error::InvalidKernel(_))), "entry outside segments");
    }

    #[test]
    fn initrd_goes_page_aligned_at_the_top_and_never_over_the_kernel() {
        let mut m = ram(8 * MIB);
        let p = load_initrd(&mut m, &[7u8; 5000], 0x40_0000).unwrap();
        assert_eq!(p.addr % 4096, 0);
        assert!(p.addr + p.size <= (8 * MIB) as u64);
        assert_eq!(rd(&m, p.addr, 3), vec![7, 7, 7]);
        assert!(matches!(load_initrd(&mut m, &[0u8; 5 * MIB], 0x40_0000), Err(Error::InitrdTooLarge { .. })));
    }

    #[test]
    fn cmdline_is_nul_terminated_and_bounded() {
        let mut m = ram(MIB);
        write_cmdline(&mut m, "console=ttyS0").unwrap();
        assert_eq!(rd(&m, CMDLINE_ADDR, 14), b"console=ttyS0\0".to_vec());
        assert!(matches!(write_cmdline(&mut m, &"x".repeat(CMDLINE_MAX)), Err(Error::CmdlineTooLong { .. })));
    }
}
