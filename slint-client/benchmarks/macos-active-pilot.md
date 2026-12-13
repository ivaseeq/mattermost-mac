# Six-minute macOS responsiveness pilot

Use one launch of Postroom `456258d646eb66b05913db6fb10bd83936def0de`.
The Apple Silicon ZIP SHA-256 is
`77d19329794f074a775c8b8243d032fa6a7434f226f9fa42d9131c994d83716f`.
The outcome is a descriptive measurement during activity. The matched idle
test and comparative release thresholds have their own [protocol](README.md).

## Prepare on a dedicated interactive desktop

- Verify the ZIP digest and strict signature. Run a scratch copy with an
  isolated app-data and credential profile. Keep the tested executable hash
  and any isolation substitutions in the receipt. Use only the synthetic
  server and accounts, with no changes to existing app installations or
  system permissions.
- Reuse the disposable [fixture](../e2e/README.md#prepare-the-server-and-the-test-profile)
  on loopback with stock Mattermost Team Edition 12.0.1. Pin the image to
  `sha256:8ca1050cb8a2ec1ec0be5aff90ee40aa03e134f48443f7526b7b2b18872cf31b`
  and use two synthetic accounts. Run
  `MM_TEST_LONG_ONLY=1 python3 slint-client/e2e/seed.py` against that fixture
  to seed the two channels with 120 deterministic history entries each,
  plus the normal setup posts. A is Coastal Launch and B is Design Notes.
  Use the existing “The reading notes are ready” root in B. Seed one reply
  before warmup. Both participants must be able to read both channels.
- Record hardware, memory, OS build, window size and scale, power and
  thermal conditions, fixture version and route, artifact digests, and
  harness revision. Use a 1180 × 790 pt window and keep it foreground.
  Open A and B, open and close the chosen thread, return to A and settle
  for 15 seconds with no new posts. Do not clear system caches.
- Reuse the PID-targeted AX operations in the [native driver](../e2e/macos.swift).
  Its existing long-history mode makes nine switch observations and exits
  after its own navigation checks. It does not execute the schedule below.
  Apply the schedule in a scratch driver loop using `roomAction`,
  `threadAction`, `click`, and `find`; use `Peer.send` and `Peer.reply`
  for the traffic. Keep the publisher task independent from UI polling.
  Stop the run and record elapsed time if focus leaves the test window.
  This pilot needs no screen recording.

The fixture helper defaults to another Mattermost version. Supply this
pilot's pinned image explicitly. For a local Apple Silicon Docker engine,
set only the scratch Compose chat service to `platform: linux/amd64` for
that image and keep PostgreSQL on arm64. Use an existing isolated engine
with the images available. The driver and both synthetic accounts use the
same loopback fixture. Create the output directory before compiling:

```sh
umask 077
scratch=$(mktemp -d "${TMPDIR%/}/postroom-active.XXXXXXXX")
```

## Workload fixed before collection

Run 18 cycles of 20 seconds, scheduled against one monotonic start time.
Allow a maximum of 1.5 seconds per measured UI observation. Retain timeout
records and schedule lateness. If a channel or thread action fails and the
next step would target the wrong view, stop and record the partial run rather
than changing the sequence. Do not send a burst to catch up.

| Time within each cycle | Native UI action | Independent peer traffic |
| --- | --- | --- |
| 0 s | Switch A → B | |
| 1 s, 3 s | | Post one channel message to B at each offset |
| 4 s | Open the seeded thread in B | |
| 5 s, 7 s, 9 s, 11 s | | Post one reply to that root at each offset |
| 12 s | Close the thread | |
| 13 s, 15 s | | Post one channel message to B at each offset |
| 16 s | Switch B → A | |
| 17 s, 19 s | | Post one channel message to A at each offset |

The full plan offers 180 peer posts including 72 thread replies, 36 channel
switches and 18 thread opens and closes. Use unique synthetic markers made
from run ID, cycle number and offset. Use a 128-byte ASCII body including the
marker, with no attachment, mentions or markup. The observer records the
actual server acceptance and visible counts. The client under test sends
no messages. Record any unexpected notification or modal as a deviation.

## Collect in the same interval

Use the exact PID returned by the test bundle launch. Compile only the
Swift sampler. Start it beside the schedule at the observed start boundary
and keep the app alive for the sample at the end of the interval.

```sh
bench=slint-client/benchmarks
swiftc -O -warnings-as-errors "$bench/sample-tree.swift" -o "$scratch/sample-tree"
"$scratch/sample-tree" "$pid" 181 2000 0 > "$scratch/tree.raw.json" 2> "$scratch/tree.stderr"
```

- **Physical footprint.** Sum footprint bytes of the observed app tree per
  sample. Report median, maximum and the time series in MiB.
- **CPU.** Sum user and system tick deltas using the sampler’s Mach timebase.
  Divide total attributed CPU time by elapsed time between sample midpoints
  and report percent of one core. Mark intervals with unaccounted process
  churn as unavailable. Keep server, sampler and driver CPU out of this sum.
- **RSS.** Collect the root process's RSS separately using
  `/bin/ps -p "$pid" -o rss=` every 10 seconds from t=0 through t=360.
  Record actual monotonic timestamps and give median and maximum in KiB.
  Never add RSS to footprint.
- **Switch and thread latency.** Prefetch the AX action handle before its
  scheduled dispatch. Record a monotonic dispatch bracket around `click`.
  Poll AX every 15 ms for the expected channel heading and known timeline
  marker, the thread root and initial reply, or the disappearance of the
  thread editor, as appropriate. Keep the last negative and first positive
  observation with actual timestamps. Count a missed marker as a timeout.
- **Incoming latency.** In the same driver clock, record the completion of
  the peer POST and the last missing/first present AX observations for the
  exact marker in the active view. Poll concurrently so an arrival seen
  before the HTTP response is recorded as such. Preserve timestamps and
  report those separately from intervals after acknowledgement. This is
  acknowledgement-to-AX visibility. It does not measure input-to-paint.

Archive the schedule, observed dispatch and sample times, raw sampler
outputs, counts, latencies, timeout records and deviations. Use no payloads
or credentials in durable evidence. Report sample count, median, nearest-rank
p95 and maximum for each latency group, with timeout counts separate. Keep
timing uncertainty from AX polling and observation overhead explicit. Keep
resource and workload data from this run together. The existing
`benchmark.py` workload decision requires paired, matched Desktop runs.
Do not substitute this single run or historical idle data into that decision.

Quit only the test copy and remove its scratch profile, temporary files,
fixture credentials and uniquely named fixture resources. Retain the
sanitized run receipt and summaries.


## Interpreting the recorded pilot

The [recorded audit](../docs/runtime-verification.md#audit-of-the-active-pilot-ax-timeouts)
reclassifies windows that crossed a route change or measured a bounded
historical view. Replaying that run uses the archived logs:

```sh
python3 slint-client/benchmarks/audit_active_pilot.py events.jsonl readback.json
```

Keep complete same-route misses separate from observations truncated by
navigation. A hit after opening a thread can come from a different view
context, and a whole-window AX hit by itself cannot establish onscreen paint.
