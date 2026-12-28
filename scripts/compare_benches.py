#!/usr/bin/env python3
"""Compare the render path's Criterion benchmarks between two checkouts.

    python3 scripts/compare_benches.py --base ../bench-base --head .

Builds the benches of PACKAGES in both checkouts with `cargo bench --no-run`,
then runs them ROUNDS times on this machine, base and head in turn, and
compares the medians Criterion reports. Each side builds into its own
checkout's `target/`: two checkouts of one workspace give their crates the
same artifact names, so a shared directory could mix them.

The table goes to stdout and, in GitHub Actions, to the job summary. Exits 1
when a benchmark is slower than the base by more than MAX_SLOWDOWN. A
benchmark only one side has is listed and never fails.

Used by .github/workflows/render-bench.yml. Standard library only; tests in
scripts/tests/test_compare_benches.py.
"""

import argparse
import json
import os
import statistics
import subprocess
import sys
import tempfile
from pathlib import Path

# A benchmark slower than the base by more than this fails the check, when
# both the median of the rounds and their fastest say so (see compare).
# Three hosted-runner runs of identical code gave ratios of 0.987 to 1.040,
# single rounds 0.934 to 1.191. With the shorter runs of CRITERION_ARGS below,
# eight unchanged benches gave 0.973 to 1.000, single rounds 0.863 to 1.030.
MAX_SLOWDOWN = 0.15

# Crates of the render path. Every bench target they have is run; one without
# benches is skipped until it gets some.
PACKAGES = ("ds-core", "ds-render", "api-wms")

# Base and head alternate, so a runner that slows down or speeds up for a
# while affects both. Many short rounds resist that better than few long ones.
#
# A bench costs some 0.8 s a run, so ROUNDS x 2 sides x 0.8 s = 11 s of the job,
# more when one iteration takes over 30 ms. The job should stay under 10
# minutes, 1.5 to 4.5 of them building. Only the median is read, so the
# resampling behind Criterion's confidence intervals is cut to its minimum.
ROUNDS = 7
CRITERION_ARGS = (
    "--bench", "--noplot",
    "--sample-size", "15",
    "--warm-up-time", "0.1",
    "--measurement-time", "0.5",
    "--nresamples", "1000",
)


def bench_packages(metadata):
    """The PACKAGES that have a bench target, from `cargo metadata`."""
    return [
        p["name"]
        for p in metadata["packages"]
        if p["name"] in PACKAGES and any("bench" in t["kind"] for t in p["targets"])
    ]


def bench_executables(messages):
    """(executable, package directory) per bench in cargo's JSON messages."""
    found = []
    for line in messages.splitlines():
        if not line.startswith("{"):
            continue
        message = json.loads(line)
        if (
            message.get("reason") == "compiler-artifact"
            and message.get("executable")
            and "bench" in message["target"]["kind"]
        ):
            found.append((message["executable"], str(Path(message["manifest_path"]).parent)))
    return sorted(found)


def build(checkout):
    env = {**os.environ, "CARGO_TARGET_DIR": str(checkout / "target")}

    def cargo(*args):
        return subprocess.run(
            ["cargo", *args], cwd=checkout, env=env, check=True, text=True, stdout=subprocess.PIPE
        ).stdout

    metadata = json.loads(cargo("metadata", "--locked", "--no-deps", "--format-version", "1"))
    packages = bench_packages(metadata)
    if not packages:
        return []
    selection = [arg for name in packages for arg in ("-p", name)]
    return bench_executables(
        cargo("bench", "--locked", "--no-run", "--message-format", "json-render-diagnostics",
              "--bench", "*", *selection)
    )


def run_round(executables, criterion_home):
    """Run the benches once; {benchmark id: median in ns}."""
    env = {**os.environ, "CRITERION_HOME": str(criterion_home)}
    for executable, package_dir in executables:
        # cargo bench runs a bench in its package's directory.
        subprocess.run([executable, *CRITERION_ARGS], cwd=package_dir, env=env, check=True)
    return read_medians(criterion_home)


def read_medians(criterion_home):
    medians = {}
    for path in Path(criterion_home).rglob("new/estimates.json"):
        name = json.loads(path.with_name("benchmark.json").read_text())["full_id"]
        medians[name] = json.loads(path.read_text())["median"]["point_estimate"]
    return medians


def compare(base_rounds, head_rounds):
    """One row per benchmark, from each side's list of per-round medians.

    The ratio is the median of the rounds' own head/base ratios: the two runs
    of a round are neighbours in time, so what slows the runner cancels out.
    Other load on the runner only ever adds time, so the fastest rounds are the
    least disturbed: a slowdown they do not show is noise.
    """
    rows = []
    for name in sorted({n for r in base_rounds + head_rounds for n in r}):
        base = [r[name] for r in base_rounds if name in r]
        head = [r[name] for r in head_rounds if name in r]
        row = {
            "name": name,
            "base": statistics.median(base) if base else None,
            "head": statistics.median(head) if head else None,
        }
        if not base:
            row["verdict"] = "new"
        elif not head:
            row["verdict"] = "removed"
        else:
            ratios = [h / b for b, h in zip(base, head, strict=True)]
            row["ratio"] = statistics.median(ratios)
            row["range"] = (min(ratios), max(ratios))
            row["fastest"] = min(head) / min(base)
            slower = min(row["ratio"], row["fastest"]) > 1 + MAX_SLOWDOWN
            row["verdict"] = "SLOWER" if slower else "ok"
        rows.append(row)
    return rows


def format_ns(ns):
    if ns is None:
        return "–"
    for unit, size in (("s", 1e9), ("ms", 1e6), ("µs", 1e3)):
        if ns >= size:
            return f"{ns / size:.3g} {unit}"
    return f"{ns:.3g} ns"


def markdown(rows, rounds):
    lines = [
        "## Render benchmarks, base against head",
        "",
        "| Benchmark | Base median | Head median | Head / base | Fastest rounds | Rounds' range | |",
        "|---|--:|--:|--:|--:|--:|---|",
    ]
    for row in rows:
        ratio, fastest, spread = "–", "–", "–"
        if "ratio" in row:
            ratio = f"{row['ratio']:.3f}"
            fastest = f"{row['fastest']:.3f}"
            spread = f"{row['range'][0]:.3f}–{row['range'][1]:.3f}"
        name = row["name"].replace("|", "\\|")
        lines.append(
            f"| `{name}` | {format_ns(row['base'])} | {format_ns(row['head'])} "
            f"| {ratio} | {fastest} | {spread} | {row['verdict']} |"
        )
    lines += [
        "",
        f"{rounds} rounds, base and head in turn on this runner; the ratio is the median of the "
        "rounds' ratios. The check fails when it and the ratio of the fastest rounds are both "
        f"above {1 + MAX_SLOWDOWN:.2f}. A benchmark whose own code this change edits is compared "
        "with its old form.",
        "",
    ]
    return "\n".join(lines)


def main():
    parser = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    parser.add_argument("--base", type=Path, required=True, help="checkout to compare against")
    parser.add_argument("--head", type=Path, required=True, help="checkout to judge")
    parser.add_argument("--rounds", type=int, default=ROUNDS)
    args = parser.parse_args()

    base, head = build(args.base.resolve()), build(args.head.resolve())
    if not head:
        # A renamed crate must not turn the check into one that always passes.
        sys.exit(f"error: no benches in {', '.join(PACKAGES)}")

    base_rounds, head_rounds = [], []
    with tempfile.TemporaryDirectory() as tmp:
        for i in range(args.rounds):
            sides = [("base", base, base_rounds), ("head", head, head_rounds)]
            for side, executables, results in sides if i % 2 == 0 else reversed(sides):
                print(f"--- round {i + 1}/{args.rounds}: {side}", flush=True)
                results.append(run_round(executables, Path(tmp) / f"{side}-{i}"))

    rows = compare(base_rounds, head_rounds)
    table = markdown(rows, args.rounds)
    print(table)
    if summary := os.environ.get("GITHUB_STEP_SUMMARY"):
        with open(summary, "a", encoding="utf-8") as f:
            f.write(table)

    slower = [row for row in rows if row["verdict"] == "SLOWER"]
    for row in slower:
        print(f"::error::{row['name']} takes {row['ratio']:.2f} × the base's time")
    return 1 if slower else 0


if __name__ == "__main__":
    sys.exit(main())
