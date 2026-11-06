#!/usr/bin/env bash
#
# run-all.sh [RUNS] - regenerate every benchmark CSV and plot (NFR-5, FR-8).
#
# E3, mitigation coverage per consumer, and E4, the readiness barrier's cost.
# RUNS defaults to 10 (FR-8.3).
# Plotting uses the pinned venv in bench/.venv, created here if missing.

set -euo pipefail
here="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
runs="${1:-10}"

if [[ ! -x "$here/.venv/bin/python" ]]; then
    python3 -m venv "$here/.venv"
    "$here/.venv/bin/pip" install --quiet --only-binary=:all: -r "$here/requirements.txt"
fi

"$here/e3-coverage.sh" "$runs"
python3 "$here/summarize_e3.py"
"$here/e4-barrier.sh" "$runs"
python3 "$here/summarize_e4.py"
"$here/.venv/bin/python" "$here/plot_e4.py"
