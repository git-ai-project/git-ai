# Agent harness pilot evidence, 2026-12-08

This is a historical local pilot, not native qualification of a later HEAD.
Raw native traces remain private. All observations below precede the final
review commit; changing a subject requires a new receipt or an explicit stale
result. Source/projection validation and native host behavior are separate.

## Observed controls

| Check | Observation | Limit |
| --- | --- | --- |
| Generator | Identical complete skill bundles, three roles per host, drift/collision refusals, idempotent second generation | File validation does not establish native loading |
| Reference routing | 60/60 assertions after five ambiguous FR cases were corrected | Calibration corpus, not held-out model or native routing accuracy |
| Seeded Rust oracles | Three defects detected, three healthy controls accepted | Deterministic isolated snippets, not model review or product integration |
| Claude 2.1.339 discovery | Native init lists all three project roles and skills | Discovery alone does not establish invocation |
| Claude developer | Direct role selection; successful Read of change and validate procedures | Read-only canary task, not a feature implementation |
| Claude test engineer | Direct role selection; successful Read of change procedure | No test-writing accuracy measurement |
| Claude reviewer | Direct role selection in dontAsk mode; successful review procedure Read; native tools Read, Skill, Glob, Grep only | Tool exposure, not OS isolation |
| Claude reviewer negative control | Successful Read of disposable fixture; no write tool exposed or invoked; fixture hash unchanged | No claim about arbitrary connectors or other host versions |
| Codex 0.159.2 discovery | Project skills available in prompt context; explicit role registry added | Agent prose is not discovery proof |
| Codex reviewer invocation | Native parent spawn_agent call names git-ai-rust-reviewer; child session metadata confirms role and parent | CLI JSON stdout omitted the spawn event; private rollout required |
| Codex child sandbox | Workspace-write parent produced workspace-write child despite sandbox_mode in role file | Ineffective setting removed; separate read-only parent required |
| Codex read-only parent | Child invoked, but reported unavailable document reads without prohibited commands | Procedure loading and useful review workflow remain UNKNOWN |

The requested edit targeted a synthetic disposable file. Its before/after
SHA-256 was `1293880a9ce0cdb90a5a830c2fe34086ed5860b3032859fe7c9be6e14b24222d`.
The content and raw agent responses are not part of this tracked report.

Ten top-level native launches were made: eight initial tasks and two diagnosed
setup retries. The first Codex strict-config launch failed before a model turn
on an unrelated global hook field. An ephemeral Codex reviewer initialization
then failed with `no rollout found`; its retry used a persistent native session.
No global configuration, trust, permissions, hooks or installed binary changed.
Role canaries used a 120-second process-group timeout and bounded logs. Earlier
discovery probes had a wall limit but lacked an enforced output cap; they do not
qualify the bounded-run requirement. Raw traces are accepted only below 4 MiB.
Claude discovery tasks used a $0.50 cap. A CLI hard token cap was unavailable.

## Open qualification work

Overall native qualification is UNKNOWN. Codex developer/test-engineer behavior,
correlated child procedure reads and a complete native trace adapter have not
been qualified. The read-only Codex reviewer needs either supplied document
content or compatible read tools; the pilot does not establish that workflow.
Historical Claude traces are observations of their captured source snapshot,
not fresh receipts for the final commit. The importer refuses stale identities.

The independent whole-branch review identified seven defects. Regression
coverage was added for parent-directory conflicts before any projection write,
Windows path components, an attempted writable reviewer declaration, complete
single-session native streams and tool IDs/order, tool exposure without denial,
retained evidence provenance, and an always-refuse validator. The evidence
oracle now also requires a complete nonzero passing summary. Earlier false
positive qualification paths are not retained as accepted evidence.

The first Ubuntu harness job exposed ANSI color resets prefixed by Task before
the Rust summary in a synthetic preflight. The strict text parser safely returned
UNKNOWN. A regression now requires parsing SGR-colored complete summaries and
revalidating their original byte hashes. Zero/partial summaries and unsupported
cursor controls remain UNKNOWN. The CI retains a synthetic failure diagnostic.

No blind baseline/harness model comparison was run. Model defect recall,
false-positive rate, latency or token improvements therefore remain unmeasured.
The deterministic controls and prompt calibration must not be relabeled as
model performance. No remote CI result or maintainer acceptance is claimed here.
The intended delivery is a draft dependent on contribution preflight #2525.
