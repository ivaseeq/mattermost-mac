# Postroom performance benchmarks

Run the same protocol on native Apple Silicon builds of Postroom and the official Mattermost Desktop client. Use a dedicated macOS test profile and an isolated [synthetic fixture](../e2e/README.md). The Swift sampler only reads the process tree rooted at an explicitly supplied PID. The Python tool seals observations and evaluates the protocol. Latency observations and integrity readbacks come from an external observer or fixture driver.

| Scenario | Candidate target |
| --- | --- |
| `idle` | Median tree footprint ≤ 200 MiB on a small channel, mean tree CPU < 1% of one core |
| `workload` | Median tree footprint at least 50% lower than official Desktop on the same workload |
| `warm-channel` | p95 ≤ 100 ms to display an already loaded channel |
| `input-to-display` | p95 ≤ 32 ms to display a typed character |
| `cold-start` | p95 ≤ 1,500 ms from launch request to usable local UI |
| `message-integrity` | Zero lost or duplicated posts in the prespecified control cases |

An idle protocol with a baseline also reports the 50% target for that small-channel scenario. Use a separate workload protocol to establish the comparison on representative activity. The [six-minute native pilot](macos-active-pilot.md) defines a single-build workload and collection plan without a target decision.

## Prepare the protocol

Use Python 3.10 or newer and the macOS command-line Swift toolchain for collection. Allocate a private scratch directory on a local filesystem. Keep the protocol, original observations, sealed receipts, report, and the supporting recordings or fixture readbacks together. Record their SHA-256 digests, the benchmark source revision, and the tested build provenance. Use fixture markers and private host aliases. Keep account secrets, message bodies, and real server addresses out of the evidence.

From the repository root:

```sh
umask 077
bench=slint-client/benchmarks
scratch=$(mktemp -d "${TMPDIR%/}/postroom-bench.XXXXXX")
swiftc -O -warnings-as-errors "$bench/sample-tree.swift" -o "$scratch/sample-tree"
```

Save a protocol as `$scratch/protocol.json`. The example describes an idle run. Replace both example package hashes and versions before collecting app data. Set `conditions.os` to the exact output of `/usr/bin/sw_vers -buildVersion` on the collector host, for example `26A434`.

```json
{
  "schema": 1,
  "scenario": "idle",
  "rounds": 6,
  "arms": {
    "candidate": {
      "version": "Postroom version + source commit, native arm64 release",
      "sha256": "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"
    },
    "baseline": {
      "version": "Mattermost Desktop version, native arm64 release",
      "sha256": "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb"
    }
  },
  "conditions": {
    "host": "isolated-mac-A, exact hardware model and RAM",
    "os": "replace with the exact macOS build",
    "display": "1180 x 822 pt window, fixed scale and refresh",
    "power": "AC, Low Power Mode disabled, awake",
    "fixture": "pinned synthetic image and seed, four text timeline entries",
    "network": "same dedicated loopback route, fixture idle",
    "profile": "fresh isolated app profile per launch, same synthetic user/preferences",
    "app_state": "foreground, same small channel, no thread, draft or dialog",
    "procedure": "one fresh launch per slot, alternate which client runs first each round"
  },
  "settle_ms": 10000,
  "interval_ms": 2000,
  "samples": 31,
  "max_jitter_ms": 100,
  "max_read_span_ms": 20
}
```

All fields above are required for the resource scenarios. `baseline` is optional except for `workload`. Both arms share the same conditions, sampling and trial schedule. Set the conditions and counts before the first trial. Use the same physical machine, fixture snapshot, settings, route, window state, power mode and display throughout. Pin a fixture seed and action sequence. Document any unavoidable implementation differences, such as app-specific renderers or a different cache layout, with the build metadata. Run one client at a time and alternate which client runs first in each paired round. Report all planned rounds. Use a pilot with a separate protocol to calibrate cadence, observer, and setup.

For `workload`, describe the action schedule relative to collection, cache warmup and state at each checkpoint. Separate large-channel switching, deep history, file activity and a long soak into their own protocols. Use the same repeats, activity and duration in both arms. The collector supports any fixed cadence and returns the full series for diagnosing growth. Energy, frame pacing and server request counts require additional evidence.

## Collect, seal, analyze

Before launching the test app for each slot, set `arm` and `round` and run the preflight on the collection Mac with native arm64 Python:

```sh
python3 "$bench/benchmark.py" "$scratch/protocol.json" "$scratch/runs" preflight "$arm" "$round"
```

Preflight exits 0 when the protocol names that arm and round, the receipt slot is empty, and the exact build ID matches. Exit 2 gives the reason on stderr. Preflight reads the protocol and checks the slot without creating a receipt or reserving it.

Use the PID of the disposable native app launched for the current slot. Resolve it from that launch and confirm the binary identity. Avoid name-based selection, which can select a different running copy. Start collection when the target condition is visible. In this example, set `arm` and `round` for each planned slot and set `pid` to that launch's root process.

```sh
raw="$scratch/$arm-$round.raw.json"
"$scratch/sample-tree" "$pid" 31 2000 10000 > "$raw"
python3 "$bench/benchmark.py" "$scratch/protocol.json" "$scratch/runs" seal "$arm" "$round" "$raw"
```

The arguments after PID are sample count, interval in ms and settle time in ms. The sampler exits nonzero on collection failure and preserves any completed snapshots with its error when possible. Retain failed captures. An empty or unparseable source remains a missing slot and must be retained with the collector's error log. Seal deviations with `--deviation "window lost foreground"` so the report records why the protocol is invalid. Sealing preserves the first receipt for each slot. If a new run is needed, retain the original corpus and start a new complete comparison.

After collecting the planned slots, run:

```sh
python3 "$bench/benchmark.py" "$scratch/protocol.json" "$scratch/runs" analyze > "$scratch/report.json"
```

Exit 0 means the targets for that protocol passed. Exit 1 means a target failed. Exit 2 means incomplete, incompatible or inconclusive evidence, or a command error. The report includes per-round observations or derived results, error details, summaries, evidence digests and each target decision. A report covers only its stated scenario. Missing slots, changed protocol bytes, recorded deviations and reuse of the same observation invalidate the comparison. The tool compares the collector's reported model, memory, OS, architecture and Mach timebase across resource runs. Build provenance, physical machine identity, fixture comparability, execution order, and the accuracy of external observations remain operator checks.

### Interpreting the resource samples

For each snapshot, the sampler enumerates parent/child links before and after reading the tree. It records each process's PID, parent PID, start identity, user/system CPU ticks and physical footprint bytes, plus monotonic timestamps bracketing the reads. macOS accounts CPU in Mach ticks here. Convert a tick delta to ns with `ticks × timebase.numer / timebase.denom`. Sum per-process user and system deltas across the tree and divide by elapsed time between snapshot midpoints. The reported CPU gives each launch equal weight and can exceed 100% under parallel work. [Darwin rusage accounting](https://github.com/apple-oss-distributions/xnu/blob/main/osfmk/kern/bsd_kern.c#L1182-L1219), [Mach time counters](https://github.com/apple-oss-distributions/xnu/blob/main/osfmk/kern/task.c#L6387-L6394).

Footprint is the sum of `ri_phys_footprint` for the observed tree. The target uses the median of per-launch medians so each launch counts once. The report also gives the peak observed sample. Reduction is `100 × (baseline − candidate) / baseline` using the two medians. List any app-attributed services outside the observable tree in the run notes. Reparented services and descendants born and reaped between censuses can escape attribution. Individual reads are sequential, so a sample has the recorded read span. Resource conclusions apply to the observed tree and sampling window.

A changed tree *within* a snapshot, failed process read or invalid cadence prevents a target decision. An idle run also requires stable process identities *between* snapshots for CPU. For workload, point-in-time footprints still count when helpers change between snapshots, but CPU is unavailable for that arm when any interval cannot be attributed. Keep the full raw series for review.

### Latency observations

For any latency scenario, omit the resource fields and add `observer`, `trials_per_round`, and `timeout_ms` to the protocol. The observer describes the event source and UI criterion, resolution, synchronization error, and how bounds are derived. Bake these into the protocol for both builds. Use one trial per cold-start round. Aim for at least 100 observations per arm for p95 and distribute warm/input trials across launches. Use the same number of trials in every round and report the number of independent launches. Interpret p95 as a sample percentile for the recorded protocol.

- **Warm channel.** Open both channels first, then alternate through the same known channels. Start at dispatch of the switch action. End when the intended channel title and known cached message are displayed. Verify caching under the same fixture conditions in both builds. Keep a separate protocol for channel opens that fetch history.
- **Input to display.** Begin at the key event or a calibrated physical key marker. End at the first frame with the expected glyph in the focused composer. Use the same alphabet, input method, keyboard and display configuration. A screen observer such as a high-speed camera can capture a physical marker and the display in the same recording. For the 32 ms target, include frame duration, exposure, rolling shutter and marker offset in the timestamp bounds. An accessibility value or submitted frame cannot establish when pixels changed.
- **Cold start.** Confirm the previous test instance and helpers are gone. Use a consistently prepared synthetic profile with the same locally available state. Start before requesting launch. End at the first usable local interface, verified with the same benign interaction in both clients. Bound readiness between the last unavailable and first successful observation. Declare OS cache conditions and keep them matched. Process-cold launches with ordinary OS caching are a different workload from launches after reboot.

Export a raw JSON object with a `trials` array in execution order. Each item has one-based `trial`, `evidence`, `trigger_ns` and `observed_ns`. Give each trigger/observation as `[earliest, latest]` in integer nanoseconds from one monotonic clock per trial. For video, use the last frame where the change is absent and the first frame showing it, expanded for calibrated uncertainty. Keep frame timestamps and the recording or event log alongside the JSON. Use relative evidence references with the relevant frame or event numbers.

```json
{
  "trials": [
    {
      "trial": 1,
      "evidence": "trial-01.mov, trigger frames 80–81, glyph frames 86–87",
      "trigger_ns": [333333333, 337500000],
      "observed_ns": [358333333, 362500000]
    }
  ]
}
```

All times in this example are synthetic. For a timeout give `"observed_ns": null` and `observed_until_ns` at least `timeout_ms` after the latest trigger bound. Completed observations must fit within the timeout measured from the earliest trigger bound. If the boundary cannot be established, keep the evidence and seal a deviation. Seal the JSON with the same command as the resource captures.

Each duration is bounded by earliest finish minus latest start, clamped at zero, and latest finish minus earliest start. Compute p50 and p95 as nearest rank (ceiling of count times percentile) separately for the lower and upper endpoints across the equally sized rounds. The target passes at or below the limit using the upper bound. It fails when the lower bound exceeds the limit or any trial timed out. It is inconclusive when the bounds straddle the limit. A null percentile bound means that rank was a timeout.

### Message integrity observations

Use a separate `message-integrity` protocol with an `expected` object that maps each planned case to its nonempty list of unique synthetic send markers. Omit the resource fields. Include independent cases for ordinary delivery, reconnect before a send is accepted, and response loss after server acceptance followed by the client's recovery path. Predefine the scopes, selected markers, and observation deadline. Verify the fault boundary independently. In particular, establish server acceptance before cutting the response in the lost-ack case, with readback through the fixture peer's independent route.

At the end of each case, collect all matching stored posts over the full scoped history and independently observe the receiver's timeline. Keep both pieces of evidence. Each row contains a test marker and a stable post ID. The server list may contain distinct IDs for the same marker if the client created duplicates. A repeated identical server ID invalidates the readback. Count all visible occurrences from the receiver, including repeated rows for the same ID. Preserve the fixture's server and peer evidence without real message content.

A minimal plan uses `"expected": {"lost-ack": ["message-a"]}`. Its corresponding illustrative raw observation is:

```json
{
  "cases": {
    "lost-ack": {
      "evidence": "round-001/lost-ack-server.json and lost-ack-receiver.json",
      "stored": [{"marker": "message-a", "post_id": "fixture-post-1"}],
      "visible": [{"marker": "message-a", "post_id": "fixture-post-1"}]
    }
  }
}
```

The tool checks exact case coverage and reports missing, duplicated and unexpected markers plus receiver rows whose marker and ID are absent from server evidence. Seal this JSON like a resource capture. A pass covers the chosen cases and observation deadlines.

## Verify the tool

```sh
python3 -B -m unittest discover -v -s slint-client/benchmarks
POSTROOM_SAMPLE_TREE="$scratch/sample-tree" \
  python3 -B -m unittest discover -v -s slint-client/benchmarks
```

The optional native smoke test creates its own short-lived parent and CPU-bound child, verifies attribution and Mach time conversion, and then exits both. The synthetic suite checks target boundaries, sample and trial accounting, process churn, receipt compatibility and message discrepancies. No app, test server, Accessibility grant or user account is needed. The historical [footprint sampler](../../scripts/sample-app-footprint.swift) remains available with its original CLI. Its CSV series do not encode this benchmark protocol.
