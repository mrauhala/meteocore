"""Tests for scripts/check_audit_ignores.py. cargo audit is not run:
fixtures/cargo_audit.json is its 0.22.2 report, advisory texts trimmed, on a
lock file of futures-util 0.3.30 (yanked), lru 0.16.4 (unsound), paste 1.0.15
(unmaintained) and rustls-webpki 0.102.8 (vulnerable)."""

import contextlib
import copy
import io
import json
import subprocess
import sys
import tempfile
import tomllib
import unittest
from pathlib import Path
from unittest import mock

sys.path.insert(0, str(Path(__file__).resolve().parents[1]))

import check_audit_ignores as cai  # noqa: E402

REPORT = json.loads(
    (Path(__file__).parent / "fixtures" / "cargo_audit.json").read_text(encoding="utf-8"))

VULNERABLE, UNSOUND, UNMAINTAINED = (
    "RUSTSEC-2026-0104", "RUSTSEC-2026-0253", "RUSTSEC-2024-0436")

CONFIG = f"""\
[output]
deny = ["warnings"]

[advisories]
# ignore = ["RUSTSEC-0000-0001"]
ignore = [
    # "{UNSOUND}" is explained here [see #594].
    "{VULNERABLE}",
    "{UNSOUND}", # trailing ]
    '{UNMAINTAINED}',
]
informational_warnings = ["unsound"]
"""


class Config(unittest.TestCase):
    def test_ignores_come_with_their_own_line_not_a_comments(self):
        self.assertEqual(cai.read_ignores(CONFIG),
                         [(VULNERABLE, 8), (UNSOUND, 9), (UNMAINTAINED, 10)])

    def test_only_the_ignore_list_is_emptied(self):
        wanted = tomllib.loads(CONFIG)
        wanted["advisories"]["ignore"] = []
        self.assertEqual(tomllib.loads(cai.without_ignores(CONFIG)), wanted)

    def test_the_repository_configuration_can_be_emptied(self):
        text = (cai.ROOT / ".cargo" / "audit.toml").read_text(encoding="utf-8")
        if cai.read_ignores(text):
            self.assertEqual(cai.read_ignores(cai.without_ignores(text)), [])

    def test_a_configuration_it_cannot_read_is_an_error(self):
        for text in ("ignore = [", "[advisories]\nignore = 'x'", "[advisories]\nignore = [1]"):
            with self.subTest(text), self.assertRaises(cai.CheckError):
                cai.read_ignores(text)
        with self.assertRaises(cai.CheckError):
            cai.without_ignores(f'advisories = {{ ignore = ["{UNSOUND}"] }}')


class Report(unittest.TestCase):
    def test_vulnerabilities_and_every_warning_kind_count(self):
        self.assertEqual(set(REPORT["warnings"]), {"unmaintained", "unsound", "yanked"})
        ids = cai.reported_ids(REPORT)
        self.assertLessEqual({VULNERABLE, UNSOUND, UNMAINTAINED}, ids)
        self.assertEqual(len(ids), REPORT["vulnerabilities"]["count"] + 2)

    def test_an_unknown_shape_is_an_error(self):
        def broken(change):
            report = copy.deepcopy(REPORT)
            change(report)
            return report
        reports = {
            "empty": {},
            "not an object": [],
            "no warnings": broken(lambda r: r.pop("warnings")),
            "warnings a list": broken(lambda r: r.update(warnings=[])),
            "count differs": broken(lambda r: r["vulnerabilities"]["list"].pop()),
            "no advisory": broken(lambda r: r["warnings"]["unsound"][0].update(advisory=None)),
            "id not text": broken(
                lambda r: r["warnings"]["unsound"][0]["advisory"].update(id=None)),
            "ignores applied": broken(lambda r: r["settings"].update(ignore=[UNSOUND])),
            "empty lock": broken(lambda r: r["lockfile"].update({"dependency-count": 0})),
        }
        for name, report in reports.items():
            with self.subTest(name), self.assertRaises(cai.CheckError):
                cai.reported_ids(report)


class Audit(unittest.TestCase):
    def run_audit(self, **result):
        with mock.patch.object(cai.subprocess, "run", **result) as run:
            return cai.run_audit(CONFIG, Path("/w/Cargo.lock"), True), run

    def finished(self, code, stdout):
        return subprocess.CompletedProcess([], code, stdout, "stderr text")

    def test_found_advisories_are_not_a_failure(self):
        for code in (0, 1):
            report, run = self.run_audit(return_value=self.finished(code, json.dumps(REPORT)))
            self.assertEqual(report, REPORT)
            self.assertEqual(run.call_args.args[0], [
                "cargo", "audit", "--json", "--file", "/w/Cargo.lock", "--no-fetch"])

    def test_a_run_that_failed_is_an_error(self):
        for result in ({"return_value": self.finished(2, json.dumps(REPORT))},
                       {"return_value": self.finished(101, "")},
                       {"return_value": self.finished(1, "")},
                       {"side_effect": FileNotFoundError("cargo")}):
            with self.subTest(result), self.assertRaises(cai.CheckError):
                self.run_audit(**result)


class Verdict(unittest.TestCase):
    def main(self, config, report=REPORT):
        """(exit status, stdout, stderr) of the script on a checkout."""
        out, err = io.StringIO(), io.StringIO()
        with tempfile.TemporaryDirectory() as root:
            (Path(root) / ".cargo").mkdir()
            (Path(root) / ".cargo" / "audit.toml").write_text(config, encoding="utf-8")
            finished = subprocess.CompletedProcess([], 1, json.dumps(report), "")
            with mock.patch.object(cai, "ROOT", Path(root)), \
                 mock.patch.object(sys, "argv", ["check_audit_ignores.py"]), \
                 mock.patch.object(cai.subprocess, "run", return_value=finished), \
                 contextlib.redirect_stdout(out), contextlib.redirect_stderr(err):
                return cai.main(), out.getvalue(), err.getvalue()

    def test_live_ignores_pass_though_other_advisories_are_reported(self):
        status, out, _ = self.main(CONFIG)
        self.assertEqual(status, 0)
        self.assertIn("All 3 ignore entries", out)

    def test_a_stale_ignore_fails_with_its_line_and_the_fix(self):
        status, out, _ = self.main(CONFIG.replace(f'"{VULNERABLE}"', '"RUSTSEC-2020-0071"'))
        self.assertEqual(status, 1)
        self.assertIn(".cargo/audit.toml:8: RUSTSEC-2020-0071", out)
        self.assertIn("1 of 3", out)
        self.assertIn("Delete each entry", out)
        self.assertNotIn(UNSOUND, out)

    def test_no_ignores_pass(self):
        self.assertEqual(self.main("[advisories]\nignore = []\n")[0], 0)

    def test_an_unknown_report_never_passes(self):
        status, _, err = self.main(CONFIG, {})
        self.assertEqual(status, 2)
        self.assertIn("could not check", err)


if __name__ == "__main__":
    unittest.main()
