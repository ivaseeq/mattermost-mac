# Postroom macOS end-to-end check

Run this scenario in a dedicated macOS test profile and a disposable Mattermost server. It drives the packaged **Postroom.app** through the native Accessibility tree and targeted keyboard events. The synthetic peer uses the real server API to read the app's message and reply in its thread. The final screenshot contains fixture data only.

## Prepare the server and the test profile

Use the existing container fixture on the test host. Supply the approved custom server image pinned by digest and use a unique Compose project per run.

```sh
scratch=tmp/postroom-e2e-YYYY-MM-DD-local
mkdir -p "$scratch"
umask 077
MM_TEST_SERVER_IMAGE="$CUSTOM_MATTERMOST_IMAGE" \
  python3 integration/fixture.py up postroom-e2e "$scratch/fixture.env"
```

If the fixture runs remotely, forward its published port to a local loopback port and substitute that address for `MM_TEST_URL` in the private macOS copy of the environment file. Retain the tunnel until both the driver and the peer have finished. Record the custom image digest, `mattermost version` and the exact package source commit alongside the receipts.

Start with a fresh test profile and no existing Postroom session. The driver checks for an existing Postroom credential by item metadata before opening the app and after signing out. The fixture's generated account and unique loopback address scope the test drafts. Use an interactive desktop with the display awake. Grant Accessibility and Screen Recording permissions to the terminal or driver in that profile. Avoid running other UI automation in the same desktop session. A dedicated profile prevents a retained Postroom session or a Keychain prompt from affecting a real account.

## Verify and extract the macOS preview

Set `PREVIEW_ZIP` to the absolute path of the inner ZIP from the [selected Actions run](../../README.md#install-an-apple-silicon-preview), with its companion `.sha256` next to it. Find `BUILD_SHA` in the macOS ARM64 job's checkout step (`git log -1 --format=%H`). For a pull-request run, use that run's checked-out merge commit. Set `BUILD_CHECKOUT` to the absolute path of a clean checkout at that exact commit. The verifier uses the checkout's license files and notice pins. If the commit cannot be recovered, leave package verification open.

The preview check below verifies the ZIP against its sidecar and checks the bundle using those sources. The job publishes the ZIP and sidecar together inside the Actions artifact. The Actions digest is for the outer wrapper.

For candidate acceptance or release, first compare the inner ZIP to a trusted release or acceptance record that explicitly pairs its SHA-256 and filename with `BUILD_SHA`. Set `EXPECTED_ZIP_SHA256` from that record:

```sh
test -n "$EXPECTED_ZIP_SHA256" &&
  test "$(shasum -a 256 "$PREVIEW_ZIP" | awk '{print $1}')" = "$EXPECTED_ZIP_SHA256"
```

CI supplies no separate record of the inner digest. If there is no independently recorded value for the selected build, record preview integrity only and leave the acceptance or release digest check open.

Set `scratch` to your isolated output directory. Stop if any verification command fails.

```sh
test "$(git -C "$BUILD_CHECKOUT" rev-parse HEAD)" = "$BUILD_SHA" &&
  test -z "$(git -C "$BUILD_CHECKOUT" status --porcelain)" &&
  "$BUILD_CHECKOUT/slint-client/scripts/verify-macos" "$PREVIEW_ZIP" &&
  preview_dir=$(mktemp -d "$scratch/preview.XXXXXXXX") &&
  ditto -x -k "$PREVIEW_ZIP" "$preview_dir" &&
  APP_BUNDLE="$preview_dir/Postroom.app"
```

Keep the extracted copy in scratch for acceptance. Use that exact `APP_BUNDLE` below.

## Run the packaged client

Before launching the driver, record the executable SHA-256 from the verified ZIP and check it against the extracted file:

```sh
binary="$(cd "$APP_BUNDLE/Contents/MacOS" && pwd -P)/postroom"
archive_binary_sha=$(unzip -p "$PREVIEW_ZIP" Postroom.app/Contents/MacOS/postroom | shasum -a 256 | awk '{print $1}')
test "$(shasum -a 256 "$binary" | awk '{print $1}')" = "$archive_binary_sha"
```

```sh
. "$scratch/fixture.env"
python3 slint-client/e2e/seed.py > "$scratch/scenario.json"
swiftc -parse-as-library slint-client/e2e/macos.swift -o "$scratch/postroom-e2e"
"$scratch/postroom-e2e" "$APP_BUNDLE" "$scratch/scenario.json" \
  "$scratch/workspace.png" > "$scratch/window.json"
```

While the isolated candidate is running, identify its PID and check the loaded executable from a second shell in the same test profile. Use the same `binary` and `archive_binary_sha` values. Record the PID, path and digest with the receipt. Leave package acceptance open if the process identity or either digest cannot be verified.

```sh
pid=$(pgrep -x postroom) &&
  lsof -a -p "$pid" -d txt -Fn | grep -Fx "n$binary" &&
  test "$(shasum -a 256 "$binary" | awk '{print $1}')" = "$archive_binary_sha"
```

A passing run exercises the following steps.

1. Use the server, username and password fields in the Postroom window to sign in.
2. Search for the seeded Coastal Launch channel by name. Select it in the filtered result and verify the existing conversation.
3. Type a message and press plain Return to add a line break. Confirm that the peer sees no post until the pointer clicks Send and that the click creates exactly one post. Open the post’s thread, send a peer reply through the fixture API and wait for it to appear. Click Close thread and verify focus returns to its opener. Press Return on that opener, verify the same thread is visible, then press Escape in the reply editor and verify focus returns again.
4. Type a channel draft. Visit Design Notes and return to Coastal Launch. Verify the same draft in the editor and confirm through the peer that it was never sent.
5. Reopen the thread, capture the actual window and sample RSS. Sign out of the synthetic account before closing.

The driver populates fields through Accessibility when supported to avoid depending on the macOS input source. It locates selectable Slint rows by their complete Accessibility value, even when the displayed label is clipped. Return, Escape and pointer Send remain native events.

The driver reports one launch's timings from Accessibility observations. Login ends when channel search is available. The reply interval includes the peer's HTTP request and its observation in the thread. The draft interval starts at the return click. RSS comes from five samples of the Postroom process after the screenshot and a two-second wait. It is the process's resident set in KiB as reported by macOS `ps`. Record the OS version, architecture, build mode and fixture route for comparisons.

For comparison with the official Desktop or Swift clients, set `MM_TEST_FOOTPRINT_SCRIPT` to the absolute path of `scripts/sample-app-footprint.swift` and `MM_TEST_FOOTPRINT_CSV` to a scratch output path before running the driver. After the thread screenshot, it closes the thread, clears the synthetic draft, settles in the same channel for ten seconds and invokes the existing process-tree physical footprint sampler. For each reference client, open the same channel with the same account, equivalent window dimensions and thread closed, then use the same settle time and sampler. Keep the CSV series separate from the process RSS samples.

If Accessibility is unavailable, use this sequence as a manual acceptance check. Open the same fixture as the synthetic peer in a separate browser profile for the message and reply steps. Record manual results without reporting driver timings. An Accessibility failure in the product remains an acceptance finding.

Set `MM_TEST_KEEP_WINDOW=1` to leave a failed fixture window available for inspection. Sign out only if the app is still connected to the disposable fixture. Quit the test copy and tear down its Compose project on the fixture host.

```sh
python3 integration/fixture.py down postroom-e2e "$scratch/fixture.env"
```

Keep the JSON receipt and synthetic screenshot in scratch space. Remove the private fixture credentials and close the port forward.

## Native VoiceOver and IME

Use the [focused acceptance inputs](macos-voiceover-ime.md) for a scrollable
VoiceOver Inbox fixture and real IME candidate confirmation in the two
editors and Search.

## Matched idle-memory comparison

Use a newly seeded scenario for all runs. Do not run the send/reply scenario on
that channel; both clients should show the same unchanged synthetic history.
Launch one of the two test apps at a time, alternate clients, and repeat:

1. For Postroom, set `MM_TEST_FOOTPRINT_ONLY=1`, `MM_TEST_FOOTPRINT_SCRIPT`
   and `MM_TEST_FOOTPRINT_CSV`, then invoke the same driver above. It opens the
   scenario channel without sending messages, waits 10 seconds in the
   foreground, samples its process tree, prints the window size, and signs out.
   The screenshot argument is unused in this mode.
2. Verify the official Desktop app signature with
   `codesign --verify --strict --deep "$DESKTOP_APP"` and its provenance with
   `spctl --assess --type execute --verbose "$DESKTOP_APP"`. If another copy
   is open, do not close it or reuse its profile. In the dedicated test
   profile, launch the reference with
   `open -n -a "$DESKTOP_APP" --args --data-dir "$scratch/desktop-profile"`.
   Configure only the disposable loopback server. Sign in with the same
   synthetic account, open the same channel, close thread/dialogue panels and
   match the Postroom window size. Wait 10 seconds, then sample the reference
   app's main PID with `swift scripts/sample-app-footprint.swift PID`.
   Use a separate empty data directory for each launch and remove those
   disposable profiles afterward.
3. Keep individual measurements and process counts. Compare only runs that
   show the same channel and window size. Foreground, idle process-tree
   physical footprint is not RSS, CPU, input latency, or a guarantee on other
   workloads.

## Mentions in another conversation

Seed a fresh scenario, then set `MM_TEST_MENTIONS_ONLY=1` and run the macOS driver.
The synthetic peer mentions the signed-in account in a reply in the other
channel. The driver opens **Recent mentions**, then **Open original** on the
matching result. The exact reply must appear in the native thread before the
driver captures the screenshot and verifies sign-out. The ordinary scenario
fixture and cleanup requirements apply.

## Mark a channel message unread

Seed a fresh scenario and set `MM_TEST_UNREAD_ONLY=1`. The native driver waits
for a read receipt, marks the peer's post unread from its **More** menu, and
reads the synthetic user's server counter. It checks the marker is still
present with the room open, then navigates away and back and verifies a new
read receipt clears it. It signs out as in the main scenario.

## Automatic channel read on X11

Use the [private Xvfb and accessibility setup](#linux-x11-at-spi-keyboard-acceptance)
with Openbox and `xterm`. Load a disposable fixture environment with a
`127.0.0.1` URL and sign into Postroom with account A in a wide window.
Seed a fresh pair of conversations for each run and leave both visible
in the channel list.

```sh
python3 slint-client/e2e/seed.py > "$scratch/unread-scenario.json"
POSTROOM_ATSPI_FIXTURE=1 python3 slint-client/e2e/linux-atspi.py \
  --unread "$scratch/unread-scenario.json"
```

The driver sets native focus to a small control window, posts from account
B and waits for Postroom to display the post. It checks account A's server
counter across multiple refresh ticks. It then checks refocus in the same
channel, followed by refocus with an immediate switch to the other channel.
The old channel remains unread until revisited. An independent session for
account A then marks the latest post unread. The marker persists while the
same visit continues and clears on return, even when the intervening
channel was never read. Quit Postroom and tear down the guest and fixture
after the test.

### Hold channel history during reconnect

Use the same X11 setup. Start the loopback relay before signing in and give
Postroom the relay origin from `relay.port`. Keep `MM_TEST_URL` pointed at
the fixture itself for the seed and the two accounts' server checks.

```sh
upstream_port=${MM_TEST_URL##*:}
python3 slint-client/e2e/loopback_gate.py "$upstream_port" "$scratch/relay.port" \
  "$scratch/relay.outage" --hold-history "$scratch/relay.hold-history"
```

In the private X11 session, sign into Postroom through the relay, seed fresh
channels and run the unread driver with the relay's outage marker.

```sh
python3 slint-client/e2e/seed.py > "$scratch/reconnect-scenario.json"
POSTROOM_ATSPI_FIXTURE=1 python3 slint-client/e2e/linux-atspi.py \
  --unread "$scratch/reconnect-scenario.json" --reconnect-outage "$scratch/relay.outage"
```

The driver leaves a new peer post unread in the cached timeline and delivers
another peer post while the connection is down. It focuses Postroom and
checks that the server count stays at two until the held history returns,
then clears after Postroom displays the missed post. Stop the relay when finished.

## Follow a thread from another channel

Seed a fresh scenario and set `MM_TEST_THREADS_ONLY=1`. The synthetic peer first
adds a reply to materialize the thread on Mattermost. The driver follows it
from the thread header, switches channels after the peer adds another reply,
and checks the server-derived unread badge in **Threads**. It marks that thread
read explicitly and checks the server counter and row focus. A new reply while
the inbox remains open must restore the unread action without reopening the
pane. The driver reopens the original thread, checks the exact reply appears
and confirms opening did not acknowledge it. Unfollow must
remove the result on the next inbox open. The driver captures the synthetic
inbox before navigation and signs out at the end.

## Open an exact message link

Seed a fresh scenario and set `MM_TEST_LINK_ONLY=1`. The peer replies in the
second channel. In **Search → Open link…**, the driver checks keyboard focus,
rejects a link to another server, reports an unavailable message without
switching channels, then presses Return on a valid link and verifies that the
exact reply appears in the native thread. This does not test macOS system link
registration or notifications.

## macOS direct message permissions

To test UserNotifications without altering the installed app, duplicate a
verified scratch package. Change **only the copy** to a unique identifier
of the form `io.github.ivaseeq.postroom.notification-test-<alphanumeric>`
and a distinct display name, then ad-hoc re-sign and verify the copy. Seed
the same loopback fixture and use `MM_TEST_NOTIFICATION_PERMISSION=allow`
or `deny` with the driver; supply each expected decision interactively in
the system prompt for that disposable identity. The driver verifies default-off,
makes the explicit opt-in request and observes the UI result; on allow it
checks local withdrawal, then signs out. The driver does not manipulate macOS
settings or test the clicking of a delivered banner.

## Reconnect with a deleted permalink anchor and unsent draft

Set `MM_TEST_RECONNECT_ONLY=1` with a fresh scenario. Start the loopback
gate with the disposable Mattermost port, an output port file and a scratch
marker path. Set `MM_TEST_PEER_URL` to the test server's direct **HTTP loopback**
address; set `MM_TEST_URL` to the gate's printed HTTP loopback address and
`MM_TEST_OUTAGE_PATH` to the marker path. Once the fixture app is signed in,
the driver opens an exact reply link and writes an unsent thread draft. It
breaks only its own relay connection; through the peer's separate route it
deletes the anchor and commits another reply. Reconnection must find the new
reply in the original surviving thread, hide the deleted reply, and preserve
the unsent draft. The peer verifies the new reply exists exactly once and
the draft was never sent. Stop the dedicated gate after the run.

```sh
python3 slint-client/e2e/loopback_gate.py "$FIXTURE_LOOPBACK_PORT" "$scratch/relay-port" "$scratch/offline"
```

## Responsive conversation header

Seed the same scenario with `MM_TEST_LAYOUT_ONLY=1` and use that flag for both
package runs. The driver resizes only its disposable app window to 1180, 920
and 670 points, prints the measured space allocated to the channel heading,
and captures a separate screenshot at each width. On the changed build add
`MM_TEST_ASSERT_COMPACT=1` to verify the wide toolbar still exposes its
individual actions and that the compact Inbox restores keyboard focus after
Escape and after closing Mentions, Threads or Saved. It also checks that
Search remains direct and Workspace can still refresh. This does not assume an
arbitrarily long name fits without truncation at the minimum window size.

## mise install, update and rollback

The [mise local-file backend](https://mise.jdx.dev/dev-tools/backends/http.html#local-files)
verifies the pinned SHA-256 before extracting. Test two already-built Apple
Silicon archives with distinct versions and their shipped checksum files:

```sh
slint-client/scripts/install-smoke-macos "$BASELINE_ZIP" "$CANDIDATE_ZIP" "$scratch/selection"
```

For an ad hoc baseline built before the combined third-party notices, pass
`--legacy-baseline` before the archive paths. Only the baseline may omit the
emoji notice or contain the pinned historical copy. The candidate must
contain all current license files, including `THIRD-PARTY-NOTICES.txt`.
Use the [separate signed comparison](../docs/macos-signing.md#developer-id-application)
for Developer ID builds.
Set `POSTROOM_MISE_BIN` to an absolute path to a disposable mise executable
when testing outside the normal tool installation.

Pass a new scratch directory. The script creates private mise caches, data,
state and config there, with no inherited settings. It verifies both inputs,
installs the baseline, appends bytes only to a scratch copy of the candidate
and verifies mise rejects it while leaving the current version and binary
untouched. It then stages and switches to the verified candidate and reselects
the original version. The paths in `selection/metadata/*.app` are absolute
paths to the two verified bundles in that scratch installation.

To exercise the **GUI profile** too, use a disposable Mattermost server and
a unique scratch root created by `mktemp -d /tmp/postroom-install.XXXXXX`.
Build the two packages from separate scratch source snapshots with distinct
versions (update the app package's own version in both its manifest and lock
entry). In both snapshots, replace only the test build's Keychain service
literal in `crates/local-state/src/session.rs` with
`io.github.ivaseeq.postroom.test.<scratch-root-basename>`. Do not make this
change in shipping source. Run the command above. Make copies of the two
installed bundles and give both copies the same dedicated bundle ID, of
the form `io.github.ivaseeq.postroom.install-smoke-<alphanumeric>`; re-sign
each copy and verify the signature. The original installed bytes are never
edited.

Compile the Swift driver as above, seed a fresh fixture and run three phases
in this order: `seed` with the baseline copy, `upgrade` with the candidate
copy, and `rollback` with the baseline copy again. For each phase, set
`MM_TEST_INSTALL_PHASE`, `MM_TEST_INSTALL_VERSION` to its exact numeric
`CFBundleShortVersionString`, `MM_TEST_INSTALL_SERVICE` to the test-only
service name and `MM_TEST_INSTALL_HOME` to the same empty-at-start scratch
home created under the root. The driver refuses to launch a build that lacks the
compiled test service or still contains the production service, checks the
same draft is present under that HOME, and verifies the peer never received it.
Between phases remove **only** the synthetic `last-session` item for that
test service after the launched fixture process has exited; the next phase
signs in with the synthetic account again. This tests on-disk draft
compatibility, not cross-build Keychain resume or migration of prior Swift-app data.

## Login with a synthetic authenticator challenge

### Mattermost-verified TOTP

For a code validated by Mattermost itself, provision a **new** disposable
fixture with voluntary MFA enabled. Account A is enrolled during setup and
account B remains the synthetic peer.

```sh
MM_TEST_SERVER_IMAGE="$CUSTOM_MATTERMOST_IMAGE" \
  python3 integration/fixture.py up postroom-totp "$scratch/fixture.env" --totp
. "$scratch/fixture.env"
python3 slint-client/e2e/seed.py > "$scratch/scenario.json"
"$scratch/postroom-e2e" "$APP_BUNDLE" "$scratch/scenario.json" "$scratch/totp.png"
```

Use a fresh Compose project suffix for each run. For a remote fixture, set
`MM_TEST_URL` to the direct loopback tunnel on the Mac, then seed and run
through that address. Provisioning selects `MM_TEST_TOTP_ONLY=1` and writes the
synthetic authenticator key to the private environment file. Keep that file
with fixture credentials and remove it when tearing down the Compose project.
The driver checks that Mattermost rejects an incorrect code, waits for a new
30-second period after enrollment, then submits a valid code in the same
challenge. It opens the seeded channel and signs out. Keep the fixture host
and test Mac clocks synchronized.

### Simulated challenge

Use an existing disposable loopback Mattermost fixture and seed a fresh
scenario. Start `python3 slint-client/e2e/mfa_gate.py FIXTURE_PORT READY_FILE`;
it writes a new port after binding to loopback. Point `MM_TEST_URL` at that
new port and run the macOS driver with `MM_TEST_MFA_ONLY=1`. The dedicated
relay simulates only the first password requests, using the pinned API error
IDs and a synthetic code. The fixture itself validates the password and serves
the workspace. The driver checks that invalid browser URLs stay in-app,
the code field receives focus, a wrong code is rejected, Start over works, the password
is cleared on cancellation, and a valid code leads to the fixture's channel.
No live identity provider or browser cookies are used. End the relay after
the scenario completes.

For the access-token control, run `MM_TEST_TOKEN_ONLY=1` against the direct
loopback fixture (no MFA relay). The driver confirms the organization-policy
notice, uses the synthetic account's token, opens the seeded conversation,
then signs out.

## Long mixed-height conversations

Set `MM_TEST_LONG_ONLY=1` while seeding and running the macOS driver. It adds
120 synthetic top-level posts to each of two joined channels, alternating two
test authors and cycling through short lines, wrapped paragraphs, long rich
text, and inline formatting. No day-to-day data, media, or corporate login is
needed. Use separate freshly seeded scenarios for each measured run.

The driver times from the Accessibility click on the target room to the
first matching visible timeline marker. The first dense room entry and eight
subsequent alternating switches are printed separately from scroll results.
The probe polls every 15 ms, so it measures the end-to-end user path (network
+ API + rendering + measurement overhead), not raw API time. A native
scrollbar drag moves away from the live end, then the driver switches rooms and compares the
vertical position of a surviving visible post. A real peer append rolls the
60-row page; the marker must stay within 12 pt and the new post must be visible
when the driver scrolls back to the live end.

To record the known pagination boundary, add
`MM_TEST_OBSERVE_HISTORY_LIMIT=1`. The driver verifies the server has rows
001–121, then checks how many the current latest-page API request returns.
This is separate from the visual scroll-anchor check. It is not a requirement
to preserve the cap when adding pagination.

## Load older channel posts

Set `MM_TEST_OLDER_ONLY=1` while seeding and running the macOS driver. It seeds
two separate synthetic channels with 132 mixed-length posts each. Launch
`loopback_gate.py` for the fixture port as in the reconnect scenario, adding
`--history-fail-and-delay`, and point the client's `MM_TEST_URL` at the relay.
Use a scratch root from `mktemp -d /tmp/postroom-older.XXXXXX`; compile a
test-only Keychain service named `io.github.ivaseeq.postroom.test.<root-basename>`
into this package and give the signed copy a disposable bundle ID like
`io.github.ivaseeq.postroom.notification-test-older1`. Supply
`MM_TEST_INSTALL_HOME` under that scratch root and `MM_TEST_INSTALL_SERVICE`
with that exact service name. The driver rejects binaries compiled against the
normal credential namespace. Set `MM_TEST_HISTORY_WITNESS` to the ready
file with its extension replaced by `.history-delay` to check that the proxy
received the delayed request before switching.
Only the first `before` request is failed with HTTP 503 and only the second
is delayed. The driver checks Retry, switches channels while the delayed
request is pending, then returns to the original room and loads two pages.
It measures an exact visible post's position across the first prepend with
one concurrent synthetic peer append, checks the actual beginning appears after the final short page, and scrolls to a
post that was outside the initial 60. Stop the relay after the scenario.

## Integrated checks without an interactive macOS session

On the designated Linux test host, run `slint-client/scripts/test-live` to
reproduce the CI server contract job. It requires Docker Compose, Python 3 and
the Rust toolchain pinned in [the workflow](../../.github/workflows/slint.yml).
Each run creates a new loopback-only Compose project with stock Mattermost
and PostgreSQL pinned by digest, seeds separate functional and history
channels plus the third account and second team used by the directory
contract. It enables custom emoji for the composer contract and starts a
separate server with a genuinely enrolled synthetic TOTP account. Both
fixtures and credentials are removed on exit. The test output reports
names and result counts. On the isolated test host, set
`MM_TEST_SERVER_IMAGE` to an approved custom image digest to run the same
contracts against that server build.

The package jobs verify the checksums and platform-specific archive contents.
The macOS verifier checks the exact bundle inventory before extraction and
compares the shipped license files with the checkout. Linux additionally
opens the packaged executable on a temporary X11 display.

Use an already provisioned disposable loopback fixture as described above;
these checks mutate only synthetic channels. Seed the history and functional
scenarios separately so that send or attachment tests cannot change the
pagination fixture. Provision the fixture with `--channel-directory` and
set `MM_SERVICESETTINGS_ENABLECUSTOMEMOJI=true` in its startup command.
Keep `scenario.json` files in scratch space.

```sh
. "$scratch/fixture.env"
MM_TEST_OLDER_ONLY=1 python3 slint-client/e2e/seed.py > "$scratch/history.json"
MM_TEST_OLDER_ONLY=0 python3 slint-client/e2e/seed.py > "$scratch/functional.json"
export MM_TEST_OLDER_CHANNEL="$(python3 -c 'import json,sys; print(json.load(open(sys.argv[1]))["channelID"])' "$scratch/history.json")"
export MM_TEST_CHANNEL="$(python3 -c 'import json,sys; print(json.load(open(sys.argv[1]))["channelID"])' "$scratch/functional.json")"
cd slint-client
cargo fmt --all --check
cargo test --release --locked --workspace
cargo test --release --locked -p mm-client --tests -- --ignored --test-threads=1 --skip enrolled_totp_accepts_only_a_current_code
SLINT_EMIT_DEBUG_INFO=1 cargo test --release --locked delayed_preview_cannot_shift -- --ignored
SLINT_EMIT_DEBUG_INFO=1 cargo test --release --locked delivery_recovery_uses_check_action
```

The real-server command exercises Rust network and storage-facing paths, not
the operating system, and does not run the credential-store test in
`local-state`. The final two commands use real Slint components with a
headless event backend. The packaged native macOS driver remains a separate
acceptance layer. Prepare a clean distribution build without
`SLINT_EMIT_DEBUG_INFO` when validating package signing or install behavior.

## Desktop SSO server preflight (no OS handler)

```sh
slint-client/e2e/sso/run
```

Run from the repository root with a local Unix-socket Docker/Compose engine,
Python 3 and OpenSSL. The pinned Mattermost image is Linux amd64; an Apple
Silicon engine needs amd64 execution available. This creates its own project,
passwords, database and synthetic GitLab-shaped OAuth provider. The only
published ports are assigned on 127.0.0.1. No credentials are printed. The
server-to-provider exception is scoped to the throwaway Docker service
`provider`; it is not an instruction to change a real server. The runner tears
down its unique project and volume even on probe failure. It doesn't reuse
the core fixture; the minimal provider is test-only, not a real GitLab server
or general-purpose IdP.

The HTTP probe uses a transient cookie jar for the provider browser flow and a
different client for the native-token exchange. It checks incorrect state and
missing browser correlation cookie before issuing a valid request. It reads
the `/login/desktop` redirect as data and never executes a `mattermost://` URI.
It then verifies session bearer identity, sequential reuse rejection and
server logout. This doesn't start Postroom, register a default protocol
handler, or test any real identity provider.

### Public OAuth + PKCE compatibility preflight

```sh
slint-client/e2e/sso/run public
```

This uses a fresh copy of the same server/provider fixture, not the corp
workspace. The newly provisioned synthetic administrator pre-registers a
public client without trusted status via `POST /api/v4/oauth/apps`. The only
callback is the exact URI of the bound loopback listener. Dynamic registration
stays disabled. A Python browser stand-in authenticates via the synthetic
provider and checks that Mattermost first serves HTML. The test simulates
Allow using the fixture user's session and the same JSON contract as Web.
No OS protocol handler or native sign-in screen is involved.

The verification also attempts a second, non-registered port, a missing
challenge, and `plain` PKCE. The real server denies those attempts and rejects
an invalid verifier, an omitted verifier and a mismatched token-exchange
redirect. The test receiver rejects inconsistent state/issuer, cancelled or
expired receiver state and callback reuse. The authorization code succeeds
once with S256, and its access token is verified against the expected
synthetic user's `/users/me`. The expired receiver case does not simulate the
server's authorization-code clock.

For the pinned version, a second authorization with new state, new S256 proof
and `prompt=consent` redirects immediately. The fixture checks for a fresh
code and the same bearer and OAuth session ID. Treat a change as a reason to
reassess the [native return contract](../docs/runtime-verification.md#public-client-consent-and-session-reuse).

To include the Rust transport, build the fixture example with the local
toolchain and supply its absolute path. Use a trusted local build only.
The Python probe passes the synthetic grant through stdin with an empty child
environment. The example constructs the loopback address from a port,
resumes the expected identity, reads teams, waits for a live connection
and checks that password-session logout is refused. The fixture independently
checks that the same OAuth session survives.

```sh
(cd slint-client && cargo build --locked -j 1 -p mm-client --example sso_fixture)
slint-client/e2e/sso/run public "$PWD/slint-client/target/debug/examples/sso_fixture"
```

If using a separate Cargo target, point the second command at its
`debug/examples/sso_fixture` instead.

## Linux x86-64 packaged startup

On an isolated Debian 12 x86-64 builder with Rust 1.99.1, install `file`,
`libfontconfig1-dev`, `libxkbcommon-dev`, and `libwayland-dev`, then run from
the repository root:

```sh
(cd slint-client && cargo test --release --locked --workspace && cargo build --release --locked --offline --bin postroom)
slint-client/scripts/package-linux slint-client/target/release/postroom
```

To test the emitted **trusted build artifact**, use a separate Debian 12
runtime with the X11 libraries and fonts. The CI workflow lists the exact
Debian packages. With `xvfb`, `xauth` and `x11-utils` installed:

```sh
slint-client/scripts/smoke-linux slint-client/dist/Postroom-*-linux-amd64.tar.gz
```

This checks the checksum, executable and its link dependencies, then starts
the extracted package using a software renderer, temporary HOME/XDG
directories and a disposable X server. Success means a visible X11 window
under that fixture. This is not an installer, a Wayland or GPU test, or a
test of login, keyrings, native attachment dialogs or real desktop sessions.
Do not use it to execute archives from an untrusted source.

## Windows x64 portable archive verification

Use the `windows-2025` x64 runner (or a Windows x64 workstation with the MSVC
C++ build tools and Windows SDK), Rust 1.99.1 and PowerShell 7. From the root:

```powershell
Push-Location slint-client
cargo test --workspace --release --locked
cargo build --release --locked --bin postroom
Pop-Location
./slint-client/scripts/package-windows.ps1 -Binary slint-client/target/release/postroom.exe
```

The packager calls the same independently invokable validator before moving
the staged archive into `dist`. With access to the matching release binary
and source licenses:

```powershell
./slint-client/scripts/verify-windows.ps1 `
    -Archive slint-client/dist/Postroom-0.3.0-alpha.2-windows-x64.zip `
    -Binary slint-client/target/release/postroom.exe -Version 0.3.0-alpha.2
```

This is a file-format and provenance check for the known build output, not
Authenticode, SmartScreen, installation or GUI launch verification.

### Linux X11 file chooser contract

Use a private session bus with no running desktop portal to exercise the
stub portal used by this test:

```sh
cd slint-client
dbus-run-session -- cargo test --release --locked --offline portal_contract -- --ignored
```

This requires an installed `dbus-run-session` (Debian 12: `dbus-daemon`).
The fixture records the OpenFile/SaveFile request and returns synthetic
local paths or Cancel through the actual D-Bus interface. It emits the
response before its method reply to cover the subscription race. It is not a
native chooser UX test. Native Linux file dialogs require an X11 window and
a functioning XDG Desktop Portal FileChooser backend in the user session.

### Linux X11 packaged GTK chooser

Run separately from the stub test, inside a disposable Debian 12 amd64
session with the trusted Linux archive and a fresh Mattermost fixture.
Install `xdg-desktop-portal`, `xdg-desktop-portal-gtk`, `dbus-x11`,
`xvfb`, `x11-utils`, `openbox`, `xdotool` and the Linux smoke test's
runtime libraries in that guest only. Start Xvfb at 1280×900×24 and Openbox,
then launch the extracted Postroom inside `dbus-run-session` with Xvfb's
`DISPLAY`, a fresh HOME and XDG directories, `XDG_CURRENT_DESKTOP=GNOME`,
`XDG_SESSION_TYPE=x11`, `GDK_BACKEND=x11` and
`SLINT_BACKEND=winit-software`. Before starting the app, use
`dbus-update-activation-environment` to pass DISPLAY, HOME and the XDG
session variables to the real portal. A container can share its disposable
Mattermost server's network namespace so `http://127.0.0.1:8065` is the
fixture origin. Never reuse an actual account or desktop session.

1. Sign into the throwaway account and open **Off-Topic**. Create a harmless
   file in the test HOME. Open **Attach file**. Using `xprop`, confirm
   `WM_TRANSIENT_FOR` is Postroom's XID and `_NET_WM_STATE` contains
   `_NET_WM_STATE_MODAL`.
2. Use Ctrl+L and enter the fixture file's absolute path; click **Select** if
   the typed path is still awaiting confirmation. Verify the attachment chip
   and send the post. From the distinct peer account, verify exactly one
   file ID in that channel and compare `GET /api/v4/files/{id}` to the
   original bytes.
3. Click **Save file** and **Cancel**, then reopen. In the private D-Bus
   session, the cancellation must be a `Response` code 1 and no save should
   occur. Choose the HOME location in the GTK sidebar, type a different
   basename and click **Save**. Use `cmp` to verify the saved file is equal
   to the peer's download and the source. Do not save over the source.
4. Check Escape separately. On Debian's GTK 1.14.1 it dismisses the dialog
   with code 2, not explicit Cancel. Expect a neutral message that the
   chooser closed without selecting a file, no attachment, and normal
   reopen. The message disappears after five seconds. Shut down only
   the private session and disposable fixture.

The archive smoke and mock portal test belong in CI. This packaged GUI
scenario is separate: it depends on an actual desktop portal backend and
a synthetic Mattermost server.

### Linux X11 AT-SPI keyboard acceptance

Use the same disposable Debian 12 amd64 Xvfb and synthetic Mattermost
setup as the GTK chooser scenario, with `at-spi2-core`, `python3-pyatspi`
and `libglib2.0-bin` also installed **in the guest only**. Before launching
the trusted package, in the new private D-Bus session with DISPLAY set,
activate the accessibility bridge (do not run this on a real desktop):

```sh
gdbus call --session --dest org.a11y.Bus --object-path /org/a11y/bus \
  --method org.freedesktop.DBus.Properties.Set org.a11y.Status IsEnabled '<true>'
gdbus call --session --dest org.a11y.Bus --object-path /org/a11y/bus \
  --method org.freedesktop.DBus.Properties.Set org.a11y.Status ScreenReaderEnabled '<true>'
```

Sign in on the synthetic workspace and open Off-Topic at a wide window
size (both channel and thread composers must be visible). Leave a
synthetic post present. Run the driver from the same private session:

```sh
POSTROOM_ATSPI_FIXTURE=1 python3 slint-client/e2e/linux-atspi.py
```

The driver sends only Tab, Shift-Tab, Return and Escape to the focused
Postroom window. It reads actual AT-SPI roles, names and focus, verifies
both directions wrap among all controls in the empty Search and Followed
Threads panes, and checks Search's Close button and Escape restore the
opener. It also checks the distinct channel and thread attachment
buttons at wide widths. It does not submit a message, open a file dialog
or exercise speech output.

For the compact-toolbar variant, resize the signed-in guest window to
700×670, then add `--compact`. This opens Followed Threads from **Inbox**
and verifies Escape restores **Inbox**; it checks that Tab can then move
to the channel composer. The synthetic team should have no followed
threads so that the two expected panel controls are deterministic.

### Native message menu and editor

Use the private X11 session above, with the packaged client signed in as
synthetic account A. Open a fresh channel from `seed.py`, with one post by
each account visible. Source the fixture environment in that same session.

```sh
POSTROOM_ATSPI_FIXTURE=1 python3 slint-client/e2e/linux-atspi.py --message-menu
```

The driver uses Tab and Return to replace the author's message menu with
the edit pane, then verifies Escape restores the opener. The peer's menu
offers neither Edit nor Delete. The driver cancels the edit without
changing fixture data. The live server contracts and private-channel
revocation scenario cover server authorization and stale results.

### Linux Wayland packaged startup

Run on a separate, disposable Debian 12 amd64 runtime with the trusted
package and its SHA-256 sidecar, the Linux runtime libraries, and Weston
10. No X11 socket or Xwayland should be present. A networkless container
with a temporary runtime directory and an unprivileged user is sufficient.

```sh
slint-client/scripts/smoke-linux-wayland /path/to/Postroom-*-linux-amd64.tar.gz
```

This boots the stock Weston headless kiosk shell with Pixman. It requires
a Wayland configure ACK and a rendered buffer attached to the same
`xdg_toplevel` surface the package declared as Postroom; merely starting
a process is not success. It does not authenticate or drive controls.

For a manual interaction check, use Debian Sway 1.7 with
`WLR_BACKENDS=headless`, `WLR_RENDERER=pixman`,
`WLR_LIBINPUT_NO_DEVICES=1`, and this scoped compositor config:
`xwayland disable`, `output HEADLESS-1 resolution 1280x900`,
`seat seat0 fallback true`. Keep `DISPLAY` unset. Use the private bus setup
from X11 AT-SPI acceptance above, with `XDG_SESSION_TYPE=wayland`.
Launch the verified package on the guest's `WAYLAND_DISPLAY` with
`SLINT_BACKEND=winit-software`. In the guest only, `wtype` can send keys
to the virtual seat; send login fields in one invocation with short pauses
between entries and Return. Keep the server and both accounts synthetic.

* Open Search and use Escape to return.
* Activate Attach file. Then refresh to clear the notice and activate
  Save file on the synthetic peer's attachment. Verify both actions report
  X11-only file dialogs; neither should open a chooser. If checking D-Bus,
  observe only the private session's `org.freedesktop.portal.FileChooser`
  calls. The negative actions do not validate Wayland file selection.

### Private channel revocation during an X11 disconnect

Use a fresh synthetic Mattermost 12.0.1 fixture and the same isolated
packaged Xvfb/GTK setup as above. Sign Postroom in as **river**, the
second test account. Verify via `/api/v4/users/me` that this user is not a
system administrator: on a fresh server, the first account **linden**
can be a system administrator, whose reads are not an ordinary
membership-revocation control. Use linden only to seed and remove the
member. Point Postroom at `loopback_gate.py`; keep peer/admin API requests
on the direct published loopback origin.

1. As linden, create a unique private channel in the synthetic team, add
   river, and post a marker root plus a reply with a tiny synthetic
   attachment. Also post a marker in Off-Topic as a positive control.
   With river's credential, compare the HTTP outcomes of channel history,
   the root thread and the attachment bytes. All three must be available.
2. In Postroom, open the private channel and exact thread, write an
   unsent reply and open the native **Save file** chooser for that reply's
   attachment. Leave the chooser open. Create the relay outage marker
   and wait for its acknowledgement and Postroom's reconnecting state.
3. Remove river from only the synthetic private channel via
   [the channel-member endpoint](https://github.com/mattermost/mattermost/blob/v12.0.1/api/v4/source/channels.yaml).
   Check that the three direct HTTP reads now return 403 for river.
   Remove the outage marker so Postroom can receive an authoritative
   membership/history result.
4. Inspect the Postroom accessibility tree while the old chooser is
   still open. The private room, root, reply, thread composer and old
   attachment action must disappear. Accept a fresh destination in the
   old chooser. In the private session, verify its response is success
   with the expected test-only path but that no destination file appears.
5. Open Off-Topic and verify both the existing marker and a new peer
   post appear. Confirm river remains denied in the private room and the
   peer sees no new ordinary post by river there. Tear down the isolated
   fixture and private profile.

This checks presentation and a pending chooser callback *after*
authoritative revocation arrives. It cannot make a disconnected client
instantly know about a server-side revocation or retract files already
saved before access changed.
