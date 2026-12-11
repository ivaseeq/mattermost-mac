# Mattermost feature coverage on macOS

The target is a Swift replacement for the existing desktop client. A user should be able to complete their existing workspace tasks after switching. Performance and interaction design are additional acceptance criteria. This inventory describes public alpha 3 (`d3ddd3e`). It is a baseline for development, not a percentage of feature parity.

| User workflow | What alpha 3 offers | What still requires work |
| --- | --- | --- |
| Sign in and manage workspaces | Password, token, MFA and browser OAuth login; switch teams in one session | Switch signed-in accounts and servers; verify enterprise SSO against an actual configured provider |
| Find and manage channels | Browse joined channels, switch conversations, create DMs and group DMs | Discover and join unjoined public channels; create public/private channels; invite, remove and inspect members; leave, edit or archive channels where permitted |
| Organize the sidebar | All and Unread, badge counts, local draft indicator | Server categories, favorites, custom ordering and mute controls |
| Read and write messages | Live timeline, local history, replies, edit/delete own posts, reactions, permalinks | Forwarding, explicit mark-unread, priority, reminders, scheduling and emoji discovery |
| Compose with team context | Plain text entry, inline Markdown and fenced-code display, file upload | Username and channel completion, formatting controls, slash-command execution and previews for richer post content |
| Catch up on activity | Open a thread beside its channel, receive native DM and mention notifications | Recent mentions view; followed-thread inbox, follow/unfollow and thread read state |
| Return to unfinished work | Local channel/thread drafts and attachments survive relaunch | Drafts overview and cross-device draft synchronization, including edits from the web client |
| Retrieve decisions | Team message search, copy link, server-backed shared pins | Private saved messages, search filters UI and file search |
| Work with files | Upload, basic image thumbnails, download | Channel file browser, richer preview and complete coverage of server-configured file workflows |
| Manage identity and attention | Session identity, connection status, app notification permission | User profile, presence/status controls, per-channel and account notification preferences |
| Calls and workspace integrations | Open the conversation in the default browser | In-client calls and screen sharing, plugin and integration workflows enabled on the target server |
| Use desktop-specific features | Native keyboard shortcuts, resizable window, adjustable text size | Multiple server workflows, notification behavior with Focus and cold launch, accessibility and keyboard coverage across message actions |

For each missing workflow, first perform the task in the official client against the configured test server. Record the server version, enabled feature or plugin, account role, starting state and observable outcome. Repeat in the native client with equivalent accounts. Separate unavailable server capabilities from native gaps, and record browser handoffs explicitly. A working component or passing unit suite alone does not establish that its user workflow is complete. Additional discovery is needed for organization-specific extensions.

References: [Mattermost end-user guide](https://docs.mattermost.com/end-user-guide/end-user-guide-index), [channels](https://docs.mattermost.com/end-user-guide/collaborate/collaborate-within-channels), [threaded discussions](https://docs.mattermost.com/end-user-guide/collaborate/organize-conversations), [saved items and pins](https://docs.mattermost.com/end-user-guide/collaborate/save-pin-messages), [calls and screen sharing](https://docs.mattermost.com/end-user-guide/collaborate/audio-and-screensharing), [previous Mac UX and performance observations](desktop-client-review.md).
