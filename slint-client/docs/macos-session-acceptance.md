# Apple Silicon session acceptance plan

[Partial native results](runtime-verification.md#apple-silicon-logout-and-profile-rollback) cover isolated, re-signed copies. Full acceptance of the unmodified packages requires a disposable
macOS login with its own home, application data and unlocked test Keychain.
Use a disposable loopback Mattermost fixture with synthetic accounts only.
Stop at an unexpected permission prompt. Leave the installed client and user
settings alone. A rewritten service name or re-signed copy requires separate
evidence and cannot certify the original package.

## One build, two archives

- A is `a1ecd1152cdab9f4b01383003083524691cc3804`. Its existing ARM64 ZIP has SHA-256 `77ea2eaad9613b24ce09d0be9fad1a891091c8f13e3f7eb8a16ba5acd841adf6`.
- B is `456258d646eb66b05913db6fb10bd83936def0de`. Check free space and the scratch budget first. Build once from clean sources with the absolute Rust toolchain, a private target and one job. Use [package-macos](../scripts/package-macos) and [verify-macos](../scripts/verify-macos). Record OS, architecture, signature, ZIP and executable digests for both builds in separate directories.
- Both versions are `0.3.0-alpha.1`. Stage the verified bundles at a single private app path in turn, with the previous process fully stopped. Verify the active executable digest at every launch. This exercises cross-build profile compatibility. [install-smoke-macos](../scripts/install-smoke-macos) requires distinct versions for the separate installer gate.

## One profile throughout

1. **A → B → A.** Keep an independent observer session for the same test member. Sign in on A, record the two session IDs privately, leave distinct channel and thread drafts with an uploaded attachment and quit. On B restore the account and drafts without login, verify the file and edit a draft. Quit and roll back to A. Require the edited draft, file, unchanged sessions and no automatic post. Never restore a profile snapshot between launches.
2. **Return to B.** Sign out of the legacy record. Require the local-only explanation, removal of test credentials and account data, and unchanged server sessions. Use a fresh synthetic member with one observer session for the next check.
3. **Fresh B login.** Use password and enrolled TOTP where available. Quit and relaunch B. Verify the account and draft.
4. **Daily interaction on B.** Check Russian and English input, IME commit without premature send, Return and Escape focus in a thread, Favorites with Unread and search in wide and compact layouts, and retained keyboard focus after a read favorite disappears. Check delayed reconnect before marking read, draft and attachment recovery without duplicate sending, and removal of an open private search result and denial of its stale link after access loss. Distinguish real keystrokes from automation when investigating the reported Cyrillic character.
5. **Sign out on B.** Require the confirmation in the login screen, exactly the observer ID remaining, and a logged-out relaunch with no account files or test credential. Check the offline warning and local cleanup in a separate fresh login with the endpoint unavailable. Never extract a token from Keychain.
6. **Close out.** Record outcomes and skipped cases separately, including VoiceOver if available. Preserve the two verified archives and sanitized evidence. Remove only the disposable fixture and this run’s temporary products.
