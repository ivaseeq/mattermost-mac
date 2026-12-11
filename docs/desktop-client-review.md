# Daily use on a Mac

Reviewed 11 December 2026. The scenarios below concern a person following a busy team, responding in DMs and threads, and returning to unfinished work. The reference implementations include Mattermost Desktop 6.4.1 and Telegram Desktop 7.5.3. Telegram Desktop and Telegram for macOS are separate products. Slack and Apple Messages are referenced through their Mac documentation. [Mattermost release](https://github.com/mattermost/desktop/releases/tag/v6.4.1) · [Telegram Desktop release](https://github.com/telegramdesktop/tdesktop/releases/tag/v7.5.3)

## Feature coverage

| Job | What other clients offer | Mattermost Mac today | Remaining work |
| --- | --- | --- | --- |
| Triage a busy workspace | Mattermost has unread filtering, categories, custom order and mute controls. Telegram folders can group conversations by rules. | All/Unread, unread badges, and a separate current row if the open conversation becomes read. | Server-synced categories, favorites, manual order and mute controls. |
| Reach a conversation without the mouse | Slack has a conversation switcher, unread navigation, and back/forward history. Messages has previous/next conversation keys and an unread view. | ⌘K searches channels, existing DMs and people. Arrows select a result while typing stays in the search field. Return opens it. | Conversation history; usability checks with an input method and VoiceOver. |
| Write, switch away and return | Telegram syncs unfinished drafts between devices. Mattermost has channel and thread drafts and a drafts view. | Local channel/thread drafts, attachment retention, a sidebar pencil for an unsent channel draft and recovery after relaunch. | A cross-device draft workflow with conflict handling and a drafts index. |
| Acknowledge or discuss | Telegram has quick reactions. Messages supports a keyboard reply and Tapbacks. | Five common emoji buttons, custom emoji by name, existing counts, and a side-by-side thread with its own composer. | Followed-thread inbox, discoverable custom emoji search and keyboard-only message actions. |
| Retrieve a decision | Mattermost distinguishes a private saved item from a message pinned for everyone in a channel. | Search results show conversation and date. Shared channel pins open in context. Pin and unpin go through the server. | Private saved-items view and richer search filters. |
| Resume after interruption | Slack and Mattermost have reported false read receipts on focus changes. | Draft/position restore, socket recovery and server reconciliation after ambiguous sends. Read receipts require the visible, key conversation window at the bottom. | Sleep/wake and expired-SSO runs with an enterprise identity provider. |
| Receive alerts | Mattermost Desktop integrates with macOS Focus and opens the target post on a notification click. | Native mention/DM notifications, account-scoped routing and navigation before explicitly focusing the destination. | Real Notification Center clicks across cold launch, Focus exceptions, displays and accounts. |
| Work with the rest of the team | Mattermost supports calls, screen sharing, integrations and file sharing. | Native attachments, image previews and downloads. The conversation menu opens the web client for calls and plugins. | Native call controls, installation-specific plugins and notification preferences. |

References for the feature inventory include the [Mattermost sidebar guide](https://docs.mattermost.com/end-user-guide/preferences/customize-your-channel-sidebar), [Telegram folders](https://telegram.org/blog/folders), [Slack shortcuts](https://slack.com/help/articles/201374536-Slack-keyboard-shortcuts), [Messages shortcuts](https://support.apple.com/guide/messages/keyboard-shortcuts-ichtc78b3bff/mac), [Telegram drafts](https://telegram.org/blog/drafts), [Telegram reactions](https://telegram.org/blog/reactions-spoilers-translations), [Mattermost saved and pinned messages](https://docs.mattermost.com/end-user-guide/collaborate/save-pin-messages), and [Mattermost calls](https://docs.mattermost.com/end-user-guide/collaborate/make-calls).

## Bug history and regression cases

| Reported problem | What upstream did | Check for this client |
| --- | --- | --- |
| Clicking an alert marked the previously open Mattermost channel read. | Desktop waited for navigation to finish before focusing the window. | Queue the post and account, suspend receipts during routing, and focus the destination after it opens. Check a cold launch with two unread channels before stable release. [Merged fix MM-46634](https://github.com/mattermost/desktop/pull/3051) |
| Slack marked messages read while its window was obscured. | Slack shipped a visibility fix. Its release notes describe the behavior and omit the internal mechanism. | Check the actual conversation window at scheduling time and again at receipt time. Include Settings, minimization, sheets and occlusion in manual acceptance. [Slack for Mac release notes](https://slack.com/release-notes/mac) |
| Mattermost notifications disappeared even when a Focus mode explicitly allowed the application. | Desktop handed notifications to macOS for policy enforcement and separated its own sounds and dock bounce. | Submit via UserNotifications. Exercise both allowed and silenced Focus profiles on a Mac configured by its owner. [Issue 3963](https://github.com/mattermost/desktop/issues/3963) · [Merged fix](https://github.com/mattermost/desktop/pull/4022) |
| Changing channels saved an untouched Mattermost draft. | The editor tracked whether it had actually changed. | Avoid persisting an unchanged draft. Switch away and relaunch with unsent text. [Merged fix MM-60541](https://github.com/mattermost/mattermost/pull/28620) |
| Sending from Mattermost’s drafts panel left a server copy that later reappeared. | The send path removed the synced draft after confirmed creation and added an end-to-end test. | For local drafts test confirmed send, lost acknowledgement and an intervening edit. Cross-device drafts need a separate server-deletion test before shipping. [Merged fix MM-69775](https://github.com/mattermost/mattermost/pull/38861) |
| Telegram Desktop users reported duplicate and stale chats in an unread folder. | The issue closed for inactivity. An upstream fix could not be established from the record. | Derive unread rows from the current room list. Keep an open read room in a separate section only while absent from the filtered set. [Issue 26561](https://github.com/telegramdesktop/tdesktop/issues/26561) |

## Scenario acceptance

| Starting state | Action | Observable result |
| --- | --- | --- |
| Several conversation names match | Open ⌘K, move down, press Return. Repeat after editing the query. | The highlighted conversation opens. Editing selects a valid result from the new list. |
| Current room has a draft while another has unread posts | Select Unread, open the unread room, let the badge clear, then return to All. | The current room remains available once. Switching filters preserves the open conversation and its draft. |
| Two users in a conversation | Choose 👍, verify the second user can see it, then choose it again. | Only the acting user's reaction toggles. The arbitrary shortcode path remains available. |
| A message is useful to the channel | Pin it, read the pinned list as the second user, unpin it. | Both clients observe the shared change, and opening a pin navigates to its post. |

Before calling this a daily-driver release, run these tasks with regular workspace users on their own Macs. Record assistance needed, wrong destinations, lost context, recoveries and task completion. Independently verify enterprise sign-in, clean signed installation and upgrade, notifications through an actual system banner, and a workday of memory and energy use.
