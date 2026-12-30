# Postroom

Postroom is an open-source Rust and Slint replacement for Mattermost Desktop. Apple Silicon macOS is the primary platform. Linux and Windows also require native runtime acceptance. [Product scope](docs/product.md), [roadmap](docs/roadmap.md), [action matrix](slint-client/docs/coverage.md).

## Project skills

Read the applicable skills before working on a change. Pass the selected skills, task boundaries and verification constraints to any subtasks. Make reversible decisions autonomously within the authorized scope.

- Drafts, outbox, send acknowledgement and quit → [postroom-reliability](.agents/skills/postroom-reliability/SKILL.md).
- Account and route boundaries, access revocation and stale work → [postroom-account-isolation](.agents/skills/postroom-account-isolation/SKILL.md).
- Mattermost REST, WebSocket, policy and fixture behavior → [postroom-mattermost-contract](.agents/skills/postroom-mattermost-contract/SKILL.md).
- Slint interactions, focus, layout and accessibility → [postroom-native-ux](.agents/skills/postroom-native-ux/SKILL.md).
- Regression reproduction and coverage evidence → [postroom-regression](.agents/skills/postroom-regression/SKILL.md).
- Packaged native workflows, relaunch and acceptance evidence → [postroom-acceptance](.agents/skills/postroom-acceptance/SKILL.md).

## Implementation

- Develop in the existing `slint-client` workspace. Keep the conversation and shell native. Put Mattermost REST and WebSocket contracts in `mm-client`, versioned durable data in `local-state`, and UI-free OS integration behind platform boundaries.
- Scope requests, receipts, subscriptions, state, credentials, caches, outbox and files by server and account, and by team/channel/thread where applicable. Obsolete responses cannot alter the active destination. Recheck membership after reconnect and before opening stale links, results or transfers.
- Preserve existing drafts and pending sends across migration and rollback. Keep a send associated with its original destination and reconcile uncertain delivery before retry. Only clear the acknowledged draft revision. Read receipts require the actual visible conversation and current read policy.
- Keep network, disk and media decoding off the UI thread. Bound queues and caches. Discover effective capabilities from server configuration, roles, channel and plugin state. Use the system browser for supported identity flows with a verified callback that coexists with official Desktop.
- Use native UI or a documented plugin adapter where available. Keep executable web extension UI isolated with scoped access. Preserve native navigation and draft context when handing actions to a browser or extension.
- Follow the established [Slint design](slint-client/docs/slint-design.md) and [interaction decisions](slint-client/docs/ux-decisions.md). Review major UI changes in real renders and exercise the task with keyboard, compact layouts and relevant assistive technology.

## Evidence and integration

- Follow the [contribution workflow](CONTRIBUTING.md) and pass its issue, PR and evidence conventions to applicable subtasks.
- Work in the assigned worktree and branch. Keep ownership boundaries, coordinate shared contracts and preserve concurrent work. The integration owner combines branches, verifies the combined artifact and controls publication.
- Run independent component work, UX, tests, reviews and research in parallel. Assign one owner per edited file and isolate worktrees and test state. Send each ready commit SHA for checks and independent review immediately. When blocked or finished, take the next unclaimed independent task while other work continues.
- Run developer builds and other heavy checks as temporary workloads in the designated project environment. Verify the execution context and namespace before starting. Create or reuse build caches within that environment, give concurrent writers separate caches, and keep credentials and test data out of caches. Clean up only the temporary resources you created.
- Targeted functional E2E checks on a real Mac are allowed with a verified package, an isolated test profile and synthetic accounts. Preserve real data and system settings, respect OS permissions and avoid disrupting normal use. Follow [postroom-acceptance](.agents/skills/postroom-acceptance/SKILL.md) for native acceptance on each target OS.
- Use isolated stock and custom servers, disposable profiles and synthetic accounts with distinct roles. Keep real accounts, closed server code, private addresses, credentials and private discussions out of the repository and shared evidence.
- Update the [action matrix](slint-client/docs/coverage.md) with source-backed progress and run `python3 slint-client/docs/validate_coverage.py --check`. Record the exact source revision and package digest, OS, effective server version and policy, role, observable result, server observation and follow-up for applicable levels. Keep older results scoped to their artifacts.
- Require independent review for release decisions, including privacy, licenses and distribution. Verify installation, update, failure recovery and rollback together with functional and performance gates.
