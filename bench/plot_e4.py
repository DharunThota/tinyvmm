#!/usr/bin/env python3
"""Plot E4 from the summary CSV (FR-8.4: plots come from CSVs, no hand-entered
numbers).

    bench/.venv/bin/python bench/plot_e4.py [SUMMARY_CSV]

Writes, into bench/results/:
  e4_ready_delay.png    - delay to the ready signal vs watchers, per mode
  e4_unsafe_window.png  - residual unsafe window vs watchers, per mode
  e4_vs_restore.png     - delay to ready as a multiple of restore time
Each is small multiples by guest RAM size, one shared y scale, medians with
interquartile-range bars.

The delay plot also draws the model the measurement should match: k
watchers each notice the change at their next poll, a uniform wait in
[0, poll), and the barrier waits for the last. The points are medians, so
the model line is the median of that maximum, poll * 0.5^(1/k) (its mean
would be poll * k/(k+1)). Handling time per watcher comes on top.

Encoding: one categorical colour per barrier mode (reference palette slots
1-3: blue, orange, aqua, which validate against each other for colour-vision
deficiency), plus a distinct marker and line style per mode and a direct label
at each line's end, so identity never rests on colour alone.
"""

import csv
import sys
from collections import defaultdict
from pathlib import Path

import matplotlib

matplotlib.use("Agg")  # files only; no display
import matplotlib.pyplot as plt  # noqa: E402

RESULTS = Path(__file__).resolve().parent / "results"
MODES = {  # mode -> (label, colour, marker, linestyle); fixed order, never cycled
    "strict": ("strict", "#2a78d6", "o", "-"),
    "timeout:5": ("timeout 5 ms", "#eb6834", "s", "--"),
    "off": ("off (baseline)", "#1baf7a", "^", ":"),
}
INK, MUTED, GRID = "#0b0b0b", "#52514e", "#e4e3df"


def load(path):
    data = defaultdict(dict)  # (mem, mode) -> watchers -> row
    with path.open(newline="") as f:
        for row in csv.DictReader(f):
            data[(int(row["mem_mib"]), row["mode"])][int(row["watchers"])] = row
    return data


def style(ax):
    ax.set_facecolor("#fcfcfb")
    ax.grid(axis="y", color=GRID, linewidth=0.8)
    ax.set_axisbelow(True)
    for side in ("top", "right"):
        ax.spines[side].set_visible(False)
    for side in ("left", "bottom"):
        ax.spines[side].set_color(MUTED)
    ax.tick_params(colors=MUTED, labelsize=9)


def place_labels(ax, ends):
    """Direct labels at line ends, nudged apart vertically so none overlap."""
    lo, hi = ax.get_ylim()
    gap = (hi - lo) * 0.07
    placed = []
    for x, y, text in sorted(ends, key=lambda e: e[1]):
        if placed and y - placed[-1] < gap:
            y = placed[-1] + gap
        placed.append(y)
        ax.annotate(text, (x, y), xytext=(8, 0), textcoords="offset points", va="center", fontsize=8, color=INK)


def figure(data, metric, ylabel, title, filename, scale=1e-3, modes=tuple(MODES), note=None, model_poll_ms=None):
    mems = sorted({mem for mem, _ in data}, reverse=True)
    fig, axes = plt.subplots(1, len(mems), figsize=(3.6 * len(mems), 3.8), sharey=True, squeeze=False)
    fig.patch.set_facecolor("#fcfcfb")
    for i, (ax, mem) in enumerate(zip(axes[0], mems)):
        style(ax)
        ends = []
        if model_poll_ms is not None:
            ks = [1, 2, 4, 8]
            model = [model_poll_ms * 0.5 ** (1 / k) for k in ks]
            ax.plot(ks, model, color=MUTED, linewidth=1, linestyle=(0, (4, 3)),
                    label=f"model (median): {model_poll_ms:g}·0.5^(1/k) ms")
            ends.append((ks[-1], model[-1], "model"))
        for mode in modes:
            rows = data.get((mem, mode))
            if not rows:
                continue
            label, colour, marker, ls = MODES[mode]
            xs = sorted(rows)
            med = [float(rows[x][f"{metric}_median"]) * scale for x in xs]
            lo = [m - float(rows[x][f"{metric}_q1"]) * scale for x, m in zip(xs, med)]
            hi = [float(rows[x][f"{metric}_q3"]) * scale - m for x, m in zip(xs, med)]
            ax.errorbar(xs, med, yerr=[lo, hi], color=colour, marker=marker, markersize=6,
                        linestyle=ls, linewidth=2, capsize=3, elinewidth=1, label=label)
            ends.append((xs[-1], med[-1], label))
        ax.set_xscale("log", base=2)
        ax.set_xticks([1, 2, 4, 8], ["1", "2", "4", "8"])
        ax.set_xlim(0.8, 14)
        ax.set_title(f"guest RAM {mem} MiB", fontsize=10, color=INK)
        ax.set_xlabel("registered watchers", fontsize=9, color=MUTED)
        if i == len(mems) - 1:
            ax.set_ylim(bottom=min(0, ax.get_ylim()[0]))
            place_labels(ax, ends)
    axes[0][0].set_ylabel(ylabel, fontsize=9, color=MUTED)
    handles, labels = axes[0][0].get_legend_handles_labels()
    fig.legend(handles, labels, frameon=False, fontsize=8, loc="upper left", ncol=len(labels),
               bbox_to_anchor=(0.02, 0.93))
    fig.suptitle(title, fontsize=11, color=INK, x=0.02, ha="left")
    if note:
        fig.text(0.02, -0.02, note, fontsize=7.5, color=MUTED, ha="left", va="top")
    fig.tight_layout(rect=(0, 0, 1, 0.88))
    out = RESULTS / filename
    fig.savefig(out, dpi=200, bbox_inches="tight")
    plt.close(fig)
    print(f"wrote {out}")


def main():
    path = Path(sys.argv[1]) if len(sys.argv) > 1 else RESULTS / "e4_barrier_summary.csv"
    data = load(path)
    common = "Median of the runs per point; bars span the interquartile range. Source: " + path.name
    figure(data, "resume_to_ready_us", "resume to ready signal (ms)",
           "E4: delay the readiness barrier adds to the ready signal", "e4_ready_delay.png",
           note=common + ". Off releases at resume by definition (0 ms). Watchers poll every 10 ms; refresh takes 0 ms.",
           model_poll_ms=10)
    figure(data, "unsafe_window_us", "residual unsafe window (ms)",
           "E4: time a clone is ready but not yet unique (lower bound)", "e4_unsafe_window.png",
           note=common + ". Strict is 0 by construction.")
    figure(data, "ready_over_restore", "resume-to-ready ÷ restore time", "E4: barrier delay as a multiple of restore time",
           "e4_vs_restore.png", scale=1.0, modes=("strict", "timeout:5"),
           note=common + ". Restore = metadata read + KVM state install; RAM is mapped copy-on-write, not copied.")


if __name__ == "__main__":
    main()
