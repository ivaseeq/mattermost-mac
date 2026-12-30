---
name: postroom-reliability
description: Work on Postroom drafts, outbox recovery, send acknowledgements, and persistence or cancellation during quit.
---

# Drafts, delivery and quit

- Follow the durable draft and pending send through [draft I/O](../../../slint-client/src/draft_io.rs), [outbox storage](../../../slint-client/crates/local-state/src/outbox.rs) and [controller send tests](../../../slint-client/src/controller_send_test.rs). Keep the original account, destination and draft revision on each attempt. An acknowledgement clears only its captured revision, even if a newer edit has identical text.
- Reconcile uncertain delivery using the stable attempt marker before retry. For a lost response after server commit, assert one total POST, one resulting post, and the exact newer draft after reconciliation.
- Check the relevant [shutdown path](../../../slint-client/src/shutdown.rs) for both window Close and application Quit. Distinguish an explicit discard from a normal exit. Verify the last accepted write on disk and inspect an actual relaunch when claiming recovery. Keep cancellation of unrelated transfers from delaying draft handling.
