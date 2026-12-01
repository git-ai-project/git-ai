# Task2 Evidence Testing Style

Date: 2026-12-01
Owner: Task2 lifecycle evidence
Audience: agents and founders running live acceptance

## Purpose

This is the operating style for evidence-only Task2 work. It is designed to
protect live data, make every verdict reproducible, and keep the founder in
control of credentials, pushes, pull requests, merges, deployments and other
externally visible actions.

## Core rules

1. Give the founder one numbered, copy/pasteable gate at a time.
2. State what the gate proves before showing the command.
3. State exact expected safe output after the command.
4. Wait for the founder's result before advancing.
5. Never ask the founder to paste a password, token, webhook secret, signing
   key, machine credential or complete private configuration.
6. Prefer read-only queries. Use a dry run before every replay, rebuild or
   backfill, and obtain separate approval before `--confirm`.
7. Do not turn absent evidence into zero. Use `Unavailable` or `Partial`.
8. Do not substitute one agent or surface for another when the adapter is the
   acceptance target.
9. Do not mark a historical green row current-green until its named acceptance
   has been observed in this run.
10. Keep the protected database, Endpoint identity, lease, enrollment and
    tenant boundaries unchanged unless their owner explicitly authorizes a
    change.

## Gate format

Every founder gate should contain these parts:

- **Gate number and name.** Use the controlled E-row where possible.
- **Purpose.** One sentence describing the invariant under test.
- **One bash block.** Keep all variables in the block so it can run in a fresh
  terminal. Avoid hidden shell state.
- **Expected output.** Itemized values, including allowed variability.
- **Stop conditions.** Tell the founder what mismatch means and to stop rather
  than repair data manually.
- **Safe reply shape.** Ask only for summary lines or tables with no secrets.

Example:

```text
### Gate E9-2 — Successful production deployment

Purpose: prove that only a successful production deployment creates Production.

Expected output:
- deployment status: success
- Merged: 399
- Production: 199
- no amber merged-proxy warning

Stop if Production appears after failure, exceeds Merged, or belongs to a
different SHA.
```

## Before any live mutation

Capture and retain:

- tenant domain;
- normalized repository URL;
- exact target SHA, PR number or deployment ID;
- current source build SHA;
- repository-wide before snapshot of affected rows;
- lifecycle totals before the change;
- dry-run output;
- rollback or stop conditions.

The dry run must expose the exact number of rows and lines that would change.
If its values differ from the reviewed values, do not apply.

## After any live mutation

Verify all of the following:

- only the expected rows changed;
- unrelated rows are byte-for-byte or field-for-field unchanged;
- code and model projections agree where model evidence is available;
- repository totals changed only when the lifecycle meaning requires it;
- a second dry run is a zero-change no-op;
- the dashboard shows the same customer-facing result as the database/API;
- tenant B cannot read tenant A evidence.

## Dashboard checks

Always name the view and scope. Do not say only "check the dashboard."

Use this order:

1. Confirm the selected tenant.
2. Confirm the selected repository and time window.
3. Check repository lifecycle values.
4. Open the exact PR or commit.
5. Check the lifecycle label and source/result SHA relationship.
6. Check session count, agent family and exact model.
7. Check Generated, Committed, In current PRs, Merged, Production,
   Reworked, Final AI, Human and Unknown where applicable.
8. Record the literal amber or blue explanatory message.

Example expected dashboard list:

- Repository → Lifecycle: Generated `737`, Committed `735`.
- Pull request #11: In current PRs `199`.
- Commit `9c2ed7d…`: Final AI `199`, Human `17`.
- Production: `Unavailable` until a successful production deployment exists.

## When to query the database

Use a read-only database query when:

- the dashboard value does not match the expected value;
- a PR, commit, session or deployment is absent;
- code and model totals disagree;
- an artifact has an unexpected lifecycle label;
- a webhook may not have arrived;
- rewrite lineage or active PR membership is unclear;
- a tenant-isolation claim needs independent evidence.

Database queries should use independent scalar subqueries or scoped CTEs. Do
not join unrelated one-to-many tables merely to count them; that multiplies
rows and inflates totals.

## What mismatches mean

| Mismatch | Interpretation | Action |
|---|---|---|
| Dashboard absent, provider object exists | delivery/reconciliation gap | inspect provider delivery before retrying |
| Generated below retained Committed | incomplete checkpoint coverage | keep Generated Partial/Unavailable |
| Code/model totals differ | model projection missing or stale | locate exact source commit; do not average |
| Old SHA still active after rewrite | lineage/membership reconciliation gap | inspect lineage and active membership |
| Company B sees Company A data | tenant-isolation failure | stop immediately; preserve evidence |
| Production appears after failure | lifecycle correctness failure | stop; do not issue success to mask it |
| Unknown lines after an AI edit | capture gap | preserve fixture; do not relabel manually |

## Agent and surface discipline

Record these independently:

- `agentFamily`: Codex, Claude, Copilot, Cursor, Antigravity, Gemini, etc.;
- `hostSurface`: terminal, VS Code, Antigravity IDE, desktop application, cloud;
- `hostMode`: CLI, IDE agent, inline completion, desktop, background;
- exact model, or `unknown` when the provider does not disclose it;
- capture channel: hook, extension, transcript, OTLP, Agent V1 or fallback.

An OpenAI model used through Antigravity is still Antigravity. A VS Code
Copilot session is not proven merely by a `github-copilot-cli` tool label.

## Evidence hierarchy

Use the strongest available source and retain all weaker context:

1. Real host action and native hook/extension evidence.
2. Git Note with exact session/model/ranges.
3. Signed TrackAI telemetry delivery.
4. Provider webhook and immutable delivery ID.
5. Normalized database projection.
6. Customer-facing API/dashboard value.
7. Commit-only fallback, explicitly partial.

Synthetic evidence may test code paths, but it cannot replace a required real
agent, provider, tenant or deployment gate.

## Fix handling

This Task2 session is evidence-only. When a defect is found, write one fix-note
section containing:

- failing E-row and live evidence;
- exact `file:line` implementation pointers;
- expected behavior;
- focused regression name and assertions;
- live acceptance required after the fix;
- protected scope and forbidden mutations.

Claude implements the consolidated bundle. Task2 reviews the exact commit
range read-only and then reruns only the affected live acceptance.

## Verdict vocabulary

- 🟢 **Green:** named acceptance freshly observed.
- 🟡 **Partial:** some evidence exists, but a required field or route is absent.
- 🔴 **Failed:** observed behavior contradicts the contract.
- ⚪ **Not applicable:** no applicable product route.
- ⬜ **Not rerun:** historical state only; no current verdict.
- **Blocked:** cannot execute without a missing fixture, external permission or
  reviewed implementation.

## Handoff minimum

Every handoff records:

- source branch and exact HEAD;
- protected stack and database identity;
- completed gates and literal values;
- failed/partial/blocked rows;
- uncommitted owner changes that must not be touched;
- pending fix bundle;
- next single founder gate;
- which tests are author-reported versus independently rerun.
