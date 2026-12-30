---
name: postroom-account-isolation
description: Review or change Postroom account and destination boundaries, membership revocation, and results returning after navigation or session changes.
---

# Account and destination isolation

- Trace the server, account, session generation and relevant team/channel/thread from initiation to application. Test A → B → A with the first A completion held. Matching a destination ID alone leaves the second A exposed to the first result.
- On membership loss, check visible content and pending actions for the affected scope, including results, media and staged saves where relevant. Require fresh exact membership before reopening protected content after reconnect or rejoin.
- Use [access-loss tests](../../../slint-client/src/tests/access_loss.rs), [media access tests](../../../slint-client/src/controller/media_access_test.rs) or [download tests](../../../slint-client/src/controller/downloads_test.rs) as the closest precedent. Assert that an unaffected account or neighboring destination still works.
