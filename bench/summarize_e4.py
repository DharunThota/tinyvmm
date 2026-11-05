#!/usr/bin/env python3
"""Summarize E4 raw runs into medians and interquartile ranges (FR-8.3).

    python3 bench/summarize_e4.py [RAW_CSV] [SUMMARY_CSV]

Reads bench/results/e4_barrier_raw.csv (from bench/e4-barrier.sh) and writes
bench/results/e4_barrier_summary.csv: one row per (watchers, mem_mib, mode),
with n, and the median, first and third quartile of every timing, in
microseconds, plus how many releases were by timeout. Standard library only,
so the numbers never depend on the plotting environment.

Quartiles: statistics.quantiles(method="inclusive"), i.e. linear
interpolation between order statistics (the same as numpy's default).
"""

import csv
import statistics
import sys
from collections import defaultdict
from pathlib import Path

RESULTS = Path(__file__).resolve().parent / "results"
METRICS = ["restore_us", "resume_to_ready_us", "resume_to_last_ack_us", "unsafe_window_us"]


def quartiles(values):
    if len(values) == 1:
        return values[0], values[0], values[0]
    q1, median, q3 = statistics.quantiles(values, n=4, method="inclusive")
    return q1, median, q3


def main():
    raw = Path(sys.argv[1]) if len(sys.argv) > 1 else RESULTS / "e4_barrier_raw.csv"
    out = Path(sys.argv[2]) if len(sys.argv) > 2 else RESULTS / "e4_barrier_summary.csv"
    groups = defaultdict(list)
    with raw.open(newline="") as f:
        for row in csv.DictReader(f):
            groups[(int(row["watchers"]), int(row["mem_mib"]), row["mode"])].append(row)
    if not groups:
        sys.exit(f"{raw}: no rows")

    header = ["watchers", "mem_mib", "mode", "n", "timeout_releases"]
    for m in METRICS:
        header += [f"{m}_median", f"{m}_q1", f"{m}_q3"]
    # Barrier cost relative to the restore it gates (SRS §6, E4), per run,
    # then summarized - not a ratio of medians.
    header += ["ready_over_restore_median", "ready_over_restore_q1", "ready_over_restore_q3"]

    with out.open("w", newline="") as f:
        w = csv.writer(f)
        w.writerow(header)
        for (watchers, mem, mode), rows in sorted(groups.items()):
            line = [watchers, mem, mode, len(rows), sum(r["release"] == "timeout" for r in rows)]
            for m in METRICS:
                q1, med, q3 = quartiles([float(r[m]) for r in rows])
                line += [f"{med:.0f}", f"{q1:.0f}", f"{q3:.0f}"]
            ratios = [float(r["resume_to_ready_us"]) / float(r["restore_us"]) for r in rows]
            q1, med, q3 = quartiles(ratios)
            line += [f"{med:.3f}", f"{q1:.3f}", f"{q3:.3f}"]
            w.writerow(line)
    print(f"wrote {out} ({len(groups)} configurations)")


if __name__ == "__main__":
    main()
