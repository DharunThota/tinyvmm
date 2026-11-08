# Software Requirements Specification

## Snapshot-Safe MicroVM: A KVM VMM with Hypervisor-Enforced Fork Safety

**Version:** 1.1
**Date:** 30 October 2026
**Course:** Cloud Computing — Individual Project
**Target completion:** 15 November 2026 · **Hard deadline:** 30 November 2026

---

## 0. Revision History

| Version | Date | Change |
|---|---|---|
| 1.0 | 13 Sep 2026 | Initial specification: two contributions (A3 trace-guided lazy restore, S1 fork safety), milestones M0–M7. |
| 1.1 | 30 Oct 2026 | Scope narrowed to a single contribution (S1). A3, virtio and lazy restore moved to future work. Novelty claim corrected against prior art. Evaluation redesigned. Details below. |
| 1.2 | 4 Nov 2026 | FR-6.6: the demonstrator is dynamically linked, not static. An `LD_PRELOAD` shim (FR-6.5) cannot attach to a static binary, so v1.1 contradicted itself. The guest initramfs therefore carries a dynamic loader and libc, copied from the build host's glibc, whose version is recorded in `docs/STATUS.md`. The agent (FR-6.4) stays static. |
| 1.3 | 5 Nov 2026 | M7 design (`docs/plans/m7-barrier-design.md`, approved 5 Nov). FR-6.6 gains an *asynchronous* consumer (`ticketd`): a per-call shim is safe from the instant of resume, so the barrier only makes a difference for state refreshed after the change is noticed, and the §8 demo shows the barrier with such a consumer. FR-7.2's port is 0x0f40, announced on the kernel command line. E4 fixes the refresh time to 0 (it measures the barrier mechanism) and randomizes the snapshot phase; restore time is state install plus a copy-on-write mapping, not a RAM copy. |
| 1.4 | 8 Nov 2026 | Factual corrections before the final report. §1.2: VMClock added to what ships (a userspace-mappable `vm_generation_counter` with `poll()`, merged in Linux 7.0 per Firecracker's documentation); AES-GCM nonce reuse stated precisely; "reached v7" applies to the SysGenId series only; kernel-level collisions qualified by the CRNG's self-heal (measured in E3); the agent's reseed recipe credited to Firecracker's documentation. §1.5: the "first" claims are stated as "to our knowledge". |

**What changed in 1.1, and why:**

1. **A3 is no longer a contribution.** Recording a restore's fault order and replaying it as a prefetch schedule is published work: REAP (Ustiugov et al., ASPLOS 2021), refined by FaaSnap (Ao et al., EuroSys 2022). FR-5 (lazy restore) and milestones M4 and M5 move to future work.
2. **The readiness barrier is not a new idea, and the specification no longer says it is.** Brooker et al., *Restoring Uniqueness in MicroVM Snapshots* (AWS, 2021), §3.3, proposes it in so many words: the `SysGenId` acknowledgement interfaces are "intended for serverless and container control planes, which want to confirm that all application code has detected and reacted to the new SysGenId before sending an invoke." The claim is now to build that barrier in the VMM, where nobody has implemented it, and to measure what it costs (§1.5).
3. **§1.2 was false as written.** Version 1.0 said userspace has "no mechanism to learn a fork occurred." Since Linux 6.11, the vDSO `getrandom()` fast path keeps a generation counter that a CRNG reseed invalidates. The gap is now stated precisely.
4. **virtio is off the critical path.** The generation device is a plain MMIO register region, the console is the 8250 UART, and the guest agent reseeds from the generation device's fresh UUID rather than from virtio-rng. FR-3.2–FR-3.6, FR-6.3 and milestone M2 move to future work. The shell-prompt check that M2 used to own moves to M1.
5. **The evaluation was redesigned.** E3 sweeps *consumer class* rather than clone count, because sweeping N only produces one bit: all clones collide or none do. E4 sweeps watcher count, barrier mode and memory size rather than prefetch aggressiveness, because prefetch is no longer built. E1 and E2 move to future work.
6. **Build order** is M0 → M6L → M1 → M3 → M6 → M7. Milestone IDs are unchanged, so every reference to them elsewhere in the repository stays valid.

---

## 1. Introduction

### 1.1 Purpose

This document specifies requirements for `tinyvmm`, a Virtual Machine Monitor built directly on the Linux KVM API. Beyond the base hypervisor, the project makes one technical contribution:

- **S1 (security):** hypervisor-enforced snapshot fork safety. Cloned VMs are given fresh entropy on every restore. A readiness barrier in the VMM holds back the clone's externally visible "ready" signal until the in-guest consumers have acknowledged the new generation. The project then measures what that costs, and which consumers today's mitigations actually cover.

Fast restore (lazy restore and trace-guided prefetch, formerly A3) is **future work**: it is context for why the barrier's cost matters, not a contribution (§0, item 1).

### 1.2 Motivation and Research Context

When N virtual machines are cloned from one snapshot, each resumes with byte-identical memory: the kernel CSPRNG state, cached userspace PRNG pools, session keys, nonces, UUIDs. A CSPRNG is deterministic, so two clones generate identical cryptographic material. For nonce-based schemes this is a total break rather than a weakening: two ECDSA signatures with the same key and the same nonce reveal the private key, and reusing an AES-GCM nonce under one key leaks the XOR of the two plaintexts and lets an attacker forge messages. The problem is twenty years old. Garfinkel and Rosenblum named it (HotOS 2005), Ristenpart and Yilek recovered real TLS and DSA keys from reset VMs (NDSS 2010), and Everspaugh et al. measured the Linux RNG under snapshot resume (IEEE S&P 2014).

It is structurally in tension with why snapshots exist. Snapshot-and-clone is how serverless platforms cut cold-start latency. The faster a clone resumes, and the wider the fleet fans out, the less time any reseed has to finish before the clone serves traffic.

**What already ships:**

- **VMGENID** (Microsoft specification, 2012; Linux `drivers/virt/vmgenid.c`, 5.18; Firecracker ships the device). The hypervisor changes a value on restore and the kernel calls `add_vmfork_randomness()` to reseed its CSPRNG. This fixes the **kernel pool**.
- **VMClock** (UAPI-group specification). Its `vm_generation_counter` changes on every restore from a snapshot; userspace can `mmap()` it and `poll()` the device for changes. Firecracker's documentation states that this support was merged in Linux 7.0 (and backported to Amazon Linux microVM kernels). This gives userspace a generation **signal**; it has no acknowledgement and no readiness barrier. (v1.4)
- **The vDSO `getrandom()` generation counter** (Linux 6.11). Per-thread userspace state is invalidated when the kernel CRNG reseeds, and glibc 2.41+ routes `arc4random` through it. This fixes **that one path**.
- **CRaC and AWS Lambda SnapStart.** Post-restore application callbacks, which are voluntary, per-runtime and opt-in.
- **SysGenId and `MADV_WIPEONSUSPEND`** (Brooker et al., AWS, 2021). These proposed a userspace generation counter *with acknowledgement*, including a wait that lets a control plane confirm every consumer has reacted before routing traffic, and a way to erase marked pages before a snapshot. The SysGenId patch series reached v7 on LKML. **Neither was merged.** Maintainers declined to expose the interface and to track acknowledgements inside the kernel.

**The gap this project addresses.** None of the shipping mechanisms:

1. **covers consumers that do not participate.** OpenSSL's DRBG detects a *process* fork by comparing PIDs, and cloning a VM changes no PID inside it. A runtime PRNG seeded once at startup never asks again.
2. **retracts secrets already derived.** A session key negotiated before the snapshot sits in every clone's memory, and no reseed can unmake it.
3. **orders the reseed before the traffic.** Nothing guarantees reseeding finishes before the clone is declared ready. Firecracker's own documentation concedes "a race window between resuming vCPUs and Linux CSPRNG getting successfully re-seeded."

(v1.4, from E3) On the pinned guest kernel the **kernel** CRNG heals itself: it reseeds from per-clone entropy at its first read once its seed is older than max(1 s, uptime/2), or 60 s after the first two minutes of uptime. Kernel-level collisions between clones are therefore bounded in time; collisions in userspace state and derived secrets are not. The agent's kernel reseed (`RNDADDENTROPY` then `RNDRESEEDCRNG`) is the recipe Firecracker's documentation recommends; it shrinks the kernel's window to one poll interval.

This project **closes gap 3 and measures gaps 1 and 2.** SysGenId put the acknowledgement wait in the guest kernel, where one guest process can wait for others. That kernel does not own the signal that tells an orchestrator to route traffic, so it cannot hold that signal back. The VMM does own it: the VMM creates the clone and answers the control plane. The barrier therefore belongs in the VMM, and that is where this project puts it.

**Research question:** *Where should snapshot fork-safety enforcement live, and what does enforcement cost?*

### 1.3 Scope

**In scope:** a type-2 VMM on KVM; boot of an uncompressed Linux `vmlinux` with an initramfs, over an 8250 serial console; full (eager) snapshot and restore; copy-on-write clone; a generation-ID MMIO device; a guest-side reseed agent; an `LD_PRELOAD` reseed shim; a readiness barrier; a benchmark harness.

**Future work (specified for completeness, not built for this submission):** virtio-MMIO transport and the virtio console, rng and block devices (FR-3.2–FR-3.6); `userfaultfd`-backed lazy restore; fault-trace recording, prefetch and fleet seeding (FR-5); *safety-aware prefetch*, which would fault the watchers' own pages in first so that the barrier costs almost nothing (FR-5.10).

**Explicitly out of scope:** live migration (requires a second host, unavailable); SMP guests (single vCPU only); nested virtualization; PCI transport; ACPI; graphics; multi-tenancy or a REST control plane; running unmodified production guest images.

### 1.4 Definitions

| Term | Meaning |
|---|---|
| **Snapshot** | Serialized vCPU state, device state, and guest RAM, persisted to disk |
| **Restore** | Reconstruction of a running VM from a snapshot |
| **Clone** | One of N VMs restored from the same snapshot, running concurrently |
| **Generation** | Monotonic `u32` incremented by the VMM on every restore and every clone |
| **Watcher** | An in-guest process registered to receive and acknowledge generation changes |
| **Readiness barrier** | VMM-side gate withholding the ready signal until all watchers acknowledge |
| **Residual unsafe window** | The interval from the clone's ready signal to the last watcher acknowledgement: the time a clone is reachable but not yet unique |
| **Coverage** | For a given random-number consumer and mitigation, whether two clones produce distinct output |
| **Cold / traced restore** | *(Future work)* lazy restore without / with a prefetch schedule |

### 1.5 Claims

To be stated in the report and presentation before any question raises them.

**Claimed:**
- To our knowledge, the first implementation of a SysGenId-style readiness barrier in an open VMM.
- Enforcement placed at the hypervisor boundary, which owns both the clone event and the outward-facing ready signal. SysGenId's wait was internal to the guest.
- To our knowledge, the first measurement of the barrier's cost.
- Per-consumer mitigation coverage, measured rather than asserted.

**Not claimed:**
- The barrier idea (Brooker et al., 2021).
- Hypervisor generation signalling (VMGENID; Firecracker ships it), including to userspace (VMClock).
- The agent's kernel-reseed recipe (Firecracker's documentation).
- Marking memory for erasure before a snapshot (`MADV_WIPEONSUSPEND`, same paper).
- That userspace cannot learn of a fork (the vDSO `getrandom()` counter does exactly that for one path).
- Lazy restore, trace-guided prefetch, or copy-on-write cloning (Catalyzer, REAP, FaaSnap, Firecracker).
- An attack. This is a hygiene property, and the adversary is a client that talks to two clones and compares what they emit.

---

## 2. Overall Description

### 2.1 Product Perspective

`tinyvmm` is a standalone command-line binary. It is not a drop-in replacement for QEMU or Firecracker and does not aim for production completeness. It is an instrument built to make one research question measurable (§1.2).

A VMM is built rather than extending an existing one because the contribution is a policy about exactly when a clone is declared ready, and owning the monitor is what makes that policy enforceable. **Fallback:** if the snapshot path takes longer than planned, the barrier can be built as a thin layer over Firecracker, and the research question does not change.

### 2.2 Operating Environment

- **Host:** Arch Linux, x86_64, kernel >= 6.1, hardware virtualization enabled
- **Required:** `/dev/kvm` accessible without `sudo` (user in the `kvm` group)
- **Future work only:** `vm.unprivileged_userfaultfd = 1`, needed by FR-5. `probe-env.sh` checks it but nothing in scope depends on it.
- **Language:** Rust (stable), using `kvm-ioctls`, `kvm-bindings`, `vm-memory`, `libc`
- **Guest kernel:** uncompressed `vmlinux` ELF, x86_64, pinned by URL and SHA-256 in `scripts/fetch-guest.sh` (not committed: it is 39 MB). Firecracker's CI kernel `vmlinux-5.10.245-no-acpi` is used. Record its version: the vDSO `getrandom()` row of E3 needs a guest kernel >= 6.11.
- **Guest userspace:** initramfs (CPIO) with BusyBox plus the project's static binaries: guest agent, reseed shim, vulnerability demonstrator

### 2.3 Design Constraints

- **C1** Single vCPU. SMP multiplies snapshot and synchronization complexity without serving the research question.
- **C2** No PCI, no ACPI. The in-scope devices are the 8250 UART and a plain MMIO register region. When virtio arrives as future work, it uses the MMIO transport. With no ACPI, the guest kernel's own `vmgenid` driver never fires, so all reseeding is driven by the guest agent (FR-6.4).
- **C3** Guest-side components are userspace programs using `/dev/mem`, `/dev/urandom` and `/dev/random`. No out-of-tree kernel module on the critical path.
- **C4** No test may require `sudo`. The build and test suite runs unprivileged.
- **C5** Every unhandled `KVM_EXIT_*` must abort with a diagnostic containing exit reason, guest `RIP`, and `CR0`/`CR3`/`CR4`. **Silent hangs are prohibited.**

### 2.4 Assumptions

- **A1** The pinned `vmlinux` is configured with `CONFIG_SERIAL_8250_CONSOLE` and `CONFIG_DEVMEM`. `CONFIG_VIRTIO_MMIO` is needed only for future work.
- **A2** *(Future work)* `userfaultfd` faults raised by KVM's access to guest memory are deliverable to a userspace handler. **Must be verified by probe before FR-5 work begins** (see M4 in §5.2).
- **A3** Host kernel version is recorded in `docs/STATUS.md` and held fixed; Arch's rolling updates must not silently change the baseline.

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
- **FR-3.2** *(Future work)* Implement virtio-MMIO transport, modern (version 2) register layout, discovery advertised through the kernel command line (`virtio_mmio.device=...`).
- **FR-3.3** *(Future work)* Implement split virtqueue handling: descriptor table traversal including chained descriptors, available-ring consumption, used-ring production, interrupt injection via `KVM_IRQ_LINE`.
- **FR-3.4** *(Future work)* Implement virtio-console as the first virtqueue consumer.
- **FR-3.5** *(Future work)* Provide a host-side **mock frontend** driving a virtqueue directly from a unit test, so ring logic is testable without a running guest.
- **FR-3.6** *(Future work)* virtio-block backed by a raw disk image.

### FR-4 — Snapshot, Restore, Clone

- **FR-4.1** Capture full vCPU state: `KVM_GET_REGS`, `KVM_GET_SREGS`, `KVM_GET_XSAVE`, `KVM_GET_XCRS`, `KVM_GET_MSRS`, `KVM_GET_LAPIC`, `KVM_GET_VCPU_EVENTS`, `KVM_GET_CPUID2`, `KVM_GET_MP_STATE`.
- **FR-4.2** Capture irqchip and PIT state, and guest clock via `KVM_GET_CLOCK`.
- **FR-4.3** Serialize device state: UART registers, and the generation device's counter, UUID and watcher registry.
- **FR-4.4** Persist guest RAM page-aligned, alongside a versioned metadata header.
- **FR-4.5** Restore in the correct order (memory, CPUID, SREGS, REGS, MSRs, LAPIC, events), then resume `KVM_RUN`.
- **FR-4.6** Support N concurrent clones from one snapshot, each an independent VMM process with copy-on-write memory backing (the snapshot file mapped `MAP_PRIVATE`).
- **FR-4.7** *(Future work)* Content-addressed snapshot storage: hash pages, store unique pages once, represent snapshots as manifests.

### FR-5 — Lazy Restore *(future work)*

Kept for continuity of numbering. Not built for this submission; see §0, item 1.

- **FR-5.1** Back guest RAM with a `userfaultfd`-registered region in `UFFDIO_REGISTER_MODE_MISSING` mode.
- **FR-5.2** Serve faults from the snapshot file via `UFFDIO_COPY`; use `UFFDIO_ZEROPAGE` for known-zero pages.
- **FR-5.3** Resume vCPU execution before guest memory is fully populated.
- **FR-5.4** Record every fault as `(guest_pfn, monotonic_timestamp, sequence_index)` to a trace file.
- **FR-5.5** Replay a trace as a prefetch schedule on a background thread, running ahead of the faulting vCPU.
- **FR-5.6** **Cluster** the schedule: merge runs of contiguous PFNs into single multi-page `UFFDIO_COPY` operations, with configurable maximum cluster size.
- **FR-5.7** **Fleet seeding:** permit a trace recorded by clone 1 to seed the prefetch schedule of clones 2..N.
- **FR-5.8** **Divergence detection:** when observed fault order departs from the trace beyond a configurable threshold, fall back to demand paging and log the divergence point.
- **FR-5.9** Expose counters: faults served, faults avoided by prefetch, prefetched-but-unused pages, bytes transferred, time to first guest instruction, time to guest-signalled ready.
- **FR-5.10** **Safety-aware prefetch:** move the agent's and watchers' pages to the front of the prefetch schedule, so that acknowledgement — and therefore the barrier — completes as early as possible.

### FR-6 — Fork Safety (S1)

- **FR-6.1** Implement a **generation-ID MMIO device** exposing a monotonic `u32` generation counter and a 128-bit generation UUID.
- **FR-6.2** Increment the generation and regenerate the UUID on every restore and every clone, guaranteeing distinct values across concurrent siblings.
- **FR-6.3** The UUID is drawn from the host CSPRNG (`getrandom`) and is the guest's source of fresh entropy after a restore. *(Version 1.0 specified virtio-rng here; that is now future work, FR-3.)*
- **FR-6.4** Provide a **guest agent** (static userspace binary in the initramfs) that watches the generation device through `/dev/mem`. On a change, it writes the fresh UUID into the kernel pool via `/dev/urandom`, credits it via the `RNDADDENTROPY` ioctl on `/dev/random`, forces an immediate CRNG reseed via `RNDRESEEDCRNG`, then notifies registered watchers. The forced reseed matters: it is what invalidates vDSO `getrandom()` state at once, rather than at the next scheduled reseed.
- **FR-6.5** Provide a **userspace reseed shim** (`LD_PRELOAD`) registering as a watcher, intercepting PRNG entry points, forcing reseed when the observed generation differs from the cached one.
- **FR-6.6** Provide a **vulnerability demonstrator**: a dynamically linked guest binary (so the FR-6.5 shim can attach; v1.2) that seeds a userspace PRNG then prints random bytes, a UUID, and a synthetic TLS client nonce. Across N clones it must produce identical output with mitigation disabled and distinct output with it enabled. (v1.3) A second demonstrator, `ticketd`, holds a session-ticket key and nonce pool that it refreshes *asynchronously* after a generation change and then acknowledges to the barrier (FR-7.2). It is the consumer the readiness barrier protects.

### FR-7 — Readiness Barrier (S1, the contribution)

- **FR-7.1** Maintain a VMM-side registry of in-guest watchers and their last acknowledged generation.
- **FR-7.2** Expose a guest-to-VMM acknowledgement path: an I/O-port write carrying the watcher's identifier and the generation it acknowledges.
- **FR-7.3** Withhold the externally visible "clone ready" signal until every registered watcher has acknowledged the current generation, or a configurable timeout expires.
- **FR-7.4** Provide **strict** mode (block indefinitely), **timeout** mode (proceed after T ms, log the violation), and **disabled** mode (baseline).
- **FR-7.5** Instrument and report the time from resume to all-watchers-acknowledged, and the **residual unsafe window** (§1.4). Both endpoints are VMM-side events on one host monotonic clock, so no guest timestamp is trusted. Report the window as a **lower bound** on exposure. The exposure that really matters ends when the last stale derived secret is overwritten, and that moment cannot be observed.

### FR-8 — Benchmark Harness

- **FR-8.1** Reproducible scripts that boot, snapshot, and restore under controlled configurations, emitting CSV to `bench/results/`.
- **FR-8.2** Clone-fleet runs with configurable N.
- **FR-8.3** Every reported figure is the median of at least 10 runs, with interquartile range recorded.
- **FR-8.4** Plots generated directly from the CSVs. No hand-entered numbers.

---

## 4. Non-Functional Requirements

- **NFR-1 (Observability)** Structured logging at `trace`/`debug`/`info`; every KVM exit loggable at `trace`.
- **NFR-2 (Testability)** Unit tests must not require a VM. Snapshot serialization, the generation device's register logic, and the barrier state machine must each be unit-testable in isolation. Virtqueue logic and trace clustering join this list if their future-work requirements are built.
- **NFR-3 (Determinism)** The barrier state machine is a pure function of the registered watchers, their acknowledgements, the mode and the elapsed time, so its decisions are deterministic and testable without a VM. *(Future work: given a fixed snapshot and trace, prefetch scheduling is deterministic.)*
- **NFR-4 (Failure loudness)** No code path may hang silently. Every blocking operation has a timeout that logs and aborts.
- **NFR-5 (Reproducibility)** Pinned `vmlinux`, pinned crate versions, recorded host and guest kernel versions, one documented command to reproduce every figure.
- **NFR-6 (Auditability)** The KVM setup and boot path must be commented well enough to defend orally, with each magic constant traced to its source in the Linux boot protocol documentation.

---

## 5. Milestones and Acceptance Criteria

> **Submission safety:** M0, M1 and M3 make a working VMM that boots Linux and clones it. **M6L comes immediately after M0** because it needs no VMM at all. It runs on the host, so the security result is banked early and does not depend on the hypervisor. M6 and M7 carry the contribution, and **M7 is the contribution**.

### 5.1 In scope, in build order

| Order | ID | Deliverable | Acceptance criterion | Status |
|---|---|---|---|---|
| 1 | **M0** | KVM skeleton | Hand-assembled guest code executes; port write observed; `cargo test` green | **Done** |
| 2 | **M6L** | Fork-safety demo, userspace only | Forked processes print identical entropy; shim makes them distinct | Next |
| 3 | **M1** | Linux boot | Kernel messages on stdout via the 8250 UART; shell prompt from the initramfs over the serial console | Planned |
| 4 | **M3** | Snapshot / restore / clone | A VM snapshotted mid-session resumes intact; N clones run concurrently | Planned |
| 5 | **M6** | In-guest fork safety | N clones: identical output before mitigation, distinct after | Planned |
| 6 | **M7** | Readiness barrier | Ready withheld until every watcher acknowledges; cost measured (E4) | Planned |
| — | ★ | **Final demo + report** | The demo in §8, item 6 | Target 15 Nov · deadline 30 Nov |

### 5.2 Future work

| ID | Deliverable | Acceptance criterion it would carry |
|---|---|---|
| **M2** | virtio-MMIO + console | virtqueue unit tests green via the FR-3.5 mock frontend |
| **M4** | Lazy restore | Probe confirms guest faults reach the `userfaultfd` handler; VM executes before RAM is populated |
| **M5** | Trace-guided prefetch + fleet seeding | CSV comparing cold / traced / fleet-seeded restore |

### 5.3 Milestone Notes

**M0** — Done. `/dev/kvm` is opened, a VM and vCPU are created, and 16 bytes of hand-assembled real-mode code write to an I/O port and halt cleanly. It has 15 unprivileged tests, one of them a negative control: an unhandled exit must produce a full register dump instead of a hang.

**M6L** — Pure userspace, no VMM. A process seeds a PRNG, forks N children, and each child prints random bytes and a UUID: identical output. Then the generation-aware shim makes the output distinct. This is the security result, banked before any hypervisor work.

**M1** — Expect the hardest debugging of the project here. On triple fault, capture exit reason, `RIP` and control registers rather than guessing; the M0 diagnostics exist for exactly this. M1 also loads the initramfs (FR-2.4) and takes UART input. The shell prompt check therefore moves here from M2, and M6 needs it anyway.

**M3** — Eager restore. A snapshot is guest RAM plus vCPU and device state written to a file. A clone is that file mapped copy-on-write, so N clones do not cost N copies of RAM.

**M6** — The generation device, the guest agent and the shim, inside the VM. Note C2: there is no ACPI, so the kernel's `vmgenid` driver never fires and the agent drives every reseed (FR-6.4).

**M7** — The contribution. Protect its schedule; do not let M6 polish consume it.

**M4 (future work)** — If ever picked up, **it begins with a probe**. Register a `userfaultfd` over guest RAM, run the guest, and confirm a fault reaches the handler. If it does not, the fallback is `KVM_MEM_READONLY`-based fault interception, a significant redesign that must not be discovered late.

---

## 6. Evaluation Plan

Two experiments are in scope. IDs are kept from version 1.0, and E1 and E2 are future work.

**E3 — Coverage: what today's mitigations reach, consumer by consumer.** Two clones (N = 2) from one snapshot. Each cell records whether the two clones' outputs are identical or distinct.

| Consumer | No mitigation | Kernel reseed (agent, FR-6.4) | Kernel reseed + shim (FR-6.5) |
|---|---|---|---|
| `getrandom()` syscall | | | |
| `getrandom()` via vDSO (guest kernel >= 6.11) | | | |
| glibc `arc4random` | | | |
| OpenSSL `RAND_bytes` | | | |
| Runtime PRNG seeded once at startup | | | |
| Secret derived before the snapshot | | | |

The prediction is falsifiable. Coverage will be per-consumer: the kernel-reseed column should go distinct for the first three rows and stay identical for OpenSSL and the startup-seeded PRNG. The derived-secret row should stay identical under every mitigation. If kernel reseed alone fixes OpenSSL, the shim's value shrinks to the bottom row, and that is reported.

The table may report less than six independent results. In glibc >= 2.36, `arc4random` is a thin wrapper over `getrandom()`, so those rows may coincide; report that rather than present them as independent results. The vDSO row is marked not applicable if the pinned guest kernel predates 6.11.

Changed from version 1.0, which swept N over {2, 4, 8, 16}. That axis only produces one bit: if the state is identical every clone collides, and if the mitigation works none do.

**E4 — Barrier cost.** Measures:

- the time from resume to all-watchers-acknowledged;
- the delay the barrier adds to the ready signal;
- the residual unsafe window in timeout and disabled modes (zero by construction in strict mode).

Each is swept over watcher count {1, 2, 4, 8}, barrier mode {strict, timeout, disabled}, and guest memory size. Each is reported as a fraction of total eager restore time, which is measured in the same runs.

Memory size is swept *downward* deliberately. As restore gets faster, the barrier's fixed cost (scheduling the agent, one acknowledgement round trip) becomes the dominant term. That lets the result be extrapolated to the lazy-restore regime without building it.

**Future work.**
- **E1:** restore latency across eager, cold lazy, traced and fleet-seeded restore.
- **E2:** prefetch effectiveness against cluster size and lead distance.
- E4 against prefetch aggressiveness, and with safety-aware prefetch (FR-5.10).

---

## 7. Risks

| Risk | Impact | Mitigation |
|---|---|---|
| Boot debugging overruns | Delays M3, M6, M7 | Pinned known-good `vmlinux`; exit diagnostics built in M0; M6L banks the security result without a VM; fallback per §2.1 (barrier over Firecracker) |
| Novelty challenged as prior art | Credibility of the whole project | Credit Brooker et al. (2021) up front; claim implementation, placement and measurement only (§1.5) |
| Guest kernel predates 6.11 | vDSO row of E3 not measurable | Pin a guest kernel >= 6.11, or report the row as not applicable |
| Arch kernel update changes behaviour mid-project | Confusing regressions | Record host kernel version; re-run `probe-env.sh` after any update; avoid `-Syu` during critical weeks |
| M7 squeezed by M6 polish | Loses the contribution | M6L banks the security result early; M6 is then incremental |
| Scope creep into virtio, lazy restore, prefetch, SMP, migration | Schedule loss | Future work or out of scope per §1.3 |

---

## 8. Deliverables

1. `tinyvmm` source, building with `cargo build --release` on stock Arch.
2. Test suite passing unprivileged via `cargo test`.
3. Benchmark harness and raw CSVs under `bench/results/`.
4. Plot-generation scripts reproducing every figure.
5. Design document covering boot path, snapshot format, generation-device protocol, barrier state machine.
6. Fork-safety demo (`scripts/forksafety.sh N`): N clones from one snapshot. With the barrier off, every clone prints the same "random" value. With it on, each prints a different value, and no clone is marked ready until it has reseeded.
7. Final report positioning the work against VMGENID, the vDSO `getrandom()` generation counter, CRaC and SnapStart, and SysGenId (Brooker et al., 2021). REAP and FaaSnap are positioned as future work.

---

## 9. References

- Brooker, M., Catangiu, A., Danilov, M., Graf, A., MacCarthaigh, C., Sandu, A. *Restoring Uniqueness in MicroVM Snapshots*, arXiv:2102.12892, 2021
- Catangiu, A. *System Generation ID driver and VMGENID backend*, LKML v1–v7 (unmerged)
- Garfinkel, T. and Rosenblum, M. *When Virtual Is Harder Than Real*, HotOS 2005
- Ristenpart, T. and Yilek, S. *When Good Randomness Goes Bad: Virtual Machine Reset Vulnerabilities and Hedging Deployed Cryptography*, NDSS 2010
- Everspaugh, A. et al. *Not-So-Random Numbers in Virtualized Linux and the Whirlwind RNG*, IEEE S&P 2014
- `drivers/virt/vmgenid.c`, Linux >= 5.18; vDSO `getrandom()`, Linux >= 6.11
- Firecracker, `docs/snapshotting/random-for-clones.md`; `docs/snapshotting/snapshot-support.md` (VMClock)
- UAPI group, *VMClock: Efficient Time Synchronisation for Virtual Machines* (specification)
- Ustiugov, D. et al. *Benchmarking, Analysis, and Optimization of Serverless Function Snapshots* (REAP), ASPLOS 2021 — future work
- Ao, L. et al. *FaaSnap: FaaS Made Fast Using Snapshot-based VMs*, EuroSys 2022 — future work
- Linux KVM API documentation, `Documentation/virt/kvm/api.rst`
- Linux x86 boot protocol, `Documentation/arch/x86/boot.rst`
- Virtio 1.2 specification — MMIO transport, split virtqueues (future work)
