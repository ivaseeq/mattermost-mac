# macOS VoiceOver and IME acceptance inputs

Use the isolated Apple Silicon copy of Postroom
`456258d646eb66b05913db6fb10bd83936def0de` from ZIP SHA-256
`77d19329794f074a775c8b8243d032fa6a7434f226f9fa42d9131c994d83716f`.
Use the [disposable Mattermost fixture and test profile](README.md#prepare-the-server-and-the-test-profile)
and record the package and test-copy digests, macOS build, input source and
window size. Run in an interactive slot with the required assistive technology
and input source already available. The steps below are pending native checks.

## VoiceOver across the compact Inbox viewport

The revision locks Slint and its winit backend to 1.19.1, winit to 0.30.13,
AccessKit to 0.25.2 and the macOS adapter to 0.27.3.
[Slint #12645](https://github.com/slint-ui/slint/issues/12645) describes loss
or misdirection of accessibility focus when a virtualized list delegates
focus by index. [Slint #13425](https://github.com/slint-ui/slint/pull/13425)
changes that lookup to use logical row indices. Postroom's
[Inbox pane](../ui/thread_inbox.slint) scrolls by index and then focuses the
materialized button by stored thread ID. The upstream report motivates testing
the viewport boundary. It establishes no failure in Postroom.

**Seed.** In one fixture channel, have the peer create 24 roots with bodies
`VO-THREAD-01` through `VO-THREAD-24`. For each root, post an initial reply,
follow it as the ordinary test account, then post one new reply with marker
`VO-REPLY-NN`. Retain the mapping of root label to returned post ID.
The follow request is `PUT /api/v4/users/{user}/teams/{team}/threads/{root}/following`.
Read back each root with `GET /api/v4/users/{user}/teams/{team}/threads/{root}`
from a separate session of the ordinary account. Require `unread_replies=1`
for all 24 before proceeding. The app's first page holds up to 40, so this
setup exercises scrolling within one loaded page.

**Perform.** Use a 670 × 600 pt window and open **Inbox → Followed threads**.
Record the initial visible range. Advance with Down from Close until past
that range. Use Up, then Down again to return to a target, with at least
one adjacent unread row. Record the target and its neighbor by their spoken
names, mapped to root IDs. Use Tab to focus the target's **Mark read**
control and activate it with Enter. Record the announced control, its
context and the row that loses the unread badge and action. Then press
Escape and observe the restored focus on **Inbox**.

**Accept.** The first offscreen target scrolls into view and is announced
with its own distinguishing marker. The announced Mark read control
belongs to that same root and the UI clears only that row. Independent
REST readback changes the target from 1 to 0 and keeps its adjacent row
at 1. Escape dismisses the pane and VoiceOver announces Inbox as focus
returns. Record speech and focus separately, including any silence, wrong
row or missing context. The prior [two-row keyboard run](../docs/runtime-verification.md#apple-silicon-compact-inbox-keyboard-navigation)
covers focus and exact opening with native keys.

## IME confirmation in both editors and message search

The pinned [composer](../ui/composer.slint) sends via **Send / Send reply**
or Control+Return. Outside composition, plain Return inserts a line break.
This ZIP has no Enter-to-send mode. Apply the candidate-confirmation check
on this ZIP using its existing behavior. The additional requirement for
an enabled Enter-to-send mode applies once a candidate offers that mode.

**Seed.** Create two channels, A and B, and a thread in A with one existing
reply. Seed a single post in B with text `IME-OLD-RESULT`. Confirm that
Search messages finds it and exposes **Open original**. Use a configured
native input method that visibly offers a candidate. For example, if
Japanese input is already available, compose `kaigi` and choose `会議`.
Record the actual committed string. Use distinct prefixes `IME-C-01`
and `IME-T-01` for the two editor checks. Read back channel and thread
history from the peer and record the baseline. A loopback trace can count
`POST /api/v4/posts` without storing request bodies or headers.

1. In the channel editor, type the prefix and begin real marked-text
   composition. With a candidate visible, press and release Return once.
   Confirm the candidate in the editor. Read the exact text and check for
   a newline and for any message-creation POST. Then press **Send** once.
   The peer should see one matching post in A with no thread root.
2. Repeat in the thread editor with the other prefix and **Send reply**.
   The peer should see one matching reply under the seeded root. For each
   editor, the first Return commits precisely the candidate without adding
   a newline or issuing a POST. The later explicit send adds one POST and
   one message with the exact committed text.
3. While A is active, display the old result from B in **Search messages**.
   Focus the query field and start real composition for a different term.
   Press Escape once while marked text is visible. Observe cancellation,
   the query and the active channel and thread. Restore the same initial
   search, compose the different term again, then press Return once with
   a candidate visible. Observe the committed query and active route.
   Neither input may open the stale result or navigate away from A. A
   refreshed result list may contain only results for the committed query.

Record the candidate and committed result from the real input method.
Set-up via Accessibility can select controls, while preedit and candidate
confirmation need native input. Report the Enter-to-send variant separately
if that setting exists on the tested build. Retain server post IDs and
status/count deltas, without any session credentials. Remove the fixture
and temporary profile after the interactive run.
