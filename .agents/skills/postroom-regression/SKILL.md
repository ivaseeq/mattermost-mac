---
name: postroom-regression
description: Reproduce a Postroom regression, test event ordering or isolation, and record scoped evidence in the existing action matrix.
---

# Regression evidence

- State the violated invariant and reproduce it on the affected source. Where feasible, run the same focused test before and after the correction. For a race, hold the relevant request, completion or worker with a controlled barrier, then assert the order and final state. A sleep alone cannot establish the order.
- Pair a denied or cancelled action with an allowed neighbor when checking the scope of a fix. Inspect observable effects such as the exact saved bytes, surviving draft or server post count.
- Use the existing [coverage rules](../../../slint-client/docs/coverage.md), [action matrix](../../../slint-client/docs/coverage-matrix.tsv) and [evidence ledger](../../../slint-client/docs/coverage-evidence.tsv). Keep revision and verification level accurate. Regenerate the report when updating it and run `python3 slint-client/docs/validate_coverage.py --check` with the assessed revision when it differs from the default.
