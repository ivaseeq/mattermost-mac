# Daily AX send and peer reply

Run only in an approved, disposable, GitHub-hosted `macos-26` ARM64 job.
Reuse the package provenance, signature, clean profile and console checks from
the desktop workflow. Extract the verified stock ZIP to scratch and compile
the Swift driver from the same checkout as the runner. Existing AX trust is required.
Destroy the VM on success, failure, cancellation or timeout. A failure can
leave the launched process alive until the VM is torn down.

The future job supplies its trusted runner environment and pins. Invoke the
runner once after verifying the package and measuring the scratch driver:

```sh
python3 -EB slint-client/e2e/run_daily_ax.py \
  --app "$scratch/Postroom.app" --driver "$scratch/postroom-e2e" \
  --expected-executable-sha256 "$PACKAGE_EXECUTABLE_SHA256" \
  --expected-driver-sha256 "$driver_sha" \
  --summary "$scratch/daily-ax.json" --confirm-disposable-arm64-vm \
  --confirmed-uid "$confirmed_uid" --confirmed-home "$confirmed_home"
```

The runner starts an in-memory server on numeric loopback and writes a private
scenario with known history and fresh markers. It passes only synthetic
credentials to the driver. No separate seeding or relay is required.

The Swift driver checks Return using `scenario.returnProbe`. It fills
`scenario.sent` only after that check. The final string is the probe plus
` | Send ` and a fixture nonce. Immediately before AXPress, the driver sends
an empty `POST /__daily/arm` to the same loopback origin with
`Authorization: Bearer <MM_TEST_DAILY_ARM_TOKEN>` and requires HTTP 204.
The arm is single-use and rejects any earlier observed message request. A
delayed Return carrying probe text is rejected even after the arm.

The driver then presses Send, reads the new root as B and posts a reply under
that root. The server counts every attempt at the message endpoint, including rejected
duplicates and malformed requests. After the driver exits, the runner stops
accepting normally, drains the listener backlog and joins the handlers. The
receipt requires one A attempt and one B attempt, the exact root, a reply
event, A's REST readback and the driver's AX observation. It contains no
message text, account IDs or credentials.

The fixture implements only the REST routes and authenticated WebSocket
frames needed for this smoke. WebSocket sends a `posted` invalidation for the
stored B reply. The actual thread contents come from REST. This covers the
packaged client's tested send and visible reply path against a synthetic
server. Mattermost server compatibility, reconnect, unrelated WebSocket
events, persistence and delivery guarantees require separate evidence.
