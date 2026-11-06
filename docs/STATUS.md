# Project status

**Current milestone: M7 — acceptance test passes and E4 measured, on branch
`m7-readiness-barrier`; awaiting verification before merge.**
**Next:** E3 (coverage table; setup per the 5 Nov kernel-pool finding), the
design document, and the report.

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
| Host glibc (copied into the guest from M6) | `2.44+r50+g1848099f063e-1` (`pacman -Q glibc`) |
| KVM API version | 12 |

---

## M7 — Readiness barrier ✅ (pending merge)

**Acceptance criterion:** ready withheld until every watcher acknowledges, and
the cost measured (E4). Met on 5 Nov.

Design: `docs/plans/m7-barrier-design.md`, approved 5 Nov (asynchronous-consumer
demo; watchers self-register and are saved in the snapshot; ready line on
`--ready-fd`). SRS amended to v1.3.

Run it: `./scripts/forksafety.sh 4` (acts e and f), and `./bench/run-all.sh` for E4.

Delivered (branch `m7-readiness-barrier`):

- **State machine** (`crates/genid/src/barrier.rs`): pure and clock-free
  (NFR-3). Strict, timeout and off modes; ready and all-acknowledged events
  with the residual unsafe window; a still-waiting report every second;
  deregistration; late registrants start out acknowledged. 16 unit tests.
- **Snapshot:** `GENID` section v2 adds the registry. v1 (M6) snapshots still
  restore, with no watchers.
- **Port:** I/O port 0x0f40, announced as `tinyvmm.barrier=0xf40`. `inl`
  registers, `outl` acknowledges or deregisters. Wire format in
  `devices::genid`.
- **Runtime** (`vmm-core/src/barrier.rs`): the barrier thread, timed from
  the moment before the restored vCPU first runs. `--barrier
  off|strict|timeout:MS`, `--ready-fd N`.
- **Guest:** `genid_barrier.h`. The agent acknowledges only after a real
  kernel reseed. `guest/demo/ticketd.c` is the asynchronous consumer.
- **Tests:** `tests/m7_readiness_barrier.rs`, 4 tests, with the test acting
  as the control plane on a real ready pipe. Passed 5 of 5.
  Mutation-checked: strict treated as off, ticketd acknowledging before it
  refreshes, and registry not saved are each caught. The ticketd mutation
  shows that a barrier is only as sound as its watchers' acknowledgements.

### The demo (forksafety.sh 4, acts e and f)

| Clones; the control plane sends a request the moment each is ready | ticketd key and nonce | State served | Unsafe window |
|---|---|---|---|
| barrier off: ready at resume | identical in all 4 | generation 1 (the snapshot's) | 502 ms |
| barrier strict: ready at 502 ms | distinct in all 4 | generation 2 (refreshed) | 0 |

### E4: what the barrier costs

Files: `bench/results/e4_barrier_{raw,summary,meta}.csv` and the plots
`e4_ready_delay.png`, `e4_unsafe_window.png`, `e4_vs_restore.png`. The sweep
covers watchers {1,2,4,8} × mode {strict, timeout:5, off} × RAM
{256,128,64} MiB, 10 runs each (360 restores), with a fresh snapshot per run.
The refresh time is 0, so the measurement isolates the mechanism (poll plus
acknowledgement); poll interval 10 ms.

Results (medians; the summary CSV has the IQRs):

- **Restore** takes 2.4–3.3 ms and doesn't depend on RAM size (64–256 MiB),
  because RAM is mapped copy-on-write, not copied.
- **Strict barrier, delay to ready:** about 1.7–1.9 ms with 1 watcher, about
  2.4–2.6 ms with 2, 3.4–4.9 ms with 4, and 4.2–6.6 ms with 8. That's 0.6×
  restore time for one watcher, rising to 1.5–2× for 8. The barrier thread
  releases 40–50 µs after the last acknowledgement.
- **Off, residual unsafe window:** 1.2–1.8 ms with 1 watcher, rising to
  3.3–7.8 ms with 8. That is the exposure strict mode removes, here with a
  zero refresh; with a real refresh the refresh dominates (502 ms in the demo).
- **Timeout 5 ms:** fires in 0–40 % of runs with 2–4 watchers and 60–70 % with
  8, leaving median windows of 0.7–3 ms at 8 watchers.
- **Method fix:** a first sweep took every snapshot at the same
  script-determined phase of the watchers' polls and measured that phase
  instead of the barrier (the delays zig-zagged with watcher count). It was
  discarded. The harness now pauses for a random 0–999 ms before each
  snapshot.
- **E4 IS PROVISIONAL (6 Nov): the delays mostly measure a restore artefact,
  not the barrier.** Investigated in worktree branch `e4-model-gap`:
  - **Timer restore.** `KVM_SET_PIT2` restarts the PIT one-shot with its
    **full** saved count from the moment of the ioctl. The saved
    `count_load_time` is ignored (`kvm_pit_load_count` → `create_pit_timer`
    at now + interval; checked in the kernel source, `arch/x86/kvm/i8254.c`).
    The snapshot's count was about 2.66 ms, so the restored guest's first
    timer interrupt arrives about 1.1 ms after resume, whatever the true
    remaining time was.
  - **Watchers overdue at the snapshot.** In 9 of 11 instrumented runs, the
    watcher had already missed its 10 ms wake when the snapshot froze the
    guest. It ran at that first interrupt, about 1 ms after resume. The cause
    of the missed wake is **not found**: it occurs only in runs that take a
    snapshot, never in an idle guest or a busy one without a snapshot.
  - **Refuted:** guest time advancing during the restore. Only 0.10–0.18 ms
    passes between the TSC write and the first KVM_RUN.
  - **So the measured ~1.8 ms floor and its growth with k** are the
    timer-reload residue plus sequential per-watcher handling on one vCPU,
    not poll phase. Don't present the 10·k/(k+1) comparison. Don't quote E4
    as the barrier's cost until the restore timer is fixed (or each watcher's
    phase is recorded) and E4 is rerun. Decision pending with the user.
- **Reproducibility:** the plots come from the CSVs via `bench/plot_e4.py`.
  The plotting venv is pinned in `bench/requirements.txt` (matplotlib 3.10.7;
  no package newer than two weeks when pinned). The palette is the dataviz
  reference slots 1–3. The skill's palette validator could not run (no
  Node.js on the host), so identity is also carried by marker, line style
  and direct labels.

---

## M6 — In-guest fork safety ✅

**Acceptance criterion:** N clones print identical output before mitigation and
distinct output after. Met on 4 Nov.

Run it: `./scripts/forksafety.sh N` (the M6L form is now `./scripts/forksafety.sh N --userspace`).

Design decisions (agreed 4 Nov):

- **Guest libc:** the demonstrator is dynamic so that the shim can attach.
  The initramfs carries this host's glibc loader and `libc.so.6`, and the agent
  is static. SRS amended to v1.2 (FR-6.6).
- **Crates:** `crates/genid` holds the generation state (counter + UUID, bump
  on restore, snapshot encoding). `crates/devices/genid.rs` holds the register
  page. `vmm-core` depends on `genid`.
- **Shim source:** the shim reads the device directly, one MMIO exit per
  PRNG call. The agent polls separately, every 10 ms by default.

Delivered (branch `m6-fork-safety`):

- **Device (FR-6.1 to FR-6.3):** one read-only page at `0xd000_0000`, the start
  of the 32-bit MMIO gap (Firecracker's split). It holds the magic, the
  generation counter and a 16-byte UUID. Generation 1 at boot; each restore
  gets the saved value + 1 and a fresh UUID from `/dev/urandom`. The device is
  announced on the kernel command line as `tinyvmm.genid=0xd0000000`, so guest
  code never maps physical memory on a plain host. Saved in the snapshot's
  `GENID` section. A Pc VM's RAM must end below the gap.
- **Probe first:** BusyBox `devmem` through `/dev/mem` read the magic,
  generation and UUID exactly before any guest code was written.
- **Agent (FR-6.4):** `guest/agent/genid_agent.c`. On a change it writes the
  UUID to `/dev/urandom`, then issues `RNDADDENTROPY` (128 bits credited) and
  `RNDRESEEDCRNG`. A reseed takes about 0.1–0.5 ms. Watcher notification is
  FR-7 (M7).
- **Shim (FR-6.5):** M6L's descriptor path, plus the device path
  (`guest/include/genid_mmio.h`).
- **Demonstrator (FR-6.6):** `guest/demo/vmdemo.c`, the same workload as
  `forkdemo` (now in `workload.h`), serving one request per line written to
  a FIFO after each restore.
- **Negative control:** `tinyvmm --restore … --genid-no-bump` keeps the
  parent's generation and UUID.
- `tinyvmm --no-hw-rng` (boot only; clones inherit it): hides RDRAND/RDSEED.
- **Compatibility:** snapshots taken before M6 have no `GENID` section and no
  longer restore. Raised with the user on 5 Nov.
- `crates/vmm-core/tests/m6_fork_safety.rs`: 4 clones plus 2 controls, plus the early-restore test.

What the M6 test pins down: across 4 clones, the plain application's bytes,
UUID and nonce are identical, and the shimmed one's are all distinct. The
pre-snapshot secret is identical everywhere, and the agent reseeded in every
clone. In the 2 no-bump controls, the shimmed output stays identical and the
agent never fires.

Third M6 test (added 5 Nov, after the E3 investigation): a clone restored
before its kernel CRNG is ready. The guest boots with `--no-hw-rng`, which
hides RDRAND and RDSEED, and is snapshotted early. The test asserts that the
CRNG was not ready at snapshot time. The agent must log a deferred reseed,
stay alive, and complete the reseed once the CRNG is ready (forced with a
blocking `/dev/random` read, so the test doesn't depend on idle-guest entropy
rates). The original agent died with `RNDRESEEDCRNG: ENODATA`. Passed 5 of 5.

Mutation checks, each re-run against the real guest:

| Broken on purpose | Caught? |
|---|---|
| Agent treats ENODATA from RNDRESEEDCRNG as fatal (the original bug) | yes (loud timeout) |
| VMM gives every clone the parent's UUID (counter still bumped) | yes |
| VMM does not bump the generation | yes (no reseed; loud timeout) |
| Shim reseeds from the PID instead of the UUID | yes: VM clones share PIDs, which is why PID-based fork detection (OpenSSL's) is blind to VM cloning |

### Finding for E3: the kernel pool heals itself (investigated 5 Nov)

The pinned 5.10.245 kernel carries the backported 5.18 `random.c` design.
Confirmed against its source and in experiments (worktree branch
`e3-kernel-pool-investigation`, not for merging):

- Between reseeds, CRNG output is deterministic, so clones of one snapshot
  start out **identical** at the kernel level.
- Each read first reseeds if the seed is older than max(1 s, uptime/2) during
  the first 120 s of uptime, or 60 s after that (`crng_has_old_seed`). A
  reseed mixes in RDSEED/RDRAND (or the TSC) and interrupt timing, which
  differ per clone. So **clones heal by themselves at their first reseed after
  restore**, even with no agent. Hiding RDRAND doesn't change this.
- The M6 snapshot was taken about 2.6 s after boot, so the window was about
  1 s: that is why agent-less clones already differed.
- Reproduced: force `RNDRESEEDCRNG` just before a snapshot taken about 30 s
  after boot. Agent-less clones are then byte-identical for `getrandom()` and
  `/dev/urandom` until the window closes; clones with the agent are distinct.
  No VMM change needed.

Consequences:

- **The headline demo is unaffected.** Userspace PRNG state and secrets
  derived before the snapshot never heal.
- **E3's kernel rows** (getrandom, urandom, arc4random-via-getrandom) report
  "identical within the self-heal window, distinct after", measured with the
  setup above, recording each read's uptime. At the kernel level the agent
  shrinks a ≤ 60 s window to one poll interval plus about 0.4 ms.
- **SRS §1.2 needs a qualifier** for kernel-level collisions. Wording to be
  proposed to and approved by the user; not yet changed.
- The investigation also found the agent's ENODATA bug, fixed above.

---

## M3 — Snapshot / restore / clone ✅

**Acceptance criterion:** a VM snapshotted mid-session resumes intact; N clones
run concurrently. Met on 3 Nov.

Run it: `./scripts/clone-fleet.sh N` (add `--fresh` to rebuild the base snapshot).

Design decisions (agreed 3 Nov):

- **Crate split.** `crates/snapshot` is the file format only (no KVM, no
  `unsafe`, unit-tested). `vmm-core` captures and restores KVM state and maps
  RAM, and now depends on `snapshot`. `devices` saves and loads UART state.
- **Format v1:** one file. A header page (magic `TVMMSNAP`, version, RAM
  offset and size, section table, CRC-32 over the metadata), then guest RAM as
  a raw page-aligned image. Zero pages are holes, so a 256 MiB guest takes
  ~35 MB on disk. KVM structs are stored as raw uapi bytes, with sizes asserted
  at compile time against `sizeof` measured on this host. Layout documented in
  `crates/snapshot/src/lib.rs`.
- **Trigger:** `tinyvmm --snapshot PATH [--snapshot-on MARKER]`. When the guest
  prints the marker (the initramfs `snapshot-now` helper does), the VMM
  completes the pending exit (`immediate_exit`), saves, and exits.
  `tinyvmm --restore PATH` resumes.

Delivered (branch `m3-snapshot`):

- `crates/snapshot`: format v1, 10 tests, including detection of every single
  flipped metadata bit.
- `crates/devices`: `SerialState` with a versioned encoding (3 more tests).
- `crates/vmm-core/src/vmstate.rs`: capture REGS, SREGS, XSAVE, XCRS, all 90
  saveable MSRs, LAPIC, events, CPUID, MP state, debug regs, PIC×2, IOAPIC,
  PIT2, clock. Restore in FR-4.5 order into a VM whose RAM is the snapshot
  mapped `MAP_PRIVATE` (`GuestMemory::from_file_private`).
- `scripts/clone-fleet.sh N`: the demo. It waits on output, never on sleeps.
- `crates/vmm-core/tests/m3_snapshot_clone.rs`: 2 tests on one shared
  snapshot. The M1 test now uses the shared harness in `tests/common/`.

Measured on this host (indicative only; E4 will produce the real CSVs):

| | |
|---|---|
| Restore (metadata + KVM state, RAM mapped lazily by the kernel) | 2–7 ms |
| Snapshot capture / write, 256 MiB guest | < 0.1 ms / 50–120 ms |
| 8 clones: total RSS vs total PSS | 165 MiB vs 22.7 MiB |

### What the M3 test pins down, and how it was checked

A guest builds up a shell variable, a tmpfs file, and a background loop
ticking every 0.1 s, then snapshots itself. A restore must see all three, the
loop still advancing, and the guest clock keeping pace with the host clock.
Four clones must all be at their prompt at once, each read back only its own
write, and leave the snapshot file's SHA-256 unchanged.

Mutation checks, each re-run against the real guest:

| Broken on purpose | Caught? |
|---|---|
| RAM mapped `MAP_SHARED` | yes (clones collide; snapshot corrupted) |
| PIT state not restored | yes (guest stalls; VMM deadline + C5 diagnostic) |
| irqchip state not restored | yes (same) |
| TSC MSR not restored | yes, by the host-clock check (guest stalled ~4 s while its TSC caught up) |
| TSC-deadline MSR not re-written after the LAPIC | **no**: this guest never uses the LAPIC timer |
| KVM clock restored with `REALTIME` flags | **no**: this guest's clocksource is `tsc`, not kvm-clock |

Both "no" rows are defensive code that follows KVM's documented rules but
can't be exercised by this guest. With no MP table, it leaves the LAPIC timer
masked and ticks on the PIT through the PIC. The code comments say so.

Flakiness: the M3 test passed 6 of 6 runs; the measured clock lag after
restore was within ±0.012 s, against a tolerance of 2 s.

---

## M1 — Linux boot ✅

**Acceptance criterion:** kernel messages on stdout via the 8250 UART; shell
prompt from the initramfs over serial. Met on 3 Nov, checkpoint A and B both
on day one. No backup-plan tier was needed.

Run it: `./scripts/run-guest.sh` (type `reboot -f` to stop the VM cleanly).

Delivered (branch `m1-linux-boot`):

- `scripts/fetch-guest.sh`: pinned, SHA-256-checked kernel (Firecracker CI
  5.10.245, no ACPI) and BusyBox 1.35.0 (musl) into `guest/cache/`.
- `guest/initramfs/` + `guest/tools/mkcpio.py`: rootless, deterministic newc
  initramfs (`make -C guest initramfs`).
- `crates/devices/src/serial.rs`: 16550A UART for COM1 (FR-3.1), 13 tests.
- `crates/vmm-core/src/boot.rs`: 64-bit boot protocol — ELF loader, zero page,
  e820, cmdline, initrd, identity-mapped page tables, GDT/IDT, long-mode
  registers. 10 tests.
- `Platform::Pc` in `vm.rs`: in-kernel PIC/IOAPIC/LAPIC, PIT, CPUID, LAPIC
  virtual-wire mode, FPU init, `IA32_MISC_ENABLE` fast strings; watchdog thread
  that kicks `KVM_RUN` at the deadline (needed because HLT no longer exits).
- `crates/vmm-core/src/pc.rs`: PC I/O bus (COM1, i8042 reset → clean stop).
- `crates/vmm-core/src/irq.rs`: interrupt lines over `KVM_IRQFD`.
- `crates/vmm-core/src/bin/tinyvmm.rs`: the `tinyvmm` command.
- C5 diagnostic now also dumps the six words at RSP (an exception frame, when
  stopped at an exception entry).
- `crates/vmm-core/tests/m1_linux_boot.rs`: drives the real binary — banner,
  `/init` marker, prompt, a command evaluated by the guest shell
  (`echo m1-$((6*7))` → `m1-42`), `reboot -f` → exit 0, no panic.

### The one real bug: a missing MSR

The first boot printed messages up to `HugeTLB registered`, then hung in a
page-fault loop. How it was found, all evidence-driven (CLAUDE.md rule 2):

1. Watchdog sampling: same RIP (`asm_exc_page_fault`) and CR2, no exits.
2. Exception frame from the new stack dump: a per-CPU read faulting.
3. Page walk: the direct-map PDPT (phys `0x2600000`, the kernel's `__brk_base`)
   had its only entry cleared.
4. A host thread polling that word timed it: cleared at ~64 ms.
5. A hardware write watchpoint (`KVM_SET_GUEST_DEBUG`) on it stopped the guest
   in `memmove`, called from printk's `record_print_text`, with a length of
   about −1 MiB.

Cause: tinyvmm did not set `IA32_MISC_ENABLE.FastStrings` (firmware does, and so
does Firecracker). Linux then clears ERMS, but host-passthrough CPUID still says
FSRM. 5.10's `__memmove` patches out its short-copy check because of FSRM, but
does not patch in `rep movsb`, which needs ERMS, so any copy under 32 bytes
underflows its length. Fix: set the MSR in `setup_pc_vcpu`. Mutation-checked:
without it the M1 test fails at the VMM deadline with a C5 diagnostic.

### Verification

```
cargo test --workspace         # 47 tests, all pass, unprivileged (1.4 s for the boot test)
cargo clippy --workspace --all-targets -- -D warnings   # clean
./scripts/run-guest.sh         # interactive shell
```

Known cosmetic: BusyBox's shell queries the cursor position (`ESC[6n`) at each
prompt; on a pipe it shows as `[6n`.

---

## M6L — Fork-safety demo, userspace only ✅

**Acceptance criterion:** forked processes print identical entropy; the shim
makes them distinct. Met.

Delivered (branch `m6l-fork-demo`):

- `guest/include/genid.h`: the generation record layout (magic, generation,
  UUID), which is the contract the M6 MMIO device will serve.
- `guest/shim/genid_shim.c`: `LD_PRELOAD` shim interposing `random`/`rand`/
  `srandom`/`srand`. It reseeds when the generation moves (FR-6.5) and never
  consults the PID, since a VM clone doesn't change one.
- `guest/demo/forkdemo.c`: the demonstrator (FR-6.6, host form). Harness and
  workload are kept separate; the harness stands in for the VMM, giving each
  forked child its own generation record on a fixed fd. `--no-device` is the
  negative control.
- `scripts/forksafety.sh N` (since M6: `--userspace`): the demo command, which exits 0 only if all three
  expectations hold.
- `crates/genid/tests/m6l_fork_safety.rs`: 5 tests, each subprocess under a
  wall-clock timeout, with guest components built once per run.

What the tests pin down:

1. Clones are genuinely separate processes.
2. Without the shim, bytes, UUID and nonce are identical across clones.
3. With the shim, all of them are distinct.
4. With the shim but no generation record, they stay identical. So the fix
   comes from the generation signal and nothing else.
5. A secret derived before the fork stays identical even with the shim. This
   is SRS gap 2, asserted so nothing can quietly claim otherwise later.

Mutation-tested: reseeding from the PID, never reseeding, and handing every
clone the same UUID are each caught by exactly one test. All runs passed 8 of
8 from a clean tree.

Known simplification: `srandom()` takes a 32-bit seed, so the shim folds the
128-bit UUID down to 32 bits. That is enough for clones to diverge, which is
what M6L measures; a production shim would replace the full generator state.

### Verification

```
$ ./scripts/forksafety.sh 4 --userspace     # PASS: 1/4 distinct without shim, 4/4 with, 1/4 with no record
$ cargo test --workspace        # 20 passed (15 M0 + 5 M6L), 0 failed
$ cargo clippy --workspace --all-targets -- -D warnings   # clean
```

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
