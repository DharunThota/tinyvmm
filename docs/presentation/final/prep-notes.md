# Final presentation — prep notes

For: the final report / presentation deck `docs/presentation/final/2026EET2401_Final_Report.pdf` (24 slides; the report and the talk are the same deck).
Everything here was checked against the repository, `docs/STATUS.md`, the CSVs in `bench/results/`, and primary sources (see the last section) on 8 Nov 2026.

---

## How to use these notes

- **Timing.** Aim for about 20 minutes plus questions. Budget: introduction and related work (slides 1–7) 5 min; method (8–13) 6 min; results (14–20) 6.5 min; conclusion (21–24) 2.5 min. If time is short, compress slides 9, 10 and 20 (one sentence each); never skip 15, 16 or 19.
- **Names to say aloud.** The slides use no internal IDs. Say "the coverage experiment" (not E3), "the cost experiment" (not E4), and describe stages by what they did ("the Linux boot stage", "the snapshot stage"), not M0–M7. Internal IDs and file names further down are for your reference only.
- **Each slide below** has: *Say* (the talking points, in order), *Have ready* (numbers and facts you may be asked for), *If asked* (likely questions with accurate answers), and sometimes *Wording* (what to say, and what not to).
- **The three sentences to land** if nothing else does:
  1. Every clone of a snapshot starts with identical random-number state, and today's mitigations reseed it only *after* the clone is already declared ready.
  2. tinyvmm moves the wait into the VMM, the one component that owns the ready signal, and the demo shows identical keys with the barrier off and unique keys with it on.
  3. It costs milliseconds — about the last watcher's 10 ms poll — and the measurements match a simple model.

---

## Numbers cheat sheet

| What | Value | Source |
|---|---|---|
| Guest | Linux 5.10.245 (Firecracker CI build), BusyBox 1.35.0, 256 MiB default | `scripts/fetch-guest.sh` |
| Boot to shell | ~0.2 s of guest time (`Run /init` at ~0.18 s) | Linux boot stage |
| Restore (snapshot stage) | 2–7 ms; 256 MiB guest → ~35 MB snapshot file (sparse) | STATUS, snapshot stage |
| 8 clones | 165 MiB RSS vs 22.7 MiB PSS total | STATUS, snapshot stage |
| Restore (cost experiment) | 2.2–3.4 ms at 64/128/256 MiB | `e4_barrier_summary.csv` |
| Agent's kernel reseed | ~0.1–0.5 ms (median ~0.3 ms) | fork-safety demo |
| Strict delay to ready, 1 / 2 / 4 / 8 watchers | 3.0–5.8 / 5.6–8.4 / 5.9–8.0 / 9.7–13.3 ms | cost experiment (medians across RAM sizes) |
| Model (median of last of k 10 ms polls) | 5.0 / 7.1 / 8.4 / 9.2 ms | 10·0.5^(1/k) |
| Off: residual unsafe window, 1 → 8 watchers | 2.8–5.8 ms → 9.7–13.1 ms | cost experiment |
| Barrier release after last acknowledgement | median 8.5 µs, max 0.13 ms (120 strict runs) | `e4_barrier_raw.csv` |
| Strict delay ÷ restore time | ~1–5× (medians 1.1–4.8) | cost experiment |
| Timeout 5 ms | fires 3–7/10 runs at 1 watcher, 10/10 at 8; windows 4.6–7.1 ms at 8 | cost experiment |
| Demo (ticketd 500 ms refresh) | off: ready 0 ms, window ≈ 502 ms, keys identical; strict: ready ≈ 502 ms, window 0, keys distinct | `forksafety.sh 4` |
| Coverage experiment | 10 runs per column, every cell unanimous | `e3_coverage_table.md` |
| Tests | 107, all unprivileged | `cargo test --workspace` |
| Cost sweep | 360 restores: 4 watcher counts × 3 modes × 3 RAM sizes × 10 runs | `e4-barrier.sh` |

---

## Slide by slide

### 1 — Title (≈20 s)

**Say:** "When a serverless platform needs a hundred sandboxes in a hurry, it doesn't boot a hundred machines. It snapshots one and clones it. That's what makes it fast — and it's also what makes every clone identical, including the parts that were supposed to be random. This project is about the moment a clone is declared ready."

**If asked what tinyvmm is:** a virtual machine monitor written from scratch in Rust on the Linux KVM interface — one vCPU, no PCI, no ACPI, no virtio, no borrowed VMM components.

### 2 — Snapshots make serverless start fast (≈40 s)

**Say:**
- Boot is too slow for a request that is already waiting, so platforms boot once, warm up, snapshot, and restore copies on demand. AWS Lambda SnapStart is a production example.
- In this project a 256 MiB clone restores in about 2–3 ms, because restore installs saved state instead of booting, and RAM is mapped copy-on-write from the snapshot file.
- The catch: byte-identical memory means byte-identical random-number state.

**If asked "how does SnapStart work":** it restores Lambda functions from a snapshot of an initialized Firecracker microVM, and offers runtime hooks for code that must re-run after restore. Don't go into more detail than that.

### 3 — Clones share memory. Memory holds secrets. (≈60 s)

**Say:**
- Walk the timeline: t0 restore; t1 the platform declares the clone ready and traffic arrives; t2 the kernel pool is reseeded; t3 applications refresh. Nothing forces t1 to come after t3. The orange band is the residual unsafe window.
- The box on the left is real data from this project: three clones of one snapshot, each asked for a ticket key before refreshing, all served `c87dc9aa…`.
- Why it matters: two ECDSA signatures with one key and one nonce reveal the private key; reusing an AES-GCM nonce leaks the XOR of the two plaintexts and lets an attacker forge messages.

**Wording:** say "leaks the XOR of the plaintexts and allows forgery", **not** "reveals the plaintext" (the proposal's wording was imprecise).

**If asked "is this an attack?":** no. It's a hygiene property. The adversary is any client that talks to two clones and compares what they emit.

### 4 — Problem definition (≈50 s)

**Say:**
- Research question, read it.
- Three things shipping mitigations do not do: reach non-participating consumers; retract a secret derived before the snapshot; order the refresh before the traffic.
- This project closes the third with a barrier in the VMM, and measures the first two (the coverage experiment).

**Have ready:** OpenSSL's fork check is `getpid()`-based (verified in the OpenSSL 3.6 source); a VM clone keeps every PID inside the guest.

### 5 — A twenty-year-old problem (≈40 s)

**Say:**
- Garfinkel and Rosenblum named the problem in 2005; Ristenpart and Yilek showed real TLS and DSA key compromise from VM reset in 2010; Everspaugh et al. measured the Linux RNG under snapshot resume in 2014 and proposed the Whirlwind RNG.
- The right-hand column is context, not a claim: Catalyzer, REAP and FaaSnap make restore faster. The faster restore gets, the larger any fixed fork-safety cost becomes relative to it — which is why the cost experiment expresses the barrier's cost as a multiple of restore time.

**Wording:** REAP and FaaSnap are **not** claimed and **not** built; lazy restore and prefetch are future work.

### 6 — What ships today, and what each covers (≈60 s)

**Say:**
- VM Generation ID: the hypervisor changes an ID on restore and the guest kernel reseeds its CRNG (Linux driver since 5.18; Firecracker implements the device). It leaves userspace state, and a race.
- vDSO `getrandom()` (Linux 6.11, glibc 2.41): the userspace fast path is invalidated when the kernel reseeds. One path.
- VMClock: a generation counter userspace can map and `poll()`; Firecracker's documentation says that support was merged in Linux 7.0. It's a signal, with no acknowledgement and no gate.
- CRaC and SnapStart: runtime hooks, opt-in and per-runtime.
- Read the Firecracker quote: VMGenID "leaves a race window between resuming vCPUs and Linux CSPRNG getting successfully re-seeded."

**If asked "doesn't VMClock solve this?":** VMClock tells userspace *that* a restore happened, which is the role my generation page plays. It doesn't make anyone *wait*. The barrier is about who waits for whom before traffic, and that's still missing.

**If asked about versions:** VMGenID spec is Microsoft's (2012); Linux `vmgenid` 5.18 (and device-tree support in 6.10); vDSO getrandom 6.11; glibc 2.41 uses it for `getrandom` and `arc4random`. Don't claim more precision than that.

### 7 — The paper that owns this space — and the gap (≈60 s)

**Say:**
- Brooker et al., AWS, 2021: SysGenId, a userspace generation counter **with acknowledgement**, and `MADV_WIPEONSUSPEND` to erase marked memory before a snapshot. The SysGenId patch series reached v7 on the kernel mailing list; neither was merged.
- Read the §3.3 quote: control planes want to confirm all code has reacted "before sending an invoke". So the barrier idea is theirs, and I say so.
- The gap is placement: SysGenId's wait was inside the guest kernel, which doesn't own the signal that sends traffic to the clone. The VMM does.
- Claims: to our knowledge, the first implementation of this barrier in an open VMM, and the first measurement of its cost; per-consumer coverage, measured.

**Wording:** always "to our knowledge" for "first". Say "v7" about **SysGenId only**. Never claim the barrier *idea*, generation signalling, or the agent's reseed recipe.

**If asked "what is left to contribute then?":** the kernel declined the proposal; I'm not aware of an open VMM that implements the wait; nobody had measured its cost. Building it where it can actually bind, and measuring it, is the contribution.

### 8 — Method: put the gate where the ready signal is (≈50 s)

**Say:** walk the arrows. 1: after a restore the generation page holds a new generation and UUID; watchers read it (an MMIO exit). 2: once a watcher has refreshed, it acknowledges on port 0x0f40 (a port exit). 3: only then does tinyvmm write the ready line. Then the box: the barrier withholds the **signal**, not traffic — the control plane must wait for it, which is SysGenId's model.

**If asked "why not a readiness probe in the guest?":** with a cooperating guest the effect is similar. The difference is placement: the VMM creates the clone and answers the control plane, so it can enforce the ordering and measure it on the host's clock without trusting guest timestamps.

### 9 — Building a VMM on KVM (≈40 s)

**Say:** KVM loop; Linux booted directly in 64-bit mode by setting up what a bootloader would (kernel ELF, zero page, e820 map, page tables, GDT, registers); in-kernel interrupt controllers and timer; four small userspace devices. One rule shaped everything: no silent hangs — every unhandled exit or deadline ends in a register dump.

**If asked "why Rust?":** memory safety for a program full of raw pointers into guest memory; `unsafe` is confined to one crate and every block states its invariant.

### 10 — Snapshot, restore, clone (≈40 s)

**Say:** what is captured; the pending exit is completed before reading state (KVM only guarantees consistent state after re-entering `KVM_RUN`, so tinyvmm re-enters with `immediate_exit`); restore order matters (CPUID first, PIT last); a clone maps the file's RAM `MAP_PRIVATE`. Numbers: 2–7 ms restore; 8 clones 165 MiB RSS but 22.7 MiB PSS.

**If asked "what's PSS?":** proportional set size: each shared page is divided between the processes sharing it, so total PSS is the real memory cost of the group.

### 11 — The generation signal and in-guest mitigations (≈50 s)

**Say:**
- The page: generation (1 at boot, +1 per restore) and a 128-bit UUID of fresh host randomness. Siblings share a generation but never a UUID.
- The shim interposes `random`/`rand`, checks the generation on every call, reseeds from the UUID when it moved, never uses the PID.
- The agent follows Firecracker's documented recipe: write to `/dev/urandom`, `RNDADDENTROPY`, `RNDRESEEDCRNG`. It acknowledges only after the reseed succeeds.
- The 5.10 guest has neither ACPI nor a vmgenid driver, so the agent drives every kernel reseed.

**Wording:** the agent's recipe is Firecracker's, not mine — say so before anyone asks.

**If asked "how does the guest find the page?":** it's announced on the kernel command line (`tinyvmm.genid=0xd0000000`), like virtio-MMIO devices, and mapped from `/dev/mem`. Guest code never touches physical memory unless that parameter is present — important because the shim also runs on plain hosts.

### 12 — The readiness barrier (≈60 s)

**Say:** the protocol in three instructions (register with `inl`, acknowledge or deregister with `outl`). The registry is saved in the snapshot, so after a restore the VMM knows exactly who owes an acknowledgement. Modes: strict, timeout, off. The state machine is pure — time is passed in — so every decision is unit-tested without a VM. Definition: the residual unsafe window is ready → last acknowledgement; zero in strict mode; a lower bound on exposure.

**If asked "why a lower bound?":** the exposure that really matters ends when the last stale derived value is overwritten inside the application, which the VMM cannot observe.

**If asked "what if a watcher dies?":** it can't acknowledge, so strict mode waits — but says so every second ("still waiting for watchers [2] after N s"), and the VMM's own timeout bounds the run. Watchers deregister on exit; a crash without deregistration is a stall, reported, not silent.

### 13 — How it was built and verified (≈40 s)

**Say:** six milestones, each ending in a passing acceptance test that drives the real binary with the real guest. 107 tests, none needs root. After writing each acceptance test I broke the code on purpose in the ways most likely to happen, to check the test notices.

### 14 — The vulnerability and the fix, inside VMs (≈50 s)

**Say:** read the table top to bottom. Then the box: a shim that reseeds from the PID leaves every clone identical — because a VM clone keeps its parent's process IDs. That's the structural reason PID-based fork detection (OpenSSL's) can't see VM clones.

### 15 — The barrier, live (≈60 s) — the money slide

**Say:** ticketd refreshes its key 500 ms after a generation change. The script plays the control plane: it waits for each clone's ready line and sends one request at once. Barrier off: ready at 0 ms, every clone serves the snapshot's key, window ≈ 502 ms. Strict: ready ≈ 502 ms after resume, every key distinct, window 0. Then: timeout mode releases at its deadline and names the late watcher; and a watcher that acknowledges *before* refreshing lets the barrier release in about 4 ms with stale state — the barrier is only as sound as its watchers' acknowledgements.

**Live demo:** `./scripts/forksafety.sh 4` (about 2 seconds; prints acts a–f with `[ok]` and `PASS`), then the `grep` commands that show the actual identical and distinct values. Full steps, an optional two-terminal version, and fallbacks: `demo-runbook.md`. Fallback: show this slide.

### 16 — Coverage: which consumers do today's mitigations reach? (≈50 s)

**Say:** two clones per snapshot, fresh snapshot each run, 10 runs per column, every cell unanimous. Kernel reseed fixes the kernel-backed rows; the shim fixes the PRNG row; OpenSSL and the derived secret stay identical under everything; vDSO is not applicable on 5.10 (checked: its vDSO exports no getrandom).

### 17 — What the coverage experiment tells us (≈60 s)

**Say:**
- The kernel heals itself, eventually: deterministic between reseeds; it reseeds from per-clone entropy once its seed is older than max(1 s, uptime/2), or 60 s after two minutes up. So the coverage experiment forces a reseed just before each snapshot and reads at once — all 80 kernel reads were inside that window, so the agent's column really is the agent's doing. The agent cuts the window to one poll; an agent that skips `RNDRESEEDCRNG` leaves clones identical.
- OpenSSL: its DRBG reseeds after a fork only when `getpid()` changes, and a VM clone keeps its PIDs. It would have to become a watcher.
- `arc4random` tracks `getrandom()`: not an independent result. Every row matched the prediction written down before the experiment.

**If asked "so is the kernel problem solved?":** on this kernel the kernel-level collision is bounded in time (seconds, up to a minute); userspace state and derived secrets are not bounded at all. The agent makes the kernel part immediate.

### 18 — Cost: what does the barrier add? (≈60 s)

**Say:** 360 restores. The model: the barrier waits for the last of k watchers' 10 ms polls; the median of that is 10·0.5^(1/k) ms — the dashed line. Strict follows it; timeout flattens at 5 ms; off is zero by definition.

**Wording:** "matches the model within the sampling spread of 10 runs" — don't say "fits exactly".

### 19 — The barrier's cost in numbers (≈50 s)

**Say:** read the table. Restore is 2–3 ms at every RAM size because RAM is mapped, not copied. Strict costs about 1–5× restore; the barrier itself releases a median 9 µs after the last acknowledgement, so the cost is the poll interval, not the gate. Timeout 5 ms fires most of the time from two watchers up.

**If asked "is 10 ms polling necessary?":** no, it's the simplest notification without a guest driver. Interrupt-driven notification (a guest driver, or VMClock's `poll()`) would cut the cost toward the acknowledgement round trip. That's future work.

### 20 — The exposure the barrier removes (≈30 s)

**Say:** with zero refresh time the off-mode window is milliseconds; with a realistic refresh it's the refresh (≈ 500 ms in the demo). Strict makes it zero; timeout bounds the wait, not the exposure.

### 21 — Limitations (≈40 s)

**Say:** read them; don't apologise. The important ones: one guest kernel (so no vDSO row); polling dominates cost; watchers must cooperate and acknowledge honestly; no mechanism can retract a derived secret; OpenSSL isn't covered.

### 22 — Conclusion (≈40 s)

**Say:** answer the research question in one breath each. Where: at the VMM, because it both creates the clone and declares it ready. Cost: milliseconds, about the last watcher's poll. Coverage: kernel reseeds reach kernel-backed consumers only; userspace state needs watchers; derived secrets need erasure before the snapshot.

### 23 — Future work (≈30 s)

**Say:** make it cheaper (interrupt-driven notification; lazy restore, where the barrier's fixed cost would dominate; safety-aware prefetch of the watchers' pages); widen coverage (OpenSSL as a watcher; erasing marked secrets; newer guest kernels with vDSO getrandom and VMClock; SMP). Everything is reproducible: `cargo test`, `forksafety.sh`, `bench/run-all.sh`, `docs/DESIGN.md`.

### 24 — Thank you

Stop. Take questions. One-line restatement if there's a pause: "AWS proposed this wait for the kernel in 2021 and it wasn't merged; this project builds it in the VMM, where the component that creates the clone can actually enforce it, and measures what it costs — milliseconds."

---

## Question bank

| Question | Answer |
|---|---|
| Doesn't the kernel already fix this? | Partly. VMGenID (5.18+) reseeds the kernel CRNG; vDSO getrandom (6.11) and VMClock reach some userspace paths. None makes the platform wait before routing traffic; Firecracker's own docs describe the race window. And PRNGs in process memory, OpenSSL's DRBG and derived secrets are outside what a kernel reseed reaches (the coverage experiment). |
| Why not do this in Firecracker? | It was the fallback plan. Owning the VMM makes the ordering enforceable and measurable on the host clock, and kept every device under my control. The mechanism is small and could be ported. |
| Isn't strict mode a denial-of-service risk? | A dead watcher stalls strict mode. It's reported every second and bounded by the VMM's timeout; timeout mode exists for exactly this trade-off. A real deployment would pick per-workload. |
| Can a malicious guest fake acknowledgements? | Yes. The barrier assumes cooperative watchers; a lying watcher defeats it (the ticketd mutation shows this). The threat model is accidental reuse, not a hostile guest. |
| Why is the residual window a lower bound? | It ends at the last acknowledgement; the real exposure ends when the last stale derived value is overwritten inside the application, which can't be observed from the VMM. |
| Why only 10 runs? | It's the minimum the project's requirements set. Individual medians are noisy; the agreement with the model across 12 configurations per mode is the robust result. |
| Why does restore not depend on RAM size? | RAM is mapped copy-on-write from the file, not copied; pages are faulted in as the clone touches them. That fault cost is not in the restore time (a stated limitation). |
| Is your agent new? | No. Its reseed is Firecracker's documented recipe. What's new is that it's a barrier watcher: it acknowledges only after the reseed succeeds. |
| What about `MADV_WIPEONSUSPEND`? | Brooker et al.'s proposal for erasing marked memory before a snapshot. Not merged, not built here; it's the only way to deal with derived secrets, and it's future work. |
| Why a port and not MMIO for acknowledgements? | A single 32-bit `OUT` is atomic across processes, registration returns an id in one `IN`, and a port exit is cheap. A boot trace showed nothing else touches 0x0f40. |
| How do you know the barrier's timestamps are right? | They're taken by the VMM on the host's monotonic clock; no guest timestamp is used. A unit test also guards the snapshot-clock bug (see "What went wrong"). |
| How is the coverage experiment's kernel row valid if the kernel heals itself? | It forces a kernel reseed right before each snapshot and reads immediately; every one of the 80 kernel reads fell inside the self-heal window. |
| What went wrong along the way? / How did you debug? | Four VMM bugs, each found by evidence, not guessing. (1) The first Linux boot hung: tinyvmm didn't set the fast-strings bit that firmware sets, so Linux believed contradictory CPU features and `memmove` underflowed; found with a hardware write watchpoint on a page-table entry. (2) The agent died with `ENODATA` when a clone was restored before its CRNG was ready; now it defers. (3) `KVM_SET_PIT2` restarts a one-shot timer's full count and KVM exposes no remaining time; clones now take one immediate tick. (4) Snapshots recorded the guest clock up to 20 ms in the future, because a thread join slept between stopping the guest and reading its clock. |
| Did the cost measurements work first time? | No. They disagreed with the model three times: every snapshot was taken at the same poll phase; snapshots were triggered by the guest's own console output; then bugs (3) and (4). Each time the cause was found before the experiment was changed. The final data matches the model. |

---

## What changed since the proposal (so you don't contradict it unknowingly)

- **Related work now includes VMClock** (userspace generation counter + `poll()`, merged in Linux 7.0 per Firecracker's docs). It narrows the claim to the wait/acknowledgement, which is what the barrier is.
- **"Both reached v7"** → only the SysGenId series is documented as v1–v7; say "neither was merged".
- **AES-GCM wording** corrected (XOR of plaintexts + forgery).
- **The agent's reseed recipe** is credited to Firecracker's documentation.
- **The barrier withholds the signal, not traffic** — the control plane must wait for it (SysGenId's model).
- **Kernel-level collisions are time-bounded** on this kernel (self-heal); the proposal implied they were permanent.
- **The demo** uses `ticketd`, an asynchronous consumer, because a per-call shim is safe without any barrier.
- **The requirements document** (`docs/SRS.md`) is now v1.4 with these corrections.

---

## Sources checked (8 Nov 2026)

- Firecracker `docs/snapshotting/random-for-clones.md`: VMGenID support in Linux since 5.18 (ACPI) and 6.10 (device tree); the "race window" quote; the `RNDADDENTROPY` + `RNDRESEEDCRNG` recipe.
- Firecracker `docs/snapshotting/snapshot-support.md`: VMClock `vm_generation_counter`, `mmap()` and `poll()`; "merged in Linux kernel v7.0"; backports to Amazon Linux microVM kernels.
- UAPI group VMClock specification (the `vm_generation_counter` field).
- OpenSSL 3.6.0: `crypto/threads_pthread.c` (`openssl_get_fork_id()` returns `getpid()`), `providers/implementations/rands/drbg.c` (reseeds when the fork id changes).
- Linux `arch/x86/kvm/i8254.c` (`KVM_SET_PIT2` → `kvm_pit_load_count` → full-count restart; `count_load_time` not updated for channel 0).
- The pinned guest's kernel config: `CONFIG_ACPI` off, no vmgenid driver.
- Brooker et al. arXiv:2102.12892 §3.3 (the quoted sentence).
