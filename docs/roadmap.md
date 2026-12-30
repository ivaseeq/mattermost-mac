# Postroom roadmap

The release target is a complete desktop replacement. The order below prioritizes safe everyday workflows and allows parallel integration. The [action matrix](../slint-client/docs/coverage.md) describes the baseline and outstanding evidence for each task.

## Work and dependencies

| Direction | Work and integration dependencies |
| --- | --- |
| Architecture and integration | Coordinate interface changes and scoped account context; split the controller incrementally as features land. Use the built artifact from the integrated revision as the release reference. |
| Product audit | Maintain the 23 reference groups, action-level acceptance, Swift regressions, custom capabilities and the [legacy migration audit](legacy-migration.md). Update evidence with the corresponding implementation. |
| Design and UX | Evolve Slint tokens and native interactions. Follow the [product interaction decisions](product.md#interaction-decisions) for task comparisons, native renders and independent design feedback. |
| Authorization | Retest the integrated TOTP challenge and retry on the candidate. Reuse the isolated SSO preflight when implementing and testing the supported return path. Account lifecycle and scoping precede multi-workspace claims. |
| Navigation | Expand channel discovery, creation, sidebar organization and member management. Enable multi-workspace routing after account scope is shared across requests, storage and windows. |
| Conversation | Restore Swift message actions and autocomplete, then extend the editor and richer send modes. Confirm uncertain-send reconciliation, locale and IME before adding more ways to send. |
| Sync | Retest channel and thread unread behavior on the integrated candidate. Extend catch-up, receipts and server drafts with scoped data and ordered invalidation. Retest existing outbox and revoke paths. |
| Search and activity | Extend search, pins, mentions and followed threads on the shared authorized exact-target route. Verify limits, stale routes, read state and context return. |
| Media | Verify multiselect, paste and gallery against their remaining acceptance cases. Complete drop, Quick Look, transfer queue and safe retries. Verify real native dialogs and bytes on each target. |
| Desktop | Implement per-workspace notifications and permissions, Dock and exact activation. Extend link routing, windows, settings, accessibility and platform-specific lifecycle. |
| Enterprise | Add capability gating, then exercise real Calls and configured plugins with versioned adapters or isolated web UI. Validate custom identity and restrictions on separate fixtures. |
| QA and performance | Maintain isolated stock and custom fixtures with synthetic datasets and distinct roles. Coordinate heavy Linux, build and server work on the designated test host and native checks on their respective platforms. |
| Release engineering | Verify CI, artifacts, license and provenance for one shipping revision. Exercise mise install, update, failed upgrade, rollback and uninstall with preserved data where required. |

The [legacy migration audit](legacy-migration.md) records `3af310a`, the initial integration base. Keep legacy source available until each relevant behavior has an equivalent or open action. The integration owner resolves shared changes, verifies the combined artifact and updates the integration PR after local validation and independent review.

## Required integrated scenarios

For the current Apple Silicon checkpoint, use one [verified macOS preview](../README.md#install-an-apple-silicon-preview). Record its source SHA, package digest and native results in the [runtime log](../slint-client/docs/runtime-verification.md) and link the applicable actions in the [matrix](../slint-client/docs/coverage.md). Read the generated report against its named revision. The full cross-platform criteria remain under [release gates](#release-gates).

- Password, allowed token, TOTP success/reject/retry, configured SSO, expired session and restored identity; two simultaneous servers with identical room names.
- Two accounts exchange posts and replies, edit, delete, react and pin. A network cut before send and a lost response after server acceptance give no lost confirmed post and no client-created duplicate. Restart with drafts and pending sends intact.
- A notification opens the exact destination without falsely clearing another channel. Revoke private-room access while disconnected, then verify stale views, routes, files and persistent data are denied or purged as required.
- Page large histories with stable position during peer arrivals and mixed heights. Run parallel file uploads with cancel/retry and a full destination disk.
- Compose in English, Russian and an IME, then complete daily flows by keyboard and native assistive technologies. Exercise real Calls and configured plugin workflows.
- Install in a clean profile, update, reject an altered or failing update, roll back with preserved data, and uninstall. Run the actual packages on Apple Silicon, Linux and Windows.

Record API, component, packaged workflow and review evidence separately. Pin source revision, artifact SHA, OS, server build and configuration, roles, setup, visible result, server readback and cleanup. Positive and denied/absent cases must reflect each capability's actual policy and role. The [runtime log](../slint-client/docs/runtime-verification.md) records earlier narrower results.

## Performance gates

| Apple Silicon metric | Release target |
| --- | --- |
| Idle process-tree physical memory in small channel | ≤ 200 MiB |
| Memory advantage on matched realistic workload | ≥ 50% vs official Mattermost Desktop |
| Warm open of cached channel, p95 | ≤ 100 ms |
| Keystroke to paint, p95 | ≤ 32 ms |
| Cold start to usable local UI, p95 | ≤ 1.5 s |
| Stabilized idle CPU, mean | < 1% of one core |
| Lost confirmed posts or client-created duplicates in control tests | 0 |

Benchmark on the same hardware, display, account policy, data and workload. Record artifact versions, cache state, operation boundaries and distributions. Cover 200+ joined channels, a 100,000-post history, multiple servers, active file transfers and a workday soak. Measure energy, scrolling, memory growth, request volume and responsiveness under live traffic. The earlier small-channel run on an M5 measured 179.76 MiB against 628.23 MiB for Desktop 6.4.1 across two launches per app. It is evidence for that narrow load, with realistic workloads and CPU still open. [Measurement log and reproduction](../slint-client/docs/runtime-verification.md#matched-idle-physical-footprint-on-macos).

## Release gates

- Every in-scope action is complete and verified at all applicable levels on the release revision, including Swift regressions, stock Mattermost and enabled workflows on the isolated custom build.
- All required integrated scenarios pass. No open critical defects, lost data, account isolation failures or incorrect access presentation.
- Measured performance meets the targets and matched UX tasks validate the improvement. Run independent code, privacy, license and distribution reviews.
- CI and distributed artifacts correspond to the release revision. mise install, update, rollback and uninstall pass. Supported workflows and real platform limitations are documented.
