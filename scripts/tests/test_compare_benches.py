"""Tests for scripts/compare_benches.py: reading cargo's and Criterion's
output, and the verdicts. No benchmark is built or run."""

import json
import sys
import tempfile
import unittest
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parents[1]))

import compare_benches as cb  # noqa: E402


class Discovery(unittest.TestCase):
    def test_only_render_packages_with_a_bench_are_built(self):
        metadata = {"packages": [
            {"name": "ds-render", "targets": [{"kind": ["lib"]}, {"kind": ["bench"]}]},
            {"name": "ds-core", "targets": [{"kind": ["lib"]}]},
            {"name": "engine-csv", "targets": [{"kind": ["bench"]}]},
        ]}
        self.assertEqual(cb.bench_packages(metadata), ["ds-render"])

    def test_render_packages_exist_in_the_workspace(self):
        root = Path(__file__).resolve().parents[2]
        manifests = "\n".join(p.read_text() for p in root.glob("crates/*/Cargo.toml"))
        for name in cb.PACKAGES:
            self.assertIn(f'name = "{name}"', manifests)

    def test_executables_are_the_bench_artifacts(self):
        def artifact(kind, executable):
            return json.dumps({
                "reason": "compiler-artifact",
                "manifest_path": "/w/crates/render/Cargo.toml",
                "target": {"kind": [kind]},
                "executable": executable,
            })
        messages = "\n".join([
            artifact("lib", None),
            artifact("bench", "/w/target/release/deps/metatile-1"),
            artifact("bin", "/w/target/release/tool"),
            "not json",
            '{"reason":"build-finished","success":true}',
        ])
        self.assertEqual(
            cb.bench_executables(messages),
            [("/w/target/release/deps/metatile-1", "/w/crates/render")],
        )


class Medians(unittest.TestCase):
    def test_reads_the_new_estimates_by_full_id(self):
        # Layout and members as Criterion 0.8 writes them, trimmed.
        with tempfile.TemporaryDirectory() as tmp:
            for run, median in (("base", 1.0), ("new", 4038213.5)):
                d = Path(tmp) / "metatile_assembly_warm" / "1280x720" / run
                d.mkdir(parents=True)
                (d / "benchmark.json").write_text(json.dumps(
                    {"group_id": "metatile_assembly_warm", "function_id": "1280x720",
                     "full_id": "metatile_assembly_warm/1280x720"}))
                (d / "estimates.json").write_text(json.dumps(
                    {"mean": {"point_estimate": 9.0}, "median": {"point_estimate": median}}))
            self.assertEqual(
                cb.read_medians(tmp), {"metatile_assembly_warm/1280x720": 4038213.5})


class Verdicts(unittest.TestCase):
    def row(self, base, head):
        (row,) = cb.compare([{"b": v} for v in base], [{"b": v} for v in head])
        return row

    def test_the_threshold_decides(self):
        limit = 1 + cb.MAX_SLOWDOWN
        self.assertEqual(self.row([100.0] * 3, [100 * limit + 1] * 3)["verdict"], "SLOWER")
        self.assertEqual(self.row([100.0] * 3, [100 * limit - 1] * 3)["verdict"], "ok")
        self.assertEqual(self.row([100.0] * 3, [50.0] * 3)["verdict"], "ok")

    def test_one_disturbed_round_does_not_fail(self):
        row = self.row([100.0] * 5, [101.0, 300.0, 99.0, 100.0, 102.0])
        self.assertEqual(row["verdict"], "ok")
        self.assertEqual(row["range"], (0.99, 3.0))

    def test_load_the_fastest_rounds_escape_does_not_fail(self):
        row = self.row([100.0] * 5, [130.0, 100.0, 140.0, 125.0, 103.0])
        self.assertEqual((row["ratio"], row["fastest"]), (1.25, 1.0))
        self.assertEqual(row["verdict"], "ok")

    def test_a_runner_that_slows_down_cancels_out(self):
        self.assertEqual(self.row([100.0, 200.0, 400.0], [101.0, 202.0, 404.0])["ratio"], 1.01)

    def test_a_benchmark_on_one_side_never_fails(self):
        rows = cb.compare([{"gone": 1.0, "same": 1.0}], [{"added": 1.0, "same": 1.0}])
        self.assertEqual(
            {r["name"]: r["verdict"] for r in rows},
            {"added": "new", "gone": "removed", "same": "ok"})
        self.assertIn("| `added` | – | 1 ns | – | – | – | new |", cb.markdown(rows, 1))

    def test_a_base_without_benches_makes_everything_new(self):
        rows = cb.compare([{}, {}], [{"b": 1.0}, {"b": 2.0}])
        self.assertEqual([r["verdict"] for r in rows], ["new"])

    def test_the_table_shows_units_and_ratio(self):
        table = cb.markdown([self.row([4e6] * 3, [5e6] * 3)], 3)
        self.assertIn("| `b` | 4 ms | 5 ms | 1.250 | 1.250 | 1.250–1.250 | SLOWER |", table)


if __name__ == "__main__":
    unittest.main()
