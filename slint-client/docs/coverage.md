# Postroom workflow coverage

Postroom's release target is a full Mattermost Desktop replacement. The [action matrix](coverage-matrix.tsv) records individual user tasks, acceptance criteria and distinct verification levels across all 23 reference groups. The [generated report](coverage-report.md) names the candidate under review and separates current evidence from historical checks. [Product contract](../../docs/product.md), [release gates](../../docs/roadmap.md#release-gates).

F01–F10 cover Web and conversation workflows, D01–D06 cover the desktop shell, and E01–E07 cover enterprise, integration and plugin scenarios. Stable IDs use the reference group and an action slug. Priority affects sequencing. All applicable actions remain release criteria. A feature gated by policy, license, plugin or role needs enabled and denied or absent cases. Use stock and custom test deployments as applicable. Prior Swift behavior, archive work and upstream observations inform acceptance. [Reference groups](reference-inventory.md), [Swift client](../../SWIFT-CLIENT.md), [archive audit](../../docs/legacy-migration.md).

## Verification levels

| Column | Evidence required for a candidate pass |
| --- | --- |
| Implementation | Complete behavior in the normal client path with account scoping and failure handling as specified by the action. |
| UI | Complete task through the relevant Slint/native surface with focus and accessibility appropriate to the action. Record real interaction and distinguish toolkit-level checks. |
| Server | Successful/denied outcomes as applicable on the matching live synthetic server and role, with peer or REST readback where needed. |
| Package | Complete action through the tested artifact on each applicable platform, scoped to the relevant OS integration and server configurations. A verified ZIP or launch covers only its own artifact gate. |
| Review | Independent assessment of the action and its failure cases with findings resolved on the same candidate. |

`open` records an outstanding level. `present:<id>` records working code or a wired UI at the baseline. `observed:<id>` records a historical or limited verification, and `partial:<id>` records incomplete or simulated evidence. `pass:<id>` represents verification for the complete level on the candidate revision. `na:<reason>` is reserved for genuinely inapplicable UI or server levels. Unavailable fixtures, platform gaps or denied configurations stay open until verified. The matrix sources are documented in the [evidence registry](coverage-evidence.tsv) and linked from the [report](coverage-report.md#evidence-cited-in-the-matrix).

An action contributes to the numerator only when every applicable level is `pass` for the same candidate. The denominator is every action. Conditional workflows require both positive and policy-denied or absent evidence where applicable. Browser access can pass the distinct handoff scenario. The in-client workflow retains its own gate. The historical observations below and in the [runtime log](runtime-verification.md) retain their original scope, including OS, fixture and package limits.

## Maintaining the matrix

The automatic channel-read guard samples the focused Postroom window and the
latest rendered message for the active route. Reconnect requires a fresh
successful history response before automatic reads resume. Explicit Mark as
Unread stays active for the current visit. The packaged X11 checks are scoped
to their verified builds. [Automatic channel read](runtime-verification.md#automatic-channel-read).

Edit `coverage-matrix.tsv` and add source records to `coverage-evidence.tsv` as needed. Use one row per observable action or closely coupled action pair, and cite the group baseline via `reference` plus any Swift or archive regression sources. Specify the result that would verify the action. For a pass, record the action, exact client revision, artifact digest and OS if applicable, server build and configuration, role, setup, UI result, server outcome and cleanup in durable evidence. Record independent review separately. When the candidate changes, review the applicability of previous results before updating the report revision. Use Python 3.10+.

For a temporary assessment, run `python3 slint-client/docs/validate_coverage.py --revision <commit>` to print the candidate report without writing it.

To update the checked-in report, review the matrix and evidence against the new candidate, set `DEFAULT_REVISION` in `validate_coverage.py` to its commit, then run both commands without a revision override. Commit the new default and generated report together with any corresponding matrix and evidence changes.

```sh
python3 slint-client/docs/validate_coverage.py --write
python3 slint-client/docs/validate_coverage.py --check
```

The checks cover the 23 groups, stable unique IDs, required cells, valid level states, evidence links and candidate revision, legacy references and report freshness. Passing the validator establishes documentation integrity. Candidate workflow evidence comes from the checks above.

## Reference and fixture

The reference is the official server-delivered Web UI on an isolated custom Mattermost 12.0.1 fixture with two synthetic accounts. An ordinary user attached a text file, another account downloaded the original bytes, and both saw bold text, inline code and a fenced block. Web also found the post and its file, switched between the search tabs with Right Arrow, added and removed a reaction visible to the other session, and opened Playbooks. Earlier clients supplied regression scenarios for reading position, thread receipts, saved items and membership changes. Their results do not carry across to the Slint client.

A read-only check on 11 December 2026 confirmed the following settings. The ordinary-account plugin manifest is the evidence for which web extensions users can load. Administrative configuration and the installed plugin list give separate evidence for availability and permissions.

| Capability | Observed on the synthetic fixture | Implication for testing |
| --- | --- | --- |
| Session methods | Email/password available. Personal access token creation, SAML, LDAP and MFA were disabled. Mattermost OAuth service provider was enabled. | Use password sign-in in the main fixture. Test token-based sign-in, MFA or enterprise identity separately with a configuration that supports each method. OAuth availability alone does not verify a browser identity-provider flow. |
| Messages, threads and drafts | Collapsed threads set to always on. Server synchronized drafts allowed. Files enabled with a 100 MiB limit, public links disabled. Slash commands and incoming/outgoing webhook capabilities enabled. | Measure channel and thread unread separately. Treat local draft restoration and web/native synchronization as separate workflows. Test downloads using an authenticated channel member. The webhook flags establish capability; configured integrations and deliveries require their own evidence. |
| Extensions | Calls 1.12.5 and Playbooks 2.12.1 active and present in the web manifest for an ordinary participant. Agents installed and inactive. | Keep product-level extensions capability-gated. An inactive or absent plugin must have a clear state. |
| Calls policy | Calls in test mode with `DefaultEnabled=false`. In the reference channel, an ordinary user's Start call action showed the administrator-only prompt. Ringing, recording, transcription and live captions disabled. | This fixture verifies the restricted state. It cannot certify ordinary-user start, media permissions, or two-party transport. Use a separately configured Calls fixture for those cases. |

## Retaining Calls and plugins

Keep the everyday chat surfaces in Slint. List a small number of understandable, capability-checked actions such as **Open Playbooks in Browser** or **Open Calls in Browser** when supported. Launch a server-derived channel or product path with the configured installation prefix. The browser establishes its own session. Show the workspace destination before opening it and keep the selected conversation, reading position and draft on return. The tested Calls version supports a channel join link via `?join_call=true`. Use that explicit intent only after verifying the plugin version, channel state, permission path and selection. Opening the ordinary channel URL remains useful where those facts are unknown.

For everyday integrations, prefer native renderers for documented post metadata, file cards and permission-checked slash commands. A command result may be ephemeral or open a purpose-built dialog, so verify both on the target server before exposing the command. Native Playbooks can begin with an explicitly mapped read-only task, such as opening an active run, once its endpoint and role semantics are verified. The Web extension manifest lists assets and identity. Its UI bundles register browser components and are not a contract for rendering a Slint control. Keep executable plugin UI out of the native process.

Native Calls should be a separate capability with versioned signaling and WebRTC transport. Start on a Calls-enabled fixture with two synthetic accounts and controllable audio/video inputs. Verify join, transmitted and received tracks, mute, video toggle, permission denial, device changes, reconnect, and complete cleanup after leave. Add screen sharing independently because it uses its own OS permissions and track lifecycle. The restricted fixture above is the negative policy control.

### References

- [Upstream 12.0.1 API definitions for posts](https://github.com/mattermost/mattermost/blob/v12.0.1/api/v4/source/posts.yaml), [files](https://github.com/mattermost/mattermost/blob/v12.0.1/api/v4/source/files.yaml), [users and thread reads](https://github.com/mattermost/mattermost/blob/v12.0.1/api/v4/source/users.yaml), [commands](https://github.com/mattermost/mattermost/blob/v12.0.1/api/v4/source/commands.yaml) and [web plugins](https://github.com/mattermost/mattermost/blob/v12.0.1/api/v4/source/plugins.yaml).
- [Mattermost search and file guide](https://docs.mattermost.com/end-user-guide/collaborate/search-for-messages), [drafts](https://docs.mattermost.com/end-user-guide/collaborate/send-messages#draft-messages), and [threaded discussions](https://docs.mattermost.com/end-user-guide/collaborate/organize-conversations).
- [Calls 1.12.5 start and join gating](https://github.com/mattermost/mattermost-plugin-calls/blob/v1.12.5/webapp/src/index.tsx#L435), [web and Desktop connection paths](https://github.com/mattermost/mattermost-plugin-calls/blob/v1.12.5/webapp/src/index.tsx#L654), and [channel join link handling](https://github.com/mattermost/mattermost-plugin-calls/blob/v1.12.5/webapp/src/index.tsx#L1097).
