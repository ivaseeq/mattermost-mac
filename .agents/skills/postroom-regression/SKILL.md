---
name: postroom-regression
description: Reproduce a Postroom regression, test event ordering or isolation, and record scoped evidence in the existing action matrix.
---

# Regression evidence

- For material risks, check Postroom history and relevant open and closed issues in comparable clients and dependencies. Record the affected versions, later fixes and which evidence supports the chosen approach. Distinguish a hypothesis, a test coverage gap and a reproduced defect.
- State the violated invariant and reproduce it on the affected source. Where feasible, run the same focused test before and after the correction. For a race, hold the relevant request, completion or worker with a controlled barrier, then assert the order and final state. A sleep alone cannot establish the order.
- Pair a denied or cancelled action with an allowed neighbor when checking the scope of a fix. Inspect observable effects such as the exact saved bytes, surviving draft or server post count.
- For a PR, verify the changed outcome and the regressions it could affect, with independent review where the risk warrants it. If two review rounds return to the same concern, revisit the problem, scope and acceptance criterion before another fix.
- Track applicable regressions in the [registry](../../../docs/regressions.tsv) and link to their reproductions. `python3 docs/validate_regressions.py --check` validates the registry structure and references. Record execution evidence separately.
- Use the existing [coverage rules](../../../slint-client/docs/coverage.md), [action matrix](../../../slint-client/docs/coverage-matrix.tsv) and [evidence ledger](../../../slint-client/docs/coverage-evidence.tsv). Keep revision and verification level accurate.
- For a temporary assessment, run `python3 slint-client/docs/validate_coverage.py --revision <commit>` to print the candidate report. To update the checked-in report, change `DEFAULT_REVISION` to the assessed commit and run `python3 slint-client/docs/validate_coverage.py --write` and `python3 slint-client/docs/validate_coverage.py --check` without a revision override. Commit the new default and report together.
