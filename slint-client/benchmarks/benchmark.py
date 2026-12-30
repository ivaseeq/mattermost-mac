"""Seal raw Postroom benchmark evidence and evaluate a prespecified comparison."""

import argparse
from collections import Counter
from fractions import Fraction
import hashlib
import json
from pathlib import Path
import platform
from statistics import median
import subprocess
import sys
from tempfile import NamedTemporaryFile


LATENCY_MS = {"warm-channel": 100, "input-to-display": 32, "cold-start": 1500}
RESOURCES = {"idle", "workload"}
NS_PER_MS = 1_000_000
BYTES_PER_MIB = 1024 ** 2


def require(condition, message):
    if not condition:
        raise ValueError(message)


def integer(value, name, minimum=0):
    require(type(value) is int and value >= minimum, f"{name} must be an integer >= {minimum}")
    return value


def nonempty(value, name):
    require(isinstance(value, str) and value.strip(), f"{name} must be nonempty text")
    return value


def unique_fields(pairs):
    result = {}
    for key, value in pairs:
        require(key not in result, f"duplicate JSON field {key!r}")
        result[key] = value
    return result


def read_json(path):
    content = path.read_bytes()
    document = json.loads(content, object_pairs_hook=unique_fields)
    require(isinstance(document, dict), f"{path} must contain a JSON object")
    return document, hashlib.sha256(content).hexdigest()


def observation_digest(data):
    canonical = json.dumps(data, sort_keys=True, separators=(",", ":"), allow_nan=False)
    return hashlib.sha256(canonical.encode("ascii")).hexdigest()


def write_json(value, stream):
    json.dump(value, stream, indent=2, sort_keys=True, allow_nan=False)
    stream.write("\n")


def validate_protocol(plan):
    require(integer(plan["schema"], "schema") == 1, "unsupported schema")
    scenario = plan["scenario"]
    require(scenario in RESOURCES | LATENCY_MS.keys() | {"message-integrity"}, "unknown scenario")
    require(isinstance(plan["conditions"], dict), "conditions must be an object")
    for field in ("host", "os", "display", "power", "fixture", "network", "profile",
                  "app_state", "procedure"):
        nonempty(plan["conditions"][field], f"conditions.{field}")
    integer(plan["rounds"], "rounds", 1)
    require(isinstance(plan["arms"], dict), "arms must be an object")
    arms = set(plan["arms"])
    require(arms in ({"candidate"}, {"candidate", "baseline"}), "invalid arms")
    if scenario == "workload":
        require("baseline" in arms, "workload requires a baseline")
    for arm, build in plan["arms"].items():
        nonempty(build["version"], f"{arm} version")
        digest = nonempty(build["sha256"], f"{arm} build SHA-256")
        require(len(digest) == 64 and all(c in "0123456789abcdef" for c in digest),
                f"invalid {arm} build SHA-256")
    if scenario in RESOURCES:
        for field in ("interval_ms", "max_jitter_ms", "max_read_span_ms"):
            integer(plan[field], field, 1)
        integer(plan["settle_ms"], "settle_ms")
        integer(plan["samples"], "samples", 2)
        require(plan["max_jitter_ms"] < plan["interval_ms"], "jitter must be below interval")
        require(plan["max_read_span_ms"] < plan["interval_ms"], "read span must be below interval")
    elif scenario in LATENCY_MS:
        trials = integer(plan["trials_per_round"], "trials_per_round", 1)
        if scenario == "cold-start":
            require(trials == 1, "cold-start requires one trial per launch")
        lim = LATENCY_MS[scenario]
        require(integer(plan["timeout_ms"], "timeout_ms") > lim, "timeout must exceed the target")
        nonempty(plan["observer"], "observer")
    else:
        require(isinstance(plan["expected"], dict) and plan["expected"], "expected cases are required")
        for case, markers in plan["expected"].items():
            nonempty(case, "case name")
            marker_counts(markers, f"{case} expected markers", unique=True)


def marker_counts(markers, name, *, unique=False):
    require(isinstance(markers, list), f"{name} must be an array")
    counts = Counter(nonempty(marker, name) for marker in markers)
    if unique:
        require(counts and max(counts.values()) == 1, f"{name} must be nonempty and unique")
    return counts


def process_snapshot(snapshot, root):
    processes = {}
    for row in snapshot["processes"]:
        pid = integer(row["pid"], "PID", 2)
        require(pid not in processes, f"duplicate PID {pid}")
        processes[pid] = row
        for name in ("parent_pid", "user_ticks", "system_ticks", "footprint_bytes"):
            integer(row[name], f"PID {pid} {name}")
        integer(row["start_abstime"], f"PID {pid} start_abstime", 1)

    require(root in processes, "snapshot lacks root")
    require(processes[root]["parent_pid"] not in processes, "root parent is in the tree")
    for pid in processes:
        visited = set()
        while pid != root:
            require(pid in processes and pid not in visited, "processes do not form a rooted tree")
            visited.add(pid)
            pid = processes[pid]["parent_pid"]
    return processes


def cpu_delta(previous, current):
    require(current.keys() == previous.keys(), "process membership changed")
    delta = 0
    for pid, row in current.items():
        earlier = previous[pid]
        for field in ("parent_pid", "start_abstime"):
            require(row[field] == earlier[field], f"process identity changed for PID {pid}")
        for field in ("user_ticks", "system_ticks"):
            require(row[field] >= earlier[field], f"{field} decreased for PID {pid}")
            delta += row[field] - earlier[field]
    return delta


def resource_run(plan, raw):
    require(raw["sampler"] == "macos-rusage-v2", "unknown process sampler")
    require(raw.get("error") is None, f"sampler failed: {raw.get('error')}")
    host = raw["host"]
    require(host["sampler_arch"] == "arm64", "Apple Silicon measurements require a native sampler")
    for field in ("model", "memory_bytes", "os_build"):
        nonempty(host[field], f"host.{field}")
    require(host["os_build"] == plan["conditions"]["os"], "actual OS build differs from protocol")
    timebase = {field: integer(raw["timebase"][field], f"timebase.{field}", 1)
                for field in ("numer", "denom")}
    interval = integer(raw["interval_ms"], "raw interval_ms", 1)
    require(interval == plan["interval_ms"], "sampling interval differs from protocol")
    require(integer(raw["settle_ms"], "raw settle_ms") == plan["settle_ms"],
            "settle time differs from protocol")
    require(len(raw["snapshots"]) == plan["samples"], "snapshot count differs from protocol")
    root = integer(raw["root_pid"], "root PID", 2)

    footprint = []
    process_counts = []
    times = []
    cpu_deltas = []
    cpu_errors = []
    last_end = None
    last_processes = None
    for snapshot in raw["snapshots"]:
        begin = integer(snapshot["begin_ns"], "begin_ns")
        end = integer(snapshot["end_ns"], "end_ns")
        require(0 <= end - begin <= plan["max_read_span_ms"] * NS_PER_MS, "invalid read span")
        processes = process_snapshot(snapshot, root)
        total_bytes = sum(row["footprint_bytes"] for row in processes.values())
        require(total_bytes > 0, "tree footprint must be positive")
        footprint.append(total_bytes)
        process_counts.append(len(processes))
        midpoint = (begin + end) // 2
        if last_processes is not None:
            require(begin > last_end, "overlapping or unordered snapshots")
            gap_error = abs(midpoint - times[-1] - interval * NS_PER_MS)
            require(gap_error <= plan["max_jitter_ms"] * NS_PER_MS, "sampling cadence exceeded jitter")
            require(processes[root]["start_abstime"] == last_processes[root]["start_abstime"],
                    "root process was replaced")
            try:
                cpu_deltas.append(cpu_delta(last_processes, processes))
            except ValueError as error:
                if plan["scenario"] == "idle":
                    raise
                cpu_deltas.append(None)
                cpu_errors.append({"after_snapshot": len(times), "error": str(error)})
        times.append(midpoint)
        last_end = end
        last_processes = processes

    elapsed = times[-1] - times[0]
    return {
        "host": host,
        "timebase": timebase,
        "elapsed_ns": elapsed,
        "process_counts": process_counts,
        "footprint_bytes": footprint,
        "cpu_deltas_ticks": cpu_deltas,
        "cpu_errors": cpu_errors,
    }


def time_window(value, name):
    require(isinstance(value, list) and len(value) == 2, f"{name} needs two bounds")
    lower, upper = (integer(x, name) for x in value)
    require(lower <= upper, f"{name} has inverted bounds")
    return lower, upper


def latency_run(plan, raw):
    trials = raw["trials"]
    require(len(trials) == plan["trials_per_round"], "trial count differs from protocol")
    bounds = []
    for index, trial in enumerate(trials, 1):
        require(integer(trial["trial"], "trial", 1) == index, "trials must be in planned order")
        nonempty(trial["evidence"], "trial evidence reference")
        first_start, last_start = time_window(trial["trigger_ns"], "trigger_ns")
        if trial["observed_ns"] is None:
            until = integer(trial["observed_until_ns"], "observed_until_ns")
            require(until >= last_start + plan["timeout_ms"] * NS_PER_MS,
                    "timeout observation ended too early")
            bounds.append(None)
            continue
        first_end, last_end = time_window(trial["observed_ns"], "observed_ns")
        require(last_end >= first_start, "observation preceded trigger")
        require(last_end <= first_start + plan["timeout_ms"] * NS_PER_MS,
                "completed observation exceeds the timeout window")
        bounds.append((max(0, first_end - last_start), last_end - first_start))
    return bounds


def post_markers(rows, name):
    require(isinstance(rows, list), f"{name} must be an array")
    return [(nonempty(row["marker"], f"{name} marker"),
             nonempty(row["post_id"], f"{name} post ID")) for row in rows]


def integrity_run(plan, raw):
    require(raw["cases"].keys() == plan["expected"].keys(), "integrity cases differ from protocol")
    results = {}
    for name, observed in raw["cases"].items():
        nonempty(observed["evidence"], "server/peer evidence reference")
        expected = Counter(plan["expected"][name])
        stored_posts = post_markers(observed["stored"], "server")
        visible_posts = post_markers(observed["visible"], "receiver")
        stored_ids = {post_id for _, post_id in stored_posts}
        require(len(stored_ids) == len(stored_posts), "server receipt repeats a post ID")
        stored = Counter(marker for marker, _ in stored_posts)
        visible = Counter(marker for marker, _ in visible_posts)
        stored_pairs = set(stored_posts)
        results[name] = {
            "lost_from_server": dict(expected - stored),
            "missing_at_receiver": dict(expected - visible),
            "duplicates_on_server": {key: count - 1 for key, count in stored.items() if count > 1},
            "duplicates_at_receiver": {key: count - 1 for key, count in visible.items() if count > 1},
            "unexpected_on_server": {key: count for key, count in stored.items() if key not in expected},
            "unexpected_at_receiver": {key: count for key, count in visible.items() if key not in expected},
            "receiver_rows_absent_from_server": dict(Counter(
                marker for marker, post_id in visible_posts if (marker, post_id) not in stored_pairs
            )),
        }
    return results


def nearest_rank(values, percentile):
    # A timeout sorts above every completed observation.
    ordered = sorted(values, key=lambda v: (v is None, v))
    return ordered[(len(ordered) * percentile + 99) // 100 - 1]


def latency_summary(runs, limit_ms):
    distribution = [bounds for run in runs for bounds in run]
    result = {"count": len(distribution), "timeout_count": distribution.count(None)}
    for percentile in (50, 95):
        bounds_ms = []
        for endpoint in (0, 1):
            bound = nearest_rank([None if b is None else b[endpoint] for b in distribution], percentile)
            bounds_ms.append(None if bound is None else bound / NS_PER_MS)
        result[f"p{percentile}_ms_bounds"] = bounds_ms
    lower, upper = result["p95_ms_bounds"]
    if result["timeout_count"] or lower > limit_ms:
        status = "fail"
    elif upper <= limit_ms:
        status = "pass"
    else:
        status = "inconclusive"
    return result, status


def cpu_fraction(run):
    timebase = run["timebase"]
    return Fraction(sum(run["cpu_deltas_ticks"]) * timebase["numer"],
                    run["elapsed_ns"] * timebase["denom"])


def resource_summary(runs):
    footprint_median = median([median(run["footprint_bytes"]) for run in runs])
    cpu_average = None
    if all(None not in run["cpu_deltas_ticks"] for run in runs):
        cpu_average = sum(cpu_fraction(run) for run in runs) / len(runs)
    return {
        "median_footprint_mib": footprint_median / BYTES_PER_MIB,
        "peak_sampled_footprint_mib": max(max(run["footprint_bytes"]) for run in runs) / BYTES_PER_MIB,
        "mean_cpu_pct_one_core": None if cpu_average is None else float(cpu_average * 100),
    }, cpu_average


def receipt_path(directory, arm, number):
    return directory / arm / f"{number:03d}.json"


def preflight(plan, args):
    require(args.arm in plan["arms"], f"arm {args.arm!r} is outside the protocol")
    require(1 <= args.round <= plan["rounds"],
            f"round {args.round} is outside the protocol (1–{plan['rounds']})")
    target = receipt_path(args.directory, args.arm, args.round)
    try:
        target.lstat()
    except FileNotFoundError:
        pass
    else:
        raise ValueError(f"slot already exists: {target}")

    require(sys.platform == "darwin" and platform.machine() == "arm64",
            "preflight requires native arm64 Python on Apple Silicon macOS")
    try:
        build = subprocess.check_output(["/usr/bin/sw_vers", "-buildVersion"], text=True).strip()
    except (OSError, subprocess.CalledProcessError) as error:
        raise ValueError(f"could not read the macOS build with sw_vers -buildVersion: {error}") from error
    require(build, "sw_vers -buildVersion returned no macOS build ID")
    declared = plan["conditions"]["os"]
    require(declared == build,
            f"conditions.os={declared!r} must match the exact sw_vers -buildVersion output {build!r}")
    print(f"preflight OK: macOS build {build}, slot available at {target}")


def seal(plan, digest, args):
    require(args.arm in plan["arms"], "arm is outside the protocol")
    require(1 <= args.round <= plan["rounds"], "round is outside the protocol")
    data, raw_digest = read_json(args.raw)
    payload_digest = observation_digest(data)
    target = receipt_path(args.directory, args.arm, args.round)
    target.parent.mkdir(parents=True, exist_ok=True)
    with NamedTemporaryFile(mode="w", encoding="utf-8", dir=target.parent) as stream:
        write_json({
            "arm": args.arm,
            "round": args.round,
            "protocol_sha256": digest,
            "raw_file_sha256": raw_digest,
            "observation_sha256": payload_digest,
            "deviations": args.deviation,
            "raw": data,
        }, stream)
        stream.flush()
        # Publish a complete receipt without racing another writer for this slot.
        target.hardlink_to(stream.name)
    print(target)


def analyze(plan, digest, directory):
    scenario = plan["scenario"]
    outcomes = {}
    errors = []
    seen_observations = set()
    machine = None
    for arm in plan["arms"]:
        runs = outcomes[arm] = []
        for number in range(1, plan["rounds"] + 1):
            path = receipt_path(directory, arm, number)
            try:
                receipt, checksum = read_json(path)
                require(receipt["protocol_sha256"] == digest, "receipt uses a different protocol")
                require(receipt["arm"] == arm and type(receipt["round"]) is int
                        and receipt["round"] == number, "receipt arm or round mismatch")
                require(receipt["deviations"] == [], f"conditions changed: {receipt['deviations']}")
                raw = receipt["raw"]
                payload_digest = observation_digest(raw)
                require(receipt["observation_sha256"] == payload_digest, "raw observation checksum mismatch")
                require(payload_digest not in seen_observations, "raw observation already used")
                if scenario in RESOURCES:
                    result = resource_run(plan, raw)
                    identity = (result["host"], result["timebase"])
                    if machine is None:
                        machine = identity
                    require(machine == identity, "reported hardware, OS or timebase differs between runs")
                elif scenario in LATENCY_MS:
                    result = latency_run(plan, raw)
                else:
                    result = integrity_run(plan, raw)
                seen_observations.add(payload_digest)
                runs.append({"round": number, "receipt_sha256": checksum,
                             "raw_file_sha256": receipt["raw_file_sha256"], "derived": result})
            except (OSError, ValueError, KeyError, TypeError, AttributeError, IndexError) as error:
                errors.append({"run": f"{arm}/{number:03d}", "error": str(error)})

    report = {
        "scenario": scenario,
        "protocol": plan,
        "protocol_sha256": digest,
        "runs": outcomes,
        "errors": errors,
        "summary": {},
        "targets": {},
        "status": "invalid",
    }
    if errors:
        return report

    summaries = report["summary"]
    targets = report["targets"]
    for arm, runs in outcomes.items():
        samples = [run["derived"] for run in runs]
        if scenario in RESOURCES:
            summaries[arm], cpu_average = resource_summary(samples)
            if arm == "candidate" and scenario == "idle":
                targets["footprint_at_most_200_mib"] = summaries[arm]["median_footprint_mib"] <= 200
                targets["mean_cpu_below_1_pct_one_core"] = cpu_average < Fraction(1, 100)
        elif scenario in LATENCY_MS:
            limit = LATENCY_MS[scenario]
            summaries[arm], status = latency_summary(samples, limit)
            if arm == "candidate":
                targets[f"p95_at_most_{limit}_ms"] = {"pass": True, "fail": False}.get(status)
        else:
            findings = Counter()
            for run in samples:
                for case in run.values():
                    for category, markers in case.items():
                        findings[category] += sum(markers.values())
            summaries[arm] = dict(findings)
            if arm == "candidate":
                targets["zero_integrity_discrepancies"] = not any(findings.values())
    if scenario in RESOURCES and "baseline" in summaries:
        baseline = summaries["baseline"]["median_footprint_mib"]
        require(baseline > 0, "baseline footprint must be positive")
        candidate = summaries["candidate"]["median_footprint_mib"]
        report["footprint_reduction_pct"] = 100 * (baseline - candidate) / baseline
        targets["footprint_reduction_at_least_50_pct"] = 2 * candidate <= baseline

    if False in targets.values():
        report["status"] = "fail"
    elif None in targets.values():
        report["status"] = "inconclusive"
    else:
        report["status"] = "pass"
    return report


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("protocol", type=Path)
    parser.add_argument("directory", type=Path)
    sub = parser.add_subparsers(dest="command", required=True)
    check = sub.add_parser("preflight", help="check the local macOS build and an available run slot")
    check.add_argument("arm")
    check.add_argument("round", type=int)
    record = sub.add_parser("seal", help="save a raw observation in its planned slot")
    record.add_argument("arm")
    record.add_argument("round", type=int)
    record.add_argument("raw", type=Path)
    record.add_argument("--deviation", action="append", default=[])
    sub.add_parser("analyze", help="write a JSON report to stdout")
    args = parser.parse_args()
    try:
        plan, digest = read_json(args.protocol)
        validate_protocol(plan)
        if args.command == "preflight":
            preflight(plan, args)
            return 0
        if args.command == "seal":
            seal(plan, digest, args)
            return 0
        report = analyze(plan, digest, args.directory)
        write_json(report, sys.stdout)
        return {"pass": 0, "fail": 1, "inconclusive": 2, "invalid": 2}[report["status"]]
    except (OSError, ValueError, KeyError, TypeError, AttributeError) as error:
        print(f"benchmark: {error}", file=sys.stderr)
        return 2


if __name__ == "__main__":
    sys.exit(main())
