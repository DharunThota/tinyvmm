# Live demo runbook and command reference

For the presenter. Every command here was run on 27 Nov 2026 on the presentation host (Arch Linux, kernel 7.3.6), and the expected output shown is what it printed.

**Shell:** your login shell is fish. The scripts run fine from fish (`./scripts/...`), but the multi-line snippets below (variables, `3>file` redirections) are bash. Type `bash` first and stay in it for the demo.

---

## 1. The day before

```bash
cd tinyvmm                         # wherever you cloned it
git status                         # clean, on main
./scripts/probe-env.sh             # expect: passed 11, failed 0, "Environment is ready."
cargo build --release
make -C guest initramfs
cargo test --workspace             # expect 107 passed (~1-2 min)
./scripts/forksafety.sh 4          # expect PASS (~2 s)
```

The probe also prints `[INFO] guest/vmlinux not present`. Ignore it: the kernel lives in `guest/cache/vmlinux`, and the probe looks in an older location.

**Do not run before the talk:**

- `make -C guest clean`. The guest image currently carries OpenSSL 3.6.5's `libcrypto.so.3` from 6 Nov. Since Arch moved to OpenSSL 4.1, a clean rebuild links the coverage experiment's probe against `libcrypto.so.4`, which the guest image does not include, and the coverage test fails. The live demo does not use OpenSSL, so it is unaffected either way.
- `sudo pacman -Syu`. Host glibc and OpenSSL are copied into the guest; an update the night before is an unnecessary risk.
- `./bench/run-all.sh`. It takes about 15 minutes and overwrites the committed results (`git checkout -- bench/results` restores them).

## 2. Five minutes before

```bash
bash
cd tinyvmm                         # wherever you cloned it
./scripts/forksafety.sh 4 > /dev/null && echo READY    # also warms the page cache
clear
```

Increase the terminal font so the back row can read hex. A light theme projects better.

---

## 3. Demo A: the whole story in one command (recommended, about 2 minutes)

Run it during **slide 15** ("The barrier, live"), or straight after it.

```bash
./scripts/forksafety.sh 4
```

It takes about 2 seconds. What happens, and what to say while it prints:

1. "It boots one guest and starts four things inside it: the agent, a plain program that seeds a PRNG, the same program under the reseed shim, and ticketd, which holds a session-ticket key and refreshes it 500 ms after a clone event. Then it snapshots."
2. "It restores four clones with the barrier off, four with it strict, and two controls that keep the parent's generation. For each clone it acts as the control plane: it waits for the ready signal and immediately sends a request."
3. Point at the acts as they appear:
   - **a**: plain program, `1 distinct of 4`: the vulnerability.
   - **b**: with the shim, `4 distinct of 4`: the fix.
   - **c**: controls, `1 distinct of 2`: the fix needs the generation signal.
   - **d**: the agent reseeded the kernel pool in 8 of 8 clones, in about a quarter of a millisecond.
   - **e**: barrier off: same ticket key in all 4 clones, ready at 0 ms, unsafe window ≈ 502 ms.
   - **f**: barrier strict: 4 different keys, ready ≈ 502 ms after resume, window 0.
4. It ends with `PASS`.

**Then show the actual values** (more convincing than counts). Each command prints four lines, one per clone:

```bash
grep -aho "demo=plain bytes=[0-9a-f]*" target/forksafety/clone*.log     # no mitigation: 4 identical
grep -aho "demo=shim bytes=[0-9a-f]*"  target/forksafety/clone*.log     # shim: 4 different
grep -aho "ticket key=[0-9a-f]*" target/forksafety/clone*.log           # barrier off: 4 identical keys
grep -aho "ticket key=[0-9a-f]*" target/forksafety/strict*.log          # barrier strict: 4 different keys
cat target/forksafety/clone0.ready target/forksafety/strict0.ready      # the ready signals themselves
```

What it looked like on 27 Nov:

```
demo=plain bytes=90a65f9f6c4249bd        (×4, identical)
ticket key=424e6970667536c0ebc8d3bb391de736   (×4, identical)    ← barrier off
ticket key=abe0e611c796b6bdf5085859e9219aa1                      ← barrier strict
ticket key=7b95bd46bd2ceea16f8fec78a6d8deea
...
ready generation=2 mode=off release=disabled resume_to_ready_us=0 ... missing=1,2
acknowledged generation=2 mode=off ... unsafe_window_us=502767
ready generation=2 mode=strict release=all-acknowledged resume_to_ready_us=501883 ... missing=
acknowledged generation=2 mode=strict ... unsafe_window_us=0
```

The values change every run; the pattern does not.

## 4. Demo B: the barrier by hand, two terminals (optional, about 4 minutes)

Use this if you have time and want the audience to *see* the wait. `ticketd` gets a 5-second refresh so the difference is visible by eye. Prepare the snapshot before the talk:

```bash
D=/tmp/tinyvmm-live; mkdir -p $D
./scripts/run-guest.sh --snapshot $D/demo.snap
```
```
guest# genid-agent &
guest# mkfifo /tmp/t
guest# ticketd --refresh-ms 5000 /tmp/t &
guest# snapshot-now
```

That prints `snapshot written to /tmp/tinyvmm-live/demo.snap` and the VM exits.

**Live, barrier off.** Terminal 1 is the control plane's view; terminal 2 is the clone.

```bash
# terminal 1
touch /tmp/tinyvmm-live/off.ready; tail -f /tmp/tinyvmm-live/off.ready
# terminal 2
D=/tmp/tinyvmm-live; ./scripts/run-guest.sh --restore $D/demo.snap --barrier off --ready-fd 3 3>$D/off.ready
guest# echo > /tmp/t        # type this as soon as the prompt appears
```

- Terminal 1 shows `ready ... resume_to_ready_us=0` immediately: "the clone says it is ready".
- The reply is the **snapshot's** key, with `state_generation=1`: "it is ready, and it is handing out the same key as every other clone".
- About 5 s later: `ticketd: generation 2: refreshed, acknowledged`, and terminal 1 shows `unsafe_window_us=≈5000000`.
- `guest# reboot -f` ends it.

**Live, barrier strict.** Same again with `--barrier strict` and `strict.ready`:

```bash
# terminal 1
touch /tmp/tinyvmm-live/strict.ready; tail -f /tmp/tinyvmm-live/strict.ready
# terminal 2
D=/tmp/tinyvmm-live; ./scripts/run-guest.sh --restore $D/demo.snap --barrier strict --ready-fd 3 3>$D/strict.ready
```

- Terminal 1 stays **empty for about 5 seconds**, then shows `ready ... release=all-acknowledged resume_to_ready_us=≈5000000` and `unsafe_window_us=0`.
- **Only then** type `guest# echo > /tmp/t`: a new key, `state_generation=2`.
- Worth saying: if you send the request *before* the ready line, you still get the old key. The barrier withholds the **signal**, not traffic; the control plane is the one that waits. That is the SysGenId model, and it is what slide 8 says.

## 5. Demo C: the VMM itself (optional, about 1 minute each)

```bash
./scripts/run-guest.sh              # boots Linux 5.10 in ~0.2 s of guest time to `tinyvmm:/# `
guest# uname -r                     # 5.10.245+
guest# reboot -f                    # clean exit, status 0

./scripts/clone-fleet.sh 8 --fresh  # 8 concurrent clones in ~3 s; per-clone restore time,
                                    # RSS vs PSS (copy-on-write sharing), "OK"
```

## 6. If something goes wrong on stage

| Symptom | What to do |
|---|---|
| `cannot open /dev/kvm` / permission denied | the host lost KVM access (reboot, group change). Fall back to slide 15. |
| `guest/cache/vmlinux is missing` | `./scripts/fetch-guest.sh` (needs network; downloads and checksums the pinned kernel and BusyBox). |
| terminal stops echoing after a VM was killed | `stty sane` (or `reset`). |
| a VM seems stuck | Ctrl-C kills the VMM from the host. Every script also has its own timeout and prints a diagnostic rather than hanging. |
| `forksafety.sh` prints `FAIL` | show the slide; investigate after. Logs are in `target/forksafety/`. |

The fallback for every demo is slide 15, which shows the same result.

---

## 7. Command reference

**Build, test, lint**

| Command | What it does |
|---|---|
| `cargo build --release` | build tinyvmm (`target/release/tinyvmm`) |
| `make -C guest initramfs` | build the guest programs and the guest image |
| `cargo test --workspace` | all 107 tests, no root needed |
| `cargo clippy --workspace --all-targets -- -D warnings` | lint (prints nothing when clean) |
| `./scripts/probe-env.sh` | check `/dev/kvm`, toolchain, sysctls |
| `./scripts/fetch-guest.sh` | download the pinned guest kernel and BusyBox (checksum-verified) |

**Demos**

| Command | What it does |
|---|---|
| `./scripts/forksafety.sh N` | the headline demo, N VM clones (2-16) |
| `./scripts/forksafety.sh N --userspace` | the same idea with `fork()` on the host, no VM |
| `./scripts/run-guest.sh` | boot to an interactive guest shell |
| `./scripts/run-guest.sh --snapshot FILE` | boot; type `snapshot-now` in the guest to snapshot and exit |
| `./scripts/run-guest.sh --restore FILE` | resume a snapshot (add `--barrier strict --ready-fd 3 3>FILE`) |
| `./scripts/clone-fleet.sh N [--fresh]` | N concurrent clones with memory-sharing figures |

**Inside the guest**

| Command | What it does |
|---|---|
| `snapshot-now` | ask tinyvmm to snapshot (when started with `--snapshot`) |
| `reboot -f` | stop the VM cleanly |
| `devmem 0xd0000004 32` | read the generation counter (1 after boot, 2 in a clone) |
| `genid-agent &` | start the agent (kernel reseed, barrier watcher 1) |
| `ticketd [--refresh-ms N] FIFO &` | start the asynchronous consumer; `echo > FIFO` asks it for a ticket |
| `vmdemo LABEL FIFO &` | the PRNG demonstrator; prefix with `LD_PRELOAD=/lib/libgenidshim.so` for the shim |

**`tinyvmm` options** (full list: `./target/release/tinyvmm` with no arguments)

| Option | Meaning |
|---|---|
| `--kernel`, `--initrd`, `--mem MIB`, `--cmdline` | boot a guest (default 256 MiB) |
| `--timeout SECS` | wall-clock limit; ends in a register dump, never a hang |
| `--snapshot PATH` with `--snapshot-on MARKER` or `--snapshot-at MS` | take a snapshot when the guest prints the marker, or at a host-chosen time |
| `--restore PATH` | resume a snapshot, RAM mapped copy-on-write |
| `--barrier off\|strict\|timeout:MS` | when the restored clone reports ready |
| `--ready-fd N` | where the ready lines go |
| `--genid-no-bump` | negative control: keep the parent's generation |
| `--no-hw-rng` | hide RDRAND/RDSEED from the guest |

**Results and documents**

| Path / command | What it is |
|---|---|
| `./bench/run-all.sh` | regenerate every CSV and plot (~15 min; overwrites `bench/results`) |
| `bench/results/e3_coverage_table.md` | the coverage table, generated from its CSV |
| `bench/results/e4_*.png`, `e4_barrier_summary.csv` | the cost figures and their data |
| `docs/presentation/final/2026EET2401_Final_Report.pdf` | the deck; `latexmk -pdf final.tex` in that folder rebuilds it as `final.pdf` |
| `docs/presentation/final/prep-notes.md` | talking points and question bank |
| `docs/DESIGN.md` | how everything works |
| `docs/STATUS.md` | what was built, measured and found, milestone by milestone |
