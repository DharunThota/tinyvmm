# tinyvmm — Snapshot-Safe MicroVM

**Hypervisor-enforced fork safety for cloned virtual machines.**
A virtual machine monitor written from scratch in Rust on Linux KVM, built to answer one question: *where should snapshot fork-safety enforcement live, and what does it cost?*

Individual project for Cloud Computing, IIT Delhi — Dharun Thota (2026EET2401).

---

## The problem

Serverless platforms start sandboxes quickly by snapshotting one warmed-up VM and restoring many clones from it. Every clone starts with byte-identical memory, including the state of every random-number generator inside it, so clones can hand out the same keys, nonces and session IDs. Existing mitigations (VM Generation ID, the vDSO `getrandom()` generation counter, VMClock) let the guest *notice* it was cloned, but nothing makes the platform *wait* until the guest's software has refreshed before sending the clone traffic. Firecracker's documentation calls this "a race window between resuming vCPUs and Linux CSPRNG getting successfully re-seeded."

Brooker et al. (AWS, 2021) proposed an acknowledgement mechanism for the Linux kernel (SysGenId); it was not merged. This project builds that wait where it can bind: in the VMM, which both creates the clone and tells the control plane it is ready.

## What it does

- **A VMM on KVM**: boots an unmodified Linux 5.10 kernel directly in 64-bit mode (no firmware), with an emulated 16550A serial console; snapshots it; restores clones whose RAM is mapped copy-on-write from the snapshot file.
- **A generation signal**: every restore gets a new generation number and 128 bits of fresh host randomness, exposed through a small MMIO device page.
- **In-guest mitigations**: an agent that reseeds the guest kernel's random pool, and an `LD_PRELOAD` shim that makes ordinary programs reseed their own PRNG.
- **The readiness barrier**: in-guest programs that need time to refresh register as *watchers* and acknowledge each new generation; tinyvmm withholds the clone's "ready" signal until all of them have (`--barrier strict`), or until a deadline (`timeout:MS`), or not at all (`off`, today's behaviour).

## Results

One snapshot, four clones, a request sent to each the moment it reports ready (`scripts/forksafety.sh 4`):

| | Barrier off | Barrier strict |
|---|---|---|
| Ready signal after resume | 0 ms | ≈ 502 ms |
| Ticket key served at ready | **identical** in all 4 clones | distinct in all 4 |
| Residual unsafe window | ≈ 502 ms | 0 |

**Coverage** — which consumers today's mitigations reach (two clones per snapshot, 10 runs per column, every cell unanimous):

| Consumer | No mitigation | Kernel reseed | Kernel reseed + shim |
|---|---|---|---|
| `getrandom()` syscall | identical | distinct | distinct |
| glibc `arc4random` | identical | distinct | distinct |
| OpenSSL `RAND_bytes` | identical | identical | identical |
| PRNG seeded once at startup | identical | identical | distinct |
| Secret derived before the snapshot | identical | identical | identical |

**Cost** — the strict barrier delays the ready signal by about the last watcher's poll: 3.0–5.8 ms with one watcher and 9.7–13.3 ms with eight, matching a simple model of 10 ms polling; restore itself takes 2.2–3.4 ms (RAM is mapped, not copied). The barrier releases a median of 8.5 µs after the last acknowledgement.

![Delay the readiness barrier adds to the ready signal](bench/results/e4_ready_delay.png)

All figures and tables are generated from the CSVs in [`bench/results/`](bench/results/). Details, methodology and the bugs found along the way: [`docs/STATUS.md`](docs/STATUS.md).

## Requirements

- Linux on x86-64 with hardware virtualization, and `/dev/kvm` accessible **without sudo** (e.g. your user in the `kvm` group). Nothing in this project needs root.
- Rust 1.98 (stable), `gcc` with a static glibc (`libc.a`), `make`, `python3`, `curl`.
- Developed and measured on Arch Linux. `./scripts/probe-env.sh` checks your machine.

## Quick start

```bash
./scripts/probe-env.sh          # check /dev/kvm, toolchain, sysctls
./scripts/fetch-guest.sh        # download the pinned guest kernel and BusyBox (SHA-256 checked)
cargo build --release
make -C guest initramfs
cargo test --workspace          # 107 tests, no root
./scripts/forksafety.sh 4       # the headline demo (~2 s), ends in PASS
```

Other entry points:

```bash
./scripts/run-guest.sh                       # boot to an interactive guest shell; `reboot -f` to exit
./scripts/run-guest.sh --snapshot snap.bin   # then type `snapshot-now` in the guest
./scripts/run-guest.sh --restore snap.bin --barrier strict
./scripts/clone-fleet.sh 8                   # 8 concurrent clones, with memory-sharing figures
./bench/run-all.sh                           # regenerate every CSV and plot (~15 min)
```

## Repository layout

```
crates/vmm-core/   KVM setup, Linux boot, vCPU loop, devices bus, snapshot capture/restore,
                   barrier runtime, the `tinyvmm` binary         (all `unsafe` lives here)
crates/devices/    16550A UART model, generation-ID page, barrier port wire format  (pure)
crates/snapshot/   snapshot file format: header, sections, CRC-32              (pure)
crates/genid/      generation counter, watcher registry, barrier state machine (pure)
guest/             initramfs, guest agent, reseed shim, demo programs, coverage probe
scripts/           probe, fetch, run, demos
bench/             experiment harnesses, summaries, plots, results/
docs/              requirements, design, status, plans, presentations
```

## Documentation

- [`docs/DESIGN.md`](docs/DESIGN.md): how everything works, written for readers new to the project and to KVM.
- [`docs/SRS.md`](docs/SRS.md): requirements, claims and what is explicitly not claimed.
- [`docs/STATUS.md`](docs/STATUS.md): what was built, measured and found, milestone by milestone.
- [`docs/presentation/final/`](docs/presentation/final/): the final report deck (PDF and LaTeX source), demo runbook and prep notes.

## Credit and scope

The readiness-barrier idea is from Brooker et al., *Restoring Uniqueness in MicroVM Snapshots* (arXiv:2102.12892, 2021). The agent's kernel-reseed recipe follows Firecracker's documentation. What this project claims is, to our knowledge, the first implementation of such a barrier in an open VMM and the first measurement of its cost. Lazy restore, trace-guided prefetch (REAP, FaaSnap) and virtio devices are future work. Limitations are listed in [`docs/DESIGN.md`](docs/DESIGN.md#20-limitations-and-future-work).

`CLAUDE.md` is the working agreement used while building the project with an AI coding assistant.

## License

MIT — see [`LICENSE`](LICENSE). The guest kernel and BusyBox are downloaded at build time and are not part of this repository.
