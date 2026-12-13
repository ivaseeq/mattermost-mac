# Postroom interaction decisions and regression checks

These proposals turn fixes from earlier messengers into acceptance cases for the native Slint window. Each check requires its own Postroom evidence. See [workflow coverage](coverage.md) for the reference fixture and release scope.

| Interaction | Prior failure and resolution | Proposed Postroom behavior and regression check |
| --- | --- | --- |
| Preserve the visible message | Telegram Desktop repaired scroll restoration by carrying message identity, date and relative position into the refreshed list. Telegram for macOS separately corrected a date jump hidden by its floating header, accounting for the header height before showing the target. [Telegram Desktop patch](https://github.com/telegramdesktop/tdesktop/commit/f33088d07bee44cc79b4d8c7b832a71b2407d2da) · [Telegram macOS #118](https://github.com/TelegramMessenger/telegram-macos/pull/118). | Keep a message ID and its offset per conversation and thread. Capture the first fully visible row while scrolled up, prepend older history and complete a delayed thumbnail above it. The same row remains visible at the same offset within layout rounding. Open an old search or saved result and measure its visible rectangle beneath the header, including after opening the thread or resizing the window. |
| Keep typing and navigation predictable | Mattermost Find Channels withheld suggestions during unfinished Korean composition in Firefox. The change removed browser-specific gating that was no longer needed and added a Chromium regression case. [Mattermost #35937](https://github.com/mattermost/mattermost/pull/35937). | Let the system text editor own marked text and candidate confirmation. In channel search and both composers, use keyboard navigation with an active IME. Return confirms a candidate without sending or opening a room. An explicit later action performs selection or send. With both editors visible, Tab and Shift-Tab reach each and Escape returns focus from the thread to the control that opened it. Test a physical keyboard or targeted native key events in addition to AX labels. |
| Keep drafts scoped to the editor | The earlier Mattermost review records an untouched draft being saved on a channel switch. The current Web editor keeps saving continuity across an asynchronous switch and avoids updating the displayed draft for a different channel or thread. [Mattermost #28620](https://github.com/mattermost/mattermost/pull/28620) · [v12.0.1 editor](https://github.com/mattermost/mattermost/blob/v12.0.1/webapp/channels/src/components/advanced_text_editor/advanced_text_editor.tsx#L253). | Compare before persisting and key drafts by server, account, channel and optional root. Visit an untouched editor and verify that no draft appears. Type distinct channel and thread drafts, switch rapidly while a save is pending, relaunch, and check both. Close and reopen the thread without focusing or overwriting the other composer. |
| Remove only the sent draft | The earlier Mattermost review records a synced draft reappearing after Send from Drafts. It attributes the fix to clearing the server draft after confirmed creation. The v12.0.1 source exposes the shared draft submission and server deletion paths. [Mattermost #38861](https://github.com/mattermost/mattermost/pull/38861) · [draft submission](https://github.com/mattermost/mattermost/blob/v12.0.1/webapp/channels/src/components/drafts/draft_row.tsx#L176) · [synced draft deletion](https://github.com/mattermost/mattermost/blob/v12.0.1/webapp/channels/src/actions/views/drafts.ts#L61). | In Postroom, submit draft A, type replacement B before the server confirms, and check that B survives. With server drafts enabled in a future release, submit from the Drafts view and verify that the other client loses the sent draft after confirmation and does not restore it on reconnect. For rejection or an uncertain outcome, retain the unsent text and its destination. |
| Recover a send without a duplicate | The earlier native client added a fixture that drops the create-post response after the server commits. It uses the send marker to find the server copy after restart. The Mattermost schema exposes `pending_post_id`; the test confirms its own recovery behavior. [Earlier delivery regression](../../Tests/MattermostMacTests/DeliveryRecoveryTests.swift) · [Mattermost post schema](https://github.com/mattermost/mattermost/blob/v12.0.1/api/v4/source/definitions.yaml#L465). | Double-submit rapidly, then repeat with one lost acknowledgement for both a root and a reply. Confirm exactly one stored post per intent, the correct destination, and useful pending feedback. Reconcile from a read before deciding whether another send is safe. An inconclusive read preserves the draft and presents uncertainty. Run the restart variant when pending records survive relaunch. |
| Route notifications before issuing receipts | Mattermost Desktop focused its window before the notification route completed. The old channel received a read receipt. Desktop waited for navigation to finish before focusing. [Mattermost Desktop #3051](https://github.com/mattermost/desktop/pull/3051). | Seed unread in two rooms. From an inactive or cold app, open a notification for the second, then compare both server counters. The first stays unread. Check a covered window and an explicit Mark as Unread at the bottom. Neither should be cleared by a visibility or focus transition. |
| Reconnect the directory and timeline together | Matterhorn backfilled posts while user and channel metadata stayed stale. Its follow-up always fetched channel metadata on reconnect and limited message backfill to relevant histories. [Matterhorn #112](https://github.com/matterhorn-chat/matterhorn/issues/112) · [follow-up patch](https://github.com/matterhorn-chat/matterhorn/commit/7c69bab4f4f71bfe6e6830b932eaf885c7829540). | Disconnect one synthetic account. Rename a channel, revoke a private membership, and send a message while it is offline. Reconnect and check the updated directory, visible post, server unread count and retained draft. Complete a stale request after switching rooms and verify that it cannot change the current room, selection or receipt. |

The public PR descriptions for the two Drafts rows were unavailable during this review. Their historical issue details come from the [earlier client review](../../docs/desktop-client-review.md); their current source paths were checked locally.

## Research comparison

- **Official Mattermost and the earlier AppKit client.** The Web reference has server drafts, followed threads and search across posts and files. The earlier Mac client recorded AppKit-window checks for an old pinned post, a thread editor at minimum size, sheet-aware channel receipts and returning to an unsent draft after a reconnect. These are reusable test cases, with fresh evidence required for the Slint window and the pinned server configuration. [Earlier Mac observations](../../docs/desktop-client-review.md#what-we-observed-on-macos) · [Workflow verification](../../docs/workflow-verification.md).
- **Slint precedents.** Slint 1.19.1 already provides the list and editor components. Litecord's Slint thread uses a separate follow-latest flag, keeps bottom following tied to viewport and content changes, and stops following when the reader scrolls away. Its composer gives an open suggestion list first use of navigation and confirmation keys. Flectar documents visible focus and labels separately from tested screen-reader behavior. These examples provide interaction and test patterns. [Slint 1.19.1 list](https://github.com/slint-ui/slint/blob/v1.19.1/docs/astro/src/content/docs/reference/std-widgets/views/listview.mdx) · [Litecord thread](https://github.com/ganddtn40/Litecord/blob/727782d19237157c7c16ab76c1986f802fa2a681/ui/thread.slint#L135) · [Litecord composer](https://github.com/ganddtn40/Litecord/blob/727782d19237157c7c16ab76c1986f802fa2a681/ui/composer-field.slint#L106) · [Flectar accessibility](https://github.com/flectar/mail/blob/78c9ddbb1dc758dc8123c8943728e3d844fa65ab/ACCESSIBILITY.md#limitations-and-testing).
- **Postroom design snapshot.** The inspected UI source records a pixel offset by address, uses a follow-latest flag, and exposes focus indicators and AX roles for selected controls. The first visible message can still change when rows above that offset are prepended or grow, so the identity-and-offset check remains open. The inspected composer source uses Control-Return for send. Verify that the released shortcut is discoverable on macOS and that plain Return, IME confirmation and focus changes behave consistently in both editors. The snapshot establishes these source choices only.

## Native review checklist

Record the commit, package or development build, macOS accessibility settings and window size. Use screenshots to check sidebar selection, reading hierarchy, the thread boundary, text wrapping and clipping at the minimum supported size. Drive Tab, Shift-Tab, Escape and IME separately. A screenshot records visible styling, while a keyboard trace or live test records focus and behavior. Include the target AX label, visible focus indicator and server result for any action that changes state.

### Let the conversation title win at compact widths

The sidebar makes the middle width band tighter than its window size suggests.
The prior Postroom toolbar forced the title into a sliver while keeping six
nearby controls visible; the long fixture conversation appeared as
“Coastal Lau…” at 920 pt and “Coastal L…” at 670 pt.

Apple's [toolbar guidance](https://developer.apple.com/design/human-interface-guidelines/toolbars)
prioritizes orientation and frequently used commands ahead of crowding;
its automatic overflow recommendation applies to standard native toolbars.
[Slack's simplified desktop layout](https://slack.com/help/articles/41214514885907-Use-simplified-layout-mode-in-Slack)
demonstrates keeping search available while grouping lower-level navigation.
Postroom keeps its Slint-rendered toolbar and typography. Below 1040 pt,
**Inbox** groups Mentions, Followed threads and Saved, Search stays directly
visible, and Refresh lives under Workspace. Above that width those actions
remain one click away. Closing the grouped destinations restores focus to
Inbox, while closing Search restores focus to Search.

Matched measurements in the signed Apple Silicon before/after packages
(same synthetic channel and 780 pt window height): heading allocation was
437 → 437 pt at 1180 pt, 177 → 406 pt at 920 pt, and 123 → 312 pt at 670 pt.
Reviewed all six screenshots. The compact fixture title still uses an ellipsis
when necessary, but retains the useful leading subject. The keyboard and
individual-action checks are part of the packaged layout driver.

### Keep both editors readable across appearances

Postroom follows Slint's platform palette. Its evergreen sidebar uses a
separate selection background, marker and keyboard focus outline. On compact
windows the channel drawer opens against the left edge. The reading
surface uses distinct colors for links, warnings and primary actions, with
foreground colors paired to each appearance. Conversation rows are 36 logical
pixels high. The formatting toolbar keeps its two rows of labeled commands
compact in the docked reply editor. The composer keeps Attach, formatting and
emoji together, with Send or Send reply aligned at the other end.

[Palette](../ui/theme.slint) · [Sidebar](../ui/sidebar.slint) · [Composer](../ui/composer.slint)

Compared the Slint software renders at baseline `586924c` and source
revision `a848e10` on Linux x86-64 at 1×. The fixture used local synthetic
conversations, Cyrillic and Latin text, a link, a code block, unread counts and
drafts for the channel and its thread. It forced each toolkit palette through
the same window. No Mattermost server or account participated.

| Window width, logical px | Observed in the fixture |
| --- | --- |
| 640 and 670 | The formatting controls and Send fit. The channel drawer at 670 aligns with the left edge and the Tab step from channel search to Browse shows a separate focus outline. |
| 920 | The header has room for Search, Inbox and Workspace alongside the channel title. |
| 1110 and 1180 | The second formatting row in the docked reply editor ended 11 px beyond Send reply at baseline. On the updated source it ends 3 px inside that edge in both appearances. The More labels are visible on the replies. |

The visual fixture executables had these SHA-256 digests.

- `586924c` · `02deffac592a477c6ac3c6f3d5597c38d405b19af2cfcbb3569bf0dddb73a2e5`
- `a848e10` · `5b513e11f513073623e0a58d4b82c9ef37d6ec64d429172728422571cc34ead2`
- `9e7bd73` · `de72abaa01a3c2e2909c3b41f047d14ca782e0a69a7a8cfd58dfc369cfa3c3d4`

The final thread preview retains 8 logical px below the text region. At 670 px
the reply list fills the reading pane. At 1180 px it stays alongside the
channel. In both appearances and at both widths, the long fixture shows an
ellipsis in the preview, keeps both reply rows visible below the card, and
routes Send reply to the synthetic reply callback.

The Linux toolkit test for channel directory keyboard search expected `p`
and received an empty query on both the baseline and the design run.
Appearance changes delivered by the macOS system, VoiceOver and editing at
2× still require a native run.

### Identify the recipient while writing

The editor footer identifies the channel or thread even after the first
keystroke hides its placeholder. Both editors use the same key bindings.
F6 moves between them when the thread is docked. In a narrow window,
Back sits beside the thread title, away from the subscription control.

The previews below were rendered on 13 December 2026 from `ae8c3dc` with
Slint's software renderer and a synthetic conversation. Wide and dark use
1180×790, compact uses 670×640. These frames show the layout. Keyboard,
platform and assistive technology checks are tracked separately in the
[verification log](runtime-verification.md).

[Wide](images/workspace.png) · [Compact](images/compact.png) · [Dark](images/workspace-dark.png)
