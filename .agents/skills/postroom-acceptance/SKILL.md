---
name: postroom-acceptance
description: Verify a Postroom candidate package, native workflow, install, upgrade, rollback, or persistence across process restarts.
---

# Candidate acceptance

- Use the [native and packaging procedures](../../../slint-client/e2e/README.md). Record the exact source SHA, package and tested executable digests, OS and architecture. Identify the running executable and PID before driving or measuring it. Record any re-signing or other changes to an isolated test copy.
- Prove restart or upgrade behavior in a new process. Verify the predecessor exited, confirm the new PID and executable, and check the exact restored state. Use independent server readback for delivery claims.
- Record results and remaining checks in the [runtime journal](../../../slint-client/docs/runtime-verification.md) under the relevant [coverage levels](../../../slint-client/docs/coverage.md). Keep ad hoc previews, signing and notarization, stock or custom servers, and each required OS attributable to their tested artifacts and conditions.
