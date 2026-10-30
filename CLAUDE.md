# tinyvmm — Agent Working Agreement

A KVM-based VMM for a Cloud Computing course project. Full requirements in `docs/SRS.md`.
Read the SRS before starting any milestone. This file governs *how* you work.

---

## The two rules that matter most

**1. Never leave the tree in a state where nothing runs.**
Every milestone ends with a passing test and a demoable command. If a change breaks
a previously working milestone, fix it or revert it before moving on.

**2. Silent hangs are prohibited.**
A hung VM is undebuggable for you — you cannot see a frozen guest. Therefore:
- Every unhandled `KVM_EXIT_*` aborts with exit reason, `RIP`, `CR0`, `CR3`, `CR4`, `EFER`.
- Every blocking operation (`poll`, `read` on a uffd, virtqueue wait, barrier wait)
  has a timeout that logs context and aborts.
- Every guest-facing test harness runs under a wall-clock timeout.
If something hangs anyway, **add tracing and reproduce. Do not guess at a fix.**

---

## Scope fence

Work on **one milestone at a time**. Milestones beyond the current one are OUT OF SCOPE
and must not be started, stubbed, or "prepared for" unless explicitly asked.

Permanently out of scope unless the SRS changes: live migration, SMP guests, nested
virt, PCI transport, ACPI, graphics, a REST control plane, running stock distro images.

Do not add dependencies without asking. Do not restructure crates without asking.

---

## Commands

```bash
cargo build --release          # build
cargo test --workspace         # unit tests — MUST pass unprivileged, no sudo
cargo clippy -- -D warnings    # lint
./scripts/probe-env.sh         # verify /dev/kvm, uffd sysctl, vmlinux present
./scripts/run-guest.sh         # boot to console  (M1+)
./scripts/clone-fleet.sh N     # start N clones   (M3+)
./scripts/forksafety.sh N      # the headline demo (M6L / M6)
./bench/run-all.sh             # regenerate all CSVs
```

**No test may require `sudo`.** You cannot answer an interactive password prompt; a
privileged test will look like a hang and you will waste time debugging correct code.

---

## Repository layout

```
crates/vmm-core/      KVM setup, vCPU loop, memory, boot protocol
crates/devices/       UART, genid MMIO device  (virtio-MMIO, virtqueue, console, rng: future work)
crates/snapshot/      state capture, serialization, restore, CoW clone
crates/uffd-restore/  userfaultfd paging, trace record/replay, prefetch   (future work)
crates/genid/         generation counter, watcher registry, readiness barrier (S1)
guest/                vmlinux (pinned), initramfs build, guest agent, LD_PRELOAD shim
bench/                harnesses + results/*.csv + plotting
docs/                 SRS.md, design notes
```

Respect crate boundaries. They exist so edits stay local and so "work only in
`crates/snapshot`" is a meaningful instruction.

---

## Milestones

Current milestone is recorded in `docs/STATUS.md`. Update it when one completes.

Scope as of SRS v1.1 (30 Oct 2026). In build order:

| ID | Deliverable | Done when |
|---|---|---|
| M0 | KVM skeleton | Hand-assembled guest code writes to an I/O port; `cargo test` green |
| M6L | Fork-safety demo (userspace only, no VMM) | Forked procs print identical entropy; shim makes them distinct |
| M1 | Linux boot | Kernel messages on stdout via the 8250 UART; shell prompt from the initramfs over serial |
| M3 | Snapshot / restore / clone | Mid-session snapshot resumes with state intact; N clones run concurrently |
| M6 | In-guest fork safety | N clones: identical output before mitigation, distinct after |
| M7 | Readiness barrier | Ready withheld until every watcher acknowledges; cost measured (SRS E4) |

**Future work — do not start without being asked:** M2 (virtio-MMIO + console),
M4 (lazy restore), M5 (trace-guided prefetch + fleet seeding). The generation device is a
plain MMIO register region and the guest agent reseeds from its UUID, so nothing in scope
needs virtio. Trace-guided prefetch is published work (REAP); it is not a contribution here.

**Do not claim the readiness barrier as a new idea.** It was proposed in Brooker et al.,
*Restoring Uniqueness in MicroVM Snapshots* (AWS, 2021). The project's claim is building
it in the VMM and measuring its cost — see SRS §1.5.

**If M4 is ever picked up, it begins with a probe, before any implementation.** Register
a `userfaultfd` over guest RAM, run the guest, confirm a fault reaches the handler. If it
does not, STOP and report — the fallback (`KVM_MEM_READONLY` interception) is a redesign,
not a patch.

---

## Engineering standards

**Correctness over cleverness in `vmm-core`.** The KVM setup and boot path will be read
line by line by a human and defended orally. Comment every magic constant with its source
(`Documentation/arch/x86/boot.rst`, the KVM API doc, the virtio 1.2 spec). Prefer explicit
and verbose over compact.

**Test without a VM wherever possible.** Virtqueue descriptor handling, trace clustering,
snapshot serialization, and the barrier state machine must all be unit-testable in
isolation. When implementing virtqueue logic, write the host-side mock frontend first
(SRS FR-3.5) so ring bugs surface as test failures rather than guest hangs.

**Benchmarks emit CSV, never printed prose.** Median of >= 10 runs with IQR. Plots are
generated from CSVs; no hand-entered numbers anywhere.

**Unsafe Rust:** confined to `vmm-core` and `uffd-restore`. Every `unsafe` block carries a
comment stating the invariant that makes it sound.

---

## Git

One branch per milestone (`m3-snapshot`), commit at each working sub-step, merge only when
the acceptance criterion passes. I need to be able to say "M2 worked, M3 broke it" and get
back. Never force-push. Never amend a merged commit.

---

## When you are stuck

Say so, and say what you tried. Do not churn. Specifically:
- Guest won't boot → dump exit reason, `RIP`, control registers; compare the boot_params
  layout field by field against the boot protocol doc.
- Guest hangs in virtio → exercise the same path through the mock frontend.
- A test is flaky → make it deterministic or delete it. Flaky tests are worse than none.

Ask before: adding a dependency, changing a public interface between crates, altering the
snapshot file format, or starting work outside the current milestone.