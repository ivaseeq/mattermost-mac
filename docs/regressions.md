# Candidate regressions

[regressions.tsv](regressions.tsv) selects required replays for the macOS Apple
Silicon candidate. Action IDs point to the [coverage matrix](../slint-client/docs/coverage.md), which
continues to track feature coverage. References are relative to the repository
root and point to a prior Postroom fix, check or related observation. Issue
links identify reported failures.
The Mattermost Desktop reload report feeds Postroom #4 and the Signal Desktop
recipient report feeds Postroom #5. The four upstream reports motivate
scenarios. They do not establish Postroom bugs or provide Postroom passes.

`postroom_status` records what is known in Postroom. `open` means the case
remains unresolved, `partial` means prior checks covered only part of the
replay, and `verified` means prior Postroom evidence demonstrates the case
within the linked scope. `external-analogue` marks a replay prompted by an
external report without a reproduced Postroom defect. Issue closure upstream
does not change this field. Every row still requires a receipt on the candidate.

The damaged-outbox replay is an exact test. Run it from `slint-client` using
`cargo test --locked --bin postroom <selector> -- --exact` and verify that one
test ran. Packaged replays require the stated observable outcome on the exact
archive. The two #4 exit routes must pass in each editor. The #5 receipt covers
delayed ACK and delayed 401 through the actual Switch UI, explicit
reauthentication, and sign-out with the other account's draft and pending send
intact. The Threads reconnect replay checks unread replies and mentions on
the target and neighboring rows inside Threads. See the [native acceptance
procedure](../slint-client/e2e/README.md) for executable identity, isolated profiles,
synthetic server fixtures and independent readback.

```sh
python3 docs/validate_regressions.py --check
python3 docs/validate_regressions.py \
  --candidate "$source_sha" --package-sha256 "$archive_sha256" --results "$receipt"
```

Supply the full local Git commit SHA and SHA-256 from the candidate archive.
Keep the JSON receipt outside the checkout. Its fields are:

| Field | Value |
| --- | --- |
| `revision`, `target`, `package_sha256` | Full source SHA, `macos-arm64` and verified archive SHA-256. |
| `registry_sha256` | SHA-256 of the bytes of this checkout's `regressions.tsv`. |
| `runs` | Object keyed by every registry ID. Each entry has `status`, `by`, `evidence` and `revision`. A `package` entry also has `package_sha256`. |
| `review` | An entry with `status`, `by`, `evidence`, `revision` and `package_sha256`. Covers the candidate and all receipts against the registry used for this check. |

Record `pass` only for complete and stable runs. A skipped case, a partial
result, or an unexplained inconsistent outcome blocks the check. Use one
consistent actor ID per person or service. The reviewer must be independent
of every runner and verify the referenced records, executed test count, required
subcases and package identity. Use `evidence` for a resolvable pointer to a
durable report with the actual observations. Keep private data out of shared
evidence.

The validator checks schema and identity claims. Evidence retrieval, runner
attestation, artifact hashing and native execution are part of the review and
test procedures. This is a targeted candidate check for the current macOS
scope. The coverage matrix and release gates still govern overall acceptance.
