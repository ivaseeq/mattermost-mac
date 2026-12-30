---
name: postroom-mattermost-contract
description: Implement or verify Postroom behavior that depends on Mattermost REST, WebSocket events, membership, server policy, or plugins.
---

# Mattermost contracts

- Match the route, response or event against the exact server version and effective policy. Record edition or image digest, role and membership where they affect the result. Check enabled and denied or absent behavior for gated capabilities.
- Keep synthetic HTTP behavior, stock server behavior and custom server or plugin behavior separately attributable. Follow the [fixture procedures](../../../slint-client/e2e/README.md) and reuse the relevant [mm-client contract tests](../../../slint-client/crates/mm-client/tests).
- For shared mutations, use an independent permitted session to read back the exact affected object. For personal preferences, use a second authenticated session of the same synthetic account when that matches the contract.
