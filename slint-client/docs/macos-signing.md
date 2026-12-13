# macOS signing and update checks

Run from the repository root on Apple Silicon. Keep each ZIP next to its
`.sha256` file. Compare the digest with an independently trusted record when
accepting an artifact. The adjacent file alone cannot authenticate a download.

## Local preview

The default [CI package job](../../.github/workflows/slint.yml) and local
command create an ad hoc preview in `slint-client/dist/`. No signing identity
is needed. The preview check requires an ad hoc signature.

```sh
slint-client/scripts/package-macos slint-client/target/release/postroom
slint-client/scripts/verify-macos "$PREVIEW_ZIP"
slint-client/scripts/verify-macos --compare "$OLD_PREVIEW_ZIP" "$PREVIEW_ZIP"
```

For an ad hoc preview built before the combined dependency notices, verify
the old archive separately. The preview may omit `emojis.txt` or contain the
original pinned copy. The candidate always needs the current license files
and [combined notices](../licenses/README.md).

```sh
slint-client/scripts/verify-macos --legacy-baseline "$OLD_PREVIEW_ZIP"
slint-client/scripts/verify-macos "$PREVIEW_ZIP"
```

This pair checks each archive independently. Use the
[isolated installation test](../e2e/README.md#mise-install-update-and-rollback)
to exercise selection and rollback between these versions.

## Developer ID Application

Use only on an authorized signing machine with a configured identity.
Set `TEAM_ID` to the expected ten-character Apple team identifier from release
policy and `CERT_SHA1` to the 40-hex fingerprint selecting its Developer ID
Application certificate. Never derive the expected team from the incoming ZIP.

```sh
slint-client/scripts/package-macos --developer-id "$TEAM_ID" "$CERT_SHA1" slint-client/target/release/postroom
slint-client/scripts/verify-macos --developer-id "$TEAM_ID" "$CANDIDATE_ZIP"
slint-client/scripts/verify-macos --developer-id "$TEAM_ID" --compare "$PREVIOUS_ZIP" "$CANDIDATE_ZIP"
```

The [packager](../scripts/package-macos) uses hardened runtime and requests a
secure timestamp. It verifies the staged ZIP before moving it into
`slint-client/dist/developer-id/`, outside the preview artifact glob.
Signing failure stops the command. The [verifier](../scripts/verify-macos)
checks the bundle identifier, signature integrity, Apple trust anchor,
Developer ID issuer and Application leaf extensions, expected team, runtime
flag and timestamp. This gate checks signing only.

For a previous Developer ID build with the historical `emojis.txt` and no
`THIRD-PARTY-NOTICES.txt`, use the following comparison.

```sh
slint-client/scripts/verify-macos --developer-id "$TEAM_ID" --legacy-baseline --compare "$PREVIOUS_ZIP" "$CANDIDATE_ZIP"
```

Only the first archive uses the historical layout. Its emoji notice must
match the pinned digest. Both apps must satisfy the same team and signing
checks, and the candidate must contain the current notices. An older signed
package without the emoji notice is outside this profile.

## Compatibility in both directions

Following [Apple TN3127](https://developer.apple.com/documentation/technotes/tn3127-inside-code-signing-requirements/),
`--compare` first verifies both packages under the chosen policy. It reads the
designated requirement of each application and checks the new app against the
old requirement for upgrade and the old app against the new requirement for
rollback. Either failure blocks a claim of transparent identity continuity.
Different CDHashes alone are normal for distinct signed builds. The relevant
question is whether each build satisfies the other's requirement.

For the [two preview archives](runtime-verification.md#apple-silicon-logout-and-profile-rollback),
the implicit requirements bind to different CDHashes. Both directions fail.
Plan for a fresh sign-in when moving from an ad hoc preview to a signed release.
Do not weaken Keychain access controls. Even a successful comparison requires
a native upgrade and rollback test with the unmodified applications in one
disposable profile, checking credentials, drafts and pending sends.

## Separate notarization gate

Before distribution, follow [Apple's notarization procedure](https://developer.apple.com/documentation/security/notarizing-macos-software-before-distribution).
Submit the signed archive through an authorized release process. Require
an accepted result and review the notary log. Staple and validate the ticket
on the app, recreate the ZIP, regenerate its SHA-256 and repeat verification
and comparison on the final bytes. Check Gatekeeper and launch a quarantined
download on a clean Mac. Signing and comparison commands perform no notary
submission, stapling or publication.

## Local contract tests

`python3 slint-client/scripts/test-macos-signing.py -v` exercises the CLI
using disposable fixtures, a text executable and synthetic tool responses.
It does not use a certificate or establish actual Developer ID acceptance.
