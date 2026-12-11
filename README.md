# Mattermost Workspace

A Tauri desktop client for Mattermost. Open your team's server in a dedicated window and use the web client that ships with that server, including its configured sign-in page, channels, threads and web plugin components. The client adds desktop interactions to that workspace.

## Product goals

- Preserve the workflows available in the selected workspace. Compare changes with the official web client on the same server, with the same role and settings.
- Make frequent actions easier to reach by keyboard and mouse. An improvement to a conversation must preserve the reading position, draft, focus and access to the original controls.
- Measure memory across the application and its WebView processes, switch latency, scrolling and typing under equivalent workloads. A small download alone says little about the cost of an open workspace.
- Support macOS, Windows and Linux with Tauri 2. Record build results and interactive checks for each platform separately.

The local launcher lives in `desktop/launcher`. The workspace authenticates through the server's own sign-in flow. For a first connection, enter the server address, including any installation prefix. Use HTTPS for a remote workspace. HTTP loopback addresses are available for local test servers.

## Develop

Use a Rust toolchain, Node.js and the operating-system build prerequisites for Tauri 2. The launcher and workspace enhancements are plain JavaScript. The shell uses the dependencies recorded in the Rust lockfile. From the repository root:

```sh
cargo test --locked --manifest-path desktop/src-tauri/Cargo.toml
node --test desktop/tests/launcher.test.cjs
desktop/scripts/tauri-cli dev
```

On Apple Silicon, `desktop/scripts/package-macos` creates and verifies a ZIP and SHA-256 file under `desktop/dist`. Preview bundles use an ad hoc signature. [Tauri prerequisites](https://v2.tauri.app/start/prerequisites/).

## Earlier Mac client

The 0.1 releases contain the SwiftUI/AppKit application. Its build instructions, verified workflows, installation pin and benchmark results are in the [Swift client guide](SWIFT-CLIENT.md). The [desktop interaction review](docs/desktop-client-review.md) records the original usability goals and upstream bugs that informed the design.
