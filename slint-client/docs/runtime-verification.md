# Verified Postroom workflows

These observations apply to the commits and paths below. The [reference inventory](reference-inventory.md) also lists workflows still needed for a full desktop replacement.

## Native window on Apple Silicon

The macOS driver operated the packaged, ad hoc signed Postroom.app built from `6b82ac6` against an isolated custom Mattermost 12.0.1 server. Two synthetic accounts participated. The test signed in with a password, found a channel, sent a message from the native editor and saw the peer's response in the open thread. Return inside the editor and explicit Send were tested separately. Closing the thread by pointer and Escape restored focus, and Return on that focused control reopened it. An unsent draft remained in the correct channel after visiting another conversation. [Driver and fixture procedure](../e2e/README.md)

One run measured 668 ms between sign-in and a usable channel search, 822 ms between the peer's send and the visible thread reply, and 7 ms between reselecting the channel and observing the restored draft. These are single task observations. In the same session three samples five seconds apart showed a summed process-tree physical footprint of 181.83, 181.88 and 181.88 MiB. The process tree contained one process. Compare multiple runs on matched workloads before making a relative performance claim. [macOS footprint sampler](../../scripts/sample-app-footprint.swift)

## Backend workflows on the custom server

- Two accounts exchanged a channel post and thread reply. The backend verified its WebSocket invalidations, creation markers and collapsed-thread semantics. [Live integration tests](../crates/mm-client/tests/live.rs)
- Two accounts exercised search, save, removal, opening an original reply and permissions. The fixture exposed a preference-route error after a successful save. The corrected route passed the same readback test and preserved separate users' saved lists. [Search and saved items](../crates/mm-client/tests/actions.rs)
- A file-only post and a reply with an attachment were sent using ordinary accounts. The receiving member downloaded the bytes. The native Mac file chooser requires its own UI interaction check. [Files](../crates/mm-client/tests/files.rs)
- The reactions check exercised adding and removing the acting user's reaction while preserving the other user's entry. [Reactions](../crates/mm-client/tests/reactions.rs)

## Remaining evidence

The packaged interaction above covers specific daily tasks. Browser sign-in on a configured enterprise IdP, full plugin UI, live two-party media, screen sharing, foreground notification policy, organizations with multiple signed-in workspaces and participant preference comparisons each require separate end-to-end evidence. Use the [design study](slint-design.md) for matched usability tasks and the [coverage study](coverage.md) for scenario boundaries.
