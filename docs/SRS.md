# Software Requirements Specification

## Snapshot-Safe MicroVM: A KVM VMM with Trace-Guided Lazy Restore and Hypervisor-Enforced Fork Safety

**Version:** 1.0
**Date:** 13 September 2026
**Course:** Cloud Computing — Individual Project
**Presentation:** 23 September 2026 · **Final demo:** early November 2026

---

## 1. Introduction

### 1.1 Purpose

This document specifies requirements for `tinyvmm`, a Virtual Machine Monitor built directly on the Linux KVM API. Beyond the base hypervisor, the project makes two technical contributions:

- **A3 (algorithm):** trace-guided lazy snapshot restore. The page-fault sequence observed during one restore is recorded and replayed as a prefetch schedule for later restores, including restores of *sibling clones* derived from the same snapshot.
- **S1 (security):** hypervisor-enforced snapshot fork safety. Cloned VMs are prevented from reusing identical cryptographic state, and a VMM-side readiness barrier withholds the "ready" signal until in-guest consumers acknowledge the new generation.

### 1.2 Motivation and Research Context

When N virtual machines are cloned from one snapshot, each resumes with byte-identical memory: the kernel CSPRNG state, cached userspace PRNG pools, session keys, nonces, UUIDs. Two clones will therefore generate identical cryptographic material. This is a known, long-standing problem (Garfinkel and Rosenblum, *When Virtual Is Harder Than Real*, HotOS 2005).

Partial mitigation exists upstream. Linux 5.18 merged `drivers/virt/vmgenid.c`, which listens for a VMGENID change signalled by the hypervisor on snapshot resume and calls `add_vmfork_randomness()` to reseed the kernel CSPRNG.

**The gap this project addresses:** VMGENID reseeds only the *kernel* pool. Userspace consumers that have already drawn and cached entropy — OpenSSL's DRBG, language-runtime PRNGs, long-running daemons holding session state — have no mechanism to learn a fork occurred. The SysGenID proposal (Catangiu, Amazon) aimed to close this by exposing a monotonic generation counter to userspace with acknowledgement semantics, including a `WAIT_WATCHERS` operation letting a serverless control plane confirm all application code had reacted before routing traffic to a restored sandbox. SysGenID reached v7 on LKML and was **never merged**. Parallel systemd proposals stalled.

There is therefore no upstream mechanism for userspace snapshot-safety notification, and no open microVM stack implements a control-plane readiness barrier tied to one. This project implements such a barrier inside the VMM and quantifies its cost against the competing objective of restoring clones as fast as possible.

### 1.3 Scope

**In scope:** a type-2 VMM on KVM; boot of an uncompressed Linux `vmlinux`; virtio-MMIO console; full snapshot and restore; copy-on-write clone; `userfaultfd`-backed lazy restore; fault-trace recording and prefetch; a generation-ID MMIO device; a guest-side reseed agent; a readiness barrier; a benchmark harness.

**Explicitly out of scope:** live migration (requires a second host, unavailable); SMP guests (single vCPU only); nested virtualization; PCI transport; ACPI; graphics; multi-tenancy or a REST control plane; running unmodified production guest images.

### 1.4 Definitions

| Term | Meaning |
|---|---|
| **Snapshot** | Serialized vCPU state, device state, and guest RAM, persisted to disk |
| **Restore** | Reconstruction of a running VM from a snapshot |
| **Clone** | One of N VMs restored from the same snapshot, running concurrently |
| **Generation** | Monotonic `u32` incremented by the VMM on every restore |
| **Watcher** | An in-guest process registered to receive and acknowledge generation changes |
| **Readiness barrier** | VMM-side gate withholding the ready signal until all watchers acknowledge |
| **Cold restore** | Lazy restore with no prefetch; every page served on demand |
| **Traced restore** | Lazy restore prefetching in previously recorded fault order |

---

## 2. Overall Description

### 2.1 Product Perspective

`tinyvmm` is a standalone command-line binary. It is not a drop-in replacement for QEMU or Firecracker and does not aim for production completeness. It is an instrument built to make two research questions measurable.

### 2.2 Operating Environment

- **Host:** Arch Linux, x86_64, kernel >= 6.1, hardware virtualization enabled
- **Required:** `/dev/kvm` accessible without `sudo` (user in the `kvm` group)
- **Required:** `vm.unprivileged_userfaultfd = 1`
- **Language:** Rust (stable), using `kvm-ioctls`, `kvm-bindings`, `vm-memory`, `libc`
- **Guest kernel:** uncompressed `vmlinux` ELF, x86_64, pinned in-repo; Firecracker's published guest kernel is an acceptable source
- **Guest userspace:** initramfs (CPIO) with BusyBox plus project-specific static binaries

### 2.3 Design Constraints

- **C1** Single vCPU. SMP multiplies snapshot and synchronization complexity without serving either research question.
- **C2** virtio-MMIO transport, not PCI. No ACPI.
- **C3** Guest-side components are userspace programs using `/dev/mem` and `/dev/urandom`. No out-of-tree kernel module on the critical path.
- **C4** No test may require `sudo`. The build and test suite runs unprivileged.
- **C5** Every unhandled `KVM_EXIT_*` must abort with a diagnostic containing exit reason, guest `RIP`, and `CR0`/`CR3`/`CR4`. **Silent hangs are prohibited.**

### 2.4 Assumptions

- **A1** The pinned `vmlinux` is configured with `CONFIG_VIRTIO_MMIO`, `CONFIG_SERIAL_8250_CONSOLE`, `CONFIG_DEVMEM`.
- **A2** `userfaultfd` faults raised by KVM's access to guest memory are deliverable to a userspace handler. **Must be verified by probe before FR-5 work begins** (see M4).
- **A3** Host kernel version is recorded in the README and held fixed; Arch's rolling updates must not silently change the baseline.

---

## 3. Functional Requirements

### FR-1 — VMM Core

- **FR-1.1** Open `/dev/kvm`, verify API version, create a VM and one vCPU.
- **FR-1.2** Allocate guest RAM as an anonymous `mmap`, register via `KVM_SET_USER_MEMORY_REGION`. Configurable, default 256 MiB.
- **FR-1.3** Configure `KVM_SET_TSS_ADDR`, `KVM_SET_IDENTITY_MAP_ADDR`, in-kernel irqchip (`KVM_CREATE_IRQCHIP`, `KVM_CREATE_PIT2`).
- **FR-1.4** Filter and apply guest CPUID via `KVM_GET_SUPPORTED_CPUID` / `KVM_SET_CPUID2`.
- **FR-1.5** Run a `KVM_RUN` loop dispatching on exit reason, handling at minimum `IO`, `MMIO`, `HLT`, `SHUTDOWN`, `FAIL_ENTRY`, `INTERNAL_ERROR`.
- **FR-1.6** On any unhandled exit, emit the C5 diagnostic and terminate non-zero.

### FR-2 — Guest Boot

- **FR-2.1** Parse the `vmlinux` ELF; load PT_LOAD segments into guest RAM.
- **FR-2.2** Construct a `boot_params` zero page: `HdrS` magic, protocol version, `type_of_loader`, command-line pointer, initramfs address and size.
- **FR-2.3** Construct an E820 map covering usable RAM with standard low-memory gaps reserved.
- **FR-2.4** Load the initramfs CPIO into high guest memory; record extents in `boot_params`.
- **FR-2.5** Enter the 64-bit entry point directly: identity-mapped page tables, long-mode `CR0`/`CR3`/`CR4`/`EFER`, flat GDT, `RSI` set to the `boot_params` address.
- **FR-2.6** Accept a configurable kernel command line; default includes `console=ttyS0`, `reboot=k`, `panic=1`.

### FR-3 — Devices

- **FR-3.1** Emulate a 16550A UART at I/O port `0x3F8`, output to host stdout, input from host stdin.
- **FR-3.2** Implement virtio-MMIO transport, modern (version 2) register layout, discovery advertised through the kernel command line (`virtio_mmio.device=...`).
- **FR-3.3** Implement split virtqueue handling: descriptor table traversal including chained descriptors, available-ring consumption, used-ring production, interrupt injection via `KVM_IRQ_LINE`.
- **FR-3.4** Implement virtio-console as the first virtqueue consumer.
- **FR-3.5** Provide a host-side **mock frontend** driving a virtqueue directly from a unit test, so ring logic is testable without a running guest.
- **FR-3.6** *(Optional, off critical path)* virtio-block backed by a raw disk image.

### FR-4 — Snapshot, Restore, Clone

- **FR-4.1** Capture full vCPU state: `KVM_GET_REGS`, `KVM_GET_SREGS`, `KVM_GET_XSAVE`, `KVM_GET_XCRS`, `KVM_GET_MSRS`, `KVM_GET_LAPIC`, `KVM_GET_VCPU_EVENTS`, `KVM_GET_CPUID2`, `KVM_GET_MP_STATE`.
- **FR-4.2** Capture irqchip and PIT state, and guest clock via `KVM_GET_CLOCK`.
- **FR-4.3** Serialize device state: virtqueue indices, MMIO config registers, UART registers.
- **FR-4.4** Persist guest RAM page-aligned, alongside a versioned metadata header.
- **FR-4.5** Restore in the correct order (memory, CPUID, SREGS, REGS, MSRs, LAPIC, events), then resume `KVM_RUN`.
- **FR-4.6** Support N concurrent clones from one snapshot, each an independent VMM process with copy-on-write memory backing.
- **FR-4.7** *(Optional)* Content-addressed snapshot storage: hash pages, store unique pages once, represent snapshots as manifests.

### FR-5 — Lazy Restore (A3)

- **FR-5.1** Back guest RAM with a `userfaultfd`-registered region in `UFFDIO_REGISTER_MODE_MISSING` mode.
- **FR-5.2** Serve faults from the snapshot file via `UFFDIO_COPY`; use `UFFDIO_ZEROPAGE` for known-zero pages.
- **FR-5.3** Resume vCPU execution before guest memory is fully populated.
- **FR-5.4** Record every fault as `(guest_pfn, monotonic_timestamp, sequence_index)` to a trace file.
- **FR-5.5** Replay a trace as a prefetch schedule on a background thread, running ahead of the faulting vCPU.
- **FR-5.6** **Cluster** the schedule: merge runs of contiguous PFNs into single multi-page `UFFDIO_COPY` operations, with configurable maximum cluster size.
- **FR-5.7** **Fleet seeding:** permit a trace recorded by clone 1 to seed the prefetch schedule of clones 2..N.
- **FR-5.8** **Divergence detection:** when observed fault order departs from the trace beyond a configurable threshold, fall back to demand paging and log the divergence point.
- **FR-5.9** Expose counters: faults served, faults avoided by prefetch, prefetched-but-unused pages, bytes transferred, time to first guest instruction, time to guest-signalled ready.

### FR-6 — Fork Safety (S1)

- **FR-6.1** Implement a **generation-ID MMIO device** exposing a monotonic `u32` generation counter and a 128-bit generation UUID.
- **FR-6.2** Increment the generation and regenerate the UUID on every restore and every clone, guaranteeing distinct values across concurrent siblings.
- **FR-6.3** Implement **virtio-rng** supplying fresh host entropy on demand.
- **FR-6.4** Provide a **guest agent** (static userspace binary) that watches the generation device and on change: draws fresh entropy from virtio-rng, writes it into the kernel pool via `/dev/urandom`, credits it via the `RNDADDENTROPY` ioctl on `/dev/random`, then notifies registered watchers.
- **FR-6.5** Provide a **userspace reseed shim** (`LD_PRELOAD`) registering as a watcher, intercepting PRNG entry points, forcing reseed when the observed generation differs from the cached one.
- **FR-6.6** Provide a **vulnerability demonstrator**: a static guest binary that seeds a userspace PRNG then prints random bytes, a UUID, and a synthetic TLS client nonce. Across N clones it must produce identical output with mitigation disabled and distinct output with it enabled.

### FR-7 — Readiness Barrier (S1, research contribution)

- **FR-7.1** Maintain a VMM-side registry of in-guest watchers and their last acknowledged generation.
- **FR-7.2** Expose a guest-to-VMM acknowledgement path through the generation device.
- **FR-7.3** Withhold the externally visible "clone ready" signal until every registered watcher has acknowledged the current generation, or a configurable timeout expires.
- **FR-7.4** Provide **strict** mode (block indefinitely), **timeout** mode (proceed after T ms, log the violation), and **disabled** mode (baseline).
- **FR-7.5** Instrument and report: time from resume to all-watchers-acknowledged, and the wall-clock window during which unsafe entropy was reachable.

### FR-8 — Benchmark Harness

- **FR-8.1** Reproducible scripts that boot, snapshot, and restore under controlled configurations, emitting CSV to `bench/results/`.
- **FR-8.2** Clone-fleet sweep with configurable N.
- **FR-8.3** Every reported figure is the median of at least 10 runs, with interquartile range recorded.
- **FR-8.4** Plots generated directly from the CSVs. No hand-entered numbers.

---

## 4. Non-Functional Requirements

- **NFR-1 (Observability)** Structured logging at `trace`/`debug`/`info`; every KVM exit loggable at `trace`.
- **NFR-2 (Testability)** Unit tests must not require a VM. Virtqueue logic, trace clustering, snapshot serialization, and barrier state machine must each be unit-testable in isolation.
- **NFR-3 (Determinism)** Given a fixed snapshot and trace, prefetch scheduling is deterministic.
- **NFR-4 (Failure loudness)** No code path may hang silently. Every blocking operation has a timeout that logs and aborts.
- **NFR-5 (Reproducibility)** Pinned `vmlinux`, pinned crate versions, recorded host kernel version, one documented command to reproduce every figure.
- **NFR-6 (Auditability)** The KVM setup and boot path must be commented well enough to defend orally, with each magic constant traced to its source in the Linux boot protocol documentation.

---

## 5. Milestones and Acceptance Criteria

> **Submission safety:** M0–M3 is a complete, defensible project on its own. M4 onward carries the novelty and depth marks. **M6L is deliberately scheduled early**, because it is independent of the VMM and banks the headline security result before the hypervisor is finished.

| ID | Deliverable | Acceptance criterion | Target |
|---|---|---|---|
| **M0** | KVM skeleton | Hand-assembled guest code executes; port write observed; `cargo test` green | 15 Sep |
| **M6L** | Fork-safety demo, userspace only | Forked processes print identical entropy; shim makes them distinct | 17 Sep |
| **M1** | Linux boot | Kernel messages on stdout via 8250 UART | 22 Sep |
| **★** | **Topic presentation** | Slides: problem, gap, M0/M1/M6L evidence | **23 Sep** |
| **M2** | virtio-MMIO + console | Shell prompt from initramfs; virtqueue unit tests green | 3 Oct |
| **M3** | Snapshot / restore / clone | VM snapshotted mid-session resumes with state intact; N clones run concurrently | 12 Oct |
| **M4** | Lazy restore | Probe confirms guest faults reach handler; VM executes before RAM populated | 18 Oct |
| **M5** | Trace-guided prefetch + fleet seeding | CSV comparing cold / traced / fleet-seeded restore | 24 Oct |
| **M6** | In-guest fork safety | N clones: identical output before mitigation, distinct after | 29 Oct |
| **M7** | Readiness barrier | Tradeoff plot: barrier latency vs prefetch aggressiveness | 2 Nov |
| **★** | **Final demo + report** | — | **early Nov** |

### 5.1 Milestone Notes

**M0** — `/dev/kvm` open, VM and vCPU created, ~16 bytes of real-mode machine code writing to an I/O port, clean exit. Establishes ioctl plumbing before complexity exists.

**M6L** — Pure userspace, no VMM. A process seeds a PRNG, forks N children, each prints random bytes and a UUID. Identical output, then the generation-aware shim makes them distinct. This is the presentation's headline slide.

**M1** — Expect the hardest debugging of the project here. On triple fault, capture exit reason, `RIP`, and control registers rather than guessing.

**M4** — **Begins with a probe.** Register a `userfaultfd` over guest RAM, run the guest, confirm a fault reaches the handler. If it does not, escalate immediately; the fallback is `KVM_MEM_READONLY`-based fault interception, a significant redesign that must not be discovered late.

**M7** — The research contribution. Protect its schedule; do not let M6 polish consume it.

---

## 6. Evaluation Plan

**E1 — Restore latency.** Time-to-first-instruction and time-to-guest-ready across eager restore, cold lazy restore, traced restore, and fleet-seeded restore. Swept over guest RAM sizes.

**E2 — Prefetch effectiveness.** Faults served, faults avoided, wasted prefetches, as functions of cluster size and prefetch lead distance. Includes a deliberately divergent workload to exercise FR-5.8.

**E3 — Fork-safety verification.** For N in {2, 4, 8, 16} clones, collect entropy output under three configurations: no mitigation, kernel-only reseed, kernel plus userspace shim. Report collision counts. The expected result is that kernel-only reseeding leaves userspace consumers colliding — this is precisely the gap the project targets, and demonstrating it empirically is itself a result.

**E4 — Barrier cost.** Time to all-watchers-acknowledged versus prefetch aggressiveness, producing the safety-versus-speed tradeoff curve. Report the residual unsafe window in each mode.

---

## 7. Risks

| Risk | Impact | Mitigation |
|---|---|---|
| `userfaultfd` does not receive KVM-originated guest faults | Blocks M4–M7 | Probe at M4 start; fallback to `KVM_MEM_READONLY` interception |
| Boot debugging overruns | Delays everything downstream | Pinned known-good `vmlinux`; mandatory exit diagnostics; M1 buffered before the presentation |
| Arch kernel update changes behaviour mid-project | Confusing regressions | Record host kernel version; avoid `-Syu` during critical weeks |
| Virtqueue bugs manifest as guest hangs | Slow debugging | FR-3.5 mock frontend turns ring bugs into unit-test failures |
| M7 squeezed by M6 polish | Loses the research contribution | M6L banks the security result early; M6 is then incremental |
| Scope creep into virtio-block, SMP, migration | Schedule loss | Explicitly out of scope per §1.3 |

---

## 8. Deliverables

1. `tinyvmm` source, building with `cargo build --release` on stock Arch.
2. Test suite passing unprivileged via `cargo test`.
3. Benchmark harness and raw CSVs under `bench/results/`.
4. Plot-generation scripts reproducing every figure.
5. Design document covering boot path, snapshot format, generation-device protocol, barrier state machine.
6. Demo script for the live presentation.
7. Final report positioning the work against VMGENID, SysGenID, and REAP.

---

## 9. References

- Linux KVM API documentation, `Documentation/virt/kvm/api.rst`
- Linux x86 boot protocol, `Documentation/arch/x86/boot.rst`
- `drivers/virt/vmgenid.c`, Linux >= 5.18
- Catangiu, A. *System Generation ID driver and VMGENID backend*, LKML v1–v7 (unmerged)
- Garfinkel, T. and Rosenblum, M. *When Virtual Is Harder Than Real*, HotOS 2005
- Ustiugov, D. et al. *Benchmarking, Analysis, and Optimization of Serverless Function Snapshots*, ASPLOS 2021
- Virtio 1.2 specification — MMIO transport, split virtqueues