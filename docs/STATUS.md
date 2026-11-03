# Project status

**Current milestone: M0 — complete.**
**Next milestone: M6L** (fork-safety demo, userspace only — SRS §5 schedules it
before M1 deliberately, to bank the headline security result early).

**Scope:** SRS v1.1 (30 Oct 2026). Build order M0 → M6L → M1 → M3 → M6 → M7.
M2, M4 and M5 are future work. **Target: complete by 15 Nov 2026; hard deadline 30 Nov 2026.**

Host baseline, recorded per SRS A3 / NFR-5 — re-run `./scripts/probe-env.sh` after
any system update and confirm this still matches:

| Item | Value |
|---|---|
| Host kernel | `7.2.14-arch1-1` (was `7.2.4-arch1-2` at M0; re-probed 3 Nov, all checks pass) |
| CPU virtualization | Intel VT-x (vmx) |
| `/dev/kvm` | openable O_RDWR unprivileged |
| `vm.unprivileged_userfaultfd` | `1` |
| rustc / cargo | 1.98.0 |
| KVM API version | 12 |

---

## M0 — KVM skeleton ✅

**Acceptance criterion:** hand-assembled guest code executes; port write observed;
`cargo test` green. All three met.

Delivered:

- `scripts/probe-env.sh` — environment verification, exits non-zero on any failure.
- Cargo workspace with the crate layout from CLAUDE.md. Crates other than
  `vmm-core` are intentionally empty; each carries a doc comment naming the
  milestone it comes alive at.
- `crates/vmm-core`:
  - `memory.rs` — anonymous `mmap` guest RAM, registered via
    `KVM_SET_USER_MEMORY_REGION` (FR-1.2).
  - `vm.rs` — open `/dev/kvm`, verify API version 12, create VM and one vCPU,
    real-mode vCPU setup, `KVM_RUN` dispatch loop (FR-1.1, FR-1.5, FR-1.6).
  - `diagnostic.rs` — the C5 diagnostic: exit reason, `RIP`, `CS`, `CR0`/`CR2`/
    `CR3`/`CR4`/`EFER`, with bit decoding. Built at M0 rather than M1 on purpose.
  - `m0.rs` — the 16-byte real-mode payload and its driver.
- `cargo run --bin tinyvmm-m0` — the demo command.
- 15 tests, all passing unprivileged (C4).

**Deliberately not done at M0** (scope fence): FR-1.3 irqchip/PIT, FR-1.4 CPUID
filtering. A real-mode payload that writes a port and halts needs neither, and
untested code carried into M1 is a liability. They land with the boot path.

### Verification

```
$ ./scripts/probe-env.sh              # exits 0
$ cargo test --workspace              # 15 passed, 0 failed
$ cargo clippy --workspace --all-targets -- -D warnings   # clean
$ cargo run --release --bin tinyvmm-m0
  exit 0: KVM_EXIT_IO out port 0x03f8 <- [42]
  exit 1: KVM_EXIT_IO out port 0x03f8 <- [0a]
  stopped: Halted after 3 exits
```

### Note on the test suite

`unhandled_exit_produces_a_c5_diagnostic` is the negative control: it runs a guest
that reads unmapped guest physical memory and asserts the VMM aborts with a full
C5 dump instead of hanging. Without it the suite would only show that the happy
path passes — which is also what a VMM unable to detect failure would show.
