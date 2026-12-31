# Native account switch

The `account-switch-e2e` job in the [desktop workflow](../../.github/workflows/slint.yml)
uses one fresh GitHub-hosted `macos-26` ARM64 VM. The two disposable HTTP listeners
have different loopback ports, passwords and sessions, with identical user,
team and channel IDs. No external Mattermost server is used.

The job is pinned to the first attempt of one Draft PR #10 synchronize event
after the separate quit-channel check. Run it only after that check has
finished and the expected previous head is confirmed. The draft-exit job
takes precedence if its trigger matches. The smoke reuses the hosted console
and clean application-data checks, then verifies the pinned stock ZIP from
PR #11. The candidate must support ordinary startup handoff and Add for
numeric loopback origins.

Only the scratch Swift driver is compiled. Before launch, the runner verifies
the driver digest, console ownership, existing AX trust, fresh Postroom
profile and absence of matching session credentials. Stop on any failed
preflight.

The first manual password sign-in must create exactly one remembered account
for A at selection revision 1. The driver edits A and opens Workspace → Accounts.
If Add is unavailable, the driver closes Accounts to let startup handoff finish
and reopens it within one deadline. After Add, it checks B's remembered
selection, distinct history and empty composer, edits B, and switches back
using A's exact server address. The original generation of A and its last
composer text must survive in the same verified PID. After Command-Q, the
driver checks the two exact draft files. The runner drains both listener
backlogs and joins all HTTP handlers. Both histories must stay unchanged, and
each server must count only its intentional anonymous control POST. The receipt
records client message POST attempts in installation order `[0, 0]`.

## WebSocket outage variant

The runner enables this variant only with `POSTROOM_OFFLINE_SWITCH=1` on
the disposable GitHub-hosted macOS ARM64 VM. It passes that flag and a
synthetic `MM_TEST_SWITCH_TOKEN_A` to the driver. On installation A, use
that token as a Bearer credential for:

- `GET /__switch/status`. Wait for `liveWebSocket: true` before cutting.
- An empty `POST /__switch/cut`. A 204 confirms that a WebSocket answered
  the fixture Ping and the server shut down its existing A WebSockets.
- An empty `POST /__switch/restore`. A 204 reopens the WebSocket endpoint.
  After switching back to A, wait for `restoredWebSocket: true` before Quit.

Enter A's final edit after cut, switch to B, edit B, restore A's WebSocket
endpoint and switch back. The runner requires the usual draft and exact-PID
exit receipt, both outage phases, a new authenticated Pong and the final
`[0, 0]` POST count after drain. A's REST remains available throughout.
This variant exercises a lost WebSocket rather than a full network outage,
and does not claim that B's WebSocket was observed.

Destroy the VM after every outcome, including failure, cancellation and
timeout. A timeout or failed identity check can leave the launched process
alive. The workflow relies on GitHub destroying the VM when the job ends.
Standalone execution without an external guarantee of VM destruction is
forbidden. Delayed ACK, 401, remote HTTPS, Dock Quit and a subsequent relaunch
require separate evidence.
