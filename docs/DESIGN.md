# tinyvmm — Design Document

**Project:** Snapshot-Safe MicroVM — hypervisor-enforced fork safety for cloned virtual machines
**Author:** Dharun Thota (2026EET2401), Cloud Computing, IIT Delhi
**Status:** describes the code on `main` as of 8 Nov 2026 (all in-scope milestones merged)
**Companion documents:** `docs/SRS.md` (requirements), `docs/STATUS.md` (what was built, when, and how it was verified), `docs/plans/m7-barrier-design.md` (the approved barrier design)

This document is SRS §8 deliverable 5. It explains the whole system: the boot path, the snapshot format, the generation-device protocol and the barrier state machine. It is written for someone who has never worked on this project and has never used KVM. Part I gives the background you need. Part II describes the system piece by piece, in the order a request flows through it. Part III covers how it was tested, what was measured, and what went wrong along the way.

---

## Contents

**Part I — Background**
1. [The problem in one page](#1-the-problem-in-one-page)
2. [Virtualization and KVM from first principles](#2-virtualization-and-kvm-from-first-principles)
3. [How an x86 machine boots Linux](#3-how-an-x86-machine-boots-linux)
4. [Snapshots, clones and randomness](#4-snapshots-clones-and-randomness)

**Part II — The system**

5. [Architecture overview](#5-architecture-overview)
6. [Repository map](#6-repository-map)
7. [Creating a virtual machine](#7-creating-a-virtual-machine)
8. [The Linux boot path](#8-the-linux-boot-path)
9. [The vCPU run loop and failure loudness](#9-the-vcpu-run-loop-and-failure-loudness)
10. [Devices: the PC bus, the UART, interrupts](#10-devices-the-pc-bus-the-uart-interrupts)
11. [Snapshot, restore and clone](#11-snapshot-restore-and-clone)
12. [The generation-ID device and the guest agent](#12-the-generation-id-device-and-the-guest-agent)
13. [The readiness barrier](#13-the-readiness-barrier)
14. [The guest: initramfs and programs](#14-the-guest-initramfs-and-programs)
15. [The `tinyvmm` command line](#15-the-tinyvmm-command-line)

**Part III — Verification, results, lessons**

16. [Testing strategy](#16-testing-strategy)
17. [Experiments: E3 and E4](#17-experiments-e3-and-e4)
18. [Bugs found and what they teach](#18-bugs-found-and-what-they-teach)
19. [Design decisions log](#19-design-decisions-log)
20. [Limitations and future work](#20-limitations-and-future-work)
21. [Glossary](#21-glossary)
22. [References](#22-references)

---

# Part I — Background

## 1. The problem in one page

Serverless platforms start sandboxes quickly by **snapshotting** one running virtual machine (writing its memory and CPU state to a file) and then **restoring** many copies from that file. Each copy is a **clone**. Restoring is much faster than booting, which is the point.

But every clone starts with byte-for-byte the same memory, and memory is where random-number generators keep their state. A random-number generator in software is deterministic: from the same state it produces the same "random" output. So two clones of one snapshot can hand out the same nonce, the same session ID, the same key material. For some cryptography that is fatal: two ECDSA signatures made with the same key and the same nonce reveal the private key, and reusing an AES-GCM nonce under one key leaks the XOR of the two plaintexts and lets an attacker forge messages.

Mitigations exist, and they cover part of the problem:

- The hypervisor can tell the guest kernel "you have been cloned" (Microsoft's **VM Generation ID**, Linux's `vmgenid` driver since 5.18), and the kernel then reseeds its own generator.
- Since Linux 6.11 the kernel's fast userspace `getrandom()` path notices kernel reseeds by itself.
- **VMClock** gives userspace a generation counter it can map and poll (support merged in Linux 7.0, according to Firecracker's documentation).

What none of them does is make the platform **wait** until every random-number consumer inside the clone has refreshed itself **before** sending the clone traffic. A clone is declared "ready" the moment it resumes. Firecracker's documentation calls this "a race window between resuming vCPUs and Linux CSPRNG getting successfully re-seeded." Brooker et al. (AWS, 2021) proposed an acknowledgement mechanism inside the Linux kernel (SysGenId) that would let a control plane wait; it was never merged.

**This project** builds a virtual machine monitor (**tinyvmm**) from scratch on Linux KVM and puts that wait in the VMM, which is the component that both creates the clone and tells the outside world that the clone is ready. In-guest programs (**watchers**) register with the VMM and **acknowledge** each new generation once they have refreshed their state; the VMM's **readiness barrier** withholds the clone's ready signal until they have. The project then measures what this costs (experiment E4) and which kinds of random-number consumer today's mitigations actually reach (experiment E3).

The research question (SRS §1.2): *Where should snapshot fork-safety enforcement live, and what does enforcement cost?*

## 2. Virtualization and KVM from first principles

### 2.1 What a virtual machine is

A **virtual machine** (VM) is a program that runs an operating system as if it had a computer to itself. The operating system inside it is the **guest**; the machine it really runs on is the **host**. The software that creates and manages VMs is the **virtual machine monitor** (VMM), also called a hypervisor. tinyvmm is a *type-2* VMM: an ordinary Linux user program that uses the host kernel's help to run guests.

A guest needs three things: CPUs to execute its instructions, memory, and devices (a console, a timer, an interrupt controller, disks, ...). The VMM provides all three, mostly by letting the guest run directly on the real CPU and stepping in only when the guest touches something that has to be emulated.

### 2.2 Hardware virtualization: guest mode and VM exits

Modern x86 CPUs (Intel VT-x, AMD-V) have a **guest mode**. In guest mode, the CPU executes the guest's instructions natively, at full speed, including privileged kernel instructions, but certain events make it stop and hand control back to the host. That hand-back is a **VM exit**. Typical reasons:

- the guest executes `IN`/`OUT` to an I/O port the hypervisor wants to emulate;
- the guest reads or writes a physical address that is not backed by RAM (memory-mapped I/O, **MMIO**);
- the guest executes `HLT` (halts until an interrupt);
- an interrupt arrives for the host, or the host asks the CPU to stop (a signal).

After handling the exit, the hypervisor re-enters guest mode and the guest continues as if nothing happened. Everything a VMM does is, in the end, "set up state, enter guest mode, handle the exit, repeat".

The CPU also translates memory twice in guest mode: the guest's page tables map guest-virtual to **guest-physical** addresses, and a second set of tables owned by the hypervisor (Intel calls them EPT) maps guest-physical to **host-physical**. That is how the guest believes it owns physical memory starting at address 0 while really using pages the host allocated anywhere.

### 2.3 KVM: the Linux kernel's hypervisor interface

**KVM** (Kernel-based Virtual Machine) is the part of the Linux kernel that drives guest mode. A user program talks to it through file descriptors and `ioctl` system calls. There are three levels of file descriptor:

```
open("/dev/kvm")              the KVM system      KVM_GET_API_VERSION, KVM_CREATE_VM,
        │                                         KVM_GET_SUPPORTED_CPUID, KVM_GET_MSR_INDEX_LIST
        ▼
ioctl(KVM_CREATE_VM)          one VM              KVM_SET_USER_MEMORY_REGION, KVM_CREATE_IRQCHIP,
        │                                         KVM_CREATE_PIT2, KVM_IRQFD, KVM_GET/SET_CLOCK, ...
        ▼
ioctl(KVM_CREATE_VCPU)        one virtual CPU     KVM_RUN, KVM_GET/SET_REGS, _SREGS, _MSRS, _LAPIC, ...
```

The vCPU file descriptor also has a shared memory page, `struct kvm_run`, which KVM fills in when `KVM_RUN` returns: it says *why* the guest exited and carries the data (for an `OUT`, the port number and the bytes written). The VMM's main loop is:

```
loop {
    ioctl(vcpu, KVM_RUN)          // the guest runs here, natively, until it exits
    match kvm_run.exit_reason {
        KVM_EXIT_IO   => emulate the port access, go round
        KVM_EXIT_MMIO => emulate the memory access, go round
        KVM_EXIT_HLT  => the guest halted
        other         => something the VMM does not handle
    }
}
```

tinyvmm uses the Rust crates `kvm-ioctls` and `kvm-bindings` (pinned to exact versions) as thin, typed wrappers around these ioctls. Where a wrapper would have needed a new dependency (`KVM_IRQFD` with an `EventFd` type), tinyvmm issues the ioctl directly through `libc` instead.

The authoritative reference is the kernel's `Documentation/virt/kvm/api.rst`; the code cites it for every magic number.

### 2.4 Guest memory

Guest RAM is ordinary host memory. The VMM `mmap`s a region and registers it with `KVM_SET_USER_MEMORY_REGION` ("guest-physical addresses 0 to 256 MiB are this host buffer"). From then on the guest reads and writes it directly, with no exits. The VMM can read and write the same buffer, which is how it loads the kernel into the guest before the first `KVM_RUN`, and how it saves RAM into a snapshot.

Any guest-physical address *not* covered by a memory region is a hole. A guest access to a hole causes a `KVM_EXIT_MMIO` exit; that is how memory-mapped devices are emulated.

### 2.5 Devices, interrupts and timers

A real PC has devices at well-known **I/O ports** (the serial port COM1 at `0x3F8`, the keyboard controller at `0x60`/`0x64`, the timer at `0x40`-`0x43`) and at well-known memory addresses (the local and I/O APICs). A guest kernel probes and drives them.

Some devices are performance-critical and fiddly enough that KVM emulates them **inside the kernel**, so they never cause an exit to userspace:

- the **8259 PIC** (programmable interrupt controller, legacy interrupts 0-15),
- the **I/O APIC** and each vCPU's **local APIC** (LAPIC; modern interrupt routing and a per-CPU timer),
- the **8254 PIT** (programmable interval timer; with `KVM_CREATE_PIT2`).

tinyvmm enables all of these (`KVM_CREATE_IRQCHIP`, `KVM_CREATE_PIT2`) and emulates only what the guest needs beyond them, in userspace: the serial console, the keyboard controller's reset line, the generation-ID page and the barrier port.

A userspace device raises an interrupt with **`KVM_IRQFD`**: the VMM creates an `eventfd`, tells KVM "a write to this eventfd means interrupt line N", and any thread can then raise the interrupt by writing to the eventfd. tinyvmm's serial port uses interrupt line 4, which is COM1's line on a PC.

### 2.6 Why build a VMM rather than use QEMU or Firecracker

The contribution is a policy about **exactly when a clone is declared ready**. That is monitor-side behaviour, and owning the monitor is what makes it enforceable rather than advisory. tinyvmm is deliberately small: one vCPU, no PCI, no ACPI, no virtio. Every device it has is one the research question needs.

## 3. How an x86 machine boots Linux

### 3.1 CPU modes

An x86 CPU starts in 16-bit **real mode**. Operating systems switch it to 32-bit **protected mode** and then to 64-bit **long mode**. The switch is controlled by a few registers:

| Register | Bits that matter here | Meaning |
|---|---|---|
| `CR0` | `PE` (bit 0), `PG` (bit 31) | protected mode on; paging on |
| `CR3` | — | physical address of the top-level page table |
| `CR4` | `PAE` (bit 5) | physical address extension, required for long mode |
| `EFER` (an MSR) | `LME` (bit 8), `LMA` (bit 10) | long mode enabled / active |

Long mode also needs **page tables** (a four-level tree: PML4 → PDPT → PD → PT, each a 4 KiB page of 512 entries) and a **GDT** (global descriptor table) describing at least a 64-bit code segment and a data segment.

A firmware or bootloader normally does all of this. tinyvmm has no firmware: it puts the vCPU **directly into long mode** by writing these registers through `KVM_SET_SREGS` before the first instruction runs. M0 (the first milestone) instead ran 16 bytes of hand-assembled real-mode code, to prove the KVM plumbing worked before any of this complexity existed.

### 3.2 The Linux 64-bit boot protocol

Linux documents exactly what it expects from whoever starts it (`Documentation/arch/x86/boot.rst`). For the **64-bit entry point**:

- the CPU is in long mode with paging on, and identity-mapped page tables cover the kernel, the zero page and the command line;
- `CS` and `DS` use GDT selectors `__BOOT_CS` (`0x10`) and `__BOOT_DS` (`0x18`), describing flat 4 GiB segments;
- interrupts are off;
- `%rsi` holds the physical address of the **zero page**, a 4 KiB `struct boot_params` describing the machine: the kernel command line's address, the initial RAM disk's address and size, and the **e820 memory map** (which physical ranges are RAM).

The kernel tinyvmm boots is an uncompressed **`vmlinux`**, an ordinary ELF file. Its program headers say which bytes go to which physical addresses, and its ELF entry point is the 64-bit entry.

### 3.3 The initial RAM disk

The kernel needs a root filesystem. tinyvmm gives it an **initramfs**: a `newc`-format cpio archive loaded into guest RAM, whose address and size go in the zero page. The kernel unpacks it into a RAM filesystem and runs `/init` from it as process 1.

## 4. Snapshots, clones and randomness

### 4.1 Snapshot, restore, clone

A **snapshot** is everything needed to resume a VM: guest RAM, every CPU register, the in-kernel interrupt controllers and timer, device state, and the guest clock. **Restoring** creates a new VM and installs all of that. A **clone** is one of N VMs restored from the same snapshot, running at the same time.

Clones do not need N copies of RAM. tinyvmm maps the snapshot file's RAM image with **`mmap(MAP_PRIVATE)`**: every clone initially shares the file's pages through the host page cache, and the first write to a page gives that clone a private copy of just that page (**copy-on-write**). The file itself is never modified.

### 4.2 Random numbers in a Linux guest

There are several distinct random-number consumers, and they behave differently when cloned:

| Consumer | Where its state lives | What can refresh it |
|---|---|---|
| Kernel CRNG (`getrandom()`, `/dev/urandom`) | guest kernel memory | a kernel reseed |
| glibc `arc4random` | implemented over `getrandom()` in current glibc | follows the kernel |
| vDSO `getrandom()` (Linux ≥ 6.11) | per-thread userspace state, invalidated by a kernel reseed | follows the kernel |
| OpenSSL `RAND_bytes` | OpenSSL's own DRBG in process memory | reseeds itself on its own schedule, or after a *process* fork, which it detects by comparing `getpid()` |
| A PRNG seeded once (`srandom(seed)` at startup) | process memory | nothing, unless the program reseeds |
| A secret derived before the snapshot | process memory | nothing can retract it |

A VM clone changes **no** process ID inside the guest. So mechanisms that detect a process fork by its PID (OpenSSL's, for example) cannot see a VM clone. This is why the problem is not solved by the kernel alone.

### 4.3 The threat model

This is a hygiene property, not an attack the project mounts. The adversary is any client that talks to two clones and compares what they emit: two identical nonces, ticket keys or session IDs from what should be independent machines.

---

# Part II — The system

## 5. Architecture overview

### 5.1 The parts

```
 ┌──────────────────────── host ─────────────────────────────────────────────────────┐
 │                                                                                    │
 │   control plane / harness            tinyvmm process (one per VM)                  │
 │   (scripts/forksafety.sh,     ┌──────────────────────────────────────────────┐     │
 │    bench/*.sh, tests)         │ vCPU thread: KVM_RUN loop, exit dispatch     │     │
 │        ▲     │                │ stdin thread: host stdin → guest UART        │     │
 │        │     │ console        │ watchdog thread: deadline / timed snapshot   │     │
 │  ready │     │ (stdin)        │ barrier thread: readiness barrier clock      │     │
 │  line  │     ▼                └───────────────┬──────────────────────────────┘     │
 │  (--ready-fd)                                 │ ioctls                             │
 │                                       ┌───────▼────────┐                           │
 │                                       │  KVM (kernel)  │ in-kernel PIC, IOAPIC,    │
 │                                       └───────┬────────┘ LAPIC, PIT               │
 │   snapshot file ─── mmap MAP_PRIVATE ─────────┤                                    │
 │   (header + sections + RAM image)             │ guest mode                         │
 │                              ┌────────────────▼───────────────────────────────┐   │
 │                              │ guest: Linux 5.10.245 + initramfs              │   │
 │                              │  /init → BusyBox shell                         │   │
 │                              │  genid-agent  (watcher 1: kernel reseed)       │   │
 │                              │  ticketd      (watcher: async consumer)        │   │
 │                              │  vmdemo / e3probe (+ LD_PRELOAD shim)          │   │
 │                              │       │ MMIO 0xd0000000   │ port 0x0f40        │   │
 │                              └───────┼───────────────────┼────────────────────┘   │
 │                                      ▼ generation, UUID  ▼ register / acknowledge  │
 └────────────────────────────────────────────────────────────────────────────────────┘
```

- **tinyvmm** creates the VM, boots Linux or restores a snapshot, runs the vCPU, emulates the few devices, and owns the readiness barrier.
- **The generation-ID device** is one read-only page of guest-physical memory at `0xd000_0000`. It holds a generation counter (1 at boot, +1 on every restore) and a 128-bit UUID that is fresh host randomness on every restore.
- **The barrier port** is I/O port `0x0f40`. Watchers register on it and acknowledge generations through it.
- **Watchers** are guest programs that hold generation-dependent state. `genid-agent` reseeds the kernel pool; `ticketd` stands in for a server with a session-ticket key.
- **The ready line** is the clone's externally visible "ready" signal: a line of text the VMM writes to a file descriptor the control plane passed in (`--ready-fd`).

### 5.2 One request through the system: a clone becoming ready

1. The control plane runs `tinyvmm --restore snap --barrier strict --ready-fd 3`.
2. tinyvmm maps the snapshot's RAM copy-on-write, installs the CPU and device state, and sets the generation to the snapshot's generation + 1 with a fresh UUID.
3. The barrier arms. The watchers registered in the snapshot each owe an acknowledgement.
4. The vCPU runs. Each watcher's poll loop wakes (every 10 ms by default), reads the generation register (one MMIO exit), sees it changed, refreshes its state, and writes an acknowledgement to port `0x0f40` (one port exit).
5. When the last watcher has acknowledged, the barrier thread writes `ready generation=2 mode=strict release=all-acknowledged ...` to the ready descriptor.
6. Only then does the control plane route traffic to the clone.

With `--barrier off`, step 5 happens at step 3, which is today's behaviour everywhere.

### 5.3 Crates

tinyvmm is a Rust workspace. Crate boundaries are deliberate: `unsafe` code is confined to `vmm-core`, and every pure state machine lives in a crate with no KVM dependency so it can be unit-tested without a VM.

```
                 ┌───────────── vmm-core ─────────────┐   KVM, unsafe, the binary
                 │  vm, boot, memory, pc, irq,         │
                 │  vmstate, barrier, diagnostic,      │
                 │  bin/tinyvmm.rs                     │
                 └───┬──────────────┬──────────────┬───┘
                     ▼              ▼              ▼
                 devices         snapshot        genid
           (UART model,      (file format,    (Generation, Registry,
            genid page,       sections, CRC;   Barrier state machine,
            barrier wire      no KVM, no       GENID state encoding;
            format; pure)     unsafe)          pure)
```

`crates/uffd-restore` exists as an empty placeholder for future lazy-restore work (M4).

## 6. Repository map

| Path | What it is |
|---|---|
| `crates/vmm-core/src/vm.rs` | VM and vCPU creation, PC platform setup (CPUID, LAPIC, FPU, MSR), the run loop, the watchdog |
| `crates/vmm-core/src/boot.rs` | the Linux 64-bit boot protocol: ELF loading, initrd, command line, zero page, e820, page tables, GDT/IDT, entry registers |
| `crates/vmm-core/src/memory.rs` | guest RAM: anonymous `mmap`, or a snapshot file mapped `MAP_PRIVATE` |
| `crates/vmm-core/src/pc.rs` | the PC I/O bus: COM1, the i8042 reset line, the genid page, the barrier port, the snapshot marker watcher |
| `crates/vmm-core/src/irq.rs` | interrupt lines over `KVM_IRQFD` |
| `crates/vmm-core/src/vmstate.rs` | snapshot capture and restore of all KVM state |
| `crates/vmm-core/src/barrier.rs` | the barrier thread: drives `genid::Barrier` with a real clock, writes ready lines |
| `crates/vmm-core/src/diagnostic.rs` | the failure dump (exit reason, registers, stack) |
| `crates/vmm-core/src/bin/tinyvmm.rs` | the command-line program |
| `crates/vmm-core/src/m0.rs`, `bin/m0.rs` | the M0 skeleton (real-mode payload) |
| `crates/devices/src/serial.rs` | 16550A UART model |
| `crates/devices/src/genid.rs` | generation-ID register page and barrier-port wire format |
| `crates/snapshot/src/lib.rs` | snapshot file format v1 |
| `crates/genid/src/lib.rs` | `Generation`, `DeviceState` (the `GENID` snapshot section) |
| `crates/genid/src/barrier.rs` | watcher `Registry` and the `Barrier` state machine |
| `guest/initramfs/` | `files.list` (archive contents), `/init`, `snapshot-now` |
| `guest/agent/genid_agent.c` | the guest agent (kernel reseed, watcher 1) |
| `guest/shim/genid_shim.c` | the `LD_PRELOAD` reseed shim |
| `guest/demo/` | `forkdemo` (host fork demo), `vmdemo` (in-VM demo), `ticketd` (async consumer), `workload.h` |
| `guest/e3/e3probe.c` | the E3 consumer probe |
| `guest/include/` | `genid.h` (record layout), `genid_mmio.h` (device discovery and reads), `genid_barrier.h` (barrier port) |
| `guest/tools/mkcpio.py`, `guest/Makefile` | building the initramfs |
| `scripts/` | `fetch-guest.sh`, `run-guest.sh`, `clone-fleet.sh`, `forksafety.sh`, `probe-env.sh`, `lib/guest.sh` |
| `bench/` | E3 and E4 harnesses, summarizers, plotting, `run-all.sh`, `results/` |
| `crates/*/tests/` | integration tests, including the VM tests that drive the real binary |

## 7. Creating a virtual machine

`Vm::with_config` (`vm.rs`) builds a VM in this order. Each step has a reason, and several have to come in this order because KVM enforces it.

| # | Call | Why |
|---|---|---|
| 1 | `open("/dev/kvm")` | The KVM system descriptor. Must be openable without `sudo` (the user is in the `kvm` group); no test may need root. |
| 2 | `KVM_GET_API_VERSION` must return 12 | api.rst: "the only supported version is 12". Anything else and every later ioctl is suspect. |
| 3 | `KVM_CREATE_VM` | The VM descriptor. |
| 4 | `KVM_SET_TSS_ADDR(0xfffbd000)`, `KVM_SET_IDENTITY_MAP_ADDR(0xfffbc000)` | Intel-specific pages KVM uses to emulate real mode on CPUs without "unrestricted guest". Placed just below 4 GiB, where KVM itself defaults, clear of RAM. Must precede vCPU creation. |
| 5 | `KVM_CREATE_IRQCHIP` (PC platform) | In-kernel PIC, IOAPIC and LAPIC. KVM refuses this once a vCPU exists. |
| 6 | `KVM_CREATE_PIT2` with `KVM_PIT_SPEAKER_DUMMY` (PC platform) | In-kernel 8254 timer on interrupt 0. The flag also answers port `0x61` (speaker gate), which Linux reads while calibrating. |
| 7 | `mmap` + `KVM_SET_USER_MEMORY_REGION` (slot 0) | Guest RAM. A PC VM's RAM must end below `0xd000_0000` (the MMIO gap) or the device page would be swallowed by RAM. |
| 8 | `KVM_CREATE_VCPU(0)` | Exactly one vCPU (constraint C1). |
| 9 | per-vCPU setup (PC platform), below | CPUID, LAPIC wiring, FPU, one MSR. |

**Per-vCPU setup** (`setup_pc_vcpu`):

- **CPUID** (`KVM_SET_CPUID2`): what the guest is told about the CPU. tinyvmm passes through what KVM supports (`KVM_GET_SUPPORTED_CPUID`), fixing the APIC ID fields to 0 (leaf 1 EBX bits 31:24; leaves 0xB and 0x1F EDX). Without a CPUID table KVM reports no features at all and Linux refuses to boot in long mode.
- **LAPIC "virtual wire"**: LVT LINT0 = ExtINT and LINT1 = NMI (SDM Vol. 3A §11.5.1). This routes the legacy PIC's interrupts (the timer above all) to the CPU, as PC firmware does.
- **FPU**: x87 control word `0x37F` and MXCSR `0x1F80`, the architectural reset values.
- **`IA32_MISC_ENABLE` (MSR `0x1A0`) bit 0, Fast-Strings Enable.** Firmware normally sets it; without it Linux boot hung. See §18.1. This is the one MSR whose absence broke the guest.

The **bare platform** (M0) skips steps 5, 6 and 9: a hand-written real-mode payload needs no interrupt controller, and without an in-kernel LAPIC, `HLT` exits to userspace, which is how M0 ends.

## 8. The Linux boot path

`Vm::setup_linux_boot` (`vm.rs`, implemented in `boot.rs`) does everything a bootloader would. Every constant is cited to `boot.rst`, the Intel SDM, or Firecracker's layout (`arch/src/x86_64/layout.rs`, used so the layout can be compared with a known-good VMM).

### 8.1 Guest physical memory map

```
0x0000_0000 ┌──────────────────────────┐
            │ real-mode IVT, BDA        │  untouched
0x0000_0500 │ GDT (5 entries, 40 bytes) │
0x0000_0530 │ IDT (one null entry)      │
0x0000_7000 │ zero page (boot_params)   │  4 KiB
0x0000_8ff0 │ initial stack pointer     │  grows down
0x0000_9000 │ PML4                      │  ┐
0x0000_a000 │ PDPT                      │  ├ identity map of the first 1 GiB
0x0000_b000 │ PD (512 × 2 MiB pages)    │  ┘
0x0002_0000 │ kernel command line       │  ≤ 2048 bytes
0x0009_fc00 ├──────────────────────────┤  end of low RAM in the e820 map
            │ EBDA / VGA / BIOS (hole)  │
0x0010_0000 ├──────────────────────────┤  high RAM
0x0100_0000 │ kernel (vmlinux PT_LOADs) │  at the ELF's physical addresses
            │ ...                       │
  top − n   │ initramfs (page-aligned)  │  as high as it fits
  RAM end   ├──────────────────────────┤
            │ (no RAM)                  │
0xd000_0000 │ generation-ID page        │  MMIO, emulated by tinyvmm
0xfec0_0000 │ IOAPIC                    │  in-kernel
0xfee0_0000 │ LAPIC                     │  in-kernel
0xfffb_c000 │ KVM identity-map page     │
0xfffb_d000 │ KVM TSS (3 pages)         │
0x1_0000_0000 (4 GiB)
```

### 8.2 Step by step

1. **Load the kernel ELF** (`load_elf`). Check the ELF magic, 64-bit, little-endian, `ET_EXEC`, `EM_X86_64`. Copy every `PT_LOAD` segment to its physical address (`p_paddr`) and zero its BSS. Refuse anything below 1 MiB or past the end of RAM. The ELF entry point (`0x100_0000` for the pinned kernel) becomes `RIP`.
2. **Place the initramfs** (`load_initrd`): at the top of RAM, page-aligned, and never overlapping the kernel.
3. **Write the command line** at `0x20000`, NUL-terminated, checked against `COMMAND_LINE_SIZE` (2048). The default is `console=ttyS0 reboot=k panic=1 pci=off nomodules i8042.noaux i8042.nomux i8042.nopnp i8042.dumbkbd`. `console=ttyS0` sends kernel messages to the emulated serial port; `reboot=k` makes `reboot` use the keyboard-controller reset (§10.2); `panic=1` reboots a second after a panic; `pci=off` because there is no PCI bus; the `i8042.*` options stop the keyboard driver probing hardware that isn't there. tinyvmm appends `tinyvmm.genid=0xd0000000 tinyvmm.barrier=0xf40` to announce its two devices (§12.3).
4. **Fill the zero page** (`write_boot_params`) at `0x7000`: `boot_flag = 0xAA55`, `header = "HdrS"`, `type_of_loader = 0xFF` ("undefined loader"), the command line pointer and size, the ramdisk address and size, the kernel alignment (16 MiB), and the **e820 map**: two RAM entries, `[0, 0x9fc00)` and `[1 MiB, end of RAM)`. Every field offset was checked with `offsetof()` against the kernel's own `asm/bootparam.h`, and the compile-time layout assertions catch overlaps (for example GDT versus IDT).
5. **Page tables** (`write_page_tables`): PML4[0] → PDPT, PDPT[0] → PD, and PD's 512 entries each map one 2 MiB page with Present | Writable | Page-Size, identity-mapping guest-physical 0-1 GiB. The kernel builds its own tables almost immediately; these only need to cover what the entry code touches.
6. **GDT and IDT** (`write_gdt_idt`): five 8-byte descriptors at `0x500`: null, null, 64-bit code (`0x00af9b000000ffff`, selector `0x10`), data (`0x00cf93000000ffff`, selector `0x18`), and a 32-bit busy TSS (selector `0x20`). The TSS is never used by the kernel, but VMX refuses to enter a guest whose task register is not a busy TSS (SDM Vol. 3C §27.3.1.2). The IDT is a single null entry: interrupts are off until the kernel installs its own.
7. **Special registers** (`long_mode_sregs`, `KVM_SET_SREGS`): GDTR and IDTR; `CS` from the code descriptor and `DS/ES/FS/GS/SS` from the data descriptor; `TR` from the TSS; `CR3 = 0x9000`; `CR4 |= PAE`; `CR0 |= PE | PG`; `EFER |= LME | LMA`. The vCPU is now in 64-bit mode before it executes anything.
8. **General registers** (`boot_regs`, `KVM_SET_REGS`): `RIP` = entry, `RSP = RBP = 0x8ff0`, `RSI = 0x7000` (the zero page, as boot.rst requires), `RFLAGS = 0x2` (bit 1 is architecturally always 1).

The pinned guest kernel is Firecracker's CI build `vmlinux-5.10.245-no-acpi`, and the guest userspace is a static BusyBox 1.35.0. Both are downloaded and SHA-256-checked by `scripts/fetch-guest.sh` and are not committed.

## 9. The vCPU run loop and failure loudness

### 9.1 The loop

`Vm::run_with(policy, handler)` (`vm.rs`) is the heart of the VMM. Each iteration:

1. **Timed snapshot check.** If `policy.snapshot_at` has passed, return `SnapshotRequested`.
2. **Deadline check.** If `policy.deadline` has passed, capture a diagnostic and return `Error::Timeout`.
3. **Exit budget check** (`max_exits`, used by M0).
4. `KVM_RUN`. The guest runs.
5. **Dispatch the exit:**

| Exit | Action |
|---|---|
| `KVM_EXIT_IO` (in/out) | `handler.io_in` / `handler.io_out` (the PC bus) |
| `KVM_EXIT_MMIO` (read/write) | `handler.mmio_read` / `mmio_write`; an address no device claims aborts with the diagnostic |
| `KVM_EXIT_HLT` | stop (only on the bare platform; with an in-kernel LAPIC, KVM handles `HLT` itself) |
| `KVM_EXIT_INTR` / `EINTR` | a signal interrupted `KVM_RUN` (the watchdog's kick): go round |
| anything else (`SHUTDOWN` = triple fault, `FAIL_ENTRY`, ...) | abort with the diagnostic |

A handler can return `Stop(GuestReset)` (the guest asked to reboot) or `Stop(SnapshotRequested)` (the snapshot marker appeared on the console), which ends the loop cleanly.

### 9.2 The watchdog

With an in-kernel LAPIC, an idle Linux guest halts inside `KVM_RUN` and makes no exits at all, so a deadline checked only between exits would never fire. The **watchdog** is a thread that, once the deadline (or the timed-snapshot moment) passes, sends the vCPU thread a real-time signal (`SIGRTMIN`, with an empty handler and no `SA_RESTART`) every 20 ms until stopped. The signal makes `KVM_RUN` return `EINTR`, and the loop's checks act.

The watchdog waits with `park_timeout` and is woken (`unpark`) when dropped. An earlier version slept with `thread::sleep`, which made `run_with` block up to 20 ms on return. That delay sat between stopping the guest and reading its clock for a snapshot. See §18.4.

### 9.3 Failure loudness: the C5 diagnostic

The project's second rule is that **silent hangs are prohibited**. Every unhandled exit, every exceeded deadline and every exceeded exit budget produces a **C5 diagnostic** (SRS constraint C5, `diagnostic.rs`):

```
=== tinyvmm: unhandled VM exit (SRS C5 diagnostic) ===
  reason   KVM_EXIT_MMIO read at 0xd0001000 (4 bytes): no device there
  exits    17788 handled before this one
  RIP      0xffffffff818dd4ba
  CS       sel=0x0010 base=0x0000000000000000
  RSP / RFLAGS / RAX
  CR0      0x0000000080050033  [PE|MP|ET|WP|PG]
  CR2      ...                 [faulting linear address]
  CR3      ...                 [page table root]
  CR4      ...                 [PSE|PAE|PGE|OSXSAVE]
  EFER     0x0000000000000d01  [SCE|LME|LMA|NXE]
  stack at RSP (if at an exception entry: error code, RIP, CS, RFLAGS, RSP, SS):
           (six words, read through KVM_TRANSLATE)
```

Every blocking operation also has a timeout: guest runs (`--timeout`), every test (a per-guest wall-clock deadline that kills the process), every script wait (`WAIT_SECS`), and the barrier in strict mode (it reports "still waiting" every second).

## 10. Devices: the PC bus, the UART, interrupts

### 10.1 What is emulated where

| Address | Device | Emulated by |
|---|---|---|
| ports `0x20`/`0xA0` | 8259 PIC | KVM |
| ports `0x40`-`0x43`, `0x61` | 8254 PIT, speaker gate | KVM |
| ports `0x3F8`-`0x3FF` | COM1, 16550A UART | tinyvmm (`devices::serial`) |
| port `0x64` | i8042 command port: `0xFE` = reset CPU | tinyvmm (`pc.rs`) |
| port `0x0F40` | readiness barrier | tinyvmm (`pc.rs`, `barrier.rs`) |
| any other port | reads as `0xFF`, writes ignored (an empty ISA bus); `TINYVMM_TRACE_IO=1` logs them | tinyvmm |
| MMIO `0xD000_0000`, 4 KiB | generation-ID page | tinyvmm (`devices::genid`) |
| MMIO `0xFEC0_0000`, `0xFEE0_0000` | IOAPIC, LAPIC | KVM |
| any other MMIO hole | abort with the C5 diagnostic | — |

A traced boot of the guest touches only three unemulated ports (`0x60`, `0x64`, `0x87`), which is why `0x0F40` is safe for the barrier: nothing the kernel does can be mistaken for a watcher.

### 10.2 The UART (COM1)

`devices::serial::Serial` is a pure state machine modelling a 16550A: registers `DATA` (with the `DLAB` divisor latch), `IER`, `IIR`/`FCR`, `LCR`, `MCR`, `LSR`, `MSR`, `SCR`, a 64-byte receive buffer, and the two interrupt conditions Linux uses: received data (`RDI`) and transmitter empty (`THRE`). Simplifications that a guest cannot see: transmission is instantaneous (so `LSR` always reports the transmitter empty), and baud rate, parity and modem-status interrupts have no effect. **Loopback mode** returns the right modem-status bits, because Linux's 8250 driver probes the chip with it (`autoconfig()` requires `MSR & 0xF0 == 0x90`).

Output goes to the VMM's stdout, through a **marker watcher** (`MarkerWatch`) that raises a flag when the guest prints the snapshot marker (§11.6). Input comes from a host thread that copies stdin into the receive buffer, waiting rather than dropping bytes when it is full.

The UART raises interrupt line 4 through an **irqfd** (`irq.rs`): an `eventfd` registered with `KVM_IRQFD` (ioctl `0x4020AE76`, checked against `linux/kvm.h`), so either the vCPU thread or the stdin thread can raise it.

### 10.3 Reset

With `reboot=k`, Linux restarts by writing `0xFE` to port `0x64`. On a PC that pulses the CPU's reset line; tinyvmm treats it as "the guest asked to stop" and exits with status 0. `panic=1` uses the same path one second after a kernel panic, so a panic is visible in the console log rather than a hang.

## 11. Snapshot, restore and clone

### 11.1 What a snapshot contains

| Section | Source | Contents |
|---|---|---|
| `VMCONFIG` | tinyvmm | RAM base, RAM size, platform |
| `REGS` | `KVM_GET_REGS` | general-purpose registers, `RIP`, `RFLAGS` |
| `SREGS` | `KVM_GET_SREGS` | segment registers, `CR0`-`CR4`, `EFER`, APIC base, descriptor tables |
| `XSAVE`, `XCRS` | `KVM_GET_XSAVE`, `KVM_GET_XCRS` | FPU/SSE/AVX state (4 KiB; capture refuses guests with larger XSAVE state) |
| `MSRS` | `KVM_GET_MSRS` | every MSR KVM lists as saveable (`KVM_GET_MSR_INDEX_LIST`; 90 on this host), including the TSC |
| `LAPIC` | `KVM_GET_LAPIC` | the local APIC's registers |
| `EVENTS` | `KVM_GET_VCPU_EVENTS` | pending exceptions, interrupts, NMIs |
| `CPUID` | `KVM_GET_CPUID2` | the CPUID table the guest saw |
| `MPSTATE` | `KVM_GET_MP_STATE` | running or halted |
| `DEBUGREG` | `KVM_GET_DEBUGREGS` | debug registers |
| `PICMSTR`, `PICSLAVE`, `IOAPIC` | `KVM_GET_IRQCHIP` | the in-kernel interrupt controllers |
| `PIT2` | `KVM_GET_PIT2` | the in-kernel timer (channel 0 adjusted, §11.4) |
| `CLOCK` | `KVM_GET_CLOCK` | the KVM clock |
| `UART` | tinyvmm | UART registers and queued input |
| `GENID` | tinyvmm | generation, UUID and the watcher registry |
| RAM image | guest memory | all of guest RAM |

KVM structures are stored as their raw bytes. They are the kernel's stable userspace ABI, and their sizes are asserted at compile time against `sizeof` measured from this host's `linux/kvm.h` (for example `kvm_regs` 144 bytes, `kvm_sregs` 312, `kvm_irqchip` 520). A section of the wrong length is refused on restore. This ties format v1 to x86-64 and the pinned `kvm-bindings`, which is all it promises.

### 11.2 The file format (version 1)

All integers are little-endian (`crates/snapshot/src/lib.rs`):

```
offset  size   field
0x00    8      magic "TVMMSNAP"
0x08    4      format version (1)
0x0c    4      metadata length (header + section table + section data)
0x10    8      RAM offset in the file (page-aligned)
0x18    8      RAM size (page-aligned)
0x20    4      section count
0x24    4      CRC-32 of bytes [0, metadata length) with this field zeroed
0x28    16·n   section table: tag (8 bytes, ASCII), data offset (u32), data length (u32)
...            section data
...            zero padding to the RAM offset
RAM            the guest RAM image; all-zero pages are holes (sparse file)
```

- **Page-aligned RAM** lets a clone `mmap` it straight from the file.
- **Sparse zero pages**: a 256 MiB guest produces a file of 256 MiB apparent size but about 35-37 MB on disk (M3 measurement).
- **CRC-32** (the zlib/IEEE polynomial) covers the metadata; a unit test flips every bit of a sample metadata block and checks each flip is detected. RAM is not checksummed: doing so would turn every restore time into a checksum time.
- **Atomic write**: the file is written as `PATH.tmp` and renamed, so a crash never leaves a truncated snapshot under the real name.
- Device sections are versioned individually: `UART` is version 1; `GENID` is version 2 (adds the registry), and version 1 (M6) still decodes, with no watchers.

### 11.3 Taking a snapshot

A snapshot is taken only when the vCPU is **outside** `KVM_RUN`: after an exit or a watchdog kick. Then:

1. **Complete the pending exit.** For I/O and MMIO exits, KVM's guest state is consistent only after userspace re-enters `KVM_RUN` (api.rst, `kvm_run`). tinyvmm sets `immediate_exit = 1` and calls `KVM_RUN`: KVM finishes the pending instruction and returns `EINTR` without running the guest.
2. **Read every state** in §11.1.
3. **Adjust PIT channel 0** (§11.4).
4. **Write the file** with the device sections the caller supplies (`UART`, `GENID`).

Two triggers stop the vCPU for a snapshot (with `--snapshot PATH`):

- the guest prints a **console marker** (`TINYVMM:SNAPSHOT-NOW`, printed by `/bin/snapshot-now`), for interactive use and the tests;
- the host chooses the moment: **`--snapshot-at MS`**, through the watchdog, unrelated to anything the guest is doing (used by E4, §17.2).

### 11.4 Restoring

`Vm::restore_snapshot` (`vmstate.rs`):

1. Read and verify the metadata (magic, version, CRC, section bounds, file long enough for its RAM).
2. **Decode every section first**, so a bad section fails before any KVM resource exists.
3. **Map RAM** from the file with `MAP_PRIVATE` (copy-on-write) and create the VM around it (which creates the in-kernel irqchip and PIT, and the vCPU). No per-vCPU boot setup runs: the saved state replaces it.
4. **VM-wide state:** the three irqchips; the clock, with flags cleared (below).
5. **vCPU state, in SRS FR-4.5 order:** CPUID first (KVM derives what XSAVE features and MSRs are valid from it), then SREGS, REGS, XSAVE, XCRS, MSRs, LAPIC, then the TSC-deadline MSR again (KVM ignores it unless the LAPIC timer is already in TSC-deadline mode), debug registers, MP state, events.
6. **PIT last.** `KVM_SET_PIT2` starts channel 0's countdown at the moment of the call, so arming it as the final step keeps the rest of the restore out of the guest's next timer interval.

Then the caller restores the UART, computes the new generation, arms the barrier, and runs.

**Two clock subtleties**, both found by measurement:

- **The PIT.** `KVM_SET_PIT2` restarts a one-shot timer with its *full* saved count; KVM keeps channel 0's remaining time in an internal timer and does not report it (`count_load_time` is never updated for channel 0; `arch/x86/kvm/i8254.c`). The pinned guest uses the PIT in one-shot mode as its timer interrupt source, so a clone's first timer interrupt used to come a full programmed count after restore, up to 55 ms. tinyvmm now saves a count of 1 for a one-shot channel 0: the clone takes one immediate timer interrupt and the guest kernel programs its true next event from its own timer queue (`pit_channel0_restore_count`).
- **The KVM clock.** `KVM_GET_CLOCK` reports flags that would make `KVM_SET_CLOCK` advance the clock by the real time elapsed since the snapshot. tinyvmm clears them, so a clone resumes exactly where the snapshot stopped, however long the file sat on disk. (The pinned guest keeps time with the TSC rather than the KVM clock; the TSC is restored through the MSRs, and the M3 test checks that the guest clock resumes at the snapshot point and keeps pace with the host's.)

### 11.5 Clones

A clone is simply `tinyvmm --restore snap` run N times, concurrently: N independent processes, each with its RAM mapped copy-on-write from the same file. The M3 measurement: 8 clones of a 256 MiB guest used 165 MiB of RSS but 22.7 MiB of PSS in total (PSS divides shared pages between the processes sharing them), and restore took 2-7 ms. The file is never written; the M3 test checks its SHA-256 before and after.

### 11.6 Snapshot of a clone

A restored VM can be snapshotted again (`--restore A --snapshot B`). Its generation keeps counting (a clone of a clone is generation 3), and a clone's registry carries over.

## 12. The generation-ID device and the guest agent

### 12.1 Generations

A **generation** (`crates/genid`) names one copy of a VM's memory: 1 at boot, and the snapshot's generation + 1 on every restore, with a fresh 16-byte **UUID** read from the host's `/dev/urandom` (the same generator as `getrandom(2)`). Concurrent clones of one snapshot share a generation number (they are all one step from the same parent) but never a UUID (128 random bits). The counter tells a reader *that* its memory was duplicated; the UUID gives each copy *different* fresh entropy. The counter refuses to wrap past 2³²−1, since a wrap could let a reader see an old value again and miss a duplication.

### 12.2 The register page

One read-only 4 KiB page at guest-physical `0xD000_0000` (`devices::genid`, guest side `guest/include/genid.h`):

```
offset  size  field
0x00    4     magic 0x49475654 ("TVGI" little-endian)
0x04    4     generation counter
0x08    16    generation UUID
0x18          rest of the page reads as zero; writes are ignored
```

Any access size reads the same bytes. The record changes only between a snapshot and a restore, when no vCPU runs, so a reader can never see a torn update. Each read of the page is one MMIO exit (a few microseconds).

### 12.3 Discovery: why the kernel command line

Guest code finds the device through `tinyvmm.genid=0xd0000000` on the kernel command line (`/proc/cmdline`), the way virtio-MMIO devices are announced, and maps the page from `/dev/mem`. **Nothing maps physical memory unless that parameter is present.** This matters because the same shim also runs on a plain host (M6L): on real hardware, physical `0xD000_0000` can be a PCI device, and reading its registers could have side effects. The barrier port is announced the same way (`tinyvmm.barrier=0xf40`). The guest kernel allows the `/dev/mem` mapping because `CONFIG_STRICT_DEVMEM` permits non-RAM addresses and `CONFIG_IO_STRICT_DEVMEM` is off. Reads use aligned 32-bit volatile loads, the access every MMIO emulator supports.

### 12.4 The guest agent (`genid-agent`)

A static program started in the guest (`genid-agent &`). It polls the generation register every 10 ms (`-i POLL_MS`). There is no interrupt to wait on: that would need a guest kernel driver, and the project keeps everything out of the guest kernel (SRS C3). On a change it reseeds the kernel's random pool from the new UUID:

1. write the UUID to `/dev/urandom` (mixes it in, no entropy credit);
2. `RNDADDENTROPY` on `/dev/random`, crediting 128 bits;
3. `RNDRESEEDCRNG`, forcing the CRNG to reseed now rather than at its next scheduled reseed.

This is the recipe Firecracker's documentation recommends for guests without a VMGenID driver (`docs/snapshotting/random-for-clones.md`); it is not a contribution of this project. Step 3 is what matters: E3 showed that an agent which skips it leaves `getrandom()` identical across clones (§17.1). A guest kernel's own `vmgenid` driver (Linux ≥ 5.18) would do this when notified through ACPI or a device tree; the pinned 5.10 guest has neither that driver nor ACPI (`CONFIG_ACPI` is off), so the agent drives every kernel reseed (SRS C2).

If the kernel's CRNG is not yet initialized (possible on a guest without RDRAND/RDSEED snapshotted early in boot), `RNDRESEEDCRNG` fails with `ENODATA`. The agent then marks the reseed **deferred** and retries every poll until it succeeds; the UUID it already credited helps the initialization complete. "Reseeded" is logged, and acknowledged to the barrier, only once true.

The agent is also **watcher 1** of the barrier: it registers at start and acknowledges each generation only after a successful kernel reseed, so a clone's "ready" implies a reseeded kernel CRNG.

### 12.5 The reseed shim (`libgenidshim.so`)

Loaded with `LD_PRELOAD`, it interposes glibc's `random`, `rand`, `srandom` and `srand`. Before every draw it reads the generation (one MMIO exit). If the generation has changed since the process last seeded, its memory must have been duplicated, so it reseeds the PRNG from the device's UUID before letting the call through. It never uses the process ID, because a VM clone changes none. Simplification: `srandom()` takes a 32-bit seed, so the 128-bit UUID is folded (FNV-1a) to 32 bits; enough for clones to diverge, which is what the experiments measure. On a plain host (M6L) the same shim reads the record from file descriptor 100 instead, where the fork harness installs it.

### 12.6 The demonstrators

- **`forkdemo`** (M6L, host): seeds a PRNG, derives a "secret", forks N children, each prints random bytes, a UUID and a nonce.
- **`vmdemo`** (M6, guest): the same workload (`workload.h`), in two phases: it seeds and derives its secret before the snapshot, then after each restore serves one request per line written to its FIFO. It is dynamically linked so the shim can attach (SRS v1.2).
- **`ticketd`** (M7, guest): the asynchronous consumer (§13.6).
- **`e3probe`** (E3, guest): every consumer class of the E3 table in one process (§17.1).

## 13. The readiness barrier

### 13.1 What it is for

A shim that checks the generation on *every* call is safe from the instant a clone resumes; it needs no barrier. The barrier matters for consumers that **react asynchronously**: they hold generation-dependent state (a session-ticket key, a pool of pre-generated nonces, a connection cache, the kernel CRNG until the agent's reseed lands) and refresh it *after* noticing the change. Between resume and the end of that refresh they serve stale, clone-identical values. The barrier withholds the clone's ready signal until every such consumer has said "refreshed for generation G". The control plane routes no traffic before ready, so no request sees stale state.

What the barrier withholds is the **signal**, not traffic. A request sent before the ready line still reaches the guest and can still see stale state; keeping traffic away until ready is the control plane's job. This is the model of Brooker et al.'s SysGenId: control planes "want to confirm that all application code has detected and reacted to the new SysGenId before sending an invoke."

### 13.2 The protocol

One 32-bit I/O port, `0x0F40` (`devices::genid` and `guest/include/genid_barrier.h`):

| Guest instruction | Meaning | Result |
|---|---|---|
| `inl(0x0F40)` | register as a watcher | the new watcher id (1-255), or 0 if the registry is full |
| `outl((id << 24) \| (G & 0xFFFFFF), 0x0F40)` | acknowledge generation G | VMM records it |
| `outl(id << 24, 0x0F40)` | deregister (generation 0 is never issued) | watcher removed |

- **Registration in one instruction:** the id comes back in the same `IN`, so no second step can race.
- **Atomic messages:** a single 32-bit `OUT` cannot interleave with another process's.
- **24-bit generations:** the id takes the top 8 bits; the VMM compares the low 24 bits of the current generation, so a mismatch needs 2²⁴ restores in one lineage.
- Guest processes gain port access with `ioperm(0x0F40, 4, 1)` (root).

### 13.3 The registry and its lifecycle

The **registry** maps watcher id → the last generation that watcher acknowledged. It lives in the VMM and is saved in the snapshot's `GENID` section:

- A watcher that registers **starts acknowledged** at the current generation (it read the current state as it started), so a late registrant never holds a barrier back.
- On **restore**, the new generation is G+1, and every watcher in the snapshot still holds G: each owes an acknowledgement.
- **Deregistration** (from an `atexit` handler; `ticketd` also exits through it on `SIGTERM`) frees the id; the lowest free id is reused.
- A watcher that **dies without deregistering** blocks a strict barrier. That is reported, not hidden: strict mode logs `still waiting for watchers [ids] after N s` every second.

### 13.4 The state machine

`genid::Barrier` (`crates/genid/src/barrier.rs`) is a pure function of the registry, the acknowledgements, the mode and the time, which is passed in as an offset from the moment of resume. It reads no clock, so every decision is deterministic and unit-tested without a VM (SRS NFR-3).

**Modes** (`--barrier`):

| Mode | Ready is released... |
|---|---|
| `off` | at resume (time 0). The baseline: what every VMM does today. |
| `strict` | once every watcher registered at resume has acknowledged the current generation. Never times out by itself (the VMM's own `--timeout` still bounds the run). |
| `timeout:MS` | when every watcher has acknowledged, or MS after resume, whichever comes first. |

**Events** the machine emits (times are offsets from resume):

- `Ready { at, release, watchers, pending }`, where `release` is `Disabled`, `AllAcknowledged` or `TimedOut { missing }`;
- `AllAcknowledged { at, ready_at, unsafe_window }`, with **`unsafe_window = max(0, last acknowledgement − ready)`**;
- `StillWaiting { at, missing }` once a second in strict mode.

The **residual unsafe window** (SRS §1.4) is the time a clone is reachable (ready) but not yet unique (not every watcher has acknowledged). It is zero by construction in strict mode. It is reported as a **lower bound** on exposure: the exposure that really matters ends when the last stale derived value is overwritten, which cannot be observed from outside.

```
                 arm (resume, t=0)
                        │
        ┌───────────────┼───────────────────────┐
     mode=off       mode=strict            mode=timeout:T
        │               │                       │
   Ready(t=0)    wait: all acked? ──yes──▶ Ready(t)   wait: all acked or t ≥ T
        │               │ no, each 1 s                │
        │        StillWaiting                  Ready(t, AllAcknowledged | TimedOut{missing})
        ▼               ▼                             ▼
   (later) last ack ──▶ AllAcknowledged{window = last_ack − ready}
```

### 13.5 The runtime

`vmm_core::barrier` supplies time and concurrency:

- The **vCPU thread** handles the port and calls `register` / `acknowledge` / `deregister`. Registration must answer within the same `IN`, so the state sits behind a mutex the vCPU thread takes directly.
- A **barrier thread** waits on a condition variable until the next deadline or the next acknowledgement, polls the state machine, and writes the events. It is a separate thread because a timeout must fire even when the guest makes no exits.
- All times come from the host's monotonic clock, starting just before the restored vCPU first runs. No guest timestamp is trusted (SRS FR-7.5).

The **ready line** goes to `--ready-fd N` (a pipe or file the control plane opened), or to stderr. For example:

```
ready generation=2 mode=strict release=all-acknowledged resume_to_ready_us=502043 restore_us=2908 watchers=2 missing=
acknowledged generation=2 mode=strict resume_to_last_ack_us=501997 resume_to_ready_us=502043 unsafe_window_us=0
unacknowledged generation=2 mode=timeout:50 missing=2          (at exit, if a watcher never acknowledged)
```

The descriptor is checked before any restore work is done, so a misconfigured control plane fails fast.

### 13.6 The asynchronous consumer: `ticketd`

`ticketd` holds a 16-byte "session ticket key" and a pool of 64 pre-generated 16-byte nonces, and serves requests from them **without** re-checking the generation per request, as a real server does. A watcher thread polls the generation every 10 ms; on a change it rebuilds the key and pool from `getrandom()`, which takes `--refresh-ms` (default 200 ms, standing in for key generation and cache rebuilds), swaps them in, and only then acknowledges. Until then every clone serves the snapshot's key and nonces.

The order matters, and a mutation test proves it: a `ticketd` that acknowledges *before* refreshing makes the barrier release in about 4 ms with stale state still being served. A barrier is only as sound as its watchers' acknowledgements.

## 14. The guest: initramfs and programs

The initramfs (`guest/initramfs/files.list`, built by `guest/tools/mkcpio.py`, a deterministic `newc` writer that needs no root because it writes device nodes as archive entries) contains:

- `/dev/console` (character device 5:1; the kernel opens it for process 1 before `/init` runs);
- `/bin/busybox` (static, 1.35.0) and `/bin/sh`; `/init` installs BusyBox's applet links, mounts `proc`, `sysfs` and `devtmpfs`, prints `tinyvmm-init: userspace reached`, sets the prompt `tinyvmm:/# ` and `exec`s a shell on the serial console;
- `/bin/snapshot-now` (prints the snapshot marker, assembled at run time so the shell's echo of the typed command can never contain it);
- `/bin/genid-agent` (static), `/bin/ticketd` (static), `/bin/vmdemo` and `/bin/e3probe` (dynamic), `/lib/libgenidshim.so`;
- this host's glibc dynamic loader and `libc.so.6` (needed so the shim can attach to a dynamic program; host glibc 2.44, recorded in STATUS), and OpenSSL's `libcrypto.so.3` 3.6.5 with its libraries (zlib, zstd, brotli, `libm`) for E3's OpenSSL row. The archive is about 14.9 MB.

## 15. The `tinyvmm` command line

```
tinyvmm --kernel PATH [--initrd PATH] [--mem MIB] [--cmdline STR] [--no-hw-rng] [run options]
tinyvmm --restore SNAPSHOT [run options] [--barrier off|strict|timeout:MS] [--ready-fd N] [--genid-no-bump]

run options: [--timeout SECS] [--snapshot PATH [--snapshot-on MARKER | --snapshot-at MS]]
```

| Option | Meaning |
|---|---|
| `--kernel`, `--initrd`, `--cmdline` | boot a Linux guest (default 256 MiB RAM, at most 3328 MiB below the MMIO gap) |
| `--no-hw-rng` | hide RDRAND and RDSEED from the guest's CPUID (clones inherit it); reproduces a guest whose CRNG initializes late |
| `--timeout SECS` | wall-clock deadline; ends in the C5 diagnostic |
| `--snapshot PATH` | take a snapshot when triggered, then exit |
| `--snapshot-on MARKER` | trigger: the guest prints MARKER (default `TINYVMM:SNAPSHOT-NOW`) |
| `--snapshot-at MS` | trigger: MS milliseconds after the VM starts, chosen by the host |
| `--restore SNAPSHOT` | resume a snapshot; RAM is mapped copy-on-write |
| `--barrier MODE` | readiness barrier mode for the restored clone (default `off`) |
| `--ready-fd N` | where the ready lines go (must be open, not 0-2) |
| `--genid-no-bump` | **negative control only:** the clone keeps its parent's generation and UUID, to show that mitigations react to the generation signal and nothing else |

Exit status: 0 when the guest resets itself or a snapshot was written; 1 on any VMM error (with the C5 diagnostic); 2 on bad arguments.

Threads in one `tinyvmm` process: the **vCPU thread** (the run loop and every device handler), the **stdin thread**, the **watchdog** (only with a deadline or timed snapshot), and the **barrier thread**.

---

# Part III — Verification, results, lessons

## 16. Testing strategy

### 16.1 Rules

- **No test needs `sudo`.** A privileged test would hang at a password prompt and look like a VM bug.
- **Every guest runs under two deadlines:** tinyvmm's own `--timeout` (ending in the C5 diagnostic) and the test harness's (killing the process). A stuck guest is a readable failure, never a hang.
- **Pure logic is tested without a VM:** the UART, the snapshot format, the barrier state machine, the generation encoding.
- **Every milestone ends with an acceptance test that drives the real binary** with the real guest, the way a user would.
- **Mutation checks:** after writing an acceptance test, each likely bug was introduced on purpose to confirm the test catches it.

### 16.2 Inventory (107 tests, all passing unprivileged)

| Where | Tests | Covers |
|---|---|---|
| `devices` (unit) | 20 | UART registers, interrupts, loopback, state encoding; genid page; barrier wire format |
| `genid` (unit) | 20 | generations, registry, every barrier mode and event, `GENID` encoding (v1 and v2) |
| `genid/tests/m6l_fork_safety.rs` | 5 | M6L: host fork demo, with and without the shim, negative control |
| `snapshot` (unit) | 10 | format round trips, every-bit-flip detection, truncation, sparse RAM |
| `vmm-core` (unit) | 35 | boot layout and descriptors, memory, PC bus, KVM state encoding, PIT restore, barrier runtime, watchdog drop latency |
| `vmm-core/tests/m0_acceptance.rs` | 5 | M0: port writes, halt, the C5 diagnostic on an unhandled exit |
| `m1_linux_boot.rs` | 1 | M1: boot to a shell over serial, a command, clean reboot |
| `m3_snapshot_clone.rs` | 2 | M3: mid-session restore with state intact; 4 concurrent isolated clones; file unchanged |
| `m6_fork_safety.rs` | 3 | M6: identical without mitigation, distinct with it; no-bump control; agent deferral without a hardware RNG |
| `m7_readiness_barrier.rs` | 4 | M7: strict, off, timeout, a silent watcher and an exited one |
| `e3_coverage.rs` | 2 | E3: the per-consumer coverage pattern |

### 16.3 Representative mutation checks

| Broken on purpose | Caught by |
|---|---|
| clone RAM mapped `MAP_SHARED` | M3 (clones collide; file modified) |
| PIT or irqchip state not restored | M3 (guest stalls; VMM deadline fires) |
| TSC not restored | M3 host-clock check (guest stalled ~4 s) |
| every clone given the parent's UUID | M6 |
| generation not bumped | M6 |
| shim reseeds from the PID | M6 (VM clones share PIDs) |
| agent treats `ENODATA` as fatal | M6 |
| strict treated as off | M7 |
| `ticketd` acknowledges before refreshing | M7 |
| registry not saved in the snapshot | M7 |
| agent skips `RNDRESEEDCRNG` | E3 |
| watchdog sleeps instead of parking | watchdog unit test |

Two defensive restore rules could not be exercised, because this guest never uses those paths (no LAPIC timer, no KVM clock): re-writing the TSC-deadline MSR after the LAPIC, and clearing the clock flags. They follow KVM's documented behaviour and are labelled as untested in the code.

### 16.4 Demos and scripts

- `./scripts/run-guest.sh` boots to an interactive shell; `--restore` resumes a snapshot.
- `./scripts/clone-fleet.sh N` restores N concurrent clones and reports RSS and PSS.
- `./scripts/forksafety.sh N` is the headline demo (§17.3); `--userspace` runs the M6L host version.
- `./bench/run-all.sh` regenerates every CSV and plot.

## 17. Experiments: E3 and E4

All raw data is CSV in `bench/results/`; summaries, tables and plots are generated from it by scripts, never typed by hand.

### 17.1 E3: what today's mitigations reach

Two clones per snapshot, a fresh snapshot each run, 10 runs per column. Every cell was unanimous over its 10 runs:

| Consumer | No mitigation | Kernel reseed (agent) | Kernel reseed + shim |
|---|---|---|---|
| `getrandom()` syscall | identical | distinct | distinct |
| `getrandom()` via vDSO | not applicable: the 5.10 guest's vDSO exports no getrandom (checked) | n/a | n/a |
| glibc `arc4random` | identical | distinct | distinct |
| OpenSSL `RAND_bytes` | identical | **identical** | **identical** |
| PRNG seeded once at startup | identical | identical | distinct |
| Secret derived before the snapshot | identical | identical | identical |

How to read it:

- **The kernel CRNG heals itself, eventually.** On this kernel (5.10.245, which carries the 5.18-era `random.c` design), output is deterministic between reseeds, and each read first reseeds if the seed is older than max(1 s, uptime/2) for the first two minutes of uptime, or 60 s after that. A reseed mixes in per-clone entropy, so clones diverge at their first reseed after restore even with no agent. E3 therefore forces a reseed just before each snapshot (`e3probe --crng-reseed`, part of the experiment) and reads at once: all 80 kernel reads fell inside the self-heal window, so the agent column's divergence is the agent's doing. At the kernel level, the agent shrinks a window of up to 60 s to one poll interval plus about 0.3 ms.
- **The forced reseed is what matters:** an agent that credits the UUID but skips `RNDRESEEDCRNG` leaves `getrandom()` identical.
- **OpenSSL stays identical under every mitigation built here.** OpenSSL 3's DRBG reseeds after a fork only when `getpid()` changes (`providers/implementations/rands/drbg.c`; `openssl_get_fork_id()` returns `getpid()`), and a VM clone changes no PID. Neither the kernel reseed nor this shim (which interposes only `random`/`rand`) reaches it. This is the clearest case for a consumer that must register as a barrier watcher.
- `arc4random` tracks `getrandom()` in every run (current glibc builds one over the other), so it is not an independent result.
- These match the SRS's prediction for every row.

### 17.2 E4: what the barrier costs

**Setup:** watchers {1, 2, 4, 8} (the agent plus k−1 `ticketd` instances with zero refresh time, so the measurement isolates the mechanism) × mode {strict, timeout 5 ms, off} × guest RAM {256, 128, 64} MiB; 10 runs each (360 restores); a fresh snapshot per run, taken by the host at a random moment (`--snapshot-at`, 4.0-5.0 s). All times are tinyvmm's, on the host's monotonic clock.

**Model:** each watcher notices the change at its next 10 ms poll, a uniform wait; the barrier waits for the last of k. The median of that maximum is 10·0.5^(1/k) ms (5.0, 7.1, 8.4, 9.2 ms), plus each watcher's handling time on the single vCPU.

**Results** (medians over the three RAM sizes):

| Watchers | Strict: delay to ready | Model | Off: residual unsafe window |
|---|---|---|---|
| 1 | 3.0-5.8 ms | 5.0 ms | 2.8-5.8 ms |
| 2 | 5.6-8.4 ms | 7.1 ms | 5.0-7.7 ms |
| 4 | 5.9-8.0 ms | 8.4 ms | 5.4-8.1 ms |
| 8 | 9.7-13.3 ms | 9.2 ms + handling | 9.7-13.1 ms |

- Restore (metadata + KVM state; RAM mapped, not copied) takes 2.2-3.4 ms at every RAM size, so the strict barrier costs about 1-5× the restore itself.
- The barrier releases a median of 8.5 µs after the last acknowledgement (at most 0.13 ms over the 120 strict runs); its cost is dominated by the poll interval.
- `timeout:5` fires in 3-7 of 10 runs with one watcher and in all 10 with eight, leaving median windows of 4.6-7.1 ms at eight watchers.
- With a realistic refresh time the refresh dominates: in the demo (500 ms refresh) the off-mode window is about 502 ms and strict releases about 502 ms after resume.

**How E4 reached valid numbers.** Three sweeps were discarded and two VMM bugs fixed (§18.3, §18.4), each found because the data disagreed with the model: snapshots taken at the same poll phase every time; snapshots tied to guest console output; a stale PIT count after restore; and snapshots that recorded the guest clock up to 20 ms in the future. After the fixes, a watcher's first wake after restore lands within 0.4 ms of its true due time in 9 of 10 instrumented runs.

### 17.3 The headline demo

`./scripts/forksafety.sh 4` boots a guest, starts the agent, two copies of `vmdemo` (plain and shimmed) and `ticketd` (500 ms refresh), snapshots it, and restores 4 clones with the barrier off, 4 with it strict, and 2 no-bump controls. Acting as the control plane, it sends each clone a request the moment it reports ready:

| | Result |
|---|---|
| plain `vmdemo` (no mitigation) | bytes, UUID, nonce identical in all 4 clones |
| shimmed `vmdemo` | all distinct |
| no-bump controls | shimmed output identical; agent never fires |
| agent | reseeds the kernel pool in every clone in about 0.3 ms |
| `ticketd`, barrier off | ready at resume; every clone serves the snapshot's key and nonce; unsafe window ≈ 502 ms |
| `ticketd`, barrier strict | ready ≈ 502 ms after resume; every clone serves a distinct, refreshed key; window 0 |
| secret derived before the snapshot | identical in every clone, in every mode |

## 18. Bugs found and what they teach

### 18.1 M1: the boot hang that was a missing MSR

The first boot printed messages up to `HugeTLB registered`, then hung. The evidence chain: watchdog samples showed the same `RIP` (the page-fault handler) with no exits; the exception frame from the C5 stack dump showed a faulting per-CPU read; a guest page-table walk found the direct map's top-level entry cleared; a host thread watching that word timed the write to about 64 ms; and a **hardware write watchpoint** (`KVM_SET_GUEST_DEBUG`) on it stopped the guest inside `memmove`, called from `printk`, with a length of about −1 MiB.

Cause: tinyvmm did not set `IA32_MISC_ENABLE` fast strings, which firmware sets. Linux then cleared the ERMS CPU feature, while host-passthrough CPUID still reported FSRM. 5.10's `__memmove` dropped its short-copy check because of FSRM but did not switch to `rep movsb`, which needs ERMS, so copies under 32 bytes underflowed their length. Fix: set the MSR. Lesson: with host CPUID passthrough, missing firmware state can make the guest believe contradictory things about its CPU.

### 18.2 M6: an agent that died on `ENODATA`

On a guest whose CRNG was not yet ready, `RNDRESEEDCRNG` returns `ENODATA`, and the agent exited. Found by the kernel-pool investigation, reproduced with `--no-hw-rng`, fixed with a deferred retry (§12.4), regression-tested.

### 18.3 E4: a stale timer after restore

`KVM_SET_PIT2` restarts a one-shot PIT with its full count, and KVM does not expose channel 0's remaining time. A clone's first timer interrupt came a full programmed count after restore. Fix in §11.4. Lesson: "restore all state" is not enough when the kernel's restore interface does not round-trip a timer's phase.

### 18.4 E4: snapshots that recorded the future

The watchdog's `Drop` joined a thread sleeping up to 20 ms, after the guest stopped and before the snapshot read its TSC, which keeps counting. Every snapshot taken with a deadline or a timed trigger saved a clock 0-20 ms ahead, and clones jumped forward, firing timers that were not yet due. Found by matching guest TSC values against host timestamps of the same events (offset by exactly 20.2 ms). Fix: park/unpark. Lesson: anything between "stop the vCPU" and "read the clock" is part of the snapshot's time.

### 18.5 Measurement lessons

E3 first showed agent-less clones' kernel output as *distinct*, which looked like the agent was unnecessary; the cause was the kernel's self-heal with a 1 s window at a 2.6 s-old snapshot. E4's first two sweeps measured the harness (same poll phase; guest-triggered snapshots). In every case the fix was to find the mechanism before changing the experiment, and to state the corrected method in `STATUS.md`.

## 19. Design decisions log

| Date | Decision | Alternatives | Why |
|---|---|---|---|
| Oct | Build a VMM, not extend QEMU/Firecracker | barrier as a layer over Firecracker (kept as fallback) | the contribution is monitor-side policy; owning the monitor makes it enforceable |
| 30 Oct | One contribution (S1); M2, M4, M5 future work | two contributions | prior art (REAP, FaaSnap) and schedule (SRS v1.1) |
| 30 Oct | No virtio; plain MMIO page and I/O port | virtio-MMIO devices | the device only exposes a counter and a UUID |
| 3 Nov | Snapshot format crate is pure; capture/restore in `vmm-core` | snapshot crate owns capture | `unsafe` confined to `vmm-core`; the format unit-testable without KVM |
| 3 Nov | One snapshot file: header page + page-aligned RAM | two files | a clone `mmap`s RAM straight from the file |
| 3 Nov | Console-marker snapshot trigger | host signal | deterministic and scriptable; `--snapshot-at` added 6 Nov for unbiased timing |
| 4 Nov | Host glibc copied into the initramfs; demonstrator dynamic | pinned musl toolchain; static with the shim linked in | an `LD_PRELOAD` shim cannot attach to a static binary (SRS v1.2) |
| 4 Nov | Generation state in `genid`, register page in `devices` | all in `devices` | CLAUDE.md layout |
| 4 Nov | Shim reads the device on every call | read a copy the agent publishes | no second unsafe window waiting on the agent |
| 4 Nov | Devices announced on the kernel command line | fixed address in guest code | guest code never touches physical memory on a plain host |
| 5 Nov | Barrier demo uses an asynchronous consumer (`ticketd`) | agent only | a per-call shim needs no barrier; async refresh is what the barrier protects |
| 5 Nov | Watchers self-register; registry saved in the snapshot | `--watchers N` | the snapshot itself records who owes an acknowledgement |
| 5 Nov | Ready signal is a line on `--ready-fd` | a Unix-socket API | same measurement, less code |
| 6 Nov | OpenSSL copied into the guest for E3 | omit the row | the SRS's E3 table includes `RAND_bytes` |
| 6 Nov | No reseed-on-demand mode in the agent | `genid-agent --reseed-now` | kept as future work; E3's forced reseed lives in `e3probe` |
| 6 Nov | One immediate PIT tick on restore | restore the remaining count | KVM does not expose channel 0's remaining time |

## 20. Limitations and future work

**Limitations of what was built and measured:**

- **One vCPU, one host, one guest kernel** (Linux 5.10.245). The vDSO `getrandom()` row of E3 is not applicable on this kernel, and the guest has neither ACPI nor a `vmgenid` driver.
- **Notification is by polling** (10 ms), which dominates the barrier's cost. Interrupt-driven notification needs a guest kernel driver.
- **Watchers must cooperate and acknowledge honestly.** A watcher that acknowledges before refreshing defeats the barrier; one that dies without deregistering stalls strict mode (reported, not silent).
- **No mechanism can retract a secret derived before the snapshot.** The barrier only orders refresh before traffic.
- **OpenSSL is not covered** by the mitigations built here; it would have to become a watcher.
- **Restore time excludes page-fault costs**: RAM is mapped, and pages are faulted in from the page cache as the clone touches them.
- **E4 has 10 runs per point** (the SRS minimum), so individual medians carry sampling noise; the comparison with the model is the robust result.
- **The guest's glibc and OpenSSL are this host's**, so they follow Arch updates (versions recorded in STATUS).

**Future work** (SRS §1.3, STATUS): virtio-MMIO devices (M2); `userfaultfd` lazy restore (M4) and trace-guided prefetch (M5), where the barrier's fixed cost would dominate; safety-aware prefetch (fault the watchers' pages first); interrupt-driven watcher notification (or VMClock's `poll()`); OpenSSL as a watcher; `genid-agent --reseed-now`; an MP table or LAPIC timer for the guest; capturing the TSC at the instant of the stop and writing it at the last moment of a restore (residual skews of about 0.15 ms each); SMP guests.

## 21. Glossary

| Term | Meaning |
|---|---|
| **ACPI** | firmware tables describing a PC's hardware; tinyvmm provides none |
| **CRNG / CSPRNG** | the kernel's cryptographically secure random-number generator |
| **CoW (copy-on-write)** | pages shared until written, then copied for the writer only |
| **e820** | the BIOS memory map Linux reads from the zero page |
| **EPT** | Intel's second-level page tables (guest-physical → host-physical) |
| **exit** (VM exit) | the CPU leaving guest mode so the hypervisor can act |
| **GDT / IDT** | global descriptor table / interrupt descriptor table |
| **generation** | the counter naming one copy of a VM's memory (1 at boot, +1 per restore) |
| **irqfd** | an eventfd that raises a guest interrupt when written |
| **KVM** | the Linux kernel's hypervisor interface (`/dev/kvm`) |
| **LAPIC / IOAPIC / PIC / PIT** | local APIC, I/O APIC, 8259 interrupt controller, 8254 timer |
| **MMIO** | memory-mapped I/O: device registers at physical addresses |
| **MSR** | model-specific register (e.g. `IA32_TSC`, `IA32_MISC_ENABLE`) |
| **PSS / RSS** | proportional / resident set size (PSS splits shared pages) |
| **readiness barrier** | the VMM gate withholding a clone's ready signal until all watchers acknowledge |
| **residual unsafe window** | time from ready to the last acknowledgement: reachable but not yet unique |
| **TSC** | the CPU's time-stamp counter; the guest's clock source here |
| **vCPU** | a virtual CPU (one KVM vCPU file descriptor) |
| **VMM** | virtual machine monitor (hypervisor) |
| **watcher** | an in-guest process registered to acknowledge generation changes |
| **zero page** | `struct boot_params`, the 4 KiB block describing the machine to Linux |

## 22. References

- Brooker, M., Catangiu, A., Danilov, M., Graf, A., MacCarthaigh, C., Sandu, A. *Restoring Uniqueness in MicroVM Snapshots*. arXiv:2102.12892, 2021.
- Catangiu, A. *System Generation ID driver and VMGENID backend*. Linux kernel mailing list, v1-v7, not merged.
- Garfinkel, T., Rosenblum, M. *When Virtual Is Harder Than Real*. HotOS 2005.
- Ristenpart, T., Yilek, S. *When Good Randomness Goes Bad: Virtual Machine Reset Vulnerabilities and Hedging Deployed Cryptography*. NDSS 2010.
- Everspaugh, A., Zhai, Y., Jellinek, R., Ristenpart, T., Swift, M. *Not-So-Random Numbers in Virtualized Linux and the Whirlwind RNG*. IEEE S&P 2014.
- Microsoft. *Virtual Machine Generation ID* specification. Linux `drivers/virt/vmgenid.c` (≥ 5.18).
- Firecracker. `docs/snapshotting/random-for-clones.md`; `docs/snapshotting/snapshot-support.md` (VMClock and `vm_generation_counter`).
- UAPI group. *VMClock: Efficient Time Synchronisation for Virtual Machines* (specification).
- Ustiugov, D. et al. *Benchmarking, Analysis, and Optimization of Serverless Function Snapshots* (REAP). ASPLOS 2021.
- Ao, L. et al. *FaaSnap: FaaS Made Fast Using Snapshot-based VMs*. EuroSys 2022.
- Du, D. et al. *Catalyzer: Sub-millisecond Startup for Serverless Computing with Initialization-less Booting*. ASPLOS 2020.
- Linux `Documentation/virt/kvm/api.rst`; `Documentation/arch/x86/boot.rst`; `arch/x86/kvm/i8254.c`; `drivers/char/random.c`.
- Intel 64 and IA-32 Architectures Software Developer's Manual, Vols. 2A, 3A, 3C, 4.
- OpenSSL 3.6 source: `providers/implementations/rands/drbg.c`, `crypto/threads_pthread.c`.
