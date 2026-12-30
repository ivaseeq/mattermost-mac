import argparse
from contextlib import redirect_stderr, redirect_stdout
from copy import deepcopy
from io import StringIO
import json
import os
from pathlib import Path
import subprocess
import sys
from tempfile import TemporaryDirectory
import unittest
from unittest.mock import patch

import benchmark as bench


MIB = 2 ** 20
MS = 10 ** 6


def protocol(scenario, *, baseline=False, rounds=1):
    arms = {"candidate": {"version": "candidate", "sha256": "a" * 64}}
    if baseline:
        arms["baseline"] = {"version": "reference", "sha256": "b" * 64}
    conditions = dict.fromkeys(("host", "os", "display", "power", "fixture", "network",
                                "profile", "app_state", "procedure"), "synthetic")
    plan = {"schema": 1, "scenario": scenario, "conditions": conditions,
            "rounds": rounds, "arms": arms}
    if scenario in bench.RESOURCES:
        plan.update(interval_ms=2000, settle_ms=10000, samples=3, max_jitter_ms=100,
                    max_read_span_ms=20)
    elif scenario in bench.LATENCY_MS:
        plan.update(trials_per_round=1, timeout_ms=3000, observer="synthetic exact clock")
    else:
        plan["expected"] = {"lost-ack": ["a", "b"]}
    return plan


def capture(*, size=200, cpu_delta=10 * MS, pid=44):
    def row(identifier, parent, bytes_, user, system):
        return dict(pid=identifier, parent_pid=parent, start_abstime=42, user_ticks=user,
                    system_ticks=system, footprint_bytes=bytes_)

    return {
        "sampler": "macos-rusage-v2",
        "root_pid": pid,
        "interval_ms": 2000,
        "settle_ms": 10000,
        "timebase": {"numer": 1, "denom": 1},
        "host": {"sampler_arch": "arm64", "model": "test", "memory_bytes": "17179869184",
                 "os_build": "synthetic"},
        "snapshots": [
            dict(begin_ns=i * 2000 * MS, end_ns=(i * 2000 + 4) * MS, processes=[
                row(pid, 1, (size - 1) * MIB, 5 + i * cpu_delta, 3),
                row(pid + 1, pid, MIB, 6, 8 + i * cpu_delta),
            ]) for i in range(3)
        ],
    }


class BenchmarkTests(unittest.TestCase):
    def setUp(self):
        self.scratch = TemporaryDirectory()
        self.addCleanup(self.scratch.cleanup)
        self.directory = Path(self.scratch.name)
        self.protocol_digest = "protocol-digest"

    def seal(self, plan, raw, *, arm="candidate", number=1, deviations=()):
        source = self.directory / "raw.json"
        source.write_text(json.dumps(raw), encoding="utf-8")
        args = argparse.Namespace(directory=self.directory, raw=source, arm=arm, round=number,
                                  deviation=list(deviations))
        with redirect_stdout(StringIO()):
            bench.seal(plan, self.protocol_digest, args)
        return bench.receipt_path(self.directory, arm, number)

    def report(self, plan):
        bench.validate_protocol(plan)
        return bench.analyze(plan, self.protocol_digest, self.directory)

    def test_matched_resource_targets_and_used_counts(self):
        plan = protocol("idle", baseline=True)
        self.seal(plan, capture(cpu_delta=9 * MS))
        self.seal(plan, capture(size=400), arm="baseline")
        result = self.report(plan)
        self.assertEqual(result["status"], "pass")
        self.assertEqual(result["footprint_reduction_pct"], 50)
        self.assertEqual(result["summary"]["candidate"]["mean_cpu_pct_one_core"], 0.9)
        self.assertEqual(result["runs"]["candidate"][0]["derived"]["cpu_deltas_ticks"], [18 * MS] * 2)
        self.assertEqual(result["runs"]["candidate"][0]["derived"]["process_counts"], [2] * 3)

    def test_mach_timebase_converts_ticks_to_cpu_time(self):
        plan = protocol("idle")
        raw = capture(cpu_delta=240_000)
        raw["timebase"] = {"numer": 125, "denom": 3}
        result = bench.resource_run(plan, raw)
        self.assertEqual(bench.resource_summary([result])[0]["mean_cpu_pct_one_core"], 1.0)

    def test_cpu_exactly_one_percent_fails_idle_target(self):
        plan = protocol("idle")
        self.seal(plan, capture())
        self.assertIs(self.report(plan)["targets"]["mean_cpu_below_1_pct_one_core"], False)

    def test_median_per_launch_and_peak(self):
        runs = [{"footprint_bytes": [MIB, 2 * MIB, 20 * MIB],
                 "elapsed_ns": 10, "cpu_deltas_ticks": [2], "timebase": {"numer": 1, "denom": 1}},
                {"footprint_bytes": [3 * MIB, 4 * MIB, 10 * MIB],
                 "elapsed_ns": 20, "cpu_deltas_ticks": [8], "timebase": {"numer": 1, "denom": 1}}]
        result, _ = bench.resource_summary(runs)
        self.assertEqual(result, {"median_footprint_mib": 3, "peak_sampled_footprint_mib": 20,
                                  "mean_cpu_pct_one_core": 30})

    def test_churn_pid_reuse_and_counter_reset_invalidate_the_run(self):
        plan = protocol("idle")
        for field, value, message in (
            ("pid", 100, "membership changed"),
            ("start_abstime", 43, "identity changed"),
            ("system_ticks", 0, "decreased"),
            ("parent_pid", 100, "rooted tree"),
        ):
            with self.subTest(field=field):
                data = capture()
                data["snapshots"][1]["processes"][1][field] = value
                with self.assertRaisesRegex(ValueError, message):
                    bench.resource_run(plan, data)

    def test_process_tree_cycle_is_rejected(self):
        data = capture()
        data["snapshots"][0]["processes"][1]["parent_pid"] = 45
        with self.assertRaisesRegex(ValueError, "rooted tree"):
            bench.resource_run(protocol("idle"), data)

    def test_workload_retains_footprint_when_helper_churn_hides_cpu(self):
        plan = protocol("workload", baseline=True)
        data = capture()
        data["snapshots"][1]["processes"].pop()
        self.seal(plan, data)
        self.seal(plan, capture(size=400), arm="baseline")
        result = self.report(plan)
        self.assertEqual(result["status"], "pass")
        self.assertEqual(result["summary"]["candidate"]["median_footprint_mib"], 200)
        self.assertIsNone(result["summary"]["candidate"]["mean_cpu_pct_one_core"])
        self.assertEqual(result["runs"]["candidate"][0]["derived"]["process_counts"], [2, 1, 2])

    def test_schedule_mismatch_and_skew_are_rejected(self):
        plan = protocol("idle")
        for field, value, message in (
            ("interval_ms", 4000, "sampling interval"),
            ("settle_ms", 0, "settle time"),
            ("error", "missing sample", "sampler failed"),
        ):
            with self.subTest(field=field), self.assertRaisesRegex(ValueError, message):
                bench.resource_run(plan, {**capture(), field: value})
        data = capture()
        data["snapshots"][1]["end_ns"] += 30 * MS
        with self.assertRaisesRegex(ValueError, "read span"):
            bench.resource_run(plan, data)
        data = capture()
        data["snapshots"][1]["begin_ns"] += 101 * MS
        data["snapshots"][1]["end_ns"] += 101 * MS
        with self.assertRaisesRegex(ValueError, "cadence"):
            bench.resource_run(plan, data)

    def test_incompatible_hosts_invalidate_matched_comparison(self):
        plan = protocol("workload", baseline=True)
        self.seal(plan, capture())
        data = capture(size=400)
        data["host"]["model"] = "another-model"
        self.seal(plan, data, arm="baseline")
        result = self.report(plan)
        self.assertEqual(result["status"], "invalid")
        self.assertIn("reported hardware", result["errors"][0]["error"])
        self.assertEqual(result["targets"], {})

    def test_missing_receipt_makes_report_invalid(self):
        plan = protocol("idle", rounds=2)
        self.seal(plan, capture())
        result = self.report(plan)
        self.assertEqual(result["status"], "invalid")
        self.assertEqual(result["errors"][0]["run"], "candidate/002")

    def test_changed_protocol_and_duplicate_capture(self):
        plan = protocol("idle", rounds=2)
        self.seal(plan, capture())
        self.seal(plan, capture(), number=2)
        self.assertIn("already used", self.report(plan)["errors"][0]["error"])
        result = bench.analyze(plan, "other-protocol", self.directory)
        self.assertIn("different protocol", result["errors"][0]["error"])

    def test_deviation_and_tampering_are_detected(self):
        plan = protocol("idle")
        path = self.seal(plan, capture(), deviations=["other window size"])
        self.assertIn("conditions changed", self.report(plan)["errors"][0]["error"])
        receipt = json.loads(path.read_bytes())
        receipt["deviations"] = []
        receipt["raw"]["snapshots"][1]["processes"][0]["footprint_bytes"] = 1
        path.write_text(json.dumps(receipt), encoding="utf-8")
        self.assertIn("checksum mismatch", self.report(plan)["errors"][0]["error"])

    def test_seal_never_overwrites_a_trial(self):
        plan = protocol("idle")
        path = self.seal(plan, capture())
        initial = path.read_bytes()
        with self.assertRaises(FileExistsError):
            self.seal(plan, capture(size=180))
        self.assertEqual(path.read_bytes(), initial)

    def test_latency_all_targets_and_observation_bounds(self):
        for scenario, limit in bench.LATENCY_MS.items():
            with self.subTest(scenario=scenario):
                plan = protocol(scenario)
                start = 3000 * MS
                raw = {"trials": [{"trial": 1, "evidence": "video A frames 720–728",
                                   "trigger_ns": [start, start + MS],
                                   "observed_ns": [start + (limit - 1) * MS, start + limit * MS]}]}
                self.assertEqual(bench.latency_run(plan, raw), [((limit - 2) * MS, limit * MS)])
                _, status = bench.latency_summary([bench.latency_run(plan, raw)], limit)
                self.assertEqual(status, "pass")
        self.assertEqual(bench.latency_summary([[(31 * MS, 33 * MS)]], 32)[1], "inconclusive")
        self.assertEqual(bench.latency_summary([[(33 * MS, 34 * MS)]], 32)[1], "fail")

    def test_nearest_rank_and_timeout_are_reported(self):
        observations = [[(10 * MS, 12 * MS)] * 18, [(30 * MS, 32 * MS), None]]
        result, status = bench.latency_summary(observations, 32)
        self.assertEqual(result, {"count": 20, "timeout_count": 1,
                                  "p50_ms_bounds": [10, 12], "p95_ms_bounds": [30, 32]})
        self.assertEqual(status, "fail")
        self.assertEqual(bench.latency_summary([[None]], 32)[0]["p95_ms_bounds"], [None, None])

    def test_timeout_requires_full_observation_and_all_trials(self):
        plan = protocol("input-to-display")
        trial = dict(trial=1, trigger_ns=[2, 4], observed_ns=None, evidence="trace frames",
                     observed_until_ns=3000 * MS + 3)
        with self.assertRaisesRegex(ValueError, "ended too early"):
            bench.latency_run(plan, {"trials": [trial]})
        trial["observed_until_ns"] += 1
        self.assertEqual(bench.latency_run(plan, {"trials": [trial]}), [None])
        with self.assertRaisesRegex(ValueError, "trial count"):
            bench.latency_run(plan, {"trials": []})

    def test_integrity_uses_message_identity_and_multiplicity(self):
        marker_a = {"marker": "a", "post_id": "1"}
        marker_b = {"marker": "b", "post_id": "2"}
        raw = {"cases": {"lost-ack": {"evidence": "peer and server snapshots",
                                      "stored": [marker_a, marker_b],
                                      "visible": [marker_a, marker_b]}}}
        plan = protocol("message-integrity")
        self.assertTrue(all(not entries for entries in bench.integrity_run(plan, raw)["lost-ack"].values()))
        broken = deepcopy(raw)
        broken["cases"]["lost-ack"]["stored"] = [marker_a, {"marker": "a", "post_id": "3"}]
        broken["cases"]["lost-ack"]["visible"] = [marker_a, marker_a, marker_b]
        self.seal(plan, broken)
        result = self.report(plan)
        findings = result["runs"]["candidate"][0]["derived"]["lost-ack"]
        self.assertEqual(result["status"], "fail")
        self.assertEqual(findings["lost_from_server"], {"b": 1})
        self.assertEqual(findings["duplicates_on_server"], {"a": 1})
        self.assertEqual(findings["duplicates_at_receiver"], {"a": 1})
        self.assertEqual(findings["receiver_rows_absent_from_server"], {"b": 1})
        broken["cases"]["lost-ack"]["stored"] = [marker_a, marker_a]
        with self.assertRaisesRegex(ValueError, "repeats a post ID"):
            bench.integrity_run(plan, broken)

    def test_cli_exit_codes_are_consistent_with_reports(self):
        plan = self.directory / "protocol.json"
        plan.write_text(json.dumps(protocol("input-to-display")), encoding="utf-8")
        command = [sys.executable, str(Path(bench.__file__).resolve()), str(plan)]
        for label, finish, status, code in (
            ("missing", None, "invalid", 2),
            ("pass", [31 * MS, 32 * MS], "pass", 0),
            ("fail", [33 * MS, 34 * MS], "fail", 1),
            ("uncertain", [31 * MS, 33 * MS], "inconclusive", 2),
        ):
            with self.subTest(label=label):
                directory = str(self.directory / label)
                if finish:
                    raw = self.directory / f"{label}.json"
                    trial = dict(trial=1, evidence="synthetic", trigger_ns=[0, 0],
                                 observed_ns=finish)
                    raw.write_text(json.dumps({"trials": [trial]}), encoding="utf-8")
                    subprocess.run([*command, directory, "seal", "candidate", "1", str(raw)],
                                   capture_output=True, check=True)
                result = subprocess.run([*command, directory, "analyze"], capture_output=True)
                self.assertEqual(result.returncode, code, result.stderr)
                self.assertEqual(json.loads(result.stdout)["status"], status)


class PreflightTests(unittest.TestCase):
    def setUp(self):
        scratch = TemporaryDirectory()
        self.addCleanup(scratch.cleanup)
        self.directory = Path(scratch.name) / "runs"
        self.protocol_path = Path(scratch.name) / "protocol.json"
        self.plan = protocol("idle", baseline=True, rounds=2)
        self.plan["conditions"]["os"] = "26A434"

    def run_preflight(self, arm="baseline", number=2, *, system="darwin",
                      machine="arm64", build="26A434\n"):
        self.protocol_path.write_text(json.dumps(self.plan), encoding="utf-8")
        args = ["benchmark.py", str(self.protocol_path), str(self.directory),
                "preflight", arm, str(number)]
        output, errors = StringIO(), StringIO()
        with patch.object(sys, "argv", args), patch.object(sys, "platform", system), \
                patch.object(bench.platform, "machine", return_value=machine), \
                patch.object(bench.subprocess, "check_output") as sw_vers, \
                redirect_stdout(output), redirect_stderr(errors):
            if isinstance(build, Exception):
                sw_vers.side_effect = build
            else:
                sw_vers.return_value = build
            status = bench.main()
        return status, output.getvalue(), errors.getvalue(), sw_vers

    def test_exact_native_build_and_available_slot_pass_without_writes(self):
        status, report, error, sw_vers = self.run_preflight()
        self.assertEqual(status, 0, error)
        sw_vers.assert_called_once_with(["/usr/bin/sw_vers", "-buildVersion"], text=True)
        self.assertIn("26A434", report)
        self.assertIn("baseline/002.json", report)
        self.assertFalse(self.directory.exists())

    def test_decorated_mismatched_and_padded_builds_are_rejected(self):
        for value in ("macOS 27.0.1 build 26A434", "26A435", "26A434 "):
            with self.subTest(value=value):
                self.plan["conditions"]["os"] = value
                status, _, error, _ = self.run_preflight()
                self.assertEqual(status, 2)
                self.assertIn(f"conditions.os={value!r}", error)
                self.assertIn("exact sw_vers -buildVersion output '26A434'", error)
                self.assertFalse(self.directory.exists())

    def test_arm_and_round_must_be_in_plan(self):
        self.plan["arms"].pop("baseline")
        for arm, number, message in (("baseline", 1, "arm 'baseline'"),
                                     ("candidate", 0, "round 0"),
                                     ("candidate", 3, "round 3")):
            with self.subTest(arm=arm, number=number):
                status, _, error, sw_vers = self.run_preflight(arm, number)
                self.assertEqual(status, 2)
                self.assertIn(message, error)
                sw_vers.assert_not_called()

    def test_existing_receipt_and_dangling_link_both_occupy_the_slot(self):
        receipt = bench.receipt_path(self.directory, "baseline", 2)
        receipt.parent.mkdir(parents=True)
        receipt.write_text("original evidence", encoding="utf-8")
        status, _, error, sw_vers = self.run_preflight()
        self.assertEqual(status, 2)
        self.assertIn("slot already exists", error)
        self.assertEqual(receipt.read_text(encoding="utf-8"), "original evidence")
        sw_vers.assert_not_called()

        receipt.unlink()
        receipt.symlink_to(receipt.with_suffix(".missing"))
        status, _, error, _ = self.run_preflight()
        self.assertEqual(status, 2)
        self.assertIn("slot already exists", error)
        self.assertTrue(receipt.is_symlink())

    def test_requires_native_macos_arm64(self):
        for system, machine in (("linux", "arm64"), ("darwin", "x86_64")):
            with self.subTest(system=system, machine=machine):
                status, _, error, sw_vers = self.run_preflight(system=system, machine=machine)
                self.assertEqual(status, 2)
                self.assertIn("requires native arm64 Python on Apple Silicon macOS", error)
                sw_vers.assert_not_called()

    def test_missing_or_failed_host_build_is_rejected(self):
        for build, message in (
            ("\n", "returned no macOS build ID"),
            (subprocess.CalledProcessError(1, "/usr/bin/sw_vers"), "could not read the macOS build"),
            (FileNotFoundError("/usr/bin/sw_vers"), "could not read the macOS build"),
        ):
            with self.subTest(build=build):
                status, _, error, _ = self.run_preflight(build=build)
                self.assertEqual(status, 2)
                self.assertIn(message, error)


class SamplerSmokeTest(unittest.TestCase):
    @unittest.skipUnless(os.environ.get("POSTROOM_SAMPLE_TREE"), "set POSTROOM_SAMPLE_TREE to test Swift")
    def test_local_child_is_included(self):
        program = """
import subprocess
import sys
child = subprocess.Popen([sys.executable, '-c', 'while True: pass'])
try:
    print(child.pid, flush=True)
    sys.stdin.read()
finally:
    child.terminate()
    child.wait()
"""
        with subprocess.Popen([sys.executable, "-c", program], stdin=subprocess.PIPE,
                              stdout=subprocess.PIPE, text=True) as root:
            try:
                child = int(root.stdout.readline())
                result = subprocess.run(
                    [os.environ["POSTROOM_SAMPLE_TREE"], str(root.pid), "4", "300", "20"],
                    check=True, capture_output=True, text=True, timeout=8,
                )
                raw = json.loads(result.stdout)
                plan = protocol("idle")
                plan.update(samples=4, interval_ms=300, settle_ms=20)
                plan["conditions"]["os"] = subprocess.check_output(
                    ["/usr/bin/sw_vers", "-buildVersion"], text=True).strip()
                captured = bench.resource_run(plan, raw)
                self.assertEqual(captured["process_counts"], [2] * 4)
                self.assertAlmostEqual(float(bench.cpu_fraction(captured)), 1.0, delta=0.25)
                first, *_, last = raw["snapshots"]
                readings = [{row["pid"]: row for row in s["processes"]} for s in (first, last)]
                self.assertEqual(readings[0][child]["parent_pid"], root.pid)
                self.assertGreater(readings[1][child]["user_ticks"], readings[0][child]["user_ticks"])
            finally:
                root.stdin.close()


if __name__ == "__main__":
    unittest.main()
