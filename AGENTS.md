# Postroom

Postroom is an open-source Rust and Slint replacement for Mattermost Desktop. Apple Silicon macOS is the primary platform. Linux and Windows also require native runtime acceptance. [Product scope](docs/product.md), [roadmap](docs/roadmap.md), [action matrix](slint-client/docs/coverage.md).

## Implementation

- Develop in the existing `slint-client` workspace. Keep the conversation and shell native. Put Mattermost REST and WebSocket contracts in `mm-client`, versioned durable data in `local-state`, and UI-free OS integration behind platform boundaries.
- Scope requests, receipts, subscriptions, state, credentials, caches, outbox and files by server and account, and by team/channel/thread where applicable. Obsolete responses cannot alter the active destination. Recheck membership after reconnect and before opening stale links, results or transfers.
- Preserve existing drafts and pending sends across migration and rollback. Keep a send associated with its original destination and reconcile uncertain delivery before retry. Only clear the acknowledged draft revision. Read receipts require the actual visible conversation and current read policy.
- Keep network, disk and media decoding off the UI thread. Bound queues and caches. Discover effective capabilities from server configuration, roles, channel and plugin state. Use the system browser for supported identity flows with a verified callback that coexists with official Desktop.
- Use native UI or a documented plugin adapter where available. Keep executable web extension UI isolated with scoped access. Preserve native navigation and draft context when handing actions to a browser or extension.
- Follow the established [Slint design](slint-client/docs/slint-design.md) and [interaction decisions](slint-client/docs/ux-decisions.md). Review major UI changes in real renders and exercise the task with keyboard, compact layouts and relevant assistive technology.

## Evidence and integration

- Work in the assigned worktree and branch. Keep ownership boundaries, coordinate shared contracts and preserve concurrent work. The integration owner combines branches, verifies the combined artifact and controls publication.
- Run heavy builds, Linux suites and server integration on the designated test host. Use isolated stock and custom servers, disposable profiles and synthetic accounts with distinct roles. Run native UI checks on each target OS. Keep real accounts, closed server code, private addresses, credentials and private discussions out of the repository and shared evidence.
- Update the [action matrix](slint-client/docs/coverage.md) with source-backed progress and run `python3 slint-client/docs/validate_coverage.py --check`. Record the exact source revision and package digest, OS, effective server version and policy, role, observable result, server observation and follow-up for applicable levels. Keep older results scoped to their artifacts.
- Require independent review for release decisions, including privacy, licenses and distribution. Verify installation, update, failure recovery and rollback together with functional and performance gates.
