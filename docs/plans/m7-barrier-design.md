# M7 design: the readiness barrier

**Status: APPROVED (5 Nov): async-consumer demo, self-registering watchers saved in the snapshot, ready line on `--ready-fd`.**

Requirements: SRS FR-7.1 to FR-7.5, E4, and §8 item 6 (the final demo). The barrier
idea is Brooker et al. 2021 §3.3. What this project claims is building it in the
VMM and measuring what it costs (SRS §1.5).

## 1. The problem the barrier solves, stated precisely

M6's shim checks the generation **on every PRNG call**. A process protected that
way is safe from the moment a clone resumes, with or without a barrier. The
barrier matters for consumers that **react asynchronously**: they hold
generation-dependent state and refresh it *after* noticing the change. Examples:

- a pool of pre-generated nonces or one-time keys;
- a TLS session-ticket key, or a cached key pair;
- a connection pool or session cache keyed by random IDs;
- the kernel CRNG itself, until the agent's reseed lands.

Between resume and the end of the refresh, such a consumer serves stale,
clone-identical values. The barrier holds the clone's **ready** signal until
every such consumer has said "refreshed for generation G". The control plane
routes no traffic before ready, so no request sees stale state.

So the demo needs one of these consumers. The M6 demonstrator, protected per
call, can't show a difference between barrier on and off.

## 2. Model

```
 guest                                              VMM (tinyvmm)
 ─────                                              ─────────────
 watcher process ── inl  BARRIER_PORT ─ register ──▶ registry: id → last acked generation
   (poll thread)  ◀─ id ──────────────────────────
   sees generation G on the device                   restore: generation G, barrier armed
   refreshes its state (takes time)                  vCPU thread ── ack(id, G) ──▶ barrier thread
   outl BARRIER_PORT ← ack(id, G) ───────────────▶   barrier thread: all acked? timeout?
                                                     ──▶ "ready" line on --ready-fd
```

- **Watcher:** an in-guest process registered with the VMM. The agent is one
  (it acknowledges after the kernel reseed), and so is each async consumer.
- **Register** (FR-7.1): `inl(BARRIER_PORT)`. The VMM allocates an id and
  returns it in the same instruction, so no second step can race. Ids start
  at 1; 0 means "registry full".
- **Acknowledge** (FR-7.2): `outl(BARRIER_PORT, id << 24 | (G & 0xffffff))`.
  One 32-bit write, so it's atomic between processes. It carries 8 bits of id
  (up to 255 watchers; E4 needs 8) and the low 24 bits of the generation. The
  VMM compares those against the low 24 bits of the current generation:
  a wrap needs 16 M restores in one lineage.
- **Deregister:** `outl(BARRIER_PORT, id << 24 | 0)`, sent from an `atexit`
  handler, since generation 0 is never issued. A watcher that dies without
  deregistering blocks a strict barrier. That's reported by id, never a
  silent hang (§5).
- **Port:** `0x0f40`, chosen because a full boot trace touches no unemulated
  port except 0x60/0x64 (i8042) and 0x87 (DMA page register, I/O delay).
  Guest processes gain access with `ioperm(0x0f40, 4, 1)` (root).
- **Notification:** each watcher runs its own poll thread on the generation
  register (default every 10 ms, the agent's interval). No new guest
  mechanism: an interrupt would need a kernel driver (SRS C3).
- **Snapshot:** the registry is part of the `GENID` device state (FR-4.3).
  On restore, every registered watcher owes an acknowledgement for the new
  generation. A watcher that registers *after* restore starts out
  acknowledged.

## 3. The barrier state machine (crates/genid, pure, NFR-3)

Inputs: the registry, the mode, acknowledgements and the clock.

- **Strict:** ready when every registered watcher has acknowledged the current
  generation.
- **Timeout T:** the same, or at resume + T, whichever comes first. A timeout
  release records which watchers were missing.
- **Disabled:** ready at resume. This is today's behaviour, and the baseline.

It is a pure function of (registry, acknowledgements, mode, elapsed time), so it
is unit-tested with no VM (NFR-2, NFR-3). The VMM drives it from a barrier
thread that receives acknowledgements from the vCPU thread over a channel. A
thread is needed because a timeout must fire even when the guest makes no
exits.

**Ready signal:** `--ready-fd N` makes the VMM write one line per release to file
descriptor N (a pipe or FIFO from the control plane):

```
ready generation=2 mode=strict resume_to_ready_us=212345 resume_to_last_ack_us=212345 watchers=3 missing=
```

Without `--ready-fd`, the same line goes to stderr.

## 4. What E4 measures (FR-7.5), all on the VMM's monotonic clock

- `resume_to_last_ack`: from the first KVM_RUN after restore to the last
  acknowledgement.
- `resume_to_ready`: what the barrier adds to the ready signal.
- **Residual unsafe window** = max(0, last_ack − ready). Zero by construction
  in strict mode; the measured exposure in timeout and disabled modes. It is
  reported as a **lower bound** (SRS §1.4).
- **Restore time**, measured in the same runs, as the denominator.
- **Sweep:** watchers {1, 2, 4, 8} × mode {strict, timeout, disabled} × RAM
  {256, 128, 64 MiB}, ≥ 10 runs each, median and IQR, CSV to `bench/results/`
  (FR-8). Plots via matplotlib in a project venv (approved 3 Nov).

## 5. Failure handling (CLAUDE.md rule 2)

- **Strict mode** never hangs silently. Every 1 s it logs
  `barrier: still waiting for watchers [ids] after N s`, and the VMM's
  `--timeout` still bounds the whole run.
- **Misbehaving guests:** an acknowledgement from an unknown id, or for a
  generation other than the current one, is logged and ignored. So are
  registrations past 255.

## 6. Guest side

- `guest/include/genid_barrier.h`: register, acknowledge and deregister,
  header-only.
- **Agent:** registers at start and acknowledges after each successful kernel
  reseed. A deferred reseed (the M6 ENODATA case) acknowledges only once it
  completes.
- **Demo consumer** (`guest/demo/ticketd.c`, FR-6.6 extended): holds a
  pre-generated "session ticket key" and a nonce pool, and serves requests from
  them without re-checking the generation per request, as a real server does.
  Its watcher thread refreshes them on a generation change, taking a
  configurable `--refresh-ms` (default 200 ms, standing in for key generation
  and cache rebuild), then acknowledges. Seeded from `getrandom()` after the
  refresh, so the refreshed state is unique per clone (the agent has reseeded
  the kernel by then).

## 7. The final demo (SRS §8 item 6)

`forksafety.sh N --barrier {off,strict}`: N clones. The "control plane" (the
script) waits for each clone's ready line, then sends one request at once.

- **Barrier off:** ready at resume. The request lands inside the 200 ms refresh,
  and every clone serves the **same** ticket key and nonce. The script reports
  each clone's measured unsafe window, about 200 ms.
- **Barrier strict:** ready only after the agent and `ticketd` have
  acknowledged. Every clone serves a **distinct** key and nonce; the window is
  0, and the barrier's added delay is reported.

## 8. Tests

- Unit tests, `crates/genid`: the state machine in every mode, registration
  limits, unknown and stale acknowledgements, the 24-bit comparison,
  deregistration, timeout release, and the snapshot encoding of the registry.
- Unit tests, `crates/devices`: the barrier port's register, acknowledge and
  deregister decoding.
- VM tests, `m7_readiness_barrier.rs`:
  - strict mode: ready only after every acknowledgement, with each watcher's
    acknowledgement time ≤ ready time;
  - disabled: ready at resume, with a measured window > 0;
  - timeout: release at T with the missing watcher named;
  - the demo outcome in both modes.
  - A negative control: a watcher that never acknowledges blocks strict until
    `--timeout` aborts, with the id reported.

## 9. Changes this needs, flagged for approval

- **Snapshot content:** the `GENID` section gains the registry, as version 2 of
  that section's encoding. M6 snapshots (version 1) still restore, with an
  empty registry.
- **SRS:** FR-6.6 gains the async consumer; the §8 item 6 demo text is unchanged
  in spirit.
- **New CLI flags:** `--barrier {off,strict,timeout:MS}` and `--ready-fd N`.
