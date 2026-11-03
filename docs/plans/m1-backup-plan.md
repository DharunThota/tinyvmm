# M1 backup plan

**Status: NOT NEEDED — M1's acceptance test passed on 3 Nov without invoking any tier
(root cause and fix in docs/STATUS.md). Kept as the record of the plan.**

_Original status: PROPOSED — awaiting review. Nothing here is executed without approval._

M1 (Linux boot) is the riskiest milestone in the project. When a boot fails,
the machine often gives no output at all. This plan fixes the decision points
in advance, so a slip triggers a choice rather than open-ended debugging.

## Baseline schedule

Started Tue 3 Nov. Expected effort is 2.5 days, worst case 4.

| Checkpoint | By | Means |
|---|---|---|
| A | end of Wed 4 Nov | The kernel prints its first boot messages on the serial console, so it got past the 64-bit entry |
| B | end of Fri 6 Nov | `/init` runs and the shell prompt appears; M1 is accepted |
| Hard stop | end of Sat 7 Nov | If B is still missed, choose a fallback below |

Everything after M1 needs about 8.5 days, so M1 by 6 Nov meets the 15 Nov
target. Every day M1 slips moves completion one day later, against the
30 Nov hard deadline.

## Before any fallback: standard diagnostics

These apply at any point, as CLAUDE.md requires ("add tracing and reproduce,
do not guess"). They are part of normal M1 work and need no approval.

1. On a fault, read the exit diagnostic (exit reason, `RIP`, `CR0`/`CR3`/
   `CR4`/`EFER`), then compare `boot_params` field by field with
   `/usr/include/asm/bootparam.h`.
2. Turn on per-exit tracing, and add `earlyprintk=serial` to the kernel
   command line.

## Fallback tiers, cheapest first

### Tier 1 — Cross-check against Firecracker (diagnostic only, ~1 hour)

Boot the same `vmlinux` and initramfs under a downloaded Firecracker binary.
It runs without root.

- **If Firecracker boots them:** the bug is in tinyvmm, and the artifacts are
  fine.
- **If it doesn't:** the kernel or initramfs is at fault, and that is cheap to
  fix.

**Cost:** one download and about an hour. **Changes nothing delivered.**
**Trigger:** checkpoint A is missed, or the boot hangs with no clear cause.

### Tier 2 — Narrow M1's acceptance criterion (saves about half a day)

Drop interactive serial *input*. M1 is accepted on output only: kernel
messages, then a line printed by `/init`, then a clean reboot.

- **Saves:** UART receive and interrupt handling, the usual cause of "boots
  but no prompt".
- **Loses:** typing at a live shell in the demo. No later milestone needs
  input. M6 and M7 drive the guest through `/init` scripts.

**Trigger:** the kernel boots and `/init` runs, but the prompt or input does
not work by checkpoint B.

### Tier 3 — Add an MP table, or switch kernels (half a day to one day)

Booting with no ACPI and no MP table leaves Linux to find its interrupt and
timer setup with nothing describing the machine. If the boot hangs in timer
calibration or interrupt setup, either:

- (a) write an Intel MP table, as Firecracker does (~200 lines), or
- (b) switch to Firecracker's 6.1 CI kernel with `acpi=off`.

**Trigger:** the boot hangs after the early messages, in the timer, APIC or
IRQ setup.

### Tier 4 — The hand-written-guest fallback (the plan from 3 Nov)

Defer Linux. Run M3, M6 and M7 on a small hand-written guest, the way M0's
code already runs one. It has no interrupts, so snapshot and restore are easy.

- **Keeps:** the barrier (the contribution), the fork-safety demo, and E4.
- **Loses:** Linux boot, and the E3 table, which needs a real Linux guest.
  The report must say so plainly, because the proposal deck promised "boots
  Linux".
- **Schedule:** about 5 days after the switch.

**Trigger:** the hard stop is reached, and Tiers 1–3 are tried or ruled out.

### Tier 5 — Barrier over Firecracker (the SRS §2.1 fallback, last resort)

Use Firecracker for boot, snapshot and clone, and build the barrier as a
control layer above it. The guest would learn of a new generation from
Firecracker's VMGENID device, which needs an ACPI-enabled kernel, rather than
from our MMIO device.

- **Keeps:** the research question and real Linux, so E3 stays possible.
- **Loses:** most of tinyvmm as a deliverable. It also redesigns the
  generation path.
- **Schedule:** about 6 days, with open questions.

**Trigger:** only if Tier 4's loss of Linux and E3 is judged worse than
losing our own VMM.

## Recommendation, if the hard stop is hit

Use Tier 4. It protects the contribution at the lowest risk, and the M0 code
proves its foundation already works. Tier 5 keeps more of the evaluation but
throws away more of the build. Choose it only if E3 matters more to you than
tinyvmm booting a guest itself.
