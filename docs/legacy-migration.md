# Legacy migration audit

Inventory at the `3af310a` Slint integration base. Archive refs can be enumerated with `git for-each-ref refs/archive/legacy`. The left/right comparison uses `git rev-list --left-right --count 3af310a...<tip>`. The last column maps behavior to the [action matrix](../slint-client/docs/coverage.md). A ref may be in the base's Git ancestry while its implementation is Swift or an earlier Slint snapshot. Ref deltas establish lineage. Action evidence establishes parity.

## Archived refs

| Suffix under `refs/archive/legacy/` | Tip | Base-only / tip-only commits | Useful behavior or evidence | Postroom disposition |
| --- | --- | ---: | --- | --- |
| `OP/alpha4-arm64-ci` | `4f2ae87` | 76 / 1 | Swift macOS 15 rebuild pinned to alpha 4 | Keep pinned toolchain, source and architecture checks as release-test inputs for `D06.mac-trust`. |
| `OP/alpha4-packaging` | `255f184` | 76 / 0 | Same Swift baseline as archived main | Use the release and fixture lessons under `D06.install` and `D06.update`. This ref adds no separate branch delta. |
| `OP/channel-discovery` | `4715c69` | 96 / 0 | Swift browse, join and public/private creation with live tests | Port behavior under `F05.browse`, `F05.join`, `F05.create-public` and `F05.create-private`. |
| `OP/channel-members` | `a4fce7e` | 95 / 0 | Swift member list, add/remove and role-sensitive flows | Port interactions and integration cases under `F05.members`, `F05.add-member`, `F05.remove-member` and `F05.member-role`. |
| `OP/composer-formatting` | `255f184` | 76 / 0 | Same baseline as archived main; separate formatting worktree patch | Use patch P1 under `F08.format`. |
| `OP/mark-unread-forward` | `0358d53` | 76 / 3 | Swift explicit unread, public link forwarding and audience-dependent previews | Slint explicit unread has scoped evidence. Port comment/destination selection and verify private audience controls under `F06.forward` and `F06.private-preview`. |
| `OP/native-client` | `ed8e6b7` | 133 / 6 | Swift native workspace, OAuth/PKCE, capped history, outbox, file drop and session cancellation | Use as regression source for `D02.sso-return`, `F02.page`, `F03.outbox`, `F08.drop` and `D01.permissions`. Retain current Slint send reconciliation and verify the server-approved callback separately. |
| `OP/notification-parity` | `70c0219` | 76 / 1 | Swift user/channel preference resolution and native notifications | Reuse policy cases under `F10.channel-notify` and `D03.mention-alert` through `D03.preview`. Current DM alert evidence is narrower. |
| `OP/postroom-totp` | `3af310a` | 0 / 0 | Points at integration base; the ref itself contributes no newer TOTP commit | Reconcile the separate TOTP implementation and P6 against built-in challenge UI. Close `F01.mfa` on real synthetic enrollment and the final package. |
| `OP/private-drafts` | `d4430f9` | 85 / 0 | Swift route intent fencing and live navigation regressions | Compare Slint epoch/destination fences under `F02.late-selection` and `F07.open-original`. Use P2 for the draft list and cross-device draft design. |
| `OP/sidebar-categories` | `067b400` | 81 / 0 | Swift server sidebar categories, ordering and merged navigation | Port organization and preference convergence under `F05.favorite`, `F05.category`, `F05.order`, `F05.collapse` and `F05.mute`. |
| `OP/slint-actions` | `52c4e21` | 76 / 2 | Search/save readback and invalidating forbidden results | Use current search/saved actions; retain account-private saves and revocation cases under `F07.saved` and `F04.revoke-live`. |
| `OP/slint-backend` | `354b38a` | 66 / 2 | REST search, post metadata and collapsed-thread counts | Use mm-client and current CRT/thread handling for `F03.collapsed`, `F04.badges` and `F07.message-search`. |
| `OP/slint-controller` | `ffe77f5` | 76 / 3 | Native entry point, fenced reads and message-based anchors | Current controller binds these operations; retain out-of-order and read visibility scenarios in `F02.anchor`, `F02.late-selection` and `F04.channel-read`. |
| `OP/slint-coverage` | `57b7be1` | 76 / 2 | Earlier Slint workflow acceptance, UX precedents and regression cases | Carry forward the action matrix, source evidence, compact-window and read-state scenarios. |
| `OP/slint-design` | `935e0a0` | 76 / 5 | Native layout, keyboard focus, stable actions and viewport restoration | Use current Slint components and retain compact/reading regressions in `F02.anchor`, `F10.keyboard` and `D04.overlay`. |
| `OP/slint-e2e` | `05f798c` | 76 / 4 | Synthetic native package driver, keyboard and thread focus, memory sampler | Retain current driver and matched measurement protocol; compare P5 before extending `F03.reply` and `F10.keyboard`. |
| `OP/slint-media` | `14d6daa` | 76 / 1 | Native upload, download and attachment routing | Use current media backend; keep `F08.attach`, `F08.remove-file` and `D05.save` with platform-specific gates. |
| `OP/slint-mfa` | `20b6001` | 39 / 0 | Slint common ancestor used by MFA work | Compare P6 to the current challenge semantics under `F01.mfa`. |
| `OP/slint-package` | `f11eeff` | 76 / 1 | Portable preview packaging and verification | Preserve provenance, signatures and extraction checks under `D06.install` and `D06.mac-trust`. |
| `OP/slint-reactions` | `3eb8723` | 76 / 2 | Native reaction round trip and copy permalink | Use current implementation with peer mutation checks under `F06.reaction-add`, `F06.reaction-remove` and `F06.copy-link`. |
| `OP/slint-rich-body` | `ce33190` | 48 / 1 | Native fenced code and prose rendering | Use existing renderer and extend `F08.markdown-inline`, `F08.code-blocks` and `F08.code-copy`. |
| `OP/slint-storage` | `e89f1d1` | 76 / 3 | OS credential storage, draft persistence, uncertain sends and sign-out | Use current local-state and preserve migration/readback cases under `F01.sign-out`, `F03.draft-channel`, `F03.draft-thread` and `F03.outbox`. |
| `OP/tauri-composer` | `56a4950` | 76 / 1 | Keyboard switch between channel and thread editors | Port behavior as native focus routing under `F03.switch-editor`. |
| `OP/tauri-desktop-e2e` | `333e339` | 76 / 2 | Native macOS window driver plus browser scenarios | Reuse task, focus and observation patterns under `F10.keyboard`, `D04.overlay` and `D06.install`. |
| `OP/tauri-packaging` | `123b2fe` | 76 / 2 | Desktop Linux Debian and Windows NSIS packaging plus fixture checks | Use release verification patterns under `D06.linux-start`, `D06.windows-start` and `D06.update`. |
| `OP/tauri-reading` | `f3e6a58` | 76 / 1 | Accessible reading mode in the desktop workspace | Retain reading mode and keyboard return under `F02.reading-mode` and `F10.keyboard`. |
| `OP/tauri-shell` | `34f14d5` | 76 / 3 | Approved origins, localized launcher, loaded preference fencing and startup restore | Use as regression source for `D01.manage`, `D01.restore`, `D02.external`, `D06.managed-policy` and `F10.language`. |
| `OP/tauri-sidebar` | `83304a4` | 76 / 28 | Shell verification and documented native commands, editor focus and reading mode | Carry over role and launcher boundaries, command routing and content focus into `E02.web-surface`, `D04.palette` and `F02.reading-mode`. |
| `OP/tauri-workspace-enhancements` | `8a13244` | 76 / 1 | Keyboard command palette and compact workspace navigation | Port native routing under `D04.palette` and `F02.switcher`; preserve shortcut ownership from P3. |
| `OP/workspace-unread-performance` | `255f184` | 76 / 0 | Same Swift baseline as archived main | Retain Swift unread and performance cases under `F04.channel-unread`, `F04.badges` and the matched performance protocol. |
| `feature/native-client` | `edebf04` | 76 / 1 | Swift availability and custom status controls | Port Web convergence, status expiry and capability cases under `F10.availability` and `F10.status`; P4 carries additional unrelated search and keyboard work. |
| `integration/slint-desktop` | `3af310a` | 0 / 0 | Slint integration base | Use as implementation baseline. Check concurrent TOTP and unread changes in the central integrated artifact. |
| `integration/tauri-desktop` | `ac7b182` | 76 / 30 | Combined launcher, reading mode, focus, packaging, desktop tests and command palette | Use the corresponding entries above for behavior and tests and keep Web extension UI isolated per `E02.web-surface`. |
| `main` | `255f184` | 76 / 0 | Retained Swift reference and package baseline | Use SWIFT-CLIENT.md and Swift code/test evidence as the historical regression source across the matrix. |

## Worktree patches

The six patch files were inspected from `postroom-migration` in the shared Git directory. Identify them by base and SHA-256 so the audit can be checked without publishing machine-specific paths or worktree labels. Evidence here comes from static patch inspection. No patch was applied or executed.

| Patch | Base | SHA-256 | Behavior and migration decision |
| --- | --- | --- | --- |
| P1 | `255f184` | `a0588e514990b7446f9798c11bfa5d03ba587ead6d2c36592a834fef496710db` | Swift formatting commands and undo, selected UTF-16 ranges, multiline quote and fences, escaped links and literal Markdown through both editors. Reimplement and port these acceptance cases for `F08.format` and `F08.rich-editor`. |
| P2 | `d4430f9` | `94048a6b31fed31b5865e889be0d7238ecbe0174063c4df0f3ba66b9d83e90b3` | Swift Drafts index including attachment-only and legacy drafts, server read/copy/dismiss, policy and membership checks and late-refresh fences. Use for `F03.draft-list`, `F03.draft-sync`, `F03.draft-conflict` and `F04.revoke-purge`. Server read/copy is a starting behavior for full bidirectional convergence. |
| P3 | `8a13244` | `960dcc254db13e0f9607de96dd7a3c66e4d0a631c4c02f4c1ff78cda21c63f76` | Tauri palette modifier and override handling. Preserve Calls participant-list shortcut, editor handling and visible launcher under `D04.palette` and `F10.shortcuts`. |
| P4 | `edebf04` | `da84a5757fd917da4dd7ef153e1455278bd8ce85c5f9b1599405fc5affdbc03e` | Swift team, author, channel and local-date search, matches in context, server cap handling, dedup/retry and stale-result fencing; compact accessible timeline actions. Port filter, race and keyboard cases under `F07.filters`, `F07.result-pages`, `F07.open-original` and `F10.keyboard`. |
| P5 | `05f798c` | `30c463717ed10233b0e738317e70f849dc736064c1f98e298af77a62e7c6cd82` | Slint package driver refinements for foreground and compact window geometry. Compare existing driver with these checks and replay compact focus/restore under `D04.overlay` and `F10.keyboard`. A live system-owned modal is a test blocker. |
| P6 | `20b6001` | `eb10da27fa32a659a56294324acf598b19d64c772fc592e47621445e1ce04977` | Slint MFA controller/UI alternative, including attempt epochs, challenge retry/cancel and focused token field. Compare to native challenge and incoming TOTP work. Reuse missing behaviors and verify stale completion, cancellation and actual enrollment under `F01.mfa`. |

Central integration verifies changes against the shared base and updates individual actions with test evidence. These mappings leave unfinished implementations and unverified equivalents visible.
