# TrackAI code provenance: customer experience guide

Date: 2026-12-01
Audience: developers, engineering leaders, auditors and dashboard users

## What TrackAI is showing you

TrackAI follows AI-assisted code from the moment an agent generates an edit to
the point where retained code is committed, proposed in a pull request, merged
and deployed. It also records what was removed or replaced.

TrackAI does not fill missing evidence with guesses. A missing value is shown
as unavailable or partial so that a customer and an auditor can tell the
difference between "zero" and "not observed."

## Color and symbol legend

These symbols render as actual colors in Markdown and should be used in product
documentation and acceptance notes:

| Symbol | Meaning | Customer interpretation |
|---|---|---|
| 🟢 ✅ | Complete/recorded | Required evidence exists for this scope |
| 🟡 ◐ | Partial | Some evidence exists, but at least one required part is missing |
| 🔴 ☐ | Absent or failed | Route is unsupported or observed behavior failed |
| ⚪ — | Not applicable | There is no applicable product route |
| 🔵 ℹ️ | Informational | Evidence detail or explanation, not a failure |

Amber does not mean zero. It means "do not make a complete claim from this
value."

## The lifecycle in one view

```text
Agent edit
   ↓
Generated
   ↓ keep/discard/rewrite
Committed
   ↓ push and open/update PR
In current PRs
   ↓ merge
Merged
   ↓ successful production deployment
Production

At any point, removal of AI-authored lines → Reworked
Current retained AI after removal             → Final AI
```

## Lifecycle metrics

### Generated

**Meaning:** gross physical lines created by an AI agent and observed by an
eligible checkpoint.

Generated includes code that is later replaced, discarded or deleted. This is
intentional: it measures AI output/work, not only retained value.

- 🟢 Recorded: complete eligible checkpoint evidence is present.
- 🟡 Partial: checkpoints exist but do not cover every retained AI commit.
- 🟡 Unavailable: no eligible checkpoint evidence was received.

Generated is not inferred from a commit. A Git Note without a checkpoint can
prove Committed, but not gross Generated.

### Committed

**Meaning:** lines attributed to AI in a commit's Git authorship Note.

Committed answers "How much AI-attributed code entered commit history?" A
historical view may include commits later superseded by amend/reset/rebase.
Current-state views apply reachability and lineage rules.

### In current PRs

**Meaning:** retained AI lines in the active head history of currently open
pull requests.

Closed-unmerged PRs contribute zero to current PR scope. Superseded or
force-pushed commits remain historically visible but are not active members.

### Merged

**Meaning:** retained AI lines that reached the default branch through a proven
merge lineage.

TrackAI follows merge commits, squash merges and rewritten/rebased merges. It
keeps source commits visible and links them to the resulting default-branch
commit.

### Merged proxy

**Meaning:** merged lines shown as a proxy while deployment evidence is absent.

🟡 The dashboard message "Production is unavailable; merged AI lines are shown
only as a proxy" means exactly that. Merged proxy is never a deployment claim.

### Production

**Meaning:** retained AI lines included in a successful deployment explicitly
classified as production.

A deployment created event is not enough. A failed deployment must leave
Production unavailable. Only success creates Production evidence.

### Reworked

**Meaning:** AI-authored lines that were removed or replaced after generation
or commit.

Rework is classified by the deleting actor:

- `ai`: an AI agent removed AI-authored lines;
- `human`: a KnownHuman edit removed AI-authored lines;
- `unknown`: the removed lines are proven AI-authored, but the deleting actor
  is not proven.

The model attached to removed lines is the **origin model**. The actor model is
the model that performed the deletion. Those may differ.

### Churned

**Meaning:** a planned measure for AI output that is abandoned before durable
lifecycle progression.

🔴 Churned is not written today. It must show `Unavailable`, not zero.

### Final AI

**Meaning:** AI-attributed lines retained in the selected artifact after
rework.

Final AI is a retained-value measure. It is therefore usually lower than or
equal to Committed for the same current scope.

### Human

**Meaning:** lines positively attributed to a KnownHuman edit.

Human is evidence-backed; it is not the default for anything that is not AI.

### Unknown

**Meaning:** changed lines that cannot be proven as AI or KnownHuman.

Unknown is an honest outcome. It can arise from unsupported tools, missing
hooks, shell mutations without complete line binding, or commit-only fallback.

## Availability language

| Display | Meaning |
|---|---|
| Recorded | Required evidence exists and the value is computed |
| Partial | Some evidence exists, but the complete claim is not supported |
| Unavailable | No eligible evidence supports the requested value |
| Zero | Eligible evidence exists and the measured result is actually zero |

Never read Unavailable as zero.

## Artifact states

### Agent session

| State | Meaning |
|---|---|
| Active | The conversation has recent observed activity |
| Has shipped work | At least one contribution reached a commit/PR lifecycle |
| Historical | The session is retained for prior commits but is not current |
| Unavailable model | The agent/provider did not expose an exact model |

A session may span multiple commits and model segments. The external
conversation ID groups the experience; internal segments preserve exact model
attribution.

### Checkpoint

| State | Meaning |
|---|---|
| Linked | Exact evidence binds it to one commit |
| Unlinked | Generated/rework evidence exists but no single commit is proven |
| Ambiguous | More than one commit could own it; TrackAI refuses to guess |
| Deduplicated | A repeated delivery was accepted once |

### Commit reachability

| Label | Meaning | Color |
|---|---|---|
| Reachable | Commit is reachable from a current observed branch | 🟢 |
| Active in PR | Commit is an active member of an open PR | 🟢 |
| Rewritten source | Historical source linked to a replacement/result | 🔵 |
| Superseded | Replaced by amend/reset/rebase successor | 🔵 |
| Unreachable | No longer reachable; retained as historical evidence | 🟡 |
| Observed | Seen, but current reachability has not yet been proven | 🟡 |

Superseded does not mean deleted. The commit remains immutable evidence.

### Pull request

| State | Meaning |
|---|---|
| Open | Current active head contributes to In current PRs |
| Updated | Membership was reconciled to the new head |
| Closed unmerged | Historical PR retained; contributes nothing to Merged |
| Merged | Source commits are linked to a merge result |

Force-pushed commits remain historical but must have inactive membership.

### Merge lineage

| Method | Meaning |
|---|---|
| merge_commit | Provider created a merge commit |
| squash_merge | Several sources became one result commit |
| rewritten_merge | Provider rebased/rewrote the source into a replacement |
| inferred lineage | A bounded, confidence-labelled relationship was derived |

The dashboard should show both source and result, not erase the source.

### Deployment

| State | Production effect |
|---|---|
| Created | None |
| Pending/in progress | None |
| Failure/error | None; Production remains unavailable |
| Success, non-production | None for Production |
| Success, production | Creates Production evidence |

## Code lifecycle views

### Tenant view

Answers: "Across this customer tenant, what evidence has TrackAI observed?"

Includes every enrolled repository and historical evidence allowed by the
selected time/scope. Tenant raw totals can exceed a current repository view.

### Repository view

Answers: "How has AI-assisted work progressed in this repository?"

Recommended values:

- Generated;
- Committed;
- In current PRs;
- Merged;
- Production;
- Reworked;
- Final AI;
- Human and Unknown;
- evidence availability and explanatory text.

Whole-repository AI share as of a date is currently unavailable because the
total repository line-count denominator is not captured. Changed-line share is
available and must be labelled as such.

### Pull-request view

Answers: "What AI-assisted work is active or retained in this proposal?"

Use active membership for open PRs. Include source commits, sessions, models,
rework, current head and merge result. Closed-unmerged PRs must not inflate
Merged.

### Commit view

Answers: "Who or what authored the changed lines in this exact commit?"

Show:

- SHA and subject;
- reachability/lineage label;
- AI, Human and Unknown final attribution;
- Generated availability;
- sessions and exact models;
- rework evidence;
- source/result relationship for rewrites.

### Contributor view

Answers: "Which human contributor committed or operated on AI-assisted code?"

Contributor identity is separate from agent/model identity. A human Git author
can commit AI-authored ranges. Bot authors require a future `automation` label
and must not be silently counted as human.

### Model view

Answers: "How much lifecycle evidence belongs to each exact model?"

Model totals are projections of the authoritative code lifecycle. They must
reconcile with code totals when exact model evidence is available. `unknown`
is allowed when a provider does not disclose a model.

Model view must not collapse agent family. For example:

```text
agentFamily=antigravity
hostSurface=antigravity-ide
hostMode=ide-agent
model=gemini-4-hydrogen-medium
```

## Terminology

### Attribution

Evidence assigning changed line ranges to AI, KnownHuman or Unknown.

### Provenance

The broader chain explaining where evidence came from, which agent/model/host
created it, and how it moved through Git, PR, merge and deployment.

### Gross versus retained

- Gross counts all observed output at that stage.
- Retained counts what remains after rework in the selected current scope.

Generated is gross. Final AI and merged/production current-head values are
retained.

### Acceptance / Keep and Discard

Accepted output remains in the working diff at the checkpoint. Discarded output
may still count in Generated but not in later retained lifecycle stages.

### Rework versus churn

- Rework removes or changes AI-authored lines with durable evidence.
- Churn is a planned broader abandoned-output concept and is unavailable today.

### Exact, inferred and unavailable

- Exact: directly proven by the source evidence.
- Inferred: bounded relationship with an explicit method/confidence.
- Unavailable: evidence does not support the claim.

### Capture channel

How TrackAI received evidence: native hook, IDE extension, transcript, OTLP,
Agent V1, provider webhook or commit fallback.

### Host surface and mode

Where and how the agent ran: terminal CLI, VS Code agent, inline completion,
desktop application, remote IDE, cloud/background worker or gateway.

## Common customer questions

### Why is Generated higher than Committed?

The agent generated code that was edited, discarded or never committed. This
is normal gross-versus-retained behavior.

### Why is Committed higher than Generated?

Checkpoint coverage is incomplete for at least one retained AI commit. The UI
should mark Generated Partial/Unavailable rather than display a misleading
ratio.

### Why is Production unavailable when Merged has a value?

No successful production deployment evidence exists. Merged is shown only as
a proxy and must remain labelled as such.

### Why does a rewritten source still appear?

TrackAI preserves immutable history. The source is shown with its successor or
merge result instead of being deleted.

### Why is the exact model unknown?

The agent/provider did not expose it on that route. TrackAI preserves the agent
family and host evidence without inventing a model.

### Why can code and model values differ?

Exact model evidence may be absent for some code evidence. A difference must be
labelled Partial and investigated; it must not be distributed proportionally
or guessed.

### Can TrackAI prove someone reviewed the PR?

Not yet. GitHub `pull_request_review` evidence is not captured. The answer must
remain Unavailable until gap G3 is implemented.

### Can TrackAI show who merged the PR?

New merged webhooks capture `merged_by`. Historical retained deliveries need a
separately recorded dry-run-first backfill before historical completeness is
claimed.

## Customer trust rules

1. Zero is a measurement; Unavailable is missing evidence.
2. Partial is useful evidence, not permission to make a complete claim.
3. Source commits are never erased by rewrite normalization.
4. Model/provider identity never replaces agent/host identity.
5. Tenant isolation applies to raw evidence, projections, APIs and UI.
6. Failed deployments never create Production.
7. Commit-only attribution is not full lifecycle provenance.
8. The dashboard explanation is part of the evidence contract.
