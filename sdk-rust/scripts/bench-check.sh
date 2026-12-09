#!/bin/sh
# The latency gate: runs the instruction-count benchmarks (tradesmart/benches/instructions.rs, under
# Valgrind's callgrind through gungraun) and compares each count with bench-baseline/instructions.txt. Fails when a
# count moves more than 5 % either way (a rise is a regression; a drop must be taken into the baseline with
# `--update`, or the stale baseline would hide a later regression of the same size), when a count is not a positive
# number (in the report or in the baseline), when a benchmark is on one side only or twice in the report, or when
# the report holds no count. Also lints the benchmark build (the `__bench` seam and both bench targets exist only
# with `--cfg tradesmart_bench`, which the other gates never set) and builds the wall-clock benchmarks.
#   sh scripts/bench-check.sh                     # the check
#   sh scripts/bench-check.sh --update            # rewrites the baseline: only with the reviewer's agreement, and the
#                                                 # reason in the commit message
#   sh scripts/bench-check.sh --from-output FILE  # checks a saved benchmark report against the baseline without
#                                                 # building or running anything (to check this script itself)
# Instruction counts do not depend on the machine's speed or load. The build goes to its own folder (<target>/bench)
# so its RUSTFLAGS never force a rebuild of the other gates.
set -eu
cd "$(dirname "$0")/.."

baseline=bench-baseline/instructions.txt
threshold_percent=5

usage() {
    echo "bench-check: usage: sh scripts/bench-check.sh [--update | --from-output FILE]" >&2
    exit 2
}
update=no
from_output=
case "${1:-}" in
"") [ "$#" -eq 0 ] || usage ;;
--update)
    [ "$#" -eq 1 ] || usage
    update=yes
    ;;
--from-output)
    [ "$#" -eq 2 ] || usage
    from_output="$2"
    if [ ! -f "$from_output" ]; then
        echo "bench-check: --from-output: no such file: $from_output" >&2
        exit 2
    fi
    ;;
*) usage ;;
esac

out="$(mktemp)"
current="$(mktemp)"
base="$(mktemp)"
trap 'rm -f "$out" "$current" "$base"' EXIT

if [ -n "$from_output" ]; then
    cp "$from_output" "$out"
else
    RUSTFLAGS="--cfg tradesmart_bench"
    CARGO_TARGET_DIR="${CARGO_TARGET_DIR:-target}/bench"
    # Docker's default seccomp profile forbids turning address-space randomisation off (setarch -R).
    GUNGRAUN_ALLOW_ASLR=yes
    export RUSTFLAGS CARGO_TARGET_DIR GUNGRAUN_ALLOW_ASLR

    cargo clippy -p tradesmart --lib --benches --locked -- -D warnings
    cargo bench -p tradesmart --bench wallclock --locked --no-run
    cargo bench -p tradesmart --bench instructions --locked >"$out"
fi

# "<function>/<bench id> <instructions>" per benchmark, from gungraun's report:
#   instructions::benches::latency::decode touchline_feed:(decoder("tf", touchline_feed))
#     Instructions:                 16276|N/A        (*********)
# The count is passed on as written; the checks below decide whether it is a number.
awk '
    /^[^ ].*::/ {
        n = split($1, path, "::")
        fn = path[n]
        id = $2
        sub(/:.*/, "", id)
        name = fn "/" id
        next
    }
    /^ *Instructions:/ && name != "" {
        count = $2
        sub(/\|.*/, "", count)
        if (count == "") count = "(none)"
        print name, count
        name = ""
    }
' "$out" >"$current"

if [ ! -s "$current" ]; then
    cat "$out"
    echo "bench-check: FAILED: no instruction counts found in the benchmark output" >&2
    exit 1
fi

# Every count a positive whole number, every benchmark once: in the report (`$1`, labelled `$2`).
check_counts() {
    awk -v what="$2" '
        /^#/ || NF == 0 { next }
        {
            if (NF != 2 || $2 !~ /^[0-9]+$/ || $2 + 0 == 0) {
                printf "bench-check: %s: %s: the instruction count \"%s\" is not a positive number\n", what, $1, $2
                bad = 1
            }
            if ($1 in seen) {
                printf "bench-check: %s: %s appears more than once\n", what, $1
                bad = 1
            }
            seen[$1] = 1
        }
        END { exit bad }
    ' "$1" >&2
}

if ! check_counts "$current" "the benchmark report"; then
    cat "$out"
    echo "bench-check: FAILED: the benchmark report is not readable (a benchmark that did not run, or a changed report format)" >&2
    exit 1
fi

if [ "$update" = yes ]; then
    mkdir -p bench-baseline
    {
        echo "# Instruction counts of tradesmart/benches/instructions.rs (scripts/bench-check.sh --update)."
        echo "# One line per benchmark: <function>/<bench id> <instructions>."
        sort "$current"
    } >"$baseline"
    echo "bench-check: $baseline updated"
    cat "$baseline"
    exit 0
fi

grep -v '^#' "$baseline" | sort >"$base"
if ! check_counts "$base" "$baseline"; then
    echo "bench-check: FAILED: $baseline is not readable; rewrite it with --update" >&2
    exit 1
fi

# Each benchmark: its baseline, the count now, the change; a move over the threshold either way or a benchmark on
# one side only fails.
sort "$current" | awk -v threshold="$threshold_percent" -v base_file="$base" '
    BEGIN {
        while ((getline line < base_file) > 0) {
            split(line, f, " ")
            base[f[1]] = f[2]
        }
        failed = 0
        printf "%-60s %12s %12s %8s\n", "benchmark", "baseline", "now", "change"
    }
    {
        seen[$1] = 1
        if (!($1 in base)) {
            printf "%-60s %12s %12d %8s  NOT IN THE BASELINE\n", $1, "-", $2, "-"
            failed = 1
            next
        }
        change = ($2 - base[$1]) * 100.0 / base[$1]
        flag = ""
        if (change > threshold) {
            flag = "  ROSE OVER +" threshold "%"
            failed = 1
        } else if (change < -threshold) {
            flag = "  DROPPED OVER -" threshold "%"
            failed = 1
        }
        printf "%-60s %12d %12d %+7.2f%%%s\n", $1, base[$1], $2, change, flag
    }
    END {
        for (name in base) {
            if (!(name in seen)) {
                printf "%-60s %12d %12s %8s  MISSING NOW\n", name, base[name], "-", "-"
                failed = 1
            }
        }
        exit failed
    }
' || {
    echo "bench-check: FAILED: a count moved more than ${threshold_percent} % either way, or a benchmark is on one side only." >&2
    echo "bench-check: a rise is a regression to fix. A drop (or a renamed, added or removed benchmark) that is real:" >&2
    echo "bench-check: run 'sh scripts/bench-check.sh --update' and give the reason in the commit message, so the" >&2
    echo "bench-check: baseline does not go stale and hide a later regression." >&2
    exit 1
}
echo "bench-check: every instruction count within ${threshold_percent} % of the baseline, either way"
