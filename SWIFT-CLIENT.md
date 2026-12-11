# Mattermost Mac

A native macOS client for Mattermost. Read a channel, open a thread alongside it, and keep your place when you return. Conversations use an AppKit message list and text editor inside a SwiftUI window.

![Channel with a thread open in the native Mac client](docs/conversation.png)

## Installation

The [releases page](https://github.com/ivaseeq/mattermost-mac/releases) hosts the Apple Silicon build for macOS 15 or later. Download the ZIP, extract **Mattermost Mac.app** and move it to Applications. Alpha archives are ad hoc signed. A Developer ID signature and Apple notarization are still release milestones. You can also build from source with full Xcode.

To install the pinned release with mise, run the following from the repository on an Apple Silicon Mac. The project configuration specifies the archive and its SHA-256 checksum. You can open the installed bundle directly or add it to Applications in Finder.

```sh
cd Packaging
mise trust ./mise.toml
mise install github:ivaseeq/mattermost-mac
open "$(mise where github:ivaseeq/mattermost-mac)/Mattermost Mac.app"
```

Enter your server's HTTPS address, including its installation path if applicable. Sign in with a username and password, MFA, an access token, or browser OAuth. Browser sign-in uses a public OAuth client with PKCE and the following callback.

```text
http://127.0.0.1:47673/oauth/callback
```

With dynamic client registration enabled, the application obtains a client ID. Otherwise enter a public client ID registered on your server for the same callback. The browser handles the identity provider. The client stores its session in the macOS login Keychain.

## Using the client

| Action | How |
| --- | --- |
| Switch conversation | Press **⌘K**, type part of a name, choose a result with ↑ or ↓, and press Return. |
| Catch up | Select **Unread** above the sidebar. The open conversation stays available as its unread count clears. |
| Join or create a channel | Choose **Browse Channels** to find a public channel in the selected team. Use the adjacent **+** to create a public or private channel when your role permits it. |
| Follow a conversation | Open a thread and choose **Follow**. The **Threads** sidebar item lists followed conversations and lets you filter for unread replies. |
| Review personal mentions | Open **Recent Mentions** and select a result to return to the original post or reply. |
| Save something privately | Choose **Save for Later** from a message’s actions. Reopen the original from **Saved Messages** in the sidebar. |
| Mention a teammate or channel | Type **@** or **~**, then part of the name. Choose a suggestion with the arrow keys and insert it with Tab or Return. |
| Acknowledge a message | Open its reaction button and choose an emoji. Choose your reaction again to remove it. |
| Find a shared decision | Choose **Pin to Channel** in the message menu. Open **Pinned Messages** in the toolbar to revisit it. |
| Find a message | Press **⌘F** and search the active team. Select a result to open it in context. |
| Write or reply | Press **⌘L** to focus the composer. Return sends. Shift-Return inserts a new line. |
| Open a thread | Use the reply button on the message. Escape closes the thread. |
| Share a file | Drop a file on the editor, paste a copied file, or use the paperclip. |
| Adjust text size | Open Settings with **⌘,**. |
| Use workspace plugins or calls | Choose **Open Conversation in Browser** from the account menu. |

The sidebar includes channels, private conversations, group messages and unread counts. The message menu supports reactions, edits, deletion and copying a permalink. Enable notifications in the account menu for mentions and direct messages while the app is running. Clicking a notification opens its conversation.

Recent history and drafts are stored in the user's Application Support directory, scoped to the server and account. Explicit sign-out erases that account's cache. An expired session brings back the sign-in screen and preserves drafts. When a send has an uncertain outcome, the client records its identifier and checks server history for the original post. A new copy requires explicitly discarding the unconfirmed attempt.

See the [workflow verification and remaining coverage](docs/workflow-verification.md) for tested scenarios and planned compatibility work.

## Build and verification

Use full Xcode 26 or newer with its default Swift toolchain. The release target is macOS 15. The package pins the [MattermostSwift SDK](https://github.com/randomsnowflake/MattermostSwift/tree/0.1.0).

```sh
swift test
scripts/package-app
```

The packaging script writes a ZIP and SHA-256 checksum under `dist/`. The archiver includes the licenses and verifies the bundle signature. To use a Developer ID signing identity, set `SIGN_IDENTITY` before running the script.

### Real-server tests

The fixture runs Mattermost Team Edition 11.11.5 and PostgreSQL 16 in an isolated Docker Compose project. It binds a random loopback port and creates two synthetic users in one team. Use Docker Compose and Python 3 to run the suite.

```sh
mkdir -p tmp
python3 integration/fixture.py up local tmp/fixture.env
(
    . tmp/fixture.env
    MM_TEST_WINDOW=1 swift test --no-parallel
    scripts/test-ui
)
python3 integration/fixture.py down local tmp/fixture.env
```

To exercise a compatible custom build, set `MM_TEST_SERVER_IMAGE` and optionally `MM_TEST_DATABASE_IMAGE` before provisioning. Pin a digest to reproduce the same build. Each fixture starts with an empty database. Integration scenarios share the two accounts and run serially.

The native window test drives the AppKit editor, verifies delivery through a second account, observes the visible incoming row and reconstructs the window with its saved draft. Hosted CI runs this scenario.

Use a fresh, interactive macOS test account with Accessibility permission for the separate XCUITest. It launches the application, signs into the local server, sends a message from the editor, receives a second user's reply and checks draft restoration after relaunch. Other integration tests cover threads, files, reactions, search, OAuth and delivery recovery. Unit tests cover cache isolation, deep links, paginated history and invalid sessions. Generated fixture credentials stay in the private environment file. Teardown removes the containers, database volume and file.

### Reproduce the window benchmark

```sh
mkdir -p tmp
python3 integration/fixture.py up profile tmp/profile.env
(
    . tmp/profile.env
    python3 integration/seed-profile.py profile
    swift run -c release -Xswiftc -DMMAC_BENCHMARK MattermostMac
)
python3 integration/fixture.py down profile tmp/profile.env
```

The benchmark opens the native window and exercises a workspace with 100 generated channels and 50,000 posts. It reports 36 warm channel switches, 240 display-link intervals during scrolling, process CPU over a 12-second idle sample, and physical memory footprint before and after another pass through the working set. Display-link intervals measure scheduling on the UI thread. Run on a fixed, awake display for comparable results.

On a MacBook Air M5 with 16 GB RAM and macOS 27.0.1, the release benchmark at `d3ddd3e` measured 92 ms p95 for a warm channel switch, 16.7 ms p95 between display-link callbacks, 0.10% CPU during the idle sample, and 62.0 to 64.1 MiB physical footprint. The 12-channel working set and test dataset above define this result.

The [desktop client review](docs/desktop-client-review.md) records feature coverage, upstream bugs, their resolutions and remaining daily-use checks.

## Roadmap

| Milestone | Acceptance |
| --- | --- |
| Public alpha | Installable Apple Silicon build, real-server message exchange, recovery tests, and reproducible window measurements. |
| Compatibility beta | Repeat the two-user scenarios on supported server versions and custom builds. Cover enterprise sign-in, notifications after cold launch, and VoiceOver navigation with a real workspace. |
| Stable Mac distribution | Developer ID signing, notarization, a verified clean installation and upgrade, and a longer battery and memory run on a second Mac. |

[CI runs](https://github.com/ivaseeq/mattermost-mac/actions) publish the Apple Silicon bundle and run release checks. This project is independent of Mattermost, Inc. Source and bundled SDK licensing are documented in the MIT [license](LICENSE) and the application bundle.
