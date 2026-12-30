# Postroom

Postroom is a Rust desktop client for Mattermost with an original Slint interface. Channels, direct messages and replies share a window. The conversation gets the most space, with a thread alongside it when the window is wide enough.

Postroom pairs original 8-bit artwork with system fonts for messages. On macOS, press ⌘K to find a conversation. When both editors are visible, F6 moves between the channel and its thread without losing either draft. Each editor keeps its destination in view as you type.

Choose English or Russian, light or dark colors, message size and spacing in Appearance. Increase contrast and reduce motion independently, or follow the system settings on macOS.

The [Postroom guide](slint-client/docs/using-postroom.md) walks through finding attachments, returning to a search result, sharing a message link, checking delivery and organizing channel categories.

![Postroom channel with its thread open alongside the conversation](slint-client/docs/images/workspace.png)

These previews use Postroom’s Slint components and synthetic conversations. See the [compact thread](slint-client/docs/images/compact.png) and the [dark workspace](slint-client/docs/images/workspace-dark.png).

[![Made with Slint](https://raw.githubusercontent.com/slint-ui/slint/master/logo/MadeWithSlint-logo-whitebg.png)](https://slint.dev)

Apple Silicon macOS has the most extensive local checks. An earlier Linux x86-64 archive passed a clean Debian X11 startup check. Full Linux desktop acceptance and current Windows runtime verification remain open. See the [Apple Silicon workflow and shutdown preview](slint-client/docs/runtime-verification.md#apple-silicon-workflow-and-shutdown-preview) and [coverage report](slint-client/docs/coverage-report.md) for tested versions and remaining work.

## Development

The Postroom workspace lives in [slint-client](slint-client). It uses Slint 1.19.1 with the winit desktop backend. Build on a Mac with the Xcode Command Line Tools and Rust 1.95 or newer.

```sh
cd slint-client
cargo run --locked --release
```

The [Slint design study](slint-client/docs/slint-design.md) connects source-level findings from real applications to native interaction and regression tests. The [official Web and Desktop inventory](slint-client/docs/reference-inventory.md) covers the user-facing baseline, desktop integration and server-specific capabilities. The [workflow coverage matrix](slint-client/docs/coverage.md) tracks what a person can do on a Mattermost server and what each workflow needs to pass in the native client. It includes permissions, enterprise sign-in, files, search, calls and plugin behavior. The [desktop-client research](docs/desktop-client-review.md) records earlier findings and their original benchmarks.

## Install an Apple Silicon preview

Open [Postroom desktop in GitHub Actions](https://github.com/ivaseeq/mattermost-mac/actions/workflows/slint.yml), select a successful macOS ARM64 job, and download its **Postroom-macos-arm64** artifact. Record the full commit from the job's checkout log. For a pull-request run, use the merge SHA the job checked out. Unpack the artifact wrapper to get the Postroom ZIP and its companion checksum. GitHub's artifact digest covers the wrapper. The job does not publish an independent digest for the inner ZIP.

Use the [single-package verification and extraction steps](slint-client/e2e/README.md#verify-and-extract-the-macos-preview). Open the extracted **Postroom.app**, or move the verified preview to Applications if you want to keep it. The preview is ad hoc signed. Review requirements for [Developer ID signing and notarization](slint-client/docs/macos-signing.md) before distribution.

## Verify macOS installation and updates

For update and rollback verification with two local Apple Silicon ZIPs and their SHA-256 files, run the [isolated install smoke check](slint-client/e2e/README.md#mise-install-update-and-rollback).
It uses mise's local-file backend, verifies the extracted apps and tests both
a rejected update and rollback, without touching your installation or mise
configuration. The earlier Swift project's mise configuration does not install
Postroom.

## Earlier macOS releases

The 0.1 series contains the Swift/AppKit client. Its [installation, keyboard shortcuts and test instructions](SWIFT-CLIENT.md) apply to those releases. The two applications use different bundle identifiers.

## License

Postroom source is available under the [MIT license](LICENSE). The [Slint license distributed with Postroom](slint-client/licenses/LicenseRef-Slint-Royalty-free-2.0.md) covers the UI toolkit. See [third-party notices](slint-client/licenses/README.md) for package contents, source checks and the remaining distribution review.
