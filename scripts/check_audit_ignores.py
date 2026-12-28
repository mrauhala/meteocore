#!/usr/bin/env python3
"""Fail on an `ignore` entry in .cargo/audit.toml that no advisory needs.

    python3 scripts/check_audit_ignores.py [--no-fetch]

`cargo audit` says nothing about an ignored id that matches no crate in
Cargo.lock, so entries outlive the crate they were written for, and would
silently accept the advisory if the crate came back. This runs `cargo audit
--json` under the same configuration with the ignore list emptied, and lists
each ignored id the report does not name.

Only stale entries fail it. The advisories in the report are the verdict of
the plain `cargo audit`, which CI runs first. Exits 1 on a stale entry and 2
when the check could not be made.

Used by the audit job in .github/workflows/ci.yml, with --no-fetch: the step
before it has just fetched the advisory database. Standard library only
(Python 3.11 or newer, for tomllib); tests in
scripts/tests/test_check_audit_ignores.py.
"""

import argparse
import json
import re
import subprocess
import sys
import tempfile
import tomllib
from pathlib import Path

ROOT = Path(__file__).resolve().parents[1]


class CheckError(Exception):
    """The check could not be made, so it has no verdict."""


def read_ignores(text):
    """[(advisory id, line number)] of the ignore list, in file order."""
    try:
        ids = tomllib.loads(text).get("advisories", {}).get("ignore", [])
    except tomllib.TOMLDecodeError as e:
        raise CheckError(f"audit.toml is not valid TOML: {e}") from e
    if not isinstance(ids, list) or not all(isinstance(i, str) for i in ids):
        raise CheckError("audit.toml: `ignore` is not a list of advisory ids")
    # No advisory id holds a `#`, so what follows one is a comment.
    code = [line.split("#", 1)[0] for line in text.splitlines()]
    found = []
    for advisory in ids:
        lines = [n for n, line in enumerate(code, 1)
                 if f'"{advisory}"' in line or f"'{advisory}'" in line]
        if not lines:
            raise CheckError(f"audit.toml: no line holds the ignored id {advisory!r}")
        found.append((advisory, lines[0]))
    return found


def without_ignores(text):
    """The configuration with an empty ignore list and all else as it was.

    tomllib cannot write TOML, so the list is cut from the text, up to the
    first `]` that leaves exactly the configuration wanted: a `]` in one of
    its comments does not.
    """
    wanted = tomllib.loads(text)
    wanted["advisories"]["ignore"] = []
    for start in re.finditer(r"^[ \t]*ignore[ \t]*=[ \t]*\[", text, re.MULTILINE):
        for end in re.finditer(r"\]", text[start.end():]):
            cut = text[:start.end()] + text[start.end() + end.start():]
            try:
                if tomllib.loads(cut) == wanted:
                    return cut
            except tomllib.TOMLDecodeError:
                pass
    raise CheckError("audit.toml: cannot find the `ignore = [...]` list to empty it")


def reported_ids(report):
    """Every advisory id in a `cargo audit --json` report, vulnerabilities and
    warnings of each kind. Raises CheckError on a shape it does not know,
    where a missed id would be called stale."""
    try:
        if report["settings"]["ignore"] != []:
            raise CheckError("cargo audit still applied an ignore list")
        if not report["lockfile"]["dependency-count"] > 0:
            raise CheckError("cargo audit read no dependencies from Cargo.lock")
        vulnerabilities = report["vulnerabilities"]
        if vulnerabilities["count"] != len(vulnerabilities["list"]):
            raise CheckError("cargo audit's vulnerability count and list differ")
        ids = {v["advisory"]["id"] for v in vulnerabilities["list"]}
        for kind, warnings in report["warnings"].items():
            for warning in warnings:
                # A yanked crate has no advisory, and no id to ignore.
                if kind == "yanked" and warning["advisory"] is None:
                    continue
                ids.add(warning["advisory"]["id"])
    except (KeyError, TypeError, AttributeError) as e:
        raise CheckError(
            f"unexpected `cargo audit --json` output: {type(e).__name__}: {e}") from e
    if not all(isinstance(i, str) for i in ids):
        raise CheckError("unexpected `cargo audit --json` output: an id is not a string")
    return ids


def run_audit(config, lockfile, no_fetch):
    """The parsed `cargo audit --json` report on lockfile under config."""
    # cargo audit has no option for its configuration file: it reads
    # .cargo/audit.toml under the working directory.
    with tempfile.TemporaryDirectory() as directory:
        (Path(directory) / ".cargo").mkdir()
        (Path(directory) / ".cargo" / "audit.toml").write_text(config, encoding="utf-8")
        command = ["cargo", "audit", "--json", "--file", str(lockfile)]
        if no_fetch:
            command.append("--no-fetch")
        try:
            run = subprocess.run(command, cwd=directory, capture_output=True,
                                 encoding="utf-8")
        except OSError as e:
            raise CheckError(f"cannot run cargo audit: {e}") from e
    # 1 is its verdict that there are advisories, expected here; an error is 2,
    # and a missing subcommand cargo's 101.
    if run.returncode not in (0, 1):
        raise CheckError(f"cargo audit failed (exit {run.returncode}):\n{run.stderr.strip()}")
    try:
        return json.loads(run.stdout)
    except ValueError as e:
        raise CheckError(f"cargo audit (exit {run.returncode}) printed no JSON: {e}\n"
                         f"{run.stderr.strip()}") from e


def check(root, no_fetch=False, audit=run_audit):
    """(number of ignores, the stale ones as (id, line))."""
    try:
        text = (root / ".cargo" / "audit.toml").read_text(encoding="utf-8")
    except OSError as e:
        raise CheckError(f"cannot read audit.toml: {e}") from e
    ignores = read_ignores(text)
    if not ignores:
        return 0, []
    reported = reported_ids(audit(without_ignores(text), root / "Cargo.lock", no_fetch))
    return len(ignores), [entry for entry in ignores if entry[0] not in reported]


def main():
    parser = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    parser.add_argument("--no-fetch", action="store_true",
                        help="use the advisory database as the last cargo audit left it")
    args = parser.parse_args()
    try:
        count, stale = check(ROOT, args.no_fetch)
    except CheckError as e:
        print(f"error: could not check the ignores: {e}", file=sys.stderr)
        return 2
    for advisory, line in stale:
        print(f".cargo/audit.toml:{line}: {advisory} matches no crate in Cargo.lock")
    if stale:
        print(f"\n{len(stale)} of {count} ignore entries are stale: the crate was removed "
              "or updated past the advisory, or the advisory was withdrawn.\n"
              "Delete each entry listed, and its comment, from .cargo/audit.toml.")
        return 1
    print(f"All {count} ignore entries in .cargo/audit.toml match an advisory.")
    return 0


if __name__ == "__main__":
    sys.exit(main())
