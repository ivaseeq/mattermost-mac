# Verified Postroom workflows

These observations apply to the commits and paths below. The [reference inventory](reference-inventory.md) also lists workflows still needed for a full desktop replacement.

## Native window on Apple Silicon

The macOS driver operated the packaged, ad hoc signed Postroom.app built from `6b82ac6` against an isolated custom Mattermost 12.0.1 server. Two synthetic accounts participated. The test signed in with a password, found a channel, sent a message from the native editor and saw the peer's response in the open thread. Return inside the editor and explicit Send were tested separately. Closing the thread by pointer and Escape restored focus, and Return on that focused control reopened it. An unsent draft remained in the correct channel after visiting another conversation. [Driver and fixture procedure](../e2e/README.md)

One run measured 668 ms between sign-in and a usable channel search, 822 ms between the peer's send and the visible thread reply, and 7 ms between reselecting the channel and observing the restored draft. These are single task observations. In the same session three samples five seconds apart showed a summed process-tree physical footprint of 181.83, 181.88 and 181.88 MiB. The process tree contained one process. Compare multiple runs on matched workloads before making a relative performance claim. [macOS footprint sampler](../../scripts/sample-app-footprint.swift)

The later Apple Silicon preview archive `Postroom-0.3.0-alpha.1-macos-arm64.zip` (SHA-256 `18f15b859db7cc969fe34ea2d1d9c62e8641d9119de5ddd11a8d5029987c052f`) passed the same native workflow, including sign-out and post-sign-out Keychain verification, against an isolated custom 12.0.1 fixture seeded with a fresh channel pair. The macOS input source was Russian. The driver populated text through Accessibility, then used real Return, Escape and pointer events. It confirms one exact post, a visible peer reply, focus restoration, and a restored unsent draft. This run observed 568 ms to channel search, 747 ms to the peer reply, and 10 ms from channel selection to the restored draft. Five single-process RSS samples were 135,312 KiB each; this is not a process-tree physical-footprint measurement.

## Matched idle physical footprint on macOS

On an Apple M5 MacBook Air (16 GiB, macOS 27.0.1 build 26A434), both Apple Silicon builds displayed the same freshly seeded channel in a 1180 × 822 pt window, foreground, thread closed and no draft. The same two-account custom Mattermost 12.0.1 loopback fixture supplied four timeline entries (two system entries, two ordinary text posts, no replies or attachments). No benchmark run sends posts. The [same sampler](../../scripts/sample-app-footprint.swift) finds current descendants on each reading and sums physical footprint, not RSS. We alternated two launches of each app and allowed a 10-second settle before taking three samples at five-second intervals.

| Build | Launch | Processes sampled | Physical footprint (MiB) |
|---|---:|---:|---|
| Postroom 0.3.0-alpha.1 | 1 | 1 | 179.77, 179.78, 179.78 |
| Official Mattermost Desktop 6.4.1 | 1 | 10 | 630.98, 631.34, 628.31 |
| Postroom 0.3.0-alpha.1 | 2 | 1 | 179.72, 179.72, 179.74 |
| Official Mattermost Desktop 6.4.1 | 2 | 10 | 627.01, 627.19, 628.14 |

The medians of the recorded samples were 179.76 MiB and 628.23 MiB respectively, about 71% less process-tree physical footprint for Postroom in this scenario. Two launches on one Mac and a short, text-only channel do not establish differences on long histories, attachments, CPU, input latency, or channel-switch latency. Samples within a launch are not independent. Official Desktop used separate synthetic data directories, with a sign-in prompt pilot in the first directory before the first measured run. Postroom signed out and verified credential removal after each run; OS and other warm caches were not purged.

Postroom archive SHA-256: `18f15b859db7cc969fe34ea2d1d9c62e8641d9119de5ddd11a8d5029987c052f`. Official Desktop archive SHA-256: `afd9e366aa667061f4bf93322d6fc0efdbd9f48cb7b5400612458ae5db46326b`; the binary passed strict signature verification and Gatekeeper reported notarized Developer ID (Mattermost, Inc.). [Repeat the comparison](../e2e/README.md#matched-idle-memory-comparison).

## Backend workflows on the custom server

- Two accounts exchanged a channel post and thread reply. The backend verified its WebSocket invalidations, creation markers and collapsed-thread semantics. [Live integration tests](../crates/mm-client/tests/live.rs)
- Two accounts exercised search, save, removal, opening an original reply and permissions. The fixture exposed a preference-route error after a successful save. The corrected route passed the same readback test and preserved separate users' saved lists. [Search and saved items](../crates/mm-client/tests/actions.rs)
- A file-only post and a reply with an attachment were sent using ordinary accounts. The receiving member downloaded the bytes. The native Mac file chooser requires its own UI interaction check. [Files](../crates/mm-client/tests/files.rs)
- The reactions check exercised adding and removing the acting user's reaction while preserving the other user's entry. [Reactions](../crates/mm-client/tests/reactions.rs)

## Outbox recovery with a damaged record

The regression reopens an isolated account store containing a damaged send
record and an intact attempt in a different thread in the same channel. A
loopback HTTP fixture authenticates a synthetic user and returns the matching
post in its history. [Regression test](../src/controller_send_test.rs)

```sh
cargo test --locked --bin postroom \
  controller::send_tests::restart_recovers_healthy_reply_alongside_corrupt_record -- --exact
```

Both runs used a Linux x86_64 container with rustc 1.99.1.

| Source revision | Source archive SHA-256 | Result |
| --- | --- | --- |
| `8251e54c42f670bd3518f7ef8a4cbbcd67cdc091` | `8c69a9d58d728ff788cde2f00d503498a5b16eb0bd8ed3ef88571218d6c3d139` | 0 passed, 1 failed. The restored attempt ID was empty. The fixture expected `healthy-attempt`. |
| `18215d26c4741f0eb8a4b249b33105495be603bf` | `cdc816e6392465fd11ed0672a6b2ca44c7bcf91465284530c57674f240d7f02c` | 1 passed, 0 failed. The controller showed the intact attempt, confirmed it through history and preserved the newer editor text both in memory and on disk. |

The fixture observed only authentication and history GETs. The damaged bytes
stayed intact even after a send action in that thread. The controller's
snapshot carried a warning without record contents, and the strict storage
listing still reported an invalid record. This evidence covers controller and
local-state behavior with a simulated server. Live Mattermost policy and role
checks, native interaction, package verification and independent review remain
outside this run.

## Recent mentions

The native Mentions pane searches all teams using the signed-in user's direct username key and applicable notification keywords. It quotes literal terms, excludes the broadcast keys, and routes results through the existing membership-checked **Open original** flow. This follows the pinned [Mattermost 12.0.1 mention lookup](https://github.com/mattermost/mattermost/blob/987e57120dca630dadbcd2638064ab66a02bb81e/webapp/channels/src/actions/views/rhs.ts#L209-L235) and [mention key selection](https://github.com/mattermost/mattermost/blob/987e57120dca630dadbcd2638064ab66a02bb81e/webapp/channels/src/packages/mattermost-redux/src/selectors/entities/users.ts#L203-L236); results still depend on the server search backend and are not unread receipts or OS notifications.

On the disposable 12.0.1 fixture, the backend test found a direct mention in a reply, skipped a neutral post and a broadcast-only post, and reopened the correct root and reply. The packaged Apple Silicon smoke clicked **Recent mentions**, then **Open original**; the reply from another channel appeared in the native thread, and sign-out cleared the test credential. Custom keys with punctuation, multiword keys, optional first-name keys and broadcast exclusion are covered at the query-construction level; enterprise index, group mentions, unread-only behavior and large result sets have not been verified.

## Automatic channel read

Postroom requires its own window to be focused and its channel timeline to
be visible at the latest post before it can send an automatic read receipt.
Focus and occlusion changes invalidate the reading sample immediately.
The controller checks the rendered post and navigation intent again before
starting the request. A new intent needs a fresh dwell even if it resolves
to the same channel.

The [native X11 scenario](../e2e/README.md#automatic-channel-read-on-x11)
used Debian 12, Xvfb and Openbox with two synthetic accounts on an isolated Mattermost
12.0.1. The `3af310a` build cleared the server counter while another window
had focus. The fixed build kept it at one after rendering the peer post in
the background, cleared it on refocus, and kept a second post unread in the
old channel when switching immediately on refocus. It cleared that count on
return to the old channel.

Automatic receipts for the same latest post are deduplicated within a
channel visit. Leaving the channel expires that cache. The X11 regression
uses another session of the same account to mark the latest post unread,
visits a different channel without reading it, and then returns. The
`c3994ff` build left the first channel unread after return. With the fix
the marker persists during the first visit and clears on return.

Full occlusion is observable through Winit on macOS and X11. On Windows
and Wayland, coverage is limited to focus and window visibility signals
when a different window covers Postroom without taking focus.

Mattermost's [channel view endpoint](https://github.com/mattermost/mattermost/blob/987e57120dca630dadbcd2638064ab66a02bb81e/server/channels/app/channel.go#L3794-L3812)
applies to the whole channel. A dispatched request can complete after focus
or navigation changes. A post that reaches the server after the last history
response and before the receipt is applied can still be marked read.

### Automatic read after reconnect

Losing or restoring the live connection invalidates eligibility for automatic
read until a history request started after that transition succeeds for the
current channel. The cached timeline remains available while the request
runs. Results and queued automatic receipts from earlier connections expire.
REST polling can still restore eligibility during a WebSocket outage.
Repeated failed WebSocket handshakes leave those REST requests in progress.
The shared receipt lane still orders explicit Mark as Unread after any
already-started receipt, and the explicit marker remains in force for the visit.

- The [native X11 reconnect scenario](../e2e/README.md#hold-channel-history-during-reconnect)
  restored the live connection with the history response still held. The
  build with the focus fix alone cleared the channel early. The final build
  held the server counter at two for three seconds while focused, displayed
  the missed post after release and then cleared the counter.
- The [controller mock](../src/controller_send_test.rs) covers late results
  from before and during the outage, a failed fresh history request, a
  receipt queued before the disconnect, and explicit unread across backfill.
- The [server integration test](../crates/mm-client/tests/actions.rs) on
  isolated Mattermost 12.0.1 verified that explicit Mark as Unread updates
  only the caller's counter and that a later read clears it.

### Delayed history after switching channels

On 13 December 2026 (Moscow), the controller test at
`4d740071bfb0a0dd92c3db50d44991012c172b46` passed on isolated Linux
x86-64 with Rust 1.99.1. A synthetic loopback HTTP server held A's real
history response until the controller had switched to B and opened
B's thread. The test leaves the old HTTP job running to exercise the
completion guard independently of normal request cancellation. It
asserts that the released successful response carries the old room and
the exact late post ID before delivering it to the controller.

Before and after that completion, the controller snapshots contain the
same exact B root and reply IDs and separate channel and thread drafts.
A's draft is also unchanged. No receipt is scheduled by the stale
completion. After a fresh visible-tail sample for B, the synthetic
server receives one channel-view POST for B. The existing reconnect
and explicit-unread regression also passed.

This covers a same-account channel and thread transition at the
controller and HTTP boundary. It does not exercise a cross-account
late response, native editor or focus, or real Mattermost readback.

The follow-up cross-account regression is present at `d590c41b1b3f9bc7ab46c5e55060df5c122cbd67`.
It uses two authenticated synthetic identities on the same loopback
origin, deliberately reuses the same channel and thread IDs and opens
separate temporary draft stores. It holds both old history responses
until the current account has rendered its own controller snapshot.
The assertions compare the exact channel posts, thread replies, both
drafts and the bearer attached to the only channel-view POST. The
retired request lane is kept for the test so that controller completion
is exercised independently of production cancellation.

On 13 December 2026 (Moscow), the test passed at
`302e3809678a971e1787fea7280c11c58c55b10b` on Apple Silicon, using a
controller-only harness with Rust 1.99.1 and the locked dependency
versions. The synthetic loopback server held both successful A responses
until B had populated the same channel and thread. The test detached
A's outstanding job from the normal cancellation path, verified the
returned old epoch and exact A post and reply IDs, then delivered that
completed job to the real controller. B's snapshot kept its exact post
and reply IDs and both draft texts. Both account-scoped temporary draft
stores remained intact. The stale completion scheduled no receipt.
After the new visibility sample the fixture received one channel-view
POST with B's bearer. The result covers the controller, HTTP transport
and presented snapshot. Native editors and a packaged account switch
were outside this run.

The targeted invocation from the Slint workspace is:

```sh
cargo test --locked --offline -p postroom --bin postroom controller::send_tests::delayed_history_from_an_old_account_cannot_replace_the_current_account -- --exact
```

### Native account switch blocked at Sign out

On 13 December 2026 (Moscow), a re-signed isolated copy of the saved
`307cfbc` ARM64 ZIP ran on macOS 27.0.1 against stock loopback
Mattermost Team 12.0.1 build 39742891057. ZIP SHA-256:
`65a9b271f98eab84f2a7f6ff87e6a899efffa2b548531862b4ec863cd1e86de9`.
Isolated executable SHA-256: `b8f6f2dfc064c9263d4e2a2ba60e80d7ede6f7f247eeda755aac2c5ad3561633`. No app rebuild was run.

B seeded two drafts. A signed in and wrote distinct drafts for the same
channel and thread. In two attempts the loopback relay captured HTTP 200
with the exact old post ID and held it. Workspace → Sign out dismissed the
menu, but A and its editors remained visible. In the first attempt the
client closed the held connection after 7.34 seconds while A was still
selected. Its cause was not established. The second connection ended with
fixture teardown. The relay forwarded neither delayed response and saw no
new channel-view request from A after the attempted switch. A direct
control using the pointer, with no proxy or held request, also left A
signed in. The test window and fixture were removed.

The run stopped at the sign-out action. It did not open B after the
attempted switch or deliver an old response to B. Cross-account draft
and timeline isolation and the current-account receipt after a switch
are still unverified. The test at `d590c41` was not executed.

### Workspace menu sign-out on Apple Silicon

On 13 December 2026 (Moscow), a real pointer press on Workspace →
Sign out closed the popup on preview `307cfbc` while A's private channel
and thread remained visible. A loopback relay recorded the two
authentication requests and no POST to the logout endpoint. The block
occurred before server logout. The fix at `4a3ee3c` invokes the sign-out
callback before dismissing the popup. It leaves controller, session and
storage policy unchanged.

The one corrected ARM64 ZIP built from
`57113d0ff16d7c072b558dc5c4f574a4ecb5716c` had SHA-256
`f3da0c0d72959d387171780aa7cb729a31c79989d02b75889f91530fc169a15e`.
The re-signed isolated executable SHA-256 was
`af791d0c70a471fccb6301ae27305dd061051b2deadb885bfe6144dff6a16d34`.
Both copies used the same private bundle, credential namespace and data
directory, on macOS 27.0.1 and stock loopback Mattermost Team 12.0.1
build 39742891057. The same native pointer action on the fixed copy
opened the login form and removed A's private timeline, thread and both
editors. The relay witnessed exactly one POST for A's current login.
Mattermost returned 200, the old bearer returned 401 on an independent
read, and the separate observer sessions for A and B remained valid.

The private HOME allowed session-only login. The login form reported
local cleanup failure after the successful server logout. A's scoped
draft files had been removed by policy, but the subsequent login in the
same process made no authentication request. After reopening the same
test copy with the same profile, B opened its own workspace, restored
both byte-identical drafts in their editors, and saw its exact shared
reply. A's private channel and messages were absent from B's UI and
B's direct server request for the private channel returned 403.
Independent reads confirmed that no draft from either account was posted.
The test did not change access to the real Keychain. Fresh-process
isolation is verified here. An uninterrupted sign-out → new account
login with an available isolated credential store remains open.

A headless Slint regression verified one sign-out callback and popup
dismissal. Six controller logout tests passed, including offline and
timeout handling. Compiling the test target exposed a type inference
error in the earlier cross-account fixture. The compile repair was
included in this build. The delayed-response test itself was not run.

### Retry after credential cleanup fails

On 13 December 2026 (Moscow), the controller regression at
`8a05ab879d37fe21d1765d5a30214be2a5ebe363` passed on Apple Silicon
with a fake credential store and synthetic loopback HTTP. The store
denied deletion during sign-out and during a subsequent password
login. The controller dropped A's live credential and view, cleared
A's local draft and received successful server logout. The attempted
login stayed signed out and opened no HTTP connection while credential
deletion failed. Once the fake store allowed deletion, another click
attempt in the same controller removed the old entry and issued a
fresh password POST without an Authorization header. Only the new
token entered the client slot. B's existing draft survived.

The same run passed the denied-resume regression and six existing logout
tests. It used the production Rust controller and transport in a temporary
controller-only Cargo harness, with UI-generated types replaced by their
data shape and no real Keychain access. The pruned dependency lock used
only records from the unchanged workspace lock. The packaged ZIP was
retained without rebuilding.

In the earlier macOS fixture, the temporary HOME independently produced
OSStatus `-25307` (no default keychain). The ordinary and
CFFIXED_USER_HOME-only controls in that earlier probe could create, read
and delete their synthetic item. `-25300` means the item is absent.
[Apple Security Framework result codes](https://developer.apple.com/documentation/security/security-framework-result-codes)
explain the distinction. The native sign-in guard treats access failure
as a pending cleanup, and a later login retries with a fresh credential
store handle. The mock does not establish native recovery from a
persistent Keychain failure or from a signature change. Native
same-process sign-out and re-login needs a disposable macOS credential
store that is available for the test. Signed cross-build Keychain
continuity is a separate release criterion.

## Explicit channel unread

A timeline post's **More → Mark as unread** uses Mattermost's [channel-from-post endpoint](https://github.com/mattermost/mattermost/blob/v12.0.1/api/v4/source/posts.yaml#L319-L363) for the current user. A single session-local mutation lane waits for an already-dispatched automatic read before the explicit unread, and prevents new automatic receipts until the user leaves that room. Refreshes, new messages and thread switches do not count as leaving. A later visit can mark the room read again. The app does not claim to order concurrent writes from another client or a response lost at the network boundary.

The two-account fixture verified that only the caller became unread and that a later read cleared the marker. The packaged Apple Silicon smoke drove the post menu, checked the live server counter stayed nonzero while the channel remained open, and then verified that returning to the conversation cleared it. The tests do not cover explicit followed-thread unread, notification preferences, or missed-event reconciliation.

## Followed threads

**Threads** lists the selected team's followed conversations (including direct/group conversations when returned by the server). It uses Mattermost 12.0.1's [thread list and follow APIs](https://github.com/mattermost/mattermost/blob/v12.0.1/api/v4/source/users.yaml#L3302-L3372) and [older-than cursor](https://github.com/mattermost/mattermost/blob/v12.0.1/server/channels/store/sqlstore/thread_store.go#L359-L370), showing server unread-reply and mention counts. Only rows in the current accessible channel directory are shown. Selecting a result reauthorizes and opens the original channel and native thread. Follow and Unfollow are in the thread header. A thread without a reply does not yet appear through the pinned server's follow-state read path; the UI offers following after the first reply.

A two-account fixture used two channels to verify account-specific follow/unfollow, an unread reply, and exact navigation. The packaged Apple Silicon flow also verified follow, unread badge, opening the exact reply in another channel, removal after unfollow, and clean sign-out. Opening a thread does not auto-clear its server unread count.

**Mark read** explicitly advances the thread receipt only through the latest reply represented by that inbox row, using the [pinned Mattermost thread-read endpoint](https://github.com/mattermost/mattermost/blob/v12.0.1/api/v4/source/users.yaml#L3477-L3521). A preflight obtains the latest server state and does not intentionally move an already newer receipt backwards. It cannot atomically order a write from another client that lands after the preflight. Late replies beyond the displayed cutoff stay unread. The primary inbox page coalesces existing authenticated WebSocket invalidations for 500 ms and refreshes over REST; it does not start another stream, poll background panes, or remount surviving rows. After Load more, use Refresh to reload the latest page. Closing the inbox or changing account invalidates outstanding reads.

[Mattermost’s thread guide](https://docs.mattermost.com/end-user-guide/collaborate/organize-conversations) establishes the selected-team scope and a distinct unread state; [Slack’s thread guide](https://slack.com/help/articles/115000769927-Use-threads-to-organize-discussions#view-all-threads) separates opening the original conversation and managing its state. Postroom keeps both actions visible, follows its own visual palette, returns focus to the same row after Mark read, and does not reorder surviving rows during live updates.

## Reading position and compact window

A separate 58-row test ran the compiled Slint components with the software renderer. It scrolled away from the latest post, verified that the channel stopped qualifying for a read receipt, prepended five rows and recovered the original visible post. Switching rooms and returning restored the same identity and offset. On a narrow window the test clicked Reply, escaped from the reply editor and used Return to reopen the same thread. These are component interaction tests with synthetic state.

The macOS E2E also captured the revised layout in the packaged application built from `f6fe982`. This image contains only the isolated fixture conversation.

![Postroom on macOS connected to the two-account Mattermost fixture](images/macos-fixture.png)

## Linux workspace

At `6b82ac6` the offline locked release build completed on Linux x86-64. The workspace suite recorded 29 passed, 0 failed and 5 skipped tests that require additional services or a configured fixture. The portable archive passed verification in a separate offline container.

## Remaining evidence

The packaged interaction above covers specific daily tasks. Browser sign-in on a configured enterprise IdP, full plugin UI, live two-party media, screen sharing, foreground notification policy, organizations with multiple signed-in workspaces and participant preference comparisons each require separate end-to-end evidence. Use the [design study](slint-design.md) for matched usability tasks and the [coverage study](coverage.md) for scenario boundaries.

### Open message links

The [Mattermost permalink guide](https://docs.mattermost.com/end-user-guide/collaborate/share-links#deep-links)
specifies the team-scoped message route. Postroom also accepts the
`/_redirect/pl/<id>` form emitted by its own Copy link. Search → Open link…
matches the signed-in origin, port and reverse-proxy path, then gives only
the validated ID to the existing authenticated original-context loader. The
link itself is never fetched, and no team/channel is joined on behalf of the
user. Missing/deleted or unauthorized messages leave the current conversation
intact. The team slug in the link does not supply authority: server-side post,
channel and joined-room checks determine the actual context. The window
anchors the exact target using the same path as search and mentions.
This is the navigation baseline, not macOS protocol registration or
notification delivery.

### Native notification eligibility and activation foundation

Verified against the [Mattermost channel-notification settings guide](https://docs.mattermost.com/end-user-guide/preferences/manage-your-channel-specific-notifications),
its [v12.0.1 posted-event and eligibility source](https://github.com/mattermost/mattermost/blob/v12.0.1/server/channels/app/notification.go),
and [Apple's contextual permission guidance](https://developer.apple.com/documentation/UserNotifications/asking-permission-to-use-notifications).
The Mattermost client's broader channel/mention/thread modes are not yet parity
targets here. The first conservative scope is new top-level direct/group
messages, with opt-in off by default, no personal content in native alert copy,
and suppression for own posts, the focused room, mute/disabled desktop settings,
Do Not Disturb, malformed or stale events and short-window replays. Current
permission/preference responses are required; API errors do not issue a route.
The OS-facing identifier is random, one-shot and expires after 15 minutes;
it maps in memory to the exact authorized post. It isn't usable from another
account or a new login, and navigation uses the same server-checked loader as
pasted links. No preview, workspace name, author or message ID is passed to the OS.

The macOS client connects this core to an alert-only UserNotifications delegate.
Workspace → Enable direct message alerts requests permission only on an explicit
click, and local consent resets on sign-out or restart. Before presenting, the
main thread rechecks the current session and focused conversation. On sign-out
or disable, pending/delivered alerts for this app bundle are cleared; a stale
completion removes its own request again. The default notification action
uses the in-memory key and existing controller route. A cold launch never
uses old account/post metadata. The package does not include an APNs client,
background daemon, sound, badge, or message preview.

Verification: the signed Apple Silicon scratch bundle used a distinct
notification identity and only the local fixture account. The app remained
off by default; the native API returned a negative permission result, which
the UI reported, then the driver signed out. The separate allow run awaited a
permission decision; accessibility inspection of that disposable bundle was
not approved, so the run timed out. The allowed, denied, focused, and
late-delivery paths were exercised with an in-process mock; the production
Mattermost account or macOS notification settings were not accessed or changed.
Actual OS delivery/click still needs an isolated allow run.

### Policy-aware macOS alerts

In a packaged session, **Workspace → Notifications** offers local alert consent,
message previews, sound, Dock bounce and the Dock unread count. Each starts off
at sign-in. The OS permission request follows an explicit click. Alert delivery
uses UserNotifications and the macOS settings for this app. Optional Dock
bounce uses AppKit independently of Focus. The sound toggle permits the
system default sound when the current channel and user settings allow it.
The Dock unread count aggregates Mattermost's team and direct-conversation
buckets for the signed-in account, using the effective collapsed-thread mode.
[Apple notification authorization](https://developer.apple.com/documentation/usernotifications/asking-permission-to-use-notifications) · [Mattermost unread aggregation](https://github.com/mattermost/mattermost/blob/v12.0.1/server/channels/app/team.go#L2006-L2066)

Alert eligibility checks current membership, the active channel, user/channel
notification preferences and user status. Mattermost computes mention and
keyword recipients and which followed-thread users qualify for desktop
alerts. Local checks suppress own, stale, replayed, silent and muted posts
and alerts for the currently visible destination. The group DM recipient
list includes implicit mentions for all members, so a group configured
explicitly for mentions only is suppressed until explicit mention matching
is available. Special post types and executable web notification hooks are
outside this implementation.
[Mattermost posted events](https://github.com/mattermost/mattermost/blob/v12.0.1/server/channels/app/notification.go#L706-L747) · [Mattermost Web policy](https://github.com/mattermost/mattermost/blob/v12.0.1/webapp/channels/src/actions/notification_actions.tsx#L249-L420)

Generic copy is the default. An opt-in preview gives macOS at most 160 plain
text characters from the authenticated post read. Native requests carry a
random key. On an ordinary click, the app consumes that key once, advances
navigation intent and uses the same membership-checked exact-message route
as pasted links. Logout, access changes, opt-out and observed OS permission
revocation clear pending and delivered alerts. A running instance also
expires notifications after 15 minutes. A cold instance discards old
notifications and their keys. Multi-account delivery, offline delivery and
additional banner actions remain open.

On Linux x86_64 the notification mocks passed at
a258a119db28b8932cf977302fa40847e65b997e. The two notification contracts at
fb4287570d7fe8d599c60e9decb28715636ee76c passed on independent disposable
fixtures: stock Mattermost 12.0.1 build 39742891057 and custom Mattermost
12.0.1 build dev. Synthetic accounts created messages, changed channel
desktop settings, set DND, followed a thread and removed private-channel
membership. The member received eligible DM, mention, keyword, reply and
channel events, opened the exact reply and received an access error after
membership was removed. The unread aggregate increased with private-channel
activity and with a DM, then cleared the DM contribution after a read.
Tests ran on the app's authenticated REST and WebSocket clients without an
app package.

The combined workspace at 3e8619d passed 81 default tests on Linux
with the channel-directory keyboard test excluded. The notification
mocks passed. In the full run and by itself, the channel-directory
test at 680px submitted q after Tab and Shift+Tab where the harness
expected pq. The isolated baseline test at 586924c also failed, earlier
in the sequence, when the first search submitted an empty query instead
of p. Native keyboard focus in the notification settings remains open.

Native acceptance still needs a disposable signed app run to observe
allow and deny, revocation, audible delivery, Focus, occlusion, Dock changes
and click ordering relative to read receipts. The isolated Apple Silicon
type check compiled the UserNotifications and AppKit bridge without
launching it. The macOS acceptance driver passed Swift syntax checking.

### Apple Silicon notification settings with permission unchanged

On 13 December 2026 (Moscow), the archived `fa1fb51` Apple Silicon
package closed the Workspace menu without exposing Notifications after
AX press, pointer click or Return. The enclosing panel did not appear
in the native window. The same failure in headless Slint reached the
Notifications menu item and then found no Enable alerts action.
In `307cfbcf456d749a1844d6bec861fcb92f07c084`, the Workspace menu
shows notification controls inside the same popup. The new headless
regression opens that panel, invokes the consent callback once through
the control, and verifies that Done dismisses it. The Presenter mock
and 54 default app tests passed, with eight ignored.

A verified ad hoc ARM64 package from that commit had ZIP SHA-256
`65a9b271f98eab84f2a7f6ff87e6a899efffa2b548531862b4ec863cd1e86de9`.
The native run used macOS 27.0.1, a re-signed copy with executable
SHA-256 `7237ec9baa8c52c1b9fc4c0e6f20fbd47ec1288e024db6ef84de8851ab629fd2`,
a private bundle identity, local data and credential namespace, and two
synthetic members on stock loopback Mattermost Team 12.0.1 build 39742891057.
Return opened the controls and the pointer reopened them. Consent and
previews started off. A real incoming message appeared with the exact
text and server post ID once, and the UI still reported alerts off.

A separate read-only UserNotifications probe for the disposable bundle
identifier reported `notDetermined` and zero pending or delivered
requests before and after the run. The Enable alerts action was left
untouched. macOS requests authorization when the user chooses that action.
[Apple's UserNotifications authorization guidance](https://developer.apple.com/documentation/UserNotifications/asking-permission-to-use-notifications)
describes the permission boundary. The test window and local fixture
were removed.

The exact notification transport source is unchanged between the
baseline and fix. Two live `mm-client` contracts passed against the same
stock fixture. They exercised consent, mute, active-room suppression,
duplicate and own events, DND, unauthorized and reused route keys, the
exact followed reply, and rejection after membership revocation.
In the app, eligibility precedes scheduling. A failed scheduling
completion removes its route. A successful scheduling completion
acknowledges the request to UserNotifications. The actual banner and
click are separate observations. The owner must grant alerts once to an
isolated test identity before checking banner delivery and clicking
through to the exact reply with mute, active, duplicate and revocation
controls. Sound, Focus and release signing were outside this check.

### Reconnect when a permalink target disappears

The pinned [Mattermost post API](https://github.com/mattermost/mattermost/blob/v12.0.1/server/channels/api4/post.go)
treats reading a particular post and reading channel history as different
operations. A revoked channel and a deleted message can both make a saved
anchor unavailable; only the separate channel and current membership checks
authorize displaying fallback history. The controller drops a missing anchor
after one latest-page fetch and membership recheck. It retains the open thread
when its root is still available, and never resends a draft or treats an HTTP
transport failure as an authorization result. An obsolete navigation epoch
still cannot install a response. This uses the existing bounded WebSocket
backoff and REST snapshot refresh rather than adding retry loops at a second
layer, consistent with [AWS's retry guidance](https://docs.aws.amazon.com/wellarchitected/latest/framework/rel_mitigate_interaction_failure_limit_retries.html).

This is limited to the surviving view's latest page and open thread. It is not
a guarantee of complete multi-channel event replay while offline, delivery of
offline notifications, or retaining the exact position of a post deleted on
the server.

### Clean installation, failed upgrade and rollback

Tested on the Apple Silicon Mac and mise 2026.12.6 using locally built
test-only labels 0.3.901 (source `1c98c9c`) and 0.3.902 (source `0ca876d`).
Both ZIPs passed SHA-256 checks, archive integrity, strict signature
verification, architecture and bundle checks. The isolated file-backed mise
install rejected an altered 0.3.902 archive and left the exact 0.3.901
selection and executable digest unchanged. It installed the authentic
candidate in a separate version directory and successfully reselected 0.3.901.
[Workflow and reproduction](../e2e/README.md#mise-install-update-and-rollback).

The signed, differently identified test copies from those installed paths
launched at 0.3.901, 0.3.902 and 0.3.901 on rollback. The app persisted the
same synthetic unsent draft in a temporary home across all phases and the
peer never received it. The two test builds used a separately named test
Keychain item, removed between launches so neither build requested access
to the previous executable's secret. OS Keychain resume across versions,
actual hosted GitHub asset selection, Developer ID/notarization, and updating
a production install were not tested.

### Workspace sign-in, MFA and browser SSO boundary

Postroom's supported native sign-ins are Mattermost username/password (with
a conditional six-digit authenticator challenge) and a personal access token
when the organization allows one. **Open workspace in browser** uses the same
address normalization as native login, keeps a configured subpath, rejects
embedded credentials/query/fragment and opens only HTTPS or fixture loopback
HTTP. It opens the configured website, not an OAuth request. Browser cookies
and OAuth responses are not imported into Postroom.

There are two distinct upstream flows. The [official desktop SSO guidance](https://docs.mattermost.com/deployment-guide/desktop/desktop-custom-dictionaries)
describes returning to the desktop with a `mattermost://` link; the pinned
[v12.0.1 web OAuth handler](https://github.com/mattermost/mattermost/blob/v12.0.1/server/channels/web/oauth.go)
and [desktop token API](https://github.com/mattermost/mattermost/blob/v12.0.1/server/channels/api4/user.go)
show the server-specific desktop handoff. The earlier Swift client instead
implements the [Mattermost public API OAuth flow](https://docs.mattermost.com/developers/integrate/apps/authentication/oauth2):
preconfigured client ID or Dynamic Client Registration, browser authorization,
fixed loopback callback, state and PKCE S256, then access-token exchange. That
flow requires an approved client/redirect and is not the same as the official
desktop token exchange. A future native integration should retain an external
browser and validate state/PKCE and the authorized callback, as in
[RFC 8252](https://www.rfc-editor.org/rfc/rfc8252.html). Do not claim form
password/MFA or a browser window substitutes for provider SSO.

The disposable server's DCR route responded to invalid metadata, but its
authorization-server metadata returned 500 because the fixture Site URL is
unset, and no external identity provider was configured or tested. The older
Swift integration test could not build with this Mac's current Command Line
Tools (SwiftData macros unavailable); the Swift sources are comparison
evidence, not a fresh successful run. No OAuth registration, corporate realm
or OS handler was changed.

The packaged Postroom UI passed a loopback challenge, rejected code, “Start
over” with the password cleared, valid code and real synthetic workspace
authentication through the fixture. A test relay simulated the MFA responses;
it did not enroll an identity provider or any real user. Browser fallback
covered the deterministic address policy and an inline rejection when trying
to open a credential-bearing URL; no real browser login was opened. SSO-only
workspaces still need the official app/browser, or an explicitly permitted
personal access token.

The [enrolled TOTP fixture](../e2e/README.md#mattermost-verified-totp) enables
voluntary MFA on a new server and enrolls a synthetic user. On the isolated
Mattermost 12.0.1 fixture, the login API requested a code for a valid password,
rejected an incorrect code, and issued a session for a fresh valid code.
`users/me` confirmed the enrolled synthetic identity before logout.

The updated Linux x86-64 build ran in a disposable Debian 12 X11 session
with AccessKit/AT-SPI and a private D-Bus session. A native keyboard run
confirmed focus on the verification field, the error and restored focus
after rejection, and Escape returning to a focused empty password field.
In the next attempt, a wrong code followed by a fresh valid code opened the
authenticated workspace without asking for the password again. Sign out
returned to the sign-in form. The offline locked Rust workspace suite passed
63 tests with 13 ignored, including checks for terminal and retryable TOTP
errors, stale attempts and the Slint form's keyboard flow. The native macOS
driver's enrolled-fixture mode was type-checked. An end-to-end run of the
updated macOS bundle remains open.

For a future Postroom SSO test, use an administrator-approved **public** client
and a disposable provider-backed workspace first. Prefer pre-registration to
requiring anonymous Dynamic Client Registration. Keep the callback separate
from the official application's `mattermost://` association and verify which
registered redirects the target server accepts. Test user cancellation, wrong
state/code, token expiry, and sign-out before making a compatibility claim.

### Long mixed-height timeline and stable reading anchor

On Apple M5 / macOS 27.0.1, the packaged client ran against two synthetic
channels with 120 mixed-height messages apiece on the same disposable
Mattermost workspace. The Accessibility driver samples from a room activation
to a visible marker in that room at 15 ms intervals. In one matched
before/after launch using the same fixture, first dense entry was 159/161 ms;
eight warm alternations had medians 125/130 ms (ranges 106–249 / 101–413 ms).
Other baseline launches produced occasional larger outliers, including 774 ms.
These are small end-to-end samples including the fixture route and observer,
not evidence that one build is faster or slower.

The baseline reproduced a user-facing position error after a scrollbar jump:
visible marker `PERF COAST 108` was replaced by `PERF COAST 104` when
returning to the same room with no new message. The fixed bundle retained
108 at **0 pt measured displacement** when returning and when a peer append
rolled the page. The test separately found that peer post at the live end.
The fix takes measurements after the virtualized
[Slint ListView](https://docs.slint.dev/latest/docs/slint/reference/std-widgets/views/listview/)
has applied the estimated jump, then adjusts on a later tick with at most
four passes. It retains a stable post rather than a guessed index or pixel
scroll offset across mixed heights. This follows the orientation principle
in [Apple's scroll-view guidance](https://developer.apple.com/design/human-interface-guidelines/scroll-views).
It does not change page size, message search or notification behavior.

The pinned server test also returned **60 of 121** messages for Postroom's
latest-page size. Loading older pages through ordinary scrolling remains a
separate gap. Implement cursor-based `before` pagination only with bounded
loaded history, deduplication, deletion/membership handling and an anchor
invariant at every prepend. No full-history or cross-client performance
claim follows from this scenario. [Reproduce](../e2e/README.md#long-mixed-height-conversations).

### Load earlier channel history

The native History control requests the pinned server's
[`/api/v4/channels/{id}/posts?before=<id>` cursor](https://github.com/mattermost/mattermost/blob/v12.0.1/api/v4/source/posts.yaml#L675-L765)
with the same collapsed-thread semantics as the live page. It retains at most
180 posts for the active channel. The request is canceled and its result
cannot commit after the channel or selection changes. Cursor overlap,
duplicates, rows belonging elsewhere, and rows that are not earlier than
the cursor are rejected. A short or non-advancing page ends the cursor loop;
a transient failure leaves the current timeline untouched and exposes Retry.
The expanded window is reloaded authoritatively instead of retaining an
indefinite stale prefix. Membership is checked again before returning
historical posts, even when the public channel API could otherwise read them.
Search remains the route outside the bounded window.

Verified independently on the same disposable Mattermost server with 132
mixed posts: latest 60, exclusive older 60 and final short page, no duplicate
IDs, and the combined chronological result matches the 180-row authorized
window request. Standalone fault injection returned 503 on the first older
request and delayed the second. Locked workspace tests and the signed
Apple Silicon package verification passed.

The packaged **UI** test for Retry, a late response during a room switch,
pixel anchor preservation under a concurrent peer append and reaching the
beginning is implemented, but the shared Mac's SecurityAgent held foreground
even with a separate scratch credential service and HOME. The driver stopped
without approving or interacting with that prompt. Do not treat exact
prepend Y, Retry presentation, deselection or live append handling as observed
package outcomes until that test passes on a disposable interactive profile.
The current Preview action opens a separate overlay (see below); no delayed
image is inserted into a timeline row. The combined prepend + live append +
image-arrival case in [the upstream regression class](https://github.com/mattermost/mattermost/pull/37007)
is not a native package result. An eventual inline image implementation should
test that exact combined case before claiming stable reading position.

### Followed-thread keyboard triage

The old pane required stepping through each row and its actions separately, and
Escape without an underlying open thread could do nothing. With Followed Threads
open, Up/Down from Close or a row action now focuses the nearest loaded unread
thread in that direction and scrolls it into view without wrapping. Enter on
Open Thread opens exactly that thread, without read acknowledgement; Tab reaches
its separate Mark read action. Escape closes the inbox. Reopening starts at Close,
not at a saved row, and arrows do not fetch unloaded pages.

This combines directional focus within the same group from
[Apple HIG](https://developer.apple.com/design/human-interface-guidelines/focus-and-selection.md),
arrow navigation in [Slack's unread view](https://slack.com/help/articles/201374536-Slack-keyboard-shortcuts)
and the separate unread-followed target in
[Zulip's reading guide](https://zulip.com/help/reading-conversations). They are
precedents for the interaction, not borrowed shortcuts outside the inbox.

Verified with real Slint component key events on the headless test backend (30
synthetic rows, including an offscreen target) and a checksum/signature-verified
Apple Silicon package build. This is not a packaged macOS input or VoiceOver
result: the host's existing system modal was not touched or tested through.

### Accepted send, lost response

The Slint controller stores the attempted draft and stable marker before the
POST. An ambiguous delivery leaves the record in place; checking delivery
reads history and never resubmits that attempt. An affected destination remains
blocked if no receipt is found (up to five pages of 60 per check); this does not
assert delivery failed. Discard is a separate explicit action, and a later
new send may duplicate a previously delivered message after discarding.

[Mattermost v12.0.1](https://github.com/mattermost/mattermost/blob/v12.0.1/server/channels/app/post.go#L115-L156)
deduplicates `pending_post_id` with a 30-second cache, not a durable promise
that resubmission is safe. Both native implementations preserve a second
marker in post props. The older Swift implementation walks back until its last
known post (or history ends); Slint bounds the read and neither requires nor
issues a replacement POST when a receipt is missing.

The offline controller regression uses a separate loopback HTTP fixture and a
temporary LocalState directory. The fixture saves exactly one synthetic reply
then closes without returning response bytes. After restart, one check sees no
visible receipt, a second sees the persisted post property (without the transient
pending ID); both are GETs. Matching acknowledgement releases the attempt but
the newer unsent draft remains in memory and on disk. Neither Keychain, a real
workspace, packaged UI input nor the Mattermost server process is used.

The UI now presents **Check delivery** while the outcome is unknown. It can
check with an empty composer. Checking is visibly pending and does not post
or modify editor text. Discard is a separate confirmation with a duplicate
warning and Cancel focused; it applies only to the particular attempt shown,
and cannot send a new message. The draft remains available after discarding.

[Apple HIG Feedback](https://developer.apple.com/design/human-interface-guidelines/feedback.md)
supports placing status feedback next to what it describes, and
[Alerts](https://developer.apple.com/design/human-interface-guidelines/alerts.md)
recommends explicit action labels. [Apple Messages](https://support.apple.com/en-us/118433)
offers retry on a known Not Delivered state. Postroom doesn't use that wording
for a lost response, because the existing message might already be posted.

Headless Slint: normal test covers compose keyboard input and Control-Return;
`SLINT_EMIT_DEBUG_INFO=1 cargo test --release --locked delivery_recovery_uses_check_action`
also locates the actual controls by accessibility label and exercises mouse
Check on an empty draft, Cancel focus, and attempt-specific discard. No macOS
window, VoiceOver, or production workspace was used.

### On-demand raster previews

Received attachments with PNG or JPEG MIME metadata have a native **Preview**
action. The preview uses only the authenticated same-installation
[`/api/v4/files/{id}/thumbnail` derivative](https://github.com/mattermost/mattermost/blob/v12.0.1/server/channels/api4/file.go),
never the original bytes, a public link, or post-body web content. The original
filename and Save action remain available. A missing or invalid thumbnail
shows a fallback explanation; oversized bodies, unsupported formats (including
SVG), and redirects are rejected. Responses are bounded at 2 MiB and decoded
rasters at 1024×1024. Only one preview and one decoder run at a time, with no
history cache or disk persistence. Closing or changing context cancels or
fences completion and releases displayed pixels.

[Mattermost's own delayed-image scroll regression](https://github.com/mattermost/mattermost/pull/37007)
illustrates why late attachment dimensions should not reflow the timeline.
The preview is an overlay with a fixed image box from loading through decoded
or failed state: no placeholder is inserted into the timeline. In the headless
Slint geometry test the same attachment Save control stayed at an identical
position when an 800×200 image arrived after a controlled 450 ms delay. Mouse,
Tab, Enter and Escape verified local focus and return. Reproduce via
`SLINT_EMIT_DEBUG_INFO=1 cargo test --release --locked delayed_preview_cannot_shift -- --ignored`.

Two accounts on the disposable loopback Mattermost instance separately verified
PNG upload, an authenticated peer receiving the smaller thumbnail, and byte-for-byte
saving of the original. The transport test also verifies streamed and declared
size limits and blocked redirects. JPEG and rejected raster sizes are decoder
unit tests. A headless geometry pass is not live macOS/VoiceOver verification;
simultaneous late decode and native timeline catch-up were not exercised together.

## Latest integrated readiness

The executable under review is the Apple Silicon build from `3d59cbf`. The
following documentation, regression test and workflow changes do not change
that executable's sources. Results are not substitutes for the independent
desktop and enterprise checks listed below. The run passed 53 standard
workspace tests, all 10 opt-in `mm-client` tests against the disposable custom
Mattermost 12.0.1 development build, and both debug-enabled headless
component checks. The OS credential-store test was not run.

| Area | Evidence for this tree | Still required |
| --- | --- | --- |
| Apple Silicon artifact | Fresh source export, separate Cargo target, offline locked Rust 1.99.1 release build; ZIP, SHA-256, arm64 binary and strict ad-hoc bundle signature verified. | Run this exact package's native acceptance driver in an isolated interactive macOS profile. The earlier latest-UI attempt couldn't acquire foreground from SecurityAgent. Local ad-hoc checks are not Developer ID/notarization or Gatekeeper distribution evidence. |
| History and exact links | Disposable Mattermost 12.0.1: fresh seeded mixed history verifies cursor exclusivity, deduplication and final short page. Two accounts exercise a standard permalink to an exact reply/root and deny a private link to a nonmember. | Confirm packaged Retry, stale navigation during late older-page response, and exact anchor position after prepend plus a peer append. |
| Send and draft | Fresh offline tests include a controlled accepted POST with lost response, restart, read-only checks and the preserved newer draft. Debug-enabled Slint component events exercise Check delivery and separate discard confirmation. | Not a latest macOS input/assistive-technology run. |
| Attachments | Two live fixture accounts exercise authenticated thumbnail and original-byte save; deterministic Slint events from delayed overlay state verify equal underlying row position. Negative transport and format/size checks run offline. | Native window, Save dialog, VoiceOver, and delayed image plus live scroll interaction on the packaged build remain unverified. |
| Identity and OS features | Password with simulated MFA challenge and token sign-in have earlier isolated evidence. Native notification logic has mock and opt-in-negative evidence. | Native corporate SSO/browser callback is not implemented; use a disposable configured IdP before claiming support. Native notification permission allow, delivery and click are not certified. |
| Linux x86-64 | The unchanged current executable sources rebuilt on Debian 12 with 53 workspace tests passing and a real extracted-package X11 window visible. See the detailed Linux acceptance below. | The packaged X11 chooser passed a real GTK portal test; Wayland launch and limited interaction now pass on isolated compositors (below). Wayland file dialogs, GPU/hardware, native keyring, spoken assistive technology and a normal user desktop session remain unverified. |
| Windows | The package gate passed in Linux PowerShell against a synthetic x64 PE; see the Windows evidence below. Hosted Windows CI is configured but not observed. | Build and launch Postroom itself on Windows, verify the credential store and UI, and implement/test the native file chooser/Save dialogs before claiming attachment parity. |

The Postroom package workflow now runs Rust formatting and the debug-enabled
headless component checks on the macOS runner, after building the ordinary
archive. Its hosted run on this change has not been started or observed. The
separate Live Mattermost workflow targets the older Swift client; use the
synthetic Slint fixture tests documented here for current backend evidence.

### Desktop SSO server handoff: additive preflight

The independent [desktop SSO fixture](../e2e/README.md#desktop-sso-server-preflight-no-os-handler)
now covers an isolated stock Mattermost Team Edition 12.0.1 with a synthetic
GitLab-shaped OAuth provider. The earlier shared fixture's missing Site URL
does not prevent checking the upstream desktop protocol in a separate
configured project.

The pinned [OAuth web route](https://github.com/mattermost/mattermost/blob/v12.0.1/server/channels/web/oauth.go)
returned HTTP 400 for tampered state and for a callback without the earlier
browser correlation cookie. A successful provider callback returned HTTP 307
to the configured Mattermost `/login/desktop`, echoed the browser request's
client nonce and supplied a different server token. A client without the
browser cookies sent that server token to
[`POST /api/v4/users/login/desktop_token`](https://github.com/mattermost/mattermost/blob/v12.0.1/server/channels/api4/user.go).
The returned Token header authenticated `GET /api/v4/users/me` as the synthetic
user; sequential reuse of the desktop token and use of the bearer after logout
both returned 401. This tests server traffic, not client-side redirect UX,
credential persistence, timeout tolerance, or concurrency.

The official [Web component](https://github.com/mattermost/mattermost/blob/v12.0.1/webapp/channels/src/components/desktop_auth_token.tsx)
locally compares the client nonce before exchanging the server token and the
external browser uses the shared `mattermost://` scheme. The probe intercepted
the HTTP landing rather than handling this scheme. Postroom must not claim
that association from the official app. A separate preregistered public OAuth
client with its own callback and PKCE is a different, promising integration
path, not a drop-in replacement for the server token handoff or a certified
corporate SSO flow. A native SSO implementation still needs an explicit
callback design, tested provider compatibility, and application-level
cancel/error and secure session handling.

### Public OAuth + PKCE does not currently solve the native callback

A separate `slint-client/e2e/sso/run public` run on stock Mattermost 12.0.1
verified the [public client authorization-code path](https://docs.mattermost.com/developers/integrate/apps/authentication/oauth2)
without using a shared `mattermost://` registration. An administrator of the
fresh fixture preregistered the precise loopback URI of a test receiver, with
Dynamic Client Registration disabled. Discovery advertised the expected
configured issuer and same-installation authorization and token endpoints.
A synthetic provider authenticated the browser, Mattermost issued the code,
and the local receiver and S256 exchange yielded a bearer that read the
expected synthetic account. The server rejected missing or plain PKCE,
incorrect/missing verifier, a different token-exchange redirect, and
sequential reuse of the authorization code. The test receiver separately
rejected mismatched state and supplied issuer, cancelled or timed-out
receiver state, and callback replay. The server-side
[ten-minute authorization-code lifetime](https://github.com/mattermost/mattermost/blob/v12.0.1/server/public/model/authorize.go)
is source evidence only, not a wall-clock test.

**Compatibility blocker:** The [pinned redirect matching](https://github.com/mattermost/mattermost/blob/v12.0.1/server/public/model/oauth.go#L174-L176)
requires the complete registered URI, including its port; the live probe
confirmed it rejects a second otherwise identical loopback URI on another
port. The
[token exchange](https://github.com/mattermost/mattermost/blob/v12.0.1/server/channels/app/oauth.go#L348-L369)
also requires the exact redirect used to authorize. That differs from
[RFC 8252 §7.3](https://www.rfc-editor.org/rfc/rfc8252.html#section-7.3),
which requires authorization servers to allow any port for loopback IP
redirects, even though the server correctly enforced S256 as specified by
[RFC 7636](https://www.rfc-editor.org/rfc/rfc7636.html). The fixture can register
a freshly selected port because it owns the test server; a normal Postroom
user cannot assume `ManageOAuth` permission or register one on every login.
No fixed-port fallback, auto-registration, shared scheme takeover, or
Postroom authentication code was added. A production path needs a verified
upstream redirect policy or a separately approved and verified callback
design for the target deployment.


### Public client consent and session reuse

On 12 December 2026 both [SSO probes](../e2e/README.md#desktop-sso-server-preflight-no-os-handler)
passed at `ed782b24d874bffd60a2014bff1537e7a3836460`. Each ran with its own
[stock Team Edition 12.0.1 instance](../e2e/sso/compose.yaml) and synthetic
GitLab-shaped provider on loopback. The source comparison used
[v12.0.1](https://github.com/mattermost/mattermost/tree/987e57120dca630dadbcd2638064ab66a02bb81e).
Python 3.15.3 simulated browser requests. The optional [Rust probe](../crates/mm-client/examples/sso_fixture.rs)
was built offline with Rust 1.99.1 on macOS 27.0.1 arm64, SHA-256
`64edc142735c754e3aa4f52eb4141473c1d91574896f8b9141d671f885c79392`.
This exercise covered server behavior and the Rust transport. Native browser
interaction, packaged Postroom, external identity services and enterprise
policies remain open. Both projects, containers, networks and volumes were removed.

- **Desktop.** Wrong provider state and missing correlation cookie each returned
  HTTP 400 without a desktop token. The correlated callback and exchange
  succeeded as [above](#desktop-sso-server-handoff-additive-preflight), with 401
  on reuse and after logout. [Web's scheme selection](https://github.com/mattermost/mattermost/blob/v12.0.1/webapp/channels/src/components/desktop_auth_token.tsx#L83-L90)
  has no Postroom destination. No OS association was used.
- **Public OAuth.** The synthetic first user was administrator. It registered
  only the fixture's own public client, with trusted status and dynamic
  registration both off. The first authorization returned HTML. The probe
  simulated [Allow](https://github.com/mattermost/mattermost/blob/v12.0.1/webapp/channels/src/components/authorize/authorize.tsx#L61-L94)
  via authenticated JSON. The Python receiver rejected incorrect or duplicate
  state, wrong issuer and a simulated denial without state (400). Expired,
  cancelled and replayed callbacks returned 410. The server rejected a second
  loopback port, missing or plain PKCE, invalid or missing verifier, changed
  exchange URI and reused code. A correct S256 exchange required no client
  secret and returned a finite bearer without a refresh token.
- **Session.** The bearer authenticated the expected user. The Rust probe
  called `Client::resume`, read teams and received `LiveEvent::Connected`.
  `logout_current_login` refused the non-password credential locally. The
  fixture user's independent session list still showed one matching OAuth
  session. A new state and verifier with `prompt=consent` produced an immediate
  302, a new code and the **same** bearer and session ID. This matches the
  [authorization preference](https://github.com/mattermost/mattermost/blob/v12.0.1/server/channels/web/oauth.go#L205-L226)
  and [grant reuse](https://github.com/mattermost/mattermost/blob/v12.0.1/server/channels/app/oauth.go#L448-L481).
  Revoking this grant on local sign-out could affect another instance.

**Decision.** Keep D02.sso-return and E06.oauth partial at the server level.
[PKCE](https://docs.mattermost.com/developers/integrate/apps/authentication/oauth2)
binds redemption to an attempt. It cannot prove which application started
a new request with a public client ID. The server requires an exact port
([RFC 8252 §7.3](https://www.rfc-editor.org/rfc/rfc8252.html#section-7.3)
requires port flexibility), and silent reauthorization on a loopback address
lacks the client identity assurance recommended by
[RFC 8252 §8.6](https://www.rfc-editor.org/rfc/rfc8252.html#section-8.6).
The successful response also omitted `iss`. A multi-server client needs
[issuer identification or distinct redirect URIs](https://www.rfc-editor.org/rfc/rfc9700.html#section-4.4.2).
The next test needs an approved return that proves app ownership, such as
a platform-verified HTTPS link dedicated to Postroom with a distinct path
per issuer. Check it in a system browser alongside official Desktop before
connecting it to the login UI. No fixed-port fallback or automatic registration.

### SSO redirect registration boundary with DCR disabled

On 13 December 2026 (Moscow), the [same stock Mattermost 12.0.1 and
GitLab-shaped fixture](../e2e/sso/compose.yaml) ran from Postroom
`220a613dc14ff4ce1cc4d7ca7a527e547b58b4b8`. Synthetic browser requests
bootstrapped its first user. The fixture's standard configuration has
OAuth provider enabled and Dynamic Client Registration (DCR) disabled.
Its metadata returned HTTP 200 without a registration endpoint. DCR
returned HTTP 400 `unsupported_operation`. The administrator's ordinary
public-client registration also rejected a private-use URI with HTTP 400.

An ordinary public-client registration with an HTTPS callback on a
reserved `.invalid` hostname returned HTTP 201. The authorization
endpoint rejected the same URL with a changed path with HTTP 400 and
no redirect. The registered path reached HTTP 200 consent. The probe
stopped there, with no authorization response delivered to that hostname.
No domain or OS handler was provisioned. The fixture was removed.

The [official registration guide](https://docs.mattermost.com/developers/integrate/apps/authentication/oauth2)
lists HTTP and HTTPS for ordinary registration. The [12.0.1 validator](https://github.com/mattermost/mattermost/blob/v12.0.1/server/public/model/oauth.go)
allows private-use schemes only through DCR. Its full-string redirect
comparison also appears in the [12.1.1 stable tag](https://github.com/mattermost/mattermost/blob/v12.1.1/server/public/model/oauth.go)
and the [12.2.0 tag](https://github.com/mattermost/mattermost/blob/v12.2.0/server/public/model/oauth.go).
Those newer tags were inspected at source level. The loopback exact-port
result from the [previous fixture](#public-oauth--pkce-does-not-currently-solve-the-native-callback)
still conflicts with the variable-port requirement of
[RFC 8252 §7.3](https://www.rfc-editor.org/rfc/rfc8252.html#section-7.3)
and [RFC 9700 §4.1.3](https://www.rfc-editor.org/rfc/rfc9700.html#section-4.1.3).
[Official Desktop's browser landing](https://github.com/mattermost/mattermost/blob/v12.0.1/webapp/channels/src/components/desktop_auth_token.tsx)
selects Mattermost's own URI scheme.

Postroom's [sign-in action](../src/main.rs#L406) opens the workspace in
the browser and handles URL errors. The application has no SSO return path.
The HTTPS registration result establishes server acceptance of a URL.
A platform-verified HTTPS return would require a domain controlled by
Postroom, verified app association and approved public-client registration
for the target server. Alternatively, the upstream loopback path needs a
verified server policy that supports an ephemeral port. Enabling anonymous
DCR or sharing Desktop's scheme changes the approved deployment and
callback assumptions. The live probe exercised registration and consent
routing only. The earlier wrong-state, replay and API session results
remain separate [fixture and transport evidence](#public-client-consent-and-session-reuse).
D02.sso-return and E06.oauth retain partial server coverage.

### Current Linux x86-64 archive and X11 startup

A clean export of `4fdb63b` was built with Rust 1.99.1
(`x86_64-unknown-linux-gnu`) in a three-CPU, 5 GiB Debian 12 (Bookworm)
Linux/amd64 container on an Apple Silicon host. The locked workspace suite
passed 53 tests; 12 fixture/credential/debug tests were not selected.
The separate locked/offline release build packaged a genuine x86-64 Linux
ELF. Archive SHA-256, extracted arch/runtime links and distributed licenses
passed the Linux packaging script. Tested libc was glibc 2.36; this does not
establish compatibility with earlier distributions. Rust's
[Tier 1 target baseline](https://doc.rust-lang.org/rustc/platform-support.html)
is not this application's package compatibility promise.

A separate Debian 12 slim Linux/amd64 runtime, with no network, read-only
root, dropped capabilities and fresh temporary HOME/XDG directories, verified
the hash and opened the extracted app in Xvfb. X11 reported the named
`Postroom` window as `IsViewable`; a corrupted input was rejected before
extraction. This follows the [Slint Winit documentation](https://docs.slint.dev/latest/docs/slint/guide/backends-and-renderers/backend_winit/)
for X11 runtime libraries and explicitly uses the software renderer for the
fixture. It does not test GPU, Wayland, bare-metal Linux, real authentication,
keyring access, native attachment chooser/Save or system accessibility.

The [package workflow](../../.github/workflows/slint.yml) now includes a
Linux x86-64 job with the tested Debian builder, the locked suite,
archive verification and [extracted X11 smoke](../e2e/README.md#linux-x86-64-packaged-startup)
before upload. The workflow passed local actionlint; no hosted job or release
has been triggered. Windows evidence is unchanged.

### Windows x64 archive gate (PowerShell exercised, native runtime pending)

The [Windows runner reference](https://docs.github.com/en/actions/reference/runners/github-hosted-runners)
lists `windows-2025` as x64. Its
[image inventory](https://github.com/actions/runner-images/blob/main/images/windows/Windows2025-Readme.md)
includes Visual Studio C++ components and Windows SDKs. Rust's
[`x86_64-pc-windows-msvc` target](https://doc.rust-lang.org/stable/rustc/platform-support/windows-msvc.html)
uses the MSVC toolchain; [Slint Winit](https://docs.slint.dev/latest/docs/slint/guide/backends-and-renderers/backend_winit.md)
supports Windows. These are prerequisites, not evidence that this revision
built or ran on Windows.

The strengthened verification ran in the existing isolated Linux/amd64
PowerShell 7.4.6 container with networking disabled. It used actual Cargo
1.99.1 metadata and a small, real x64 GUI [PE32+](https://learn.microsoft.com/en-us/windows/win32/debug/pe-format) control binary made with clang
and the existing Rust LLD linker, **not a Windows build of Postroom**. The
packager/verifier accepted the Cargo-versioned archive, found exactly the
expected Postroom root and three payload files, recomputed SHA-256 and
matched both licenses and the executable to their original bytes.
`Expand-Archive` independently confirmed the root and files. The gate
rejected wrong version, bad checksum, nested root, extra payload,
substituted executable or license (even with a recomputed checksum), wrong PE
machine and truncated PE. Scoped cleanup now also removes the hidden
staging folder under Unix PowerShell; no staged files remained after the
positive or rejected package runs.

The existing Windows CI job now runs this validation as part of packaging
before artifact upload. A hosted run and the exact native Windows x64
build, launch, GUI/credential store and distribution trust checks remain
unobserved. No Windows VM or compatibility layer was installed, no synthetic
PE was executed, and the product executable was not changed.

### Attachment Save never replaces an existing destination

A loopback regression reproduced the old Save race with a disposable file:
the path was empty when chosen, another writer created it before the download
started, and the old client replaced that writer's bytes. Save now rejects a
known existing path before issuing a download and always commits the staged
file with no-clobber semantics. If a destination appears while the bytes are
streaming, the commit fails, the existing file stays untouched, and the
temporary sibling is cleaned up. A distinct free path saves the complete file.

This intentionally does not implement overwriting. Even if a native Save
dialog offers its own Replace prompt, Postroom asks for a different name or
location rather than assuming a path authorizes replacement. A future
explicit replacement action would need to tie confirmation to the actual
destination and reject a changed target. The dialog callbacks are unchanged:
Cancel returns no path and sends no download command. No native dialog was
opened for this check. The test suite uses throwaway loopback transfers and
temporary files; its interrupted and redirected transfers still do not
publish any partial destination.

### Linux X11 attachment dialogs

Postroom uses the [XDG FileChooser portal](https://flatpak.github.io/xdg-desktop-portal/docs/doc-org.freedesktop.portal.FileChooser.html)
directly over its existing zbus dependency. It requests a modal **OpenFile**
or **SaveFile**, with the Winit X11 window as parent, and accepts a single
local file URI. The selector registers for the predicted
[Request response](https://flatpak.github.io/xdg-desktop-portal/docs/doc-org.freedesktop.portal.Request.html)
before calling the portal; it checks the returned handle. Cancel is distinct
from portal/permission or malformed response failure. There is no alternate
external executable, GTK package dependency in Postroom, or fallback to a
custom picker. The native macOS implementation and Windows limitation are
unchanged.

The chooser is asynchronous. A pending request blocks re-entry and new
automatic read samples for its duration. Application logout immediately
invalidates a result; a new navigation intent or selection revision (even
A→B→A) invalidates the previous route, and Save checks the attachment still
belongs to the visible conversation before it dispatches. The existing
download engine still never overwrites or publishes partial data.

A Debian 12 Linux/amd64 build passed 58 ordinary workspace tests, including
local-path validation, invalidated chooser/route gating and the existing
no-clobber tests. A separate private-session D-Bus test passed with a mock
portal sending its response before its method reply; it checked X11
parent, OpenFile, sanitized SaveFile title hint, a selected Save path, and
Cancel. The new package passed extraction and an isolated Xvfb startup
check. The macOS workspace also passed its 55 ordinary tests. CI runs the
D-Bus contract before packaging; hosted CI is unobserved.

A separate Debian 12 amd64 runtime exercised the actual packaged executable
from `1d7edd7` (archive SHA-256
`4b54ed1db5bea1077c2469b4e40f198d0593577ebe39b9c7a9e5b3e8eabbe732`)
under Xvfb and Openbox. It used stock Debian XDG Desktop Portal 1.16.0-2
and GTK backend 1.14.1-1, a private D-Bus session and the separate stock
Mattermost test fixture. Both dialogs were modal and had the Postroom
window's XID as their transient parent. Selecting and sending a 26-byte
fixture file produced exactly one attachment visible from the synthetic
peer account; the peer's API download and the file saved via the actual
GTK dialog matched the source byte for byte. Clicking Save dialog Cancel
returned code 1; afterwards reopening and saving to a new name worked.

On the initial package, Escape closed the GTK Open dialog with response
code 2. GTK 1.14.1
[maps window dismissal to 2](https://github.com/flatpak/xdg-desktop-portal-gtk/blob/1.14.1/src/filechooser.c#L204-L230),
which the [portal protocol](https://flatpak.github.io/xdg-desktop-portal/docs/doc-org.freedesktop.portal.Request.html#org-freedesktop-portal-request-response)
distinguishes from explicit cancellation. Postroom did not attach anything,
but initially displayed a misleading “chooser is unavailable” message.
The adapter now treats this as a distinct non-success outcome, not Cancel
or proof of a broken portal. A neutral, temporary message says that
the chooser closed without a selection. It leaves independent errors and
connection state untouched. Only a success response with one validated
local path can dispatch an attachment transfer. The corrected Linux archive
(SHA-256 `016d3a8b3bf03fe80efcad7a14299438acad7bc429272c63839ef6d54e9411ba`)
passed 59 workspace tests plus the isolated D-Bus contract. A packaged GTK
replay in the same disposable setup observed code 2 on Escape and code 1
on Cancel, with the view unobstructed and able to reopen the picker.
The neutral overlay was present immediately after Escape, gone by six
seconds, and absent after Cancel. The peer saw no uploaded attachment.

This exercises a real GTK chooser, not a normal desktop installation or
assistive technology run. The isolated non-Flatpak session had no FUSE
document mount or system keyring. Wayland, Flatpak write grants, Windows
dialogs and native AT are unverified. See the
[reproduction steps](../e2e/README.md#linux-x11-packaged-gtk-chooser).

### Packaged Linux keyboard and accessibility

A trusted Debian 12 amd64 package (SHA-256
`90fc55bb46513a32bc16c3cbe4212c15abc1a3a98e0e13212657356e9b86bf3a`)
ran on isolated Xvfb/Openbox with the actual AccessKit-to-AT-SPI bridge.
Following [AccessKit's Linux inspector guidance](https://github.com/AccessKit/accesskit/blob/main/README-APPLICATION-DEVELOPERS.md#linux-1),
the test enabled AT-SPI only on the private guest session bus before launch.
Unlike a visual check or a toolkit-only test, the driver read actual
platform roles, name and keyboard focus as seen by AT-SPI consumers.

The live baseline passed Search and Followed Threads focus/restore and
reached the channel composer, then failed: once a thread was open, both
composer attachment buttons reported the same accessible name. The
corrected package passed that exact walk, with **Attach file** in the
channel and **Attach file to reply** in the thread. The visible UI and key
bindings are unchanged; it uses Slint's existing
[accessible label](https://docs.slint.dev/latest/docs/slint/reference/common/#accessible-label)
mechanism. The 56 macOS headless workspace tests also passed.

[Apple's focus guidance](https://developer.apple.com/design/human-interface-guidelines/focus-and-selection/)
and the [WAI-ARIA modal dialog keyboard pattern](https://www.w3.org/WAI/ARIA/apg/patterns/dialog-modal/)
set the expectation for predictable forward/reverse containment, a visible
Close action, Escape and focus return. The baseline let Tab leave the
dimmed pane; the headless regression could actually type into the channel
draft behind Search. Search and Followed Threads now use a
[Slint PopupWindow](https://docs.slint.dev/latest/docs/slint/reference/window/popupwindow/)
for a separate toolkit focus tree, without maintaining per-control tab
lists. The visual scrim and pane layout, buttons, and model are retained.
The offline headless workspace passed 60 tests on Linux and 57 on macOS,
including draft isolation and the existing ordinary editor keyboard test.

A new packaged Debian amd64 build (SHA-256
`2adf39d1517d21f18cc3fe5162e04a6f34326beb35f6c8edf4d93a7f136bf389`)
passed the real X11 AT-SPI regression at default wide width and 700×670
(compact toolbar). In each pane, eight
Tab and eight Shift-Tab presses visited all expected controls without
touching underlying focus. Escape restored each opener; activating
Search's Close by keyboard also restored its opener. The compact Threads
pane returned to its Inbox opener, and normal composer controls remained
reachable afterwards. The
[fixture and driver](../e2e/README.md#linux-x11-at-spi-keyboard-acceptance)
do not test virtual-cursor isolation, spoken Orca output, macOS VoiceOver,
Windows UI Automation, Wayland, or a real user account.

### Packaged Linux Wayland session

The current package (same SHA-256 as the preceding focus check) ran on
Debian 12 amd64 **without `DISPLAY`, an X11 socket, or Xwayland**. In a
networkless, software-rendered Weston 10.0.1 kiosk session, the client
Wayland log showed Postroom's own `xdg_toplevel`, acknowledged configure,
and a real buffer attached to the same Wayland surface. With the Wayland
socket deliberately absent, Winit failed to initialize rather than
falling back to X11. The standard Weston desktop shell crashed in this
headless fixture; the kiosk shell and a separate Sway compositor worked.
This does not attribute that compositor crash to Postroom.

On headless Sway 1.7/Pixman (non-root, Xwayland explicitly disabled), the
compositor listed Postroom as `xdg_shell` with no X11 window ID. Virtual
Wayland keyboard input signed into the disposable workspace. Search
opened via real AT-SPI and closed via Wayland Escape. **Attach file** and
**Save attachment** for a synthetic peer file both displayed the explicit
X11-only notice. The private bus received no `FileChooser.OpenFile` or
`FileChooser.SaveFile` call. The
[Wayland smoke instructions](../e2e/README.md#linux-wayland-packaged-startup)
separate this optional acceptance check from the existing Xvfb CI gate.

The [Slint Winit backend](https://docs.slint.dev/latest/docs/slint/guide/backends-and-renderers/backend_winit/)
can support both Linux window systems, but a window starting on Wayland
does not enable X11-only integrations. Per
[XDG Portal window identifiers](https://flatpak.github.io/xdg-desktop-portal/docs/window-identifiers.html),
a parented Wayland picker needs a real exported `xdg_foreign` handle
tied to the live surface. A Wayland pointer, XID or empty parent is not a
replacement for that scoped integration. Wayland GPU, compositor diversity,
keyring and portal-based attachments remain unverified or unsupported.

### Private channel access revoked while disconnected

The current packaged Linux amd64 artifact (SHA-256
`2adf39d1517d21f18cc3fe5162e04a6f34326beb35f6c8edf4d93a7f136bf389`)
passed this scenario in Debian 12 Xvfb with the GTK portal, AT-SPI,
Mattermost Team Edition 12.0.1, and the private loopback outage relay.
Before revocation the ordinary synthetic client got 200 for private
history, thread and file, opened that thread, and had an unsent reply in
its disposable draft store. While all of this client's relay sockets were
cut, the fixture administrator removed its membership. Direct requests
from that ordinary account then returned 403 for all three reads.

After reconnecting, the private room, root/reply, thread composer and
attachment action disappeared. The already-open GTK Save dialog returned
a successful selection (code 0, exact fresh destination URI on the private
bus), but no destination file was created. The unrelated room loaded and
rendered a fresh peer post. The removed account was still denied, and no
ordinary post by it appeared in the private room. The test does not assert
that locally retained drafts are wiped or that bytes saved previously
can be revoked. No production code change was needed for this case.
See the [reproduction](../e2e/README.md#private-channel-revocation-during-an-x11-disconnect).

## Personal channel favorites

On 12 December 2026, the F05.favorite checks ran on Linux x86_64 against source revision `e5c2126379866e6da57525cbef5a03a7b89fbdfa` (source archive SHA-256 `32d80544fe760b975d2847aeb0572ed39a8794b11c364a7995ef0a0ff5ba029d`). The Slint 1.19.1 headless test observed keyboard activation, pointer removal, a visible Favorites group, one channel row and an unchanged draft and selection. The controller test rejected a late result after revocation and excluded data from a different team or account. The transport test observed exactly one personal preference in the request and deduplication in server order on readback. [Slint test](../src/channel_directory.rs), [controller test](../src/controller_send_test.rs), [transport test](../crates/mm-client/tests/transport.rs).

The live test used a loopback-only stock Mattermost Team Edition 12.0.1 fixture (image digest `sha256:8ca1050cb8a2ec1ec0be5aff90ee40aa03e134f48443f7526b7b2b18872cf31b`) with password sign-in and MFA disabled. Two distinct sessions of the same ordinary member added and removed a private channel. The second session received the update event. Independent REST reads confirmed the order of favorites and categories, preservation of the channel's explicit custom-category assignment, and isolation from the other account and team. The write was refused after membership was removed. [Live test](../crates/mm-client/tests/favorites_live.rs), [fixture configuration](../../integration/compose.yaml).

The preference endpoint changes a channel's Favorites entry without replacing category lists. An explicit custom assignment can coexist with the Favorites entry on the server. Postroom displays the channel once, in Favorites. Stock Web 12.0.1 skips category invalidation for this preference's event because it lacks a team ID. A fresh category fetch sees the update. The preference endpoint also lacks an atomic membership precondition, so membership or a channel move in the interval between the membership check and the write remains a server-side race. A combined run through the native window and Web, compact layout and system accessibility checks, and packaged acceptance remain open. [Mattermost preference handler](https://github.com/mattermost/mattermost/blob/v12.0.1/server/channels/app/preference.go#L44), [category store](https://github.com/mattermost/mattermost/blob/v12.0.1/server/channels/store/sqlstore/channel_store_categories.go#L824), [Web event handler](https://github.com/mattermost/mattermost/blob/v12.0.1/webapp/channels/src/actions/websocket_actions.ts#L2163).

## Recovery of uploaded draft attachments

On 12 December 2026, the controller regression ran on Linux x86_64 with Rust 1.99.1 against synthetic HTTP responses for an ordinary signed-in account. Revision `7f9a14f374731042123cd69ef13d68a973b59ab3` accepted the upload and returned no attachment after reopening the same local store. At revision `a676b1104f5041b0f665ae728c2fd5a1938c3bf8` (source archive SHA-256 `c81a523a5ca0823c6922964407fb1dee8e57c44cb1aa89ee3a95a51612011f87`), `cargo test --locked --workspace` passed 92 tests with 24 ignored. The fixture saw only reads on recovery and one attachment-only POST after explicit confirmation. A 503 kept the ID on disk, produced no pending send, and allowed another check. The tests also exercised server, account, channel and thread isolation, wrong file metadata, deleted or already attached files, unavailable files, membership denied before or after the metadata read, and a late verification after editor removal or revocation. [Controller fixture](../src/controller_send_test.rs), [file contract fixture](../crates/mm-client/tests/files.rs), [local state](../crates/local-state/src/drafts.rs).

In Mattermost v12.0.1, the upload records the uploader and original channel. The uploader can still read file info after losing membership, subject to additional server policy. The post operation can change a file's channel when it binds the ID and can omit IDs it could not bind. Postroom checks membership, file identity, uploader, original channel, deletion and prior use, and confirms a reply's root in the same channel. It checks again before submitting a restored ID. The server can consume an upload between GET and POST, so a confirmed post missing an expected attachment is surfaced as such and is reconciled without another POST. [Upload initialization](https://github.com/mattermost/mattermost/blob/v12.0.1/server/channels/app/file.go#L769-L779), [file info handler](https://github.com/mattermost/mattermost/blob/v12.0.1/server/channels/api4/file.go#L841-L874), [file binding](https://github.com/mattermost/mattermost/blob/v12.0.1/server/channels/store/sqlstore/file_info_store.go#L405-L419), [post attachment handling](https://github.com/mattermost/mattermost/blob/v12.0.1/server/channels/app/post.go#L580-L597).

The private versioned ID records sit beside the existing drafts and outbox. Earlier binaries can still read those drafts and pending sends and do not display the new records. The run used a source archive with a mock server and produced no package. Live Postroom acceptance, native UI and package verification remain open.

## Current session logout on Mattermost 12.0.3

On 12 December 2026 the independent Linux x86_64 runner reported one passing
`logout_live` test using [mm-client](../crates/mm-client/src/lib.rs) from
`456258d646eb66b05913db6fb10bd83936def0de`. The external driver changed only
its expected server version from 12.0.1 to 12.0.3. The disposable loopback
fixture used a checksum-verified Mattermost Team Edition 12.0.3 archive
and PostgreSQL 17.12 without Docker. The runner stopped the fixture and
removed 4.5 GiB of temporary files.

| Operation for one synthetic member | Independent REST observation |
| --- | --- |
| Supply an existing session token through the token login path | One session. Retain its ID for comparison. |
| Sign in separately with a password | Two distinct sessions including the original. |
| Request logout on the supplied token | Client refuses. Both IDs remain. |
| Resume the password session with its known origin and sign out | One session remains with exactly the original ID. The closed token returns 401 on the user lookup and the supplied token returns 200. |

The same source previously passed seven filtered synthetic logout tests on
Linux with Rust 1.99.1. The runner reported 86 passed and 8 ignored in the
workspace run. These counts are separate from the live test. The supplied
credential was a synthetic login token. Actual PAT and OAuth issuance,
other server versions, native credential persistence, desktop UI and package
transitions remain unverified by this test. See the [planned Mac checks](macos-session-acceptance.md).

## Apple Silicon logout and profile rollback

On 12 December 2026, macOS 27.0.1 (26A434) arm64, the candidate was built
once from a Git archive using Rust 1.99.1, frozen dependencies, one job,
the unoptimized dev profile and stripped symbols. Packaging used the
[macOS script](../scripts/package-macos) with an ad hoc signature. Both
0.3.0-alpha.1 ZIPs passed the [verifier](../scripts/verify-macos). This
checks package integrity. Neither ZIP was launched against a personal profile.

| Artifact | A | B |
| --- | --- | --- |
| Git | `a1ecd1152cdab9f4b01383003083524691cc3804` | `456258d646eb66b05913db6fb10bd83936def0de` |
| ZIP SHA-256 | `77ea2eaad9613b24ce09d0be9fad1a891091c8f13e3f7eb8a16ba5acd841adf6` | `77d19329794f074a775c8b8243d032fa6a7434f226f9fa42d9131c994d83716f` |
| Packaged executable SHA-256 | `b788c2da0452f83ac6fc671cc11e2e42b769a0204e0bdeedab1d1754869abff0` | `4d620b0d6ad5c877dcc4f0f85c69e11af9b1c910905ac0a6748ca46d6a8b9b6e` |
| Isolated executable SHA-256 | `58ae7df092b8fbc6e6022f83a0c2e9c8a3beb4447929741b88b98edad7a6053d` | `31b87aa7ca343350ed3da00c2913c026c95bd010be28cffb2e8115ef7ed6b725` |

Native Accessibility actions targeted only the launched test PID. Both copies
used the real HOME with a private CFFIXED_USER_HOME, the same unique application
data namespace, test bundle ID and Keychain service, and the same private app
path. Each copy was re-signed after those substitutions. Each launch checked its
executable digest and signature. Independent REST reads used synthetic members
on loopback Mattermost Team Edition 12.0.1 build 39742891057, password login
without MFA. Session comparisons used IDs without reading Keychain secrets.

- **A → B → A, partial.** A saved a password session and distinct Cyrillic
  channel and thread drafts. B encountered a macOS Keychain access prompt for
  the test service. No permission was granted by the runner. B quit without
  demonstrating restoration. On rollback A reopened the same account without
  login, displayed both exact drafts and retained the same two session IDs.
  No draft was posted. Signing out on A removed the credential and account
  files while both server sessions remained. This reproduces the old behavior.
- **Fresh B, online.** A second member started with one independent session.
  Password login added one. Quit and relaunch restored the channel draft and
  the identical pair without another login. Sign out displayed “Server confirmed
  sign-out.” Only the original observer ID remained. The test item and account
  files were absent and the next launch showed the login form.
- **Fresh B, offline.** After another login, adding Town Square to Favorites
  and selecting Unread left one current row. Returning to All retained the draft.
  With the fixture server stopped, Sign out warned that the session might remain
  active. The item and account files were absent. Restarting the same database-backed
  fixture on its newly assigned loopback port confirmed both previous IDs remained.
  A further app launch showed the login form.
- **Limits.** The two builds have the same version. Installer updates, unmodified
  package interaction, cross-signature credential migration, legacy logout in B,
  attachment selection, TOTP, physical keyboard and IME, VoiceOver, delayed
  reconnect and private search revocation remain outside this result. The native
  file chooser opened but automation could not address the path field and cancelled.
  The test processes exited. The test item, profile, containers, network and
  database volume were removed. A pending system access dialog for the retired
  test item remained visible at cleanup. See the [acceptance plan](macos-session-acceptance.md).

## Enrolled TOTP retry on Apple Silicon

On 12 December 2026, Postroom `456258d646eb66b05913db6fb10bd83936def0de`
ran on macOS 27.0.1 arm64 using an isolated re-signed copy of ZIP SHA-256
`77d19329794f074a775c8b8243d032fa6a7434f226f9fa42d9131c994d83716f`.
The loopback fixture was stock Mattermost Team Edition 12.0.1 build 39742891057.
The server enrolled a synthetic user through its MFA API and confirmed
`mfa_active`. The password opened the native verification field and focused it.
An invalid code produced “Mattermost could not verify that code. Try a current
code.” The now-empty field regained focus and the independent session list
remained at one. A fresh code entered in the same challenge opened Town Square
and showed Connected. The session count rose to two and included the original
observer ID. This was a session-only login with isolated app data. The test
process, profile, fixture credentials and server resources were removed.


## Apple Silicon message search and exact thread navigation

On 12 December 2026, the macOS 27.0.1 arm64 native test passed using
Postroom `456258d646eb66b05913db6fb10bd83936def0de` from ZIP SHA-256
`77d19329794f074a775c8b8243d032fa6a7434f226f9fa42d9131c994d83716f`.
The ad hoc signed ZIP passed signature verification. The re-signed test
executable used unique app data, bundle and credential namespaces and had
SHA-256 `6beb75e086dba073a0a174e5f1aebccf6a7a510da6c5eda714b360eaf4d05af5`.
A temporary Swift AX driver adapted the
[existing native driver](../e2e/macos.swift). The test used a fresh loopback-only
stock Team Edition 12.0.1 build 39742891057 and two ordinary synthetic members.

With one channel open, a peer posted the target reply and a decoy in a
thread in another channel. The driver searched by message text, checked the
matching result, and invoked its Open original action. The native thread
opened in the correct channel with the original root, exact hit and distinct
reply visible. Earlier in the same run the synthetic different-origin
`other-workspace.invalid` URL was rejected inline. The original conversation
remained visible and Postroom remained foreground. The
[origin check](../crates/mm-client/src/reactions.rs)
rejects the other origin during parsing. The driver did not instrument
background browser processes.

The native sign-out returned to the login screen. The test process exited
and its app data, credentials file, temporary app and server resources
were removed. This covers the tested ZIP's macOS search and cross-channel
navigation and the different-origin rejection. It does not establish the
non-root install-prefix, revoked-membership or Inbox cases.


## Apple Silicon Inbox with two unread followed threads

On 12 December 2026, the macOS 27.0.1 arm64 run used Postroom
`456258d646eb66b05913db6fb10bd83936def0de` from ZIP SHA-256
`77d19329794f074a775c8b8243d032fa6a7434f226f9fa42d9131c994d83716f`.
The ZIP executable matched the recorded digest. The isolated ad hoc signed
copy used separate app data, bundle and credential namespaces. Its executable
SHA-256 was `d48e93765ed61026ba41c21c1d4fff69b573142cff26b3cbefa797cf2a20e649`.
No Postroom rebuild was needed.

The temporary Swift AX driver adapted the [native driver](../e2e/macos.swift)
at that revision. Two ordinary synthetic members used stock loopback
Mattermost Team Edition 12.0.1 build 39742891057. In one channel the second
member wrote similar checklist roots for the east group (A) and west group
(B). The first member followed both. After one new peer reply to each root,
a separate session of the first member read both counters via
`GET /api/v4/users/me/teams/{team_id}/threads/{root_id}`.

| Native action at 670 pt | Observed interface | REST unread replies A / B |
| --- | --- | --- |
| Inbox → Followed threads | Both rows exposed Mark read | 1 / 1 |
| Open A, close the thread, reopen Inbox | A's root and reply appeared, B's reply was absent, and both rows still exposed Mark read on return | 1 / 1 |
| Mark read on A | A's row remained, A's action disappeared and B retained Mark read | 0 / 1 |

Sign-out returned to login. The test instance exited and its profile,
credentials file, temporary copy, containers, database volume and network
were removed. This covers pointer activation, exact root selection and
independent receipts on this artifact. Paging, keyboard triage and newer
replies arriving during Mark read were outside this run.


## Apple Silicon Check delivery after a committed send

On 12 December 2026, the native macOS 27.0.1 arm64 run used Postroom
`456258d646eb66b05913db6fb10bd83936def0de` from ZIP SHA-256
`77d19329794f074a775c8b8243d032fa6a7434f226f9fa42d9131c994d83716f`.
The re-signed executable in the test copy had SHA-256
`cea2e438bd86dfd5b8bc956ba0329f3297ff0875d9438f15eb6ac1ba2d0365eb`
and used unique bundle, app data and credential namespaces. The fixture was
stock loopback Mattermost Team Edition 12.0.1 build 39742891057 with two
synthetic members. The existing [Swift AX driver](../e2e/macos.swift) was
adapted temporarily for the native workflow.

The client reached the fixture through a loopback relay. The relay passed the
first `POST /api/v4/posts` body to the real server, read its HTTP 201 response
headers, then closed the client connection without sending any response bytes.
The relay left other REST requests and WebSocket traffic available. Independent
server reads from the other member went directly to the fixture.

1. After Send, the app displayed the delivery-unconfirmed status and
   **Check delivery**. The peer read exactly one matching server post.
2. The author entered a different draft and clicked **Check delivery**. The
   relay recorded the recovery history GET (`per_page=60`) and just one POST
   for message creation over the entire run. Postroom restored **Send** and
   kept the newer text in the editor.
3. The peer read back the same single post ID. The newer draft was absent
   from the server history and stayed in the editor after switching channels.
   The final relay counts were one message POST and three target history GETs.

An initial run used the fixture's default channel for its GET counter. The
passing run used a fresh seeded conversation and its actual channel ID. The
test completed native sign-out and verified absence of the synthetic credential.
The profile, patched copy, relay, containers, database volume and network
were removed. This run confirms same-session recovery through the native
control. Recovery after app restart remains covered separately by the
[controller test evidence](#accepted-send-lost-response).


## Apple Silicon pending send recovery after relaunch

On 12 December 2026, macOS 27.0.1 arm64 ran Postroom
`456258d646eb66b05913db6fb10bd83936def0de` from ZIP SHA-256
`77d19329794f074a775c8b8243d032fa6a7434f226f9fa42d9131c994d83716f`.
The isolated re-signed executable SHA-256 was
`752bf80dab5f9e2cc9f9810f51a4f8d2a8232f215ea3661229f6bc53b0721f5a`.
The test used a private application home, unique credential namespace,
session-only password sign-in, and stock loopback Mattermost Team Edition
12.0.1 build 39742891057 with two synthetic members.

The app sent one message. A local relay received HTTP 201 from Mattermost
and closed the client connection without forwarding the response. The
native Check delivery button appeared. The driver entered a newer draft.
Its pre-quit assertion attempted to decode the pending record as plain
UTF-8, although the record has a binary header. The assertion timed out
and normal driver cleanup terminated the test process. A byte check
confirmed the newer draft was present. The peer's independent read recorded
the one posted ID. The relay had registered one POST and zero recovery GETs.

The relay resumed at the same origin with the existing counts. The app
relaunched once using the same profile and signed in to the same synthetic
account. It issued one recovery GET before any Check delivery action,
which matches `restore_attempts()` followed by `reconcile()` after sign-in
in the [controller](../src/controller.rs). The driver timed out waiting for
the manual button. Independent readback confirmed the same single server ID,
one total POST and one recovery GET. The destination record contained exactly
the newer draft bytes, with the pending send removed. The run did not
independently observe the draft in the editor after relaunch because the
driver waited for the manual button first. Same-session manual Check delivery
is covered by the preceding run. A native manual check after relaunch would
require holding back the receipt during the automatic recovery.

The test app, profile, relay, temporary files, containers, database volume and
network were removed. No personal credential was used.


## Apple Silicon private search after offline membership revocation

On 12 December 2026, the native test ran on macOS 27.0.1 arm64 with
Postroom `456258d646eb66b05913db6fb10bd83936def0de` from ZIP SHA-256
`77d19329794f074a775c8b8243d032fa6a7434f226f9fa42d9131c994d83716f`.
The isolated re-signed executable SHA-256 was
`9c2ca357d4890d99f2413246fd6095eb1f2b9f76a4391126ccb75ec91ba80ab2`.
The copy used a private application home, unique credential namespace and
session-only login. The loopback server was stock Team Edition 12.0.1 build
39742891057. A synthetic owner and an ordinary, initially authorized member
were used. The [native AX driver](../e2e/macos.swift) and
[loopback relay](../e2e/loopback_gate.py) were reused with temporary changes.

Before the outage, the member could open the private channel, render its
post, and find it in native Search. Independent reads of channel history
and the exact post returned 200. With the search result open, the relay
closed all sockets for the test client and Postroom showed Reconnecting.
The owner used the supported DELETE channel membership operation (200).
The same member then received 403 for history and the exact post. The owner
still received 200 for the post.

After reconnect, the private channel row, text and open search result were
absent. A fresh search for the same term displayed No matching messages.
The driver timed out waiting for the expected linked-message error text.
A focused follow-up from an authorized public channel, with the same account
still revoked, verified that submitting the old post permalink sent the
member's GET for that exact post and the relay received HTTP 403. The public
route remained visible and the private channel and text remained absent.
The driver found no matching user-visible access explanation in that
follow-up. A [focused notice check](#apple-silicon-feedback-for-a-revoked-message-link)
later verified the combined visible notification.

Only the test app and its private data, relay, fixture, containers, database
volume and network were removed. Persisted-data purge and in-flight save
were outside this run. The separate
[Linux in-flight Save check](#private-channel-access-revoked-while-disconnected)
retains its original scope.


## Apple Silicon feedback for a revoked message link

A focused check on 12 December 2026 used the same Postroom
`456258d646eb66b05913db6fb10bd83936def0de` Apple Silicon ZIP
(SHA-256 `77d19329794f074a775c8b8243d032fa6a7434f226f9fa42d9131c994d83716f`).
The isolated ad hoc test executable SHA-256 was
`49684a3fcbb213cf79bce7f279e03c0abf22fd14de1268b1f1f8ea7394a1bd7d`.
The isolated ordinary account was already removed from a private channel
on stock Mattermost Team Edition 12.0.1. An independent read confirmed 403
for the exact post. The driver opened its old same-server permalink from an
authorized public channel using the native link field and Open button.

The Accessibility element for the conversation notice contained both
“This message is no longer available to this account.” and the existing
session-only sign-in warning. The earlier exact-text predicate failed on
that same element. The notice aggregates these statuses in
[the controller snapshot](../src/controller.rs), and the native UI renders
the result in one element. The public conversation remained visible,
the private title and body were absent, and Postroom remained foreground.
The reconnect itself was not repeated. Existing application behavior was
confirmed without changing the executable sources. The copy, isolated profile,
credentials file, fixture containers, database volume and network were removed.


## Apple Silicon session revocation and two restored drafts

On 12 December 2026, the macOS 27.0.1 arm64 run used Postroom
`456258d646eb66b05913db6fb10bd83936def0de`, ZIP SHA-256
`77d19329794f074a775c8b8243d032fa6a7434f226f9fa42d9131c994d83716f`.
The isolated ad hoc test executable SHA-256 was
`ead4c68ae5c11d0f37e66bb84dc151551fb3a2049f4d704d84b3f6b42de77dfd`.
It ran with a private application home, unique bundle and credential
namespaces, and session-only sign-in on stock loopback Mattermost Team
Edition 12.0.1 build 39742891057. Two synthetic accounts participated.

The temporary [native AX driver](../e2e/macos.swift) entered different
drafts in the channel and a thread and waited for both records in the
private profile. A pre-existing observer session of the same ordinary
account listed its sessions before and after the native password login.
It used Mattermost's [targeted revoke API](https://github.com/mattermost/mattermost/blob/v12.0.1/server/channels/api4/user.go#L2604-L2647)
(`POST /api/v4/users/{user_id}/sessions/revoke` with the single new
`session_id`). The session list returned to its original single ID.
Postroom returned to the login screen on its own and displayed
“Your session expired. Sign in again to continue your saved drafts.”

After native password entry for the same user, the driver selected the
original channel and thread. It read back the two exact texts in their
respective editors. The observer and a fresh app session were present,
the revoked session ID was absent, and neither draft was posted. This
covers targeted loss of a server session in the running app and password
re-entry on the tested ZIP. Saved-credential prompts and password changes
were outside scope. The isolated app, profile, credentials file, containers,
database volume and network were removed.


## Apple Silicon compact Inbox keyboard navigation

On 12 December 2026, macOS 27.0.1 arm64 ran the packaged Postroom
`456258d646eb66b05913db6fb10bd83936def0de` from ZIP SHA-256
`77d19329794f074a775c8b8243d032fa6a7434f226f9fa42d9131c994d83716f`.
The re-signed isolated copy's executable SHA-256 was
`d31efbe3cf88c832321c7c1293a74bad4b312a9fdc49b89ee12719128b65dc9b`.
It used a private home and session-only password sign-in. An ordinary
synthetic member had two followed threads in the same conversation,
each with one unread reply on local stock Mattermost Team Edition 12.0.1
build 39742891057. The previous [pointer and receipt run](#apple-silicon-inbox-with-two-unread-followed-threads)
did not exercise these keys.

The temporary [native AX driver](../e2e/macos.swift) waited for an idle desktop
before launching, checked foreground ownership before delivering keys and
used a 670 pt window. It used native keys directed to the fixture PID and AX
to observe focus and activate the Followed threads menu item. Escape closed
the Followed Threads pane and restored focus to Inbox. After reopening,
Down moved from Close to the first unread row. Tab focused Mark read for
that row. Down moved to the other unread row, Up moved back, and Down returned
to the second. Enter opened the second root and its reply, with the other
reply absent. The navigation sequence took under one second in this run
and was not a latency benchmark.

The app copy, profile, scratch driver and fixture resources were removed.
VoiceOver, IME, paging and Mark read activation were outside this run.


## Apple Silicon active responsiveness pilot

On 12 December 2026, one isolated launch of Postroom
`456258d646eb66b05913db6fb10bd83936def0de` ran on a Mac17,3 with 16 GiB,
AC power, and macOS 27.0.1 (26A434). The original Apple Silicon ZIP
SHA-256 was `77d19329794f074a775c8b8243d032fa6a7434f226f9fa42d9131c994d83716f`
and the re-signed test executable SHA-256 was
`7dc6d95ff75d7ffaff83b3f4e436c2832dcf78ac62b2e01dc67ed5c83a2832e1`.
The test used stock loopback Mattermost Team Edition 12.0.1 build
39742891057 with synthetic accounts.

The [pilot schedule](../benchmarks/macos-active-pilot.md) ran 16 complete
20-second cycles instead of the planned 18 to cap the entire window slot
at six minutes, including sign-in and warmup. Active workload lasted
320 s. The time from launch request to last recorded observation was
340.512 s. The test copy exited before independent server readback. The
driver prepared the open-thread action through Followed Threads as the
root scrolled out of the channel, and used the previous reply as a witness.
It completed 32 channel switches, 16 thread opens and 16 closes.

| Measurement | Samples | Median | p95 | Maximum |
| --- | ---: | ---: | ---: | ---: |
| App tree physical footprint | 161 | 178.064 MiB | 179.314 MiB | 179.517 MiB |
| App root RSS | 33 | 130,848 KiB | 139,776 KiB | 139,840 KiB |
| Channel A, action to AX observation | 16 | 95.746 ms | 104.530 ms | 104.530 ms |
| Channel B, action to AX observation | 16 | 161.856 ms | 173.340 ms | 173.340 ms |
| Thread open, action to AX observation | 16 | 133.857 ms | 167.349 ms | 167.349 ms |
| Thread close, action to AX observation | 16 | 17.018 ms | 19.001 ms | 19.001 ms |

Mean app tree CPU was 33.454% of one core across 160 attributable
intervals and one observed process. The driver and server were outside
the sampled tree. AX calls can induce work in the app. Navigation times
are upper observation bounds from one launch, with zero action timeouts.
The bounds include AX polling and do not measure pixel presentation.

The peer made 160 sends with no HTTP errors and no skipped sends. A
separate server readback found 160 expected distinct IDs, including 64
thread replies, with no missing or duplicate markers. The AX observer
saw 63 markers within 1.5 s of dispatch. It timed out for 32/32 posts
in A, 49/64 in B, and 16/64 thread replies. For observed posts only,
p95 from server acknowledgement to AX visibility was 1,086.981 ms
in B (15 posts) and 1,076.117 ms in the thread (48 replies). The
timeouts restrict visibility conclusions and are separate from server
delivery. The run had no matched Desktop arm or long soak. Raw event
and resource traces, the summary and independent receipts were preserved
locally. The isolated copy, profile and fixture were removed.


### Audit of the active pilot AX timeouts

Replayed the preserved events and independent server receipts with
[audit_active_pilot.py](../benchmarks/audit_active_pilot.py).
All 160 observer markers mapped to distinct exact server post IDs. The
97 missing AX observations break down as follows.

| Peer dispatch offset in each 20 s cycle | UI phase | AX misses | Interpretation |
| --- | --- | ---: | --- |
| B +1 s | B before Inbox | 16 | No recorded route change, unresolved |
| B +3 s | Inbox preparation, then open docked thread | 8 | Context changes inside the window |
| Thread +5, +7, +9 s | Thread remains open | 0 | All 48 seen |
| Thread +11 s | Thread closes at +12 s | 16 | Observation continued after the reply pane was closed |
| B +13 s | B after closing the thread | 9 | Cycles 8–16 exceed the 30-post page after the original root |
| B +15 s | Switch to A at +16 s | 16 | Destination changed during observation. Nine also exceed the anchored page |
| A +17 s | A remains selected | 16 | No recorded route change, unresolved |
| A +19 s | Next cycle switches to B | 16 | 15 cross that switch. The final cycle has no switch |

The watcher scanned the entire AX window tree for exact text and used a
fixed deadline from dispatch. It lacked a destination and viewport predicate.
The 47 windows cut short by a channel switch or thread close cannot be used
as full-window live latency trials. Forty-five of those exact markers were
later seen by the next-cycle switch or open assertion. The eight successful
B +3 s observations all finished after thread-open dispatch, so even those
latencies mix two contexts. At 1180 pt the thread is docked, so opening it
does not itself hide B. The test cannot attribute those eight other misses
to the overlay alone.

The Followed Threads action sends OpenOriginal. In the pinned
[controller](../src/controller.rs), opening sets the original post as
`active_context`; closing the thread restarts the view without clearing
that context. A channel selection clears it. In fixed context the
[transport](../crates/mm-client/src/actions.rs) fetches the nearest 30 posts
after the root in collapsed-thread mode. The
[pinned server test](https://github.com/mattermost/mattermost/blob/v12.0.1/server/channels/api4/post_test.go#L4150-L4166)
confirms that an after page starts next to its anchor. Four ordinary posts
land in B per cycle. At B +13 s in cycles 8–16 the post is 31st or later.
Those nine misses arise from measuring a newest-message expectation in a
bounded historical view. The source and schedule establish the limitation.
Individual history responses were not captured in the pilot.

The 33 remaining misses have no recorded route change in their windows.
They remain candidates for a delay. Posted events drive channel and thread
invalidations in [the feed](../crates/mm-client/src/live.rs). The controller
marks the matching view dirty and refreshes on its one-second tick when no
conflicting job is running. Navigation and generation checks discard stale
responses before publishing. The [timeline](../ui/conversation.slint)
either follows the latest row or preserves a reading position and uses
virtualized delegates. None of the archived fields records the WebSocket
arrival, applied view generation, actual viewport, mount state or AX cache
freshness. The data cannot assign the remaining misses to any of those
causes or establish an end-to-end live-delivery regression.

**Discriminating check for a future slot.** Keep the existing exact ZIP in
one unanchored channel on its latest row. Use one distinct peer marker per
trial, and keep the same route and viewport available for the full 1.5 s
from dispatch. On the disposable loopback route, timestamp the posted event
and the first app history response containing the exact post ID. Scope the
observer to the correct timeline and use the post's stable accessibility
element identifier where exposed. Record frame intersection and timestamp
the first positive scoped AX probe. If necessary, inspect the painted row
within that same authorized test window. Treat an early route change as a
separate incomplete observation. This separates a late event/response from
timely data with a late or missing visible row, and a visible row missed by
AX. No native run was repeated for this audit.


### Fixed direct-conversation visibility diagnostic

On 12 December 2026 (Moscow), one fixed-DM run used the stored Apple Silicon
Postroom `456258d646eb66b05913db6fb10bd83936def0de` ZIP, SHA-256
`77d19329794f074a775c8b8243d032fa6a7434f226f9fa42d9131c994d83716f`.
The isolated re-signed executable SHA-256 was
`657272a798cac75d9071ec00865f11ccf69ea2ae82a87111cae2c5442bba5970`.
The app ran on macOS 27.0.1 arm64 with a private application home and
session-only login. Two synthetic accounts used stock loopback Mattermost
Team Edition 12.0.1 build 39742891057.

The setup attempt used the bare username for the direct-conversation row.
It stopped before sending any measured message. The measured attempt
used the native `@username` label. It opened the fresh DM at the bottom
with one seeded post and left it foreground without navigating or opening
a thread. The peer sent eight unique markers with at least three seconds
between trials. A loopback relay forwarded the WebSocket and HTTP streams
and recorded only the synthetic marker, post ID and time for the
`posted` event and the history response containing that ID. Both
observations used the same Mach clock as the peer and UI driver. HTTP
requests took separate connections through the relay. The driver checked
each marker in the AX tree with a frame intersecting the test window.
A capture of that window alone followed each AX success or timeout,
and local OCR independently checked for the exact marker. The capture
was sampled after AX, so its end time is an upper observation bound on
painted visibility and does not establish the first frame.

| Stage from peer POST dispatch | Count | Min / median / max (ms) |
| --- | ---: | ---: |
| Peer HTTP 201 | 8 | 43.88 / 72.50 / 393.11 |
| Relayed WebSocket posted | 8 | 40.67 / 58.31 / 382.75 |
| Relayed DM history contains post ID | 8 | 419.01 / 646.04 / 768.63 |
| AX marker inside test window | 8 | 458.12 / 693.62 / 925.76 |
| Completed window capture with OCR match | 8 | 590.37 / 807.41 / 1047.46 |

The median from WebSocket observation to history response was 598.23 ms.
The median from history response to AX observation was 62.99 ms. Independent
REST readback matched all eight IDs and found eight single instances.
There were no AX timeouts, OCR misses, duplicates or relay diagnostic
errors. The measured phase lasted 56 s, with one longer gap during
the first window capture and OCR setup. The diagnostic does not reproduce
the mixed-workload misses, assign a root cause to them or measure the
performance of an uninstrumented session. The test app closed and its
isolated profile, relay and fixture were removed. Raw receipts and window
captures were preserved locally.


### Exact draft in the native channel editor after outbox relaunch

On 12 December 2026 (Moscow), two launches on macOS 27.0.1 arm64 used
the saved Postroom `456258d646eb66b05913db6fb10bd83936def0de` ZIP
(SHA-256 `77d19329794f074a775c8b8243d032fa6a7434f226f9fa42d9131c994d83716f`).
The re-signed isolated executable SHA-256 was
`10ce5fab6b144b7cb5909ca8cd10151e1a76d5737d439c9544b33b6e5fb5363f`.
The app used a private profile, session-only password login and stock
loopback Mattermost Team Edition 12.0.1 build 39742891057. Both
launches shared the same loopback relay origin and test profile.

On the first launch the relay suppressed the accepted HTTP 201. Native
Check delivery appeared. The peer read one committed post. The author
entered a different text in the channel editor and the driver verified
that the persisted record held both the old send and the new draft.
The test copy exited before any delivery check (one message POST and
zero recovery GETs).

On the second launch the driver confirmed a new process, signed into
the same synthetic account and re-opened the original channel. AX
read the exact newer draft from the native editor and located the
old sent text in the timeline. The ordinary Send control returned
after the automatic recovery. The relay observed one message POST
and one recovery history GET across both launches. An independent
peer read found exactly one match at the original post ID and no
post with the newer draft text. This supplies the editor readback
missing from the [preceding relaunch run](#apple-silicon-pending-send-recovery-after-relaunch).
The isolated app, relay, profile, credentials file, and server
resources were removed. The original ZIP was preserved.


### Visibility after switching between two loaded channels

On 12 December 2026 (Moscow), the native test used Postroom
`456258d646eb66b05913db6fb10bd83936def0de` from ZIP SHA-256
`77d19329794f074a775c8b8243d032fa6a7434f226f9fa42d9131c994d83716f`.
The re-signed isolated executable SHA-256 was
`1421485150ff41e41b7fca02d87463970e2686bcf2fbdf4c43b660c82d2bb6a2`.
It ran on macOS 27.0.1 arm64 with a private profile, session-only login
and two synthetic members of stock loopback Mattermost Team Edition
12.0.1 build 39742891057.

The [pilot audit](#audit-of-the-active-pilot-ax-timeouts) found 16 unexplained
misses at B +1 s and 16 at A +17 s. The focused run reproduced the shared
transition, switching between the two 120-entry seeded channels and sending
a unique short marker one second later. The driver confirmed the intended
channel heading and the latest existing server marker inside the scoped
timeline before sending. It held the route unchanged and used a 1180 × 790 pt
window. Actual dispatch was 1.04–1.10 s after the native switch action.
This run omitted thread and Inbox interaction from the mixed pilot and used
shorter message bodies. It checked the visible prior tail rather than the
internal follow-latest flag.

Three B and three A observations used one Mach clock for the switch, peer
HTTP result, relayed posted event, first app history response containing the
same ID, and scoped AX. From peer dispatch, HTTP 201 arrived in 31–51 ms,
the WebSocket event in 28–45 ms and history in 161–976 ms. Independent
REST readback matched all six exact IDs with no duplicates. All six markers
were absent from the scoped AX window at 1.5 s. Independent OCR from only
the test window found none on the immediate captures (1.61–1.70 s from
dispatch) or the later captures (2.51–2.77 s). Direct image inspection of
one B capture confirmed it still showed the previous marker and no newer
row. The next switch back exposed the preceding marker in each of the four
cases with a subsequent same-channel visit in this run.

One follow-up B sample again received the WebSocket event and history well
before the AX deadline and had no matching visible text. A PID-targeted
wheel event failed to reveal the marker in three seconds. The driver did
not establish that the event moved the viewport to the new end, so this
control cannot distinguish an offscreen row from a stale applied/rendered
view. It does not establish a scroll defect. The six alternating
observations establish a visibility delay in this controlled workload.
They rule out slow arrival at the proxy and a miss limited to AX for those
samples. They do not assign a cause to all 33 pilot misses. A remaining
diagnostic boundary is the timestamped applied post model and its
relationship to the visible viewport on receipt.

Both native test processes closed. The app copy, profile, relay, fixture
and temporary build products were removed. Exact synthetic receipts,
time traces and test-window captures were retained locally.


### Live tail after a rolling history page

On 13 December 2026, the new headless Slint regression on Linux x86_64
with Rust 1.99.1 reproduced a timeline failure on
`c0bfb0656f8b3fea676830b1c38436b5f04c83ea`. The test passes two
channel selections and full 60-row snapshots through the real
[render and model update path](../src/main.rs). A live page removes its
oldest post and adds one at the end. The new ID is already at index 59
in the Slint model. Before the fix the timeline loses its bottom state,
even though it was at the latest row before the update.

The [timeline](../ui/conversation.slint) now watches the last post ID.
A rolling page can leave the model reference, row count and total height
unchanged, so those signals do not cover this update. A changed tail ID
schedules the existing scroll restore only while following the latest
row. The headless test on fix `b7582fcfbae05c6a76df3bf29fd3c7a813e725bc`
verified that the new row is mounted in the selected channel, the older
post stays mounted when the reader scrolls back, and the other channel
retains its own position. The Escape-to-thread-opener test also passed.
The full Cargo workspace passed 100 tests with 25 ignored. Both focused
headless cases ran separately with `SLINT_EMIT_DEBUG_INFO=1`.

The fixed source was tested in one isolated Linux build. The existing
native macOS ZIP still contains the original code, and this run did not
build or verify a macOS package with the fix. The headless regression
establishes a defect matching the native symptom and leaves exact
packaged macOS confirmation open. The temporary Linux build and async
records were removed after saving the three test logs.

### Apple Silicon package confirmation

On 13 December 2026 (Moscow), the local ad hoc preview built from
`fa1fb5126271e26a035720dfdfc9be3727dd7a27`, which contains `b7582fc`.
The archive passed the preview verifier and the executable was arm64.
ZIP SHA-256:
`3022a4c60eb0983173d6a501f9ec043d007fc64170a355c502c0bfbc4b7e91b2`.
The native run used a re-signed copy with a private bundle and credential
namespace, independent app data, and session-only login. Its executable
SHA-256 was
`0acd0d4b1ab99cda061df2069c029c4750399b50bab8bdfe9e71188368137f0e`.
The archives were kept unchanged. This was macOS 27.0.1 and stock loopback
Mattermost Team 12.0.1 build 39742891057, with two synthetic channel members.

The focused comparison used the same 1180 × 790 pt window, two channels
seeded with 120 mixed-height entries each, six alternating switches, and
a 1.5 s observation window. Peer dispatch occurred 1.048–1.095 s after
switching. With the prior tail visible at dispatch, all six new rows
appeared without reopening the channel, compared with 0/6 on `456258d`.
Scoped AX saw them in 140–942 ms and OCR confirmed the six window
captures taken 259–1080 ms after dispatch. Independent REST readback
matched the exact channel, ID and text for each marker with one copy.

The reading-position control used the native scrollbar to move from
`PERF COAST 120` to `PERF COAST 108`, with the previous live tail offscreen.
The next post reached app history at 787 ms and matched the exact ID
and text on the server. The older row remained at the same AX y-coordinate
(619.88 pt) and was visible in the window capture. The new tail did not
enter the viewport. Two setup attempts sent no control post because the
test driver had not first established the scrolled viewport.

This confirms the focused channel-switch regression and one scrolled
reading position on Apple Silicon. Overall mixed-pilot behavior, production
signing and other platforms were outside the run.

### Mixed native pilot on the corrected Apple Silicon preview

On 13 December 2026 (Moscow), the same verified arm64 ZIP from
`fa1fb5126271e26a035720dfdfc9be3727dd7a27` ran without a rebuild. Its
SHA-256 was `3022a4c60eb0983173d6a501f9ec043d007fc64170a355c502c0bfbc4b7e91b2`.
The re-signed copy with private state and credential namespaces had
executable SHA-256
`91c8c15e8048bd0cd43981649e66527acf4ff56f9459b5cc3cbaf4f6f0afb7cc`.
The Mac17,3 ran macOS 27.0.1 (26A434) on AC power with 16 GiB.
The stock loopback Mattermost Team 12.0.1 fixture used two synthetic
members, 120 seeded rows per channel and a followed thread with one seed
reply. The short root was placed at the end of B before warmup.

The same 20-second schedule as the [original pilot](#apple-silicon-active-responsiveness-pilot)
ran 16 cycles, 320 seconds of work and 339.944 seconds from launch
request to last measurement. There were 32 channel switches, 16 thread
opens and 16 closes, with no navigation timeouts, peer errors or skips.
Independent direct REST readback matched the exact author, destination,
body and ID for all 160 posts, including 64 thread replies. There were no
missing or duplicate server markers. The relay saw the exact IDs on WS.

Live-tail admission required the previous tail row to intersect the correct
timeline viewport and no observed route change during the 1.5-second window.
The driver correlated the marker with the mounted AX post row identifier
and its bounds. AX observes the mounted row and geometry. Direct internal
model state, the follow-latest flag and paint timing were unavailable.

| Context | Sent | Exact AX row in the viewport within 1.5 s |
| --- | ---: | ---: |
| Live tail in the intended view for the whole window | 81 | 81 |
| Window crossed a navigation action | 63 | 54 |
| B in fixed historical context without a navigation action | 16 | 7 |

All 18 misses occurred at B +13 or +15 after closing the followed thread,
in cycles 8–16. B +15 also crossed a channel switch. The live-tail group
had dispatch-to-AX median 496 ms, p95 549 ms and maximum 554 ms.
Acknowledgement-to-AX p95 was 471 ms. The relay saw the post ID in the
designated channel-history or thread response within 1.5 seconds for
77 of 81 live-tail observations. In the other four the exact AX row and
WS event were already present when a later designated response contained
the ID. The relay did not inspect every endpoint.

At the B +1 and A +17 schedule points, the previous pilot saw 0/32
markers by whole-window AX and the corrected run saw 32/32 by scoped AX.
At thread +5, +7 and +9 both pilots saw 48/48. Their observed
dispatch-to-AX p95 values were 1,163 ms in the original and 552 ms in the
corrected run. The original records have no per-post viewport witness.

| Active workload measurement | Original `456258d` | Corrected `fa1fb51` |
| --- | ---: | ---: |
| Physical footprint median / peak, MiB | 178.06 / 179.52 | 181.39 / 182.14 |
| Root RSS median / peak, MiB | 127.78 / 136.56 | 115.48 / 137.70 |
| App tree mean CPU, % of one core | 33.45 | 19.20 |

Each run sampled 161 footprint values, 160 CPU intervals and 33 RSS
values. The corrected run added a loopback relay with one HTTP request
per connection and scoped AX queries. Successful early observations also
reduce repeated AX polling. These single-run comparisons do not isolate
the patch's effect on CPU, memory or latency. No matched Desktop arm, long
soak or release threshold was tested. Both ZIPs and local measurement
records were preserved. The test window, profile, relay and fixture were
closed and removed.

### Apple Silicon draft compatibility across the notification panel change

On 13 December 2026 (Moscow), verified ARM64 previews A and B ran on
macOS 27.0.1 against the same disposable Mattermost Team 12.0.1 instance.

| Artifact | A | B |
| --- | --- | --- |
| Source | `fa1fb5126271e26a035720dfdfc9be3727dd7a27` | `307cfbcf456d749a1844d6bec861fcb92f07c084` |
| ZIP SHA-256 | `3022a4c60eb0983173d6a501f9ec043d007fc64170a355c502c0bfbc4b7e91b2` | `65a9b271f98eab84f2a7f6ff87e6a899efffa2b548531862b4ec863cd1e86de9` |
| Isolated executable SHA-256 | `65c45e8348ea75a92322a237ac5896687c296eefe8037bbad548d1a95a1cc44f` | `3674a2ac0bd7b1308d190ccbdb6cb85ea9842c8e835dcff306ac142f89691245` |

Both scratch copies used the same private app path, HOME, app-data
namespace and private bundle and credential identities. Each launch used
session-only password sign-in as the same synthetic account and checked
the expected workspace channels. The two source revisions share their
draft storage implementation. No format migration was expected or used.

| Phase | Observed in the app and on disk |
| --- | --- |
| A seed | Saved two distinct Cyrillic drafts in a channel and the editor of a specific thread. The on-disk snapshot matched the two exact texts. |
| A → B | Reopened the same channel and exact thread, restored both drafts, and edited each. The same two files held the updated texts and matched the new snapshot by SHA-256. |
| B → A | Reopened both editors and verified the two updated drafts. Both files remained byte-identical to the snapshot from B. |

Independent REST reads confirmed no draft was posted in any phase. The
launches verify profile data after manual replacement of the scratch
app. Automatic restoration of the selected screen, remembered session,
pending outbox, signed updater, Gatekeeper and notarization were outside
this check. Both original ZIPs were kept. The temporary profile,
snapshots and fixture were removed.

### Apple Silicon outbox recovery across two preview revisions

On 13 December 2026 (Moscow), macOS 27.0.1 ran `fa1fb51 → 57113d0 → fa1fb51`
from the saved ARM64 ZIPs, SHA-256
`3022a4c60eb0983173d6a501f9ec043d007fc64170a355c502c0bfbc4b7e91b2` and
`f3da0c0d72959d387171780aa7cb729a31c79989d02b75889f91530fc169a15e`.
The re-signed isolated executables had SHA-256
`bf74115c8edfe4b4d2d18156f3823d5b61593465819570921cf2b655599f93fd` and
`802eba37f8c2eed4dd12d611dd3879005b345338197761f38e809f0c4b31f2df`.
The copies shared a test profile and one stock loopback Mattermost
Team 12.0.1 fixture. Every launch used a session-only password login
to the same synthetic account.

- **Seed on `fa1fb51`.** The peer verified one committed post. The relay
  received 201 and withheld the response from Postroom. The app showed
  Check delivery. The destination file contained the exact pending send
  and a newer, distinct draft entered in the native editor.
- **Open `57113d0`.** Reconciliation issued one recovery history GET
  without a second POST. The exact committed row appeared in the native
  timeline and the newer draft was intact in the editor. The local record
  changed from pending to plain draft text at the same destination.
- **Return to `fa1fb51`.** The exact posted ID and draft were still
  visible. The destination file matched its post-recovery SHA-256 and
  no recovery GET or POST was added.

Direct server reads matched the same single post ID in all three phases.
An initial attempt to open the newer copy stopped before sign-in because
the driver had not confirmed window activation. The passing retry used
the existing pending entry and relay origin without a second submission.
This proves cross-preview recovery and readability of the reconciled
draft after returning to the older build. It leaves unresolved
new-to-old pending records, signed updating, and credential migration
outside the run. Both ZIPs were preserved. The test profile, relay, and
fixture were removed.

### Apple Silicon recovery when rolling back before reconciliation

On 13 December 2026 in Moscow, macOS 27.0.1 ARM64 ran the two
[preview ZIPs above](#apple-silicon-outbox-recovery-across-two-preview-revisions)
in the reverse direction. The newer source was
`57113d0ff16d7c072b558dc5c4f574a4ecb5716c` and the older source was
`fa1fb5126271e26a035720dfdfc9be3727dd7a27`. Their ZIP SHA-256 values
were respectively `f3da0c0d72959d387171780aa7cb729a31c79989d02b75889f91530fc169a15e`
and `3022a4c60eb0983173d6a501f9ec043d007fc64170a355c502c0bfbc4b7e91b2`.
Only scratch copies used a disposable bundle ID, isolated credential
service, temporary home and ad hoc signing. Executable SHA-256 values
after isolation were `003b8af7ad925e2b5264e6faba3471785725e6ddf66a3af32793b99f3956f528`
and `3f23361ca6717806b54e42c75fed22a17cd58a4667843bb051cf84a17891feab`.

All three checks below used session-only password sign-in, separate
synthetic channels and stock loopback Mattermost Team 12.0.1 build
39742891057. The client and peer used different accounts. The two
ordinary-member checks used separate profiles from the rollback run.

- The synthetic administrator sent once from the newer preview. The
  relay received HTTP 201 and closed the response. The editor showed
  **Check delivery**. On quit, one destination record contained the
  original pending body and a distinct, newer Cyrillic draft.
- The older preview opened that same profile first. One recovery history
  GET matched the committed post. The accessibility tree contained the
  exact server row ID and the editor held the newer draft. The destination
  file now held only its UTF-8 text. The peer saw one matching post with
  the expected channel and author across both launches. Total POST count
  was one.

This checks local outbox compatibility in both directions together with
the previous run. Neither preview needed a format migration. Signed
updates, credential migration and rollback across different schemas
remain open.

### Apple Silicon outage before delivery

The [isolated 57113d0 preview and fixture](#apple-silicon-recovery-when-rolling-back-before-reconciliation)
ran as the ordinary member. A loopback relay closed the first create-post
request before forwarding any of it. **Check delivery** issued one
recovery history GET. The confirmation focused **Cancel**. Return kept
the attempt. Reopening the confirmation showed the duplicate warning.
**Discard attempt** removed the attempt and restored **Send**. The
native editor still held the exact text at each of the four checkpoints,
and the peer found zero matching posts each time.

One subsequent explicit **Send** forwarded one create-post request.
The peer found exactly one matching post from the expected member in the
selected channel. Its ID appeared in the native timeline and the editor
cleared. The relay saw two client POST attempts including the blocked one.
This covers an uncertain outcome and explicit retry in the channel editor.
A definitive server rejection and thread retry were outside the run.

### Apple Silicon attachment-only draft after restart

The ordinary member used the same [57113d0 package and server](#apple-silicon-recovery-when-rolling-back-before-reconciliation)
in another disposable profile. The system file panel selected a unique
55-byte text fixture. Postroom uploaded it once. The editor displayed
the exact filename with no message text. The peer saw no file post.
After quit, the local attachment sidecar contained one server file ID.
The source file was moved out of the selected path before relaunch.

After signing in again, the original editor restored the filename with
no text. The adjacent channel had no such attachment. Returning to the
original channel restored it again. The relay observed metadata reads
for that same ID and no second upload. Only an explicit **Send** created
a post. The peer verified the channel, author, empty message, absent
thread root, one original file ID and byte-identical download with SHA-256
`ac1fc7333464594c4680603274fd2ab6a7e6df6f28d9c837310109fa5a66bb4f`.
The app showed the exact post ID and Save action. The sidecar was gone
after quit.

Earlier driver attempts stopped before choosing the file. A setup
assertion on the first relaunch incorrectly required the removed source
file. The corrected driver checked that path only during upload and
reused the same saved record. Thread restoration, denial after revocation
and a custom server remain outside this native result. All test copies,
profiles, relay processes, fixture containers, network and volume were
removed. Both original ZIPs still matched their checksums.

### Queued submissions and explicit reply retry

On 13 December 2026, two synthetic tests exercised the Rust controller,
loopback HTTP client and temporary per-account storage on Apple Silicon
macOS 27.0.1. The controller polls both UI commands and completed jobs.
An acknowledgement can be processed before a second submit from the
same editor frame.

- On `2590b3203bb2222bce2d3c2e853251d1539a572b`, the HTTP fixture
  received two create-post requests for one editor revision. The first
  acknowledgement cleared the body and retained the edit number. The
  queued submit restored the old body and reserved another attempt.
- On `d45effd1170dde1f7d980bbdaf253b255decfffb`, a submit with a
  conflicting body at the same revision or an older edit number
  produces no new job. The newer unsent draft remains intact on disk.
  Typing the identical text at a fresh revision still sends successfully.
  A separate scratch control with only the equal-revision guard failed
  the newer-edit check.
- In the reply test, the first interrupted POST yielded no stored reply.
  An empty history check kept the attempt. Discard preserved the text
  in the original thread. An explicit retry used a new attempt ID.
  A delayed discard targeting the previous ID left the second attempt
  intact. History then acknowledged the second attempt. Only the reply
  draft cleared. The independent channel draft survived in memory and
  on disk.

The [two regressions](../src/controller_send_test.rs) each passed five
additional runs. The offline Rust 1.99.1 controller harness passed all
34 included tests, including the 18 in the controller send module.
The harness used the production controller and transport with the
same 287 package identities and checksums as the workspace lock subset.
It supplied the data shape of the generated delivery state, extracted
the unchanged post mutation types and excluded the Slint-only UI test.
No real account, native credential store or GUI was involved. This
establishes the command ordering failure and its fix. Reproduction by
physical double-click and a package containing this fix remain open.
The native results above used the earlier preview.

Run the two regressions from the complete Slint workspace with

```sh
cargo test --locked --bin postroom -- queued_submit_cannot_resend dropped_reply_can_be_discarded
```

#### Stock server readback for queued submissions

A separate driver connected the same controller harness to a disposable
loopback Mattermost Team 12.0.1 build 39742891057 on macOS 27.0.1.
It submitted a unique body from an ordinary synthetic member in a
public channel, completed the successful response, then replayed the
same submit command with the same editor revision. A separate peer
read the channel after each step.

| Command sequence | Before, 2590b32 | After, d45effd |
| --- | --- | --- |
| First submit and acknowledgement | 1 post | 1 post |
| Queued submit of that revision | 2 distinct post IDs | 1 original post ID |
| Older submit after a newer unsent edit | Outside this control | 1 original post ID, newer text retained locally |
| Intentional repeat with a fresh revision | Outside this control | 2 distinct post IDs |

Independent REST readback verified the author, destination, exact body,
post counts and distinct pending IDs. The newer unsent edit was absent
on the server. The preflight driver initially opened its store using the
raw origin without the normalized trailing slash. This prevented local
acknowledgement of a separate setup post. Both measured runs used the
same canonical server address as the production login path and fresh
markers. The fixture, database volume, relay-free local connections and
scratch target were removed. No packaged window or physical input was
used for this comparison.

## Apple Silicon queued-send control on a38369d

The macOS 27.0.1 ARM64 preview from
`a38369db43172ae6eade9c2c5467124defcf6bb7` had ZIP SHA-256
`00caa34e0a416f8a14c5ce8263f145455604048c9bf8ce0a5b50d792c8e49149`.
The verifier accepted the ad hoc signed bundle and its macOS 11.0 deployment
target. An extracted test copy used a fresh home and distinct bundle and
credential-service identifiers, with a replacement ad hoc runtime signature.
The app used session-only password sign-in. An ordinary synthetic member sent
in a loopback stock Mattermost Team Edition 12.0.1 build 39742891057 with MFA
disabled. A peer account read directly from the server.

Two native Send clicks 12.65 ms apart produced one relayed create-post request
and one matching post. Retyping the same content and explicitly sending
produced a second post with a different post ID and pending ID. A newer edit
typed before the held acknowledgement survived in the editor and on disk and
had no matching server post. The click sequence demonstrates that UI and
server outcome. It does not establish how many Submit commands Slint delivered
or that acknowledgement landed between clicks.

Two targeted tests built from the same source separately passed:
`queued_submit_cannot_resend_an_acknowledged_draft_or_send_a_new_edit` and
`dropped_reply_can_be_discarded_and_retried_without_reusing_the_attempt`.
Those exercise deterministic command ordering and deliberate reply retry.
The isolated app, profile and server were disposed of. The native observation
applies to this preview. [Controller regressions](../src/controller_send_test.rs).

## Pixel interface acceptance on Apple Silicon

The preview ZIPs used the regular developer packaging and verification
scripts. Both passed checksum, archive and ARM64 bundle checks and used ad hoc
signatures. Only extracted test copies were given unique bundle and credential
service identifiers and replacement ad hoc runtime signatures. They ran on
macOS 27.0.1 in fresh homes, with session-only password sign-in. The isolated
loopback server was stock Mattermost Team Edition 12.0.1 build 39742891057.
An ordinary synthetic member used the app and a second synthetic account read
back server history. No installation, Developer ID, Gatekeeper acceptance,
notification authorization or Keychain grant is evidenced by these checks.
Native key and Accessibility automation exercised the app without changing
the system input source. [Package procedure](../e2e/README.md).

| Preview source | ARM64 ZIP SHA-256 |
| --- | --- |
| `3a0e17a54234ee9aaff06f4af1f7a93214034225` | `cd50642bd63a6031d9458e1c101df445cad0a14e6a7cc02296368b0adf8b1f09` |
| `9b4504a0be49d39f857e6e4594bdc7dfa76bc8f6` | `f419d913e3af742957e768637c223aad6cfeb8b7d56668b077528ac0a287ac70` |

- **Quick Switch and Return.** With the same native driver using explicit
  modifier down/up events, Command-K left focus in the editor on `3a0e17a54`.
  The toolbar control provided a passing comparison. On `9b4504a0b` the
  shortcut opened the switcher with the Russian layout, a Russian query
  matched two synthetic rooms, and Escape restored the original editor and
  draft. Down and Return selected the intended other room, whose separate
  editor started empty. Changing the Return setting restored editor focus.
  Shift-Return inserted a line break and the original newline setting was
  restored. Peer readback found zero ordinary messages in either room.
- **Drafts.** On `9b4504a0b` Workspace → Drafts listed the exact destinations
  of two distinct channel drafts. Cancelling a discard kept the second draft.
  A fresh confirmed discard emptied only its editor. Reopening the first
  recovered its text and another switch preserved it. Peer readback found
  zero ordinary messages. Native cross-team thread opening and live access
  revocation of an open Drafts panel were outside this run.
- **Multiple attachments.** Earlier driver attempts stopped in the system
  dialog before a verified pair selection and sent no messages. The final
  run on `9b4504a0b` verified each of two generated file rows and the
  native selection count before accepting the chooser. Both exact filename
  chips disappeared on leaving the channel and returned on reentry. One
  explicit send produced one post in the original channel and none in the
  other. The peer verified sender and destination, two distinct file IDs,
  exact names and byte-identical downloads. This run exercised the channel
  composer. It did not count transport requests or cover a revoked channel,
  a partial upload error or the thread chooser in the native package.

These observations apply to the tested Apple Silicon previews, roles and
server configuration. Native VoiceOver, active IME composition, other
platforms, custom-server behavior and distribution trust are open.

### Pixel interface component and controller checks

The `9b4504a0b` unoptimized ARM64 `postroom` binary test target ran
`97` tests with zero failures or skips. This was the headless application
target with Slint test support, synthetic state and HTTP fixtures where
applicable. The full workspace and live server gate were separate.

To reproduce the application-target checks on Apple Silicon from
`slint-client/` with an isolated Cargo target and dependencies already cached:

```sh
SLINT_EMIT_DEBUG_INFO=1 cargo test --locked --offline --bin postroom \
  --target aarch64-apple-darwin -- --include-ignored --test-threads=1
```

- The Quick Switch test reproduced the lost Russian-layout shortcut before
  `b8536b5085594cd93f2394fd86e2f5ff5e3d23da` and passed with the fix.
  It also exercises draft preservation and selecting a live result by ID
  after reordering. The Return test exercises both editors, modifiers, key
  repeat and synthetic composition. The Mentions checks combine server
  count models, the selected room, favorites and text filtering. The scoped
  sidebar count refresh rejects results that became stale while a read
  changed. Native Mentions filtering and live comparison against Web remain
  open. [Quick Switch tests](../src/quick_switch.rs),
  [composer tests](../src/composer/tests.rs),
  [sidebar tests](../src/channel_directory.rs).
- The Drafts test initially retained private rows and a confirmation while
  another route was pending. With
  `f0f6223ec0962fe5523084026da613b21f27f41a` it clears both immediately on
  access invalidation. Controller fixtures also verify exact cross-team
  thread routing, stale discard rejection, membership rechecks and pending
  attempt reconciliation across storage handles. On `9b4504a0b` an unrelated
  post change leaves independent draft work in progress and an affected
  thread loses its stale label. This verifies the modeled UI and controller
  cases. Persistent revocation purge is a separate action.
  [Draft panel test](../src/drafts_panel.rs),
  [controller fixtures](../src/controller/drafts_panel_test.rs).
- After `2ef67f97f6f61cd12169034212e3936f5316fe9c` three targeted tests
  passed for queued text and attachment changes. The controller checks the
  original draft revision and file IDs before a queued send. The candidate
  suite also covers attachment-only replacement and rendered submission in
  both editors. The upload tests cover partial errors, stopping after
  denial, the original thread across a team switch and a membership recheck
  before each upload. These are deterministic regressions with synthetic
  HTTP. [Send and upload tests](../src/controller_send_test.rs).
- The controller and UI share published `Arc<Snapshot>` values from
  `3a0e17a54`. The room-removal predicate from
  `ade1364bceb40e4d300fadaf80a43b91a1696a2e` was checked against the
  previous implementation for short sequences, large lists, insertions,
  reorders, metadata changes and revocation. A standalone paired Rust
  microbenchmark used generated IDs, one warm-up and nine measured batches
  per case. At 5,000 rows the median for an unchanged list was
  19.29 ms before and 13.42 µs after; removing the tail was 16.12 ms before
  and 62.67 µs after. This measures the predicate only. Package latency,
  end-to-end invalidation and memory effects of shared snapshots require
  separate measurement. [Publication and invalidation](../src/main.rs),
  [room predicate and tests](../src/room_membership.rs).

The review follow-ups cover the specific shortcut, access-invalidation,
attachment-membership and pending-attempt issues above. This is scoped review
evidence. Candidate-wide independent release review remains open.

## Localized pixel preview on Apple Silicon

On 13 December 2026 the ARM64 development ZIP from
`28a07e85ecd40067fbcf7a8cf3797445e0f60799` passed the package verifier,
including ad hoc signature and macOS 11.0 deployment target. Its SHA-256 was
`ebd2e0dacd436d64b42dde7632738089fe1dbb77f46d20ba1a77d75439ec0a77`.
The app was built offline with Rust 1.99.1, without Slint debug metadata,
and ran on macOS 27.0.1. Only extracted test copies received distinct bundle
and credential service identifiers and replacement ad hoc signatures. They
ran with disposable home and temporary directories. The test authenticated
an ordinary synthetic member for the current session on loopback stock
Mattermost Team Edition 12.0.1 build 39742891057. The platform test verified
the target executable and process before driving it through Accessibility
and native keys.

The login panel switched to English, selected Dark, then switched to Russian.
Focus remained on the clicked language button after translation. Escape
returned to the Appearance opener and Return reopened the panel. The driver
selected compact timeline density and large message text with the keyboard.
After sign-in, the workspace panel exposed all four choices as selected.
Escape returned to the workspace menu and preserved the channel. After quit
and relaunch with the same disposable profile, the sign-in form was visible
and the same four choices remained selected. The persisted profile agreed
with both launches. Server readback found zero ordinary posts in the two
fixture rooms and the default room.

The initial driver tried to activate the disabled sign-in button on an empty
form at relaunch and timed out. A fresh run checked the form fields and
selected settings directly and completed. The verified window showed the
localized settings panel on the dark workspace with compact density and
large text. This covers the explicit Dark choice and English-to-Russian
transition at the tested entry points. Native live system-theme following,
RTL, VoiceOver, real credential persistence, upgrades and distribution trust
remain open. Test processes and fixture resources were removed.
[Appearance UI and regressions](../src/appearance.rs),
[profile preferences](../crates/local-state/src/appearance.rs).

### Thread unread on the stock fixture

After the window run ended, one targeted `mm-client` test passed with
seven tests filtered out. An ordinary member followed two roots in one
channel, and an independent second session of that member read the state.
Marking one root unread produced two unread replies on that root. The
neighbor's receipt and the channel's `last_viewed_at`, `msg_count`,
`msg_count_root` and `mention_count` stayed unchanged. A reply ID, an
unfollowed root and the target after membership revocation were rejected.
This is stock-server evidence for the client API. Activation from the
packaged Inbox and custom server configurations remain open.
[Server contract](../crates/mm-client/tests/actions.rs).

### Localized component and controller evidence

At `28a07e85ecd40067fbcf7a8cf3797445e0f60799`, the locked offline workspace
run recorded **156 passed, 39 ignored, zero failed**. A separate headless
`postroom` application-target run with Slint debug metadata included the
normally ignored component tests and recorded **119 passed, zero ignored,
zero failed**. These runs overlap. The targeted live thread test is separate.
On Apple Silicon with an isolated Cargo target and cached dependencies,
reproduce from `slint-client/`:

```sh
SLINT_EMIT_DEBUG_INFO=1 cargo test --locked --offline --workspace \
  --target aarch64-apple-darwin -- --test-threads=1
SLINT_EMIT_DEBUG_INFO=1 cargo test --locked --offline --bin postroom \
  --target aarch64-apple-darwin -- --include-ignored --test-threads=1
```

- **Localization and layout.** Software-rendered Slint fixtures exercised
  login and MFA/error states, workspace, Quick Switch, thread, Inbox, code
  and settings in compact and wide light/dark layouts, including large
  message text. Component checks verified both editor buttons fit the
  minimum window after a language change. The thread count test switches
  between English and Russian and asserts Russian reply forms for 1, 2, 5,
  11, 21 and 112 as well as mixed reply and mention counts. The renders
  demonstrate these sampled screens with fixture data. They do not cover
  all strings, window configurations or assistive technology.
  [Layout test](../src/appearance/layout_test.rs),
  [count test](../src/thread_inbox.rs).
- **Editor focus and clipboard.** Headless F6 and Shift+F6 switch between
  the visible editors in both directions while preserving drafts and the
  thread. Completion requests and popups retain priority. The Copy message
  text test checks access and replaced-row fences, and the Copy code test
  compares exact source whitespace without fences or the info string and
  exercises clipboard refusal. Clipboard tests use test backends.
  The macOS attachment paste path has component tests for focus, selection,
  marked text, navigation and clipboard representations, plus synthetic
  controller HTTP evidence for an image submitted to the original reply and
  oversized input staying local. These tests do not establish native
  clipboard behavior on the bundle. [Editor tests](../src/composer/tests.rs),
  [copy tests](../src/rich_body.rs), [paste tests](../src/media/paste.rs).
- **Navigation and access.** The headless Quick Switch regression and sparse
  sidebar update checks passed. Same-team revocation tests hide an affected
  row or clear the active private content while navigation is pending and
  preserve the unrelated active draft. Inbox tests keep an authorized
  outstanding receipt across dismiss/reopen and cancel when access is
  superseded. The pending-navigation redaction in this revision is scoped
  to the same team; team loss during a superseded route remains an open
  P1. The native Quick Switch run above stays scoped to `9b4504a0b`.
  [Snapshot application](../src/main.rs),
  [access loss tests](../src/tests/access_loss.rs),
  [Inbox tests](../src/thread_inbox.rs).
- **Drafts and delivery.** The local state suite also covers listing a
  pending delivery whose editor has been emptied. This is durable-index
  evidence. Native Drafts and queued-send observations remain scoped to
  their earlier previews. [Draft index](../crates/local-state/src/draft_index.rs).

## Apple Silicon editor and workflow previews

Two offline Rust 1.99.1 development builds ran on Apple Silicon with macOS
27.0.1 (26A434). Their ARM64 ZIPs passed the developer package verifier and
SHA-256 verification. The original archives were preserved. Extracted test
copies used distinct bundle and credential namespaces, replacement ad hoc
signatures with hardened runtime, and disposable home directories. Only
synthetic users signed in, with credentials scoped to the session. The
private loopback fixture was stock Mattermost Team Edition 12.0.1 build
39742891057. An ordinary member operated the Russian interface and a
separate synthetic author supplied posts and attachments. The driver
targeted only the test app's PID. These checks left OS settings and
permissions unchanged. Developer ID, notarization, real credential storage,
effective OS notification delivery and other platforms remain unverified.

| Source | ARM64 ZIP SHA-256 |
| --- | --- |
| `f6d3dbc57af59513772da1e904a6c087f0ad5a36` | `b15ba18aef55330e69901d48a2788c0baaaa00299e3cdec6690ef3d7eae81965` |
| `e5d81928bfa14883966a58279a177f83000e7601` | `56f17a5a71e1886e29547a14c4db9d9f4721c27226cf74560c22ff9cf656c285` |

### F6 and focus baselines on f6d3dbc

The packaged two-editor scenario opened the expected root, typed separate
channel and reply drafts and switched focus with F6 and Shift+F6. Both
values stayed in their original editors. Server readback retained all
seven known posts and found no user post in the neighboring channel.
Relaunch was outside this scenario. Separate runs verified the Channel
Info title and description and exposed focus regressions: leaving a gallery
or workspace menu opened through AXPress could lose the opener. Return
activation of the gallery restored focus. The Mentions filter isolated
the expected thread, but marking that thread read left a boundary
mention and the UI described it as a newer reply. Those runs are retained
as before-fix observations. [Editor regression](../src/composer/tests.rs).

### Gallery, thread receipts, mute and search on e5d8192

- **Gallery and menu.** AXPress and Escape restored focus to the workspace
  menu opener. The gallery navigated between two attachments in the
  order returned for the post, zoomed in, fit the image, returned to the
  first attachment by keyboard and restored its opener on Escape. Native
  Save was outside this run. [Gallery implementation](../src/media/gallery.rs).
- **Followed threads.** Mentions selected the mention-only thread and
  Unread showed both threads. At an exact timestamp boundary, applying
  Mark read left the target at zero unread replies and one unread mention,
  with an explanation for that state. After a fresh reply, Mark read
  reached the displayed reply and changed its counts from `(1, 1)` to
  `(0, 0)`. Mark unread then produced `(3, 1)`. The neighboring thread
  stayed at `(1, 0)`. Readback confirmed the cutoff matched a displayed
  reply without adding time. The expected post set remained intact.
  [Inbox implementation](../src/thread_inbox.rs).
- **Channel Info and mute.** The ordinary member switched the current
  channel from `all` to `mention` and back to `all`. Fresh server reads
  verified the viewer's other preference fields, peer preferences and the
  neighboring room stayed unchanged. The native test covers that channel
  and setting. Category mute and actual banner delivery remain open.
  [Channel settings contract](../crates/mm-client/tests/channels.rs).
- **Return to search.** Starting with two authorized matches, the driver
  opened the exact target. After its author edited the post, returning
  kept the query, displayed the new text and focused the target. After the
  author deleted it, returning showed only the neighbor, with focus and
  query preserved and the old text absent. Independent API reads confirmed
  the sets of two and one permitted posts. Native paging across this
  transition and the subsequent navigation race were outside this run.
  [Search return tests](../src/post_actions/search_return/tests.rs).

### Workspace, component and stock contracts

On `e5d81928b` the workspace log records 211 passed, 51 ignored and
zero failed. The separate Slint application target records 176 passed,
zero ignored and zero failed. These suites overlap. The same application
suite covers Recent ordering and keyboard filtering in short windows,
account-scoped recent emoji after confirmed use, and preview isolation for
PNG/JPEG draft attachments, including late pixels and access changes.
The Recent control was visible in the native workspace. Selecting it,
using recent emoji and opening a draft preview were headless scenarios.

Three targeted stock tests each passed: authorized search and original
navigation after deletion or membership loss, viewer-only channel mute,
and authenticated thumbnail access for the author before posting and the
joined peer after posting. A separate one-test stock thread receipt
contract passed. Three transport tests cover a boundary mention without
reading into a later reply, a second-session read during intent validation,
and bounded read cutoffs. Those transport cases use synthetic responses.
[Search and receipt contracts](../crates/mm-client/tests/actions.rs),
[thumbnail contract](../crates/mm-client/tests/files.rs),
[draft preview](../src/media/draft_preview.rs),
[emoji history](../src/composer/emoji_history.rs).

### Source-only access and navigation follow-ups

The assessed source `9022bac61857e5a8c03806ca766d1ba1b68e870d` includes
three corrections after the `e5d8192` ZIP. The follow-up logs record
180 of 180 application tests and 26 of 26 `mm-client` library tests.
These suites overlap earlier workspace coverage.

- `b4f05fbd6d7430f1ac1ce2178337996be323ed86` cancels a stale search return
  when a second navigation defers the visible snapshot. The targeted
  regression failed before the change and passed afterward.
  [Controller regression](../src/post_actions/search_return/tests.rs).
- `cc82ff5840bfafc5c6e1d3041a9a718816536860` retires a visible draft
  media preview at notification dispatch. The headless test covers the
  interval before the next snapshot. [Notification tests](../src/notifications.rs).
- `9022bac61857e5a8c03806ca766d1ba1b68e870d` treats missing current
  self-membership during Channel Info or mute as access loss. The synthetic
  test verifies that a membership 404 hides Info, timeline and preview and
  removes the copy path before directory refresh. The guarded stock mute
  test passed separately for an authorized member. The earlier deferred
  team-revocation scenarios from `1f5e7da` and `9e913e0` also appear in
  source and headless coverage. [Membership-loss regression](../src/controller/channel_directory/mute_access_loss_test.rs),
  [team access tests](../src/tests/access_loss.rs).

These follow-ups establish the recorded component, synthetic transport and
targeted stock outcomes. A packaged replay of the new access fences,
notification routing and ordinary user journeys remains open.

## Apple Silicon reader and filtered search preview

The ARM64 development ZIP from
`48e707cbb089c095f8fc978b15f7032d3c5f2fdc` passed the developer package
verifier. ZIP SHA-256 was
`c8d9ba22189bd4e0133209d083c0bd3426902f8c9bfacad8597e48b152d37929`.
The Rust 1.99.1 dev build ran on macOS 27.0.1 (26A434). Extracted test
copies used ad hoc signatures, distinct bundle and credential service
identifiers, disposable profiles and session-only password sign-in. The
driver used native keys and Accessibility against the test window.
An ordinary synthetic member used the Russian interface, following the
dark system theme, on private loopback Mattermost Team Edition 12.0.1
build 39742891057. Test processes and fixture resources were removed.
The system profile, permissions and real accounts were outside the run.

| Area | Observed on the preview |
| --- | --- |
| Channel Info and followed threads | The Close control measured 73 × 34 pt. Five adjacent row steps for six visible threads each measured 94 pt. The first driver compared two nonadjacent target threads and stopped. The corrected driver measured all adjacent pairs on the same package. This is a geometry check at the tested settings. |
| Search reset, Gallery and Recent | Clear removed the old query and result, restored search focus and cleared the link input. Switching back to search restored focus to the search input. Escape from Gallery returned to the exact attachment opener. Recent ordered three rows consistently with their server last-post times. |
| Reading mode | Accessibility activation of the message menu opened the exact short post in the reader. Escape restored focus to that post's menu button. Long selection and paging were exercised in the headless component. |
| Search filters | In team search, the selected author and local day found the expected post in another channel. The controls retained their values after reopening. Current-channel scope excluded the result and Clear reset the fields. Author and day become server operators. Channel scope filters returned pages by channel ID. |
| Draft image preview | The ordinary member picked one PNG in the native chooser, opened the preview before sending, and returned to the attachment via Escape. The Zoom action was available. The driver did not activate it. Save was unavailable for the draft preview. Removing the chip removed its actions. Peer readback showed the original post sets unchanged. Orphan file cleanup and a reply-composer preview were outside this native scenario. |

These are single-platform development-package observations. Native
VoiceOver, IME, other roles, custom servers, release signing and other
platforms remain open. The earlier localization and workflow previews
above retain their original scope.

### Candidate-only idle measurement

Three foreground launches of this same dev package used fresh isolated
profiles, one Mac on AC power, a small synthetic channel and a
1180 × 822 pt window. After 10 seconds of settling, each run took 16
process-tree samples two seconds apart over approximately 30 seconds.
Each sample contained one process. The median of per-launch physical
footprint medians was **117.16 MiB**, the highest sampled footprint
**131.69 MiB**, and mean CPU **0.391% of one core** with equal run weights.
The protocol reported that both absolute idle thresholds were met for
this scenario. The raw-run summary and independent calculation agreed.
No matched official-client baseline was run. These results leave
relative performance, long-session behavior and active workloads open.

### Component checks and post-package fixes

The offline workspace suite on `48e707cbb` recorded **222 passed, 57
ignored, zero failed**. The separate all-application headless run
recorded **192 passed, zero failed or ignored** and overlaps the workspace
run. The headless checks exercised long reading selection and paging,
local-day and daylight-saving boundaries, permission-scoped previews,
and upload progress and cancel controls in compact editors. Synthetic
HTTP exercised recovery from a transient 503 during a mute-related
membership recheck. Recovery required a fresh matching directory and
a new authorized membership result. A stale directory and late
denials for another scope cannot reinstate protected content.
[Reader tests](../src/rich_body/reading.rs),
[search filter tests](../src/post_actions/filters/tests.rs),
[membership recovery tests](../src/controller/channel_directory/mute_access_loss_test.rs).

Two targeted regressions added after the package failed on its code
and passed together after the fixes. The
192-test application suite preceded these regressions.

- `afae68f1640f55636fb7dcc1965c5e285304432b` honors a cancellation for
  the captured upload batch after an unrelated membership update.
  The regression checks that acknowledged attachments remain and an
  old cancel cannot stop the next batch.
  [Upload cancellation test](../src/controller/uploads/tests.rs).
- `8d8209b18659cd67b6b61c1633c6828313deb26e` preserves a reader opened
  while a search return is still checking access. The late result no
  longer steals focus or closes the reader.
  [Search return test](../src/post_actions/search_return/tests.rs).

The `48e707cbb` ZIP predates both fixes. The two passing targeted
tests are source follow-up evidence. Native replay on a newly identified
artifact and consolidated release acceptance remain open.

## Apple Silicon workflow and shutdown preview

The `0.3.0-alpha.2` ARM64 development ZIP from
`3474dec880f61361b73096821326418823c96de9` passed the ad hoc package
verifier (deployment target macOS 11.0). ZIP SHA-256 was
`c5a8f508d3bd44e863f04a8fdbc2d165eacb549403c640c98998133dc948f19e`.
The build used Rust 1.99.1 and ran on macOS 27.0.1 (26A434).
Native keyboard and Accessibility automation targeted a protected, extracted
test copy re-signed ad hoc with a distinct bundle identifier and credential
service and a disposable profile. An ordinary synthetic member used the
Russian UI and session-only sign-in on loopback stock Mattermost Team
Edition 12.0.1 with custom status and SQL file search enabled. The fixture
used distinct synthetic membership roles. Independent authenticated
readbacks checked the post sets, including the untouched forwarding
destination, before and after the recorded journeys. No real accounts,
normal client profiles or OS permission changes were used.

| Native journey | Observed result and scope |
| --- | --- |
| GIF preview | The selected attachment opened still, then played and paused by explicit action. Closing returned focus to the exact opener. The native scenario did not toggle the OS Reduce Motion setting. |
| Posted files | Channel Files and the Files search tab opened the exact attachment. Returning restored the query and opener. This was ordinary-member discovery on an enabled index. |
| History | Keyboard Back and Forward returned between two verified conversations. Cross-account behavior, stale history and receipt gating were covered separately in components. |
| Availability and custom status | An independent viewer confirmed DND then Online. Escape left the previous status unchanged. A chosen 30-minute status with emoji was written, read back and explicitly cleared. Natural expiry and a scheduled DND interval were outside the run. |
| Sidebar categories | Native create and confirmed delete returned focus. Independent readback confirmed the lifecycle and preserved prior room placements. Native rename, reorder and collapse were outside this journey. |

The preceding `605d1b972184254af4d6a4eac85d9af5d0074d84` development
ZIP (SHA-256
`d9f76debec0c4e54cfeb62b188ceb8631a8f37f697c8a8ade4e27378b8910862`)
lost the immediately queued channel draft on ⌘Q and reopened at the default
1180 × 822 pt in the corresponding window check. Native window Close
preserved the draft and geometry in the predecessor checks. The candidate
includes the resulting shutdown fix.

On `3474dec`, immediate ⌘Q and native window Close each left one exact
unsent channel draft in isolated durable storage after process exit. The exit
request was initiated 36 ms and 33 ms after the editor change, respectively.
The draft assertion inspected the file on disk. The separate geometry check
actually reopened the app and matched the saved 778 × 596 pt frame after
both kinds of exit. The independent server readbacks found no new sends.
Multiple window/display transitions and thread draft recovery were outside
these native checks. [Shutdown drain](../src/shutdown.rs),
[window geometry](../src/window_state/geometry.rs).

### Targeted stock contracts

The loopback Mattermost Team Edition 12.0.1 fixture was seeded from
`f9afb8a6272822b053dc4802e50308bb1f7f347a`. The test sources landed in
`609d3b4a4ca1bd9152f27a606d480a4f2279c950`. The targeted executions
were on the evolving integration test sources against that fixture, ahead
of the candidate build.

- The first batch passed a two-session self-availability and custom-status
  round trip, channel and reply attachment round trips, and authenticated
  thumbnail access for a joined peer. The favorites assertion failed because
  it expected the same numeric positions after category creation and deletion.
  The rerun allowed gaps in stock sort positions while requiring the same
  category order and contents. Independent sessions read back the single
  account's preferences. Category creation, rename, collapse, deletion and
  favorite membership checks preserved the expected
  contained rooms. [Presence](../crates/mm-client/tests/presence_live.rs),
  [favorites and categories](../crates/mm-client/tests/favorites_live.rs),
  [attachments](../crates/mm-client/tests/files.rs).
- The file contract passed for channel and team discovery, retained exact
  file and post identities, an empty next page on the stock SQL index,
  authenticated reads and revoked private-room access. The fixture used
  enabled search. The test also defines a separate disabled-index 501
  branch. [Stock discovery](../crates/mm-client/tests/file_discovery_live.rs).
- The forwarding, posting and channel edit contract passed. The authorized
  public link and commentary reached the intended destination and were read
  independently. Protected, stale or re-scoped sources were rejected.
  Stock allowed reading a public post after leaving its channel while
  forwarding still required exact channel membership. The contract checked
  ordinary-member posting availability on joined public/private channels
  and an authorized header edit with independent readback and an
  unauthorized edit denial. Enforcement of managed read-only channel
  policy uses synthetic coverage. [Stock workspace contract](../crates/mm-client/tests/workspace_features_live.rs).

### Component evidence since the reader preview

- History replay uses current exact membership, stable anchors and a
  current visible tail before sending receipts. A matching fresh directory
  and verified rejoin can restore access. Components check obsolete
  history, visibility denial, unrelated scope, and retaining a queued edit
  locally for an exact-source recheck. The upload cancellation and
  reader-vs-search-return regressions after `48e707c` are included in this
  source. [History route tests](../src/navigation_history/route_tests.rs),
  [controller tests](../src/controller/channel_directory/membership_rejoin_test.rs),
  [upload cancellation](../src/controller/uploads/tests.rs),
  [search return](../src/post_actions/search_return/tests.rs).
- Before the changes represented by `ee8670b` and `10c9ad4`, two targeted
  cases failed: a late Channel Files result displaced a newer navigation,
  and a denial did not follow a cross-team result to its actual room.
  The follow-up set passed 19/19. The boundary warning regression held
  across the correction. The separate boundary milestone had 57/57
  `mm-client` library tests. The pre-commit run for the status controls
  in `4903875` recorded 281/281 application tests, including download
  publication checks. These are overlapping synthetic suites. A full timestamp window now
  produces a warning before paging past tied attachments.
  [File paging](../crates/mm-client/src/actions/channel_files/tests.rs),
  [Channel Files routing](../src/post_actions/channel_files/tests.rs),
  [media access](../src/controller/media_access_test.rs).
- `ce64e3a5879fe68db884bb132bae6ab59136519b` bounds the post-download
  source recheck when live edits invalidate its proof repeatedly. The
  regression exercises a new manual save after the bounded interruption.
  Synthetic tests also cover withdrawal of access before publication,
  refusal to replace an independently created file, and confirmed ownership
  after the final byte. [Download publication tests](../src/controller/downloads_test.rs).
- Selectable Markdown tables, compact and ordinary layouts, semantic focus,
  increased contrast and reduced motion were checked in components. The
  native GIF case exercised explicit playback in the recorded setting.
  [Markdown table tests](../src/rich_body/table.rs),
  [appearance tests](../src/appearance.rs).

On `605d1b9` the offline workspace ran 332 passed, 74 ignored and zero
failed. The overlapping application headless run passed 283/283.
After the shutdown changes the development headless run passed 285/285.
On clean `3474dec880f61361b73096821326418823c96de9` the locked offline
ARM64 workspace exited successfully with **334 passed, 74 ignored and
zero failed**. The separate all-application headless run exited
successfully at **285/285**, overlapping the workspace and pre-commit
shutdown runs. The test executable linked with an `__eh_frame` compact
unwind size warning. These counts exclude the separate targeted stock
runs above.

### Local upgrade, notices and trust gates

An existing mise executable used isolated configuration, registration and
data in a disposable local scratch. It selected the local `48e707c`
`0.3.0-alpha.1` development ZIP (the reader preview above) for clean
install, rejected a corrupted `3474dec` candidate while retaining the
baseline, selected the checked `0.3.0-alpha.2` ZIP and rolled back.
The installed binaries matched the corresponding archives byte for byte.
Isolated uninstall removed both versions with a synthetic local data marker
intact. The smoke did not exercise credentials, outbox migration, installed
user data or hosted asset resolution. [Smoke script](../scripts/install-smoke-macos).

The packaging input snapshot `a1bf59278aa3ae492bc8b4e511a87df8f85a2c91`,
integrated in `232bb58`, reproduced the three locked-target notice outputs
offline (801,583 bytes Darwin ARM64, 911,253 bytes Linux x86-64 and
785,533 bytes Windows x86-64). Installed-package notice checks used pinned
digests without Cargo. A Windows-target regeneration from an automatic
CRLF checkout failed before the Slint notice was marked byte-preserving
and matched the pin after the fix in
`605d1b972184254af4d6a4eac85d9af5d0074d84`. These are generation and
static packaging checks on the recorded host.
[Digest pins](../licenses/notices-sha256.json),
[generator and verifier](../scripts/third-party-notices.py).

Eight synthetic signing tests exercised the script and test contents
integrated in `523dde7b3caf36724905fad4f87b43b6c33d07a2`, originally
tested at `9cb8bf0305f3b0cdef8d492650f883295551c823`. The explicit comparison mode
accepts the pinned historical emoji layout for the old Developer ID ZIP,
retains the current notices layout for the candidate, and verifies both
expected team identities and both designated requirements. Tests rejected
a changed historical emoji notice, a missing candidate notice, an ad hoc
signature and a different team. The actual local upgrade test used ad hoc
development artifacts. Real Developer ID signing, notarization,
Gatekeeper, hosted update selection, native Linux and Windows and wider
server, role and accessibility acceptance remain open.
[Signing verifier](../scripts/verify-macos),
[synthetic signing checks](../scripts/test-macos-signing.py).
