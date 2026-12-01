# Task2 consolidated evidence fix bundle

Date: 2026-12-01
Implementer: Claude leads
Task2: evidence owner and read-only reviewer
Scope: all fixes are handed off together; do not apply them piecemeal to the
kept stack.

## Protected live environment

- API `http://127.0.0.1:8080`
- dashboard `http://127.0.0.1:3000`
- PostgreSQL container `trackai-task20j-pg`
- database `trackai_task20h_founder` on port `55432`
- tenant A `task20j-a.acceptance.invalid`
- tenant B `task20j-b.acceptance.invalid`
- repository `github.com/mahamannu-ai/git-ai-teamz-lab`

Do not reset the database, rebind the Endpoint, change its lease or credentials,
or patch live rows by hand.

## F1 — E20 Claude Bash multi-file attribution loses four lines

**Verdict:** 🔴 E20 commit two blocked.

Live fixture:

- worktree `Task2-rerun-e20-rebase-lab`;
- accepted commit one `63e874c766d155db204366c44d28be73939cc06d`;
- commit-two diff: 270 additions, 3 deletions;
- checkpoints: 216/1 and 54/2, Claude `claude-opus-5-5`;
- reconstructed status: AI 266, Unknown 4;
- byte-identical Write after Bash correctly produced no mutation and did not
  repair the missing attribution.

Implementation pointers:

- `src/commands/checkpoint_agent/presets/claude.rs:51-130`
- `src/commands/checkpoint_agent/orchestrator.rs:426-595`
- `src/commands/checkpoint_agent/bash_tool.rs:1082-1245`
- `src/authorship/virtual_attribution.rs:528-570`
- `src/commands/status.rs:128-170`
- `src/authorship/stats.rs:446-452`
- regression home `tests/integration/bash_attribution.rs`

Expected behavior:

- a real Claude Bash/Python call that edits multiple files attributes every
  causally proven final added line;
- checkpoint total and reconstructed line coverage agree;
- ambiguity fails closed as Partial/Unknown, rather than presenting a complete
  checkpoint with silently missing ranges;
- a byte-identical later Write remains a no-op.

Required regression:

`test_claude_bash_python_multi_file_edit_has_complete_line_attribution`

It must cover two files, replacements, insertions, repeated text, adjacent or
moved blocks and blank lines. Assert Git additions equal AI additions, Unknown
is zero, the Git Note covers every added line, and the same external Claude
conversation/model remains attached.

Live acceptance: preserve commit one; create a fresh genuine Claude mutation
under the corrected binary; require 270 AI, 0 human, 0 unknown before commit.

## F2 — E13a/E13c/E17 Antigravity IDE does not invoke capture

**Verdict:** 🔴 route absent in the live host; do not synthesize evidence.

Live fixture:

- host `/Applications/Antigravity IDE.app`;
- selected model `gemini-4-hydrogen-medium`;
- real transcript at
  `~/.gemini/antigravity/brain/1d78c370-60a8-4fe4-a10d-bac03617fd5c/.system_generated/logs/transcript.jsonl`;
- transcript contains two `write_file` calls and a `run_command`;
- two files were created and seven tests passed;
- `git-ai status --json` returned zero additions and zero checkpoints;
- no GitAI working log or daemon checkpoint was created.

Implementation pointers:

- `src/commands/checkpoint_agent/presets/antigravity.rs:10-73` parses a valid
  Antigravity payload and preserves tool `antigravity`, conversation and model;
- `agent-support/vscode/src/known-human-checkpoint-manager.ts:32-41` enables the
  detector only when the extension host selects it;
- `agent-support/vscode/src/known-human-checkpoint-manager.ts:200-231` groups
  detected Antigravity edits and spawns a checkpoint;
- `agent-support/vscode/src/antigravity-edit-detector.ts:31` watches a different
  default brain-root spelling than the observed live transcript path;
- installer output reported VS Code and Gemini hooks, but no Antigravity IDE
  installation/wiring acceptance.

Expected behavior:

- installation detects Antigravity IDE separately from Gemini CLI and VS Code;
- a real Antigravity Write/Edit automatically invokes the adapter;
- evidence records `agentFamily=antigravity`, host Antigravity IDE, the exact
  provider model and edited files;
- model switches in one conversation create distinct model segments without
  changing agent ownership;
- desktop Antigravity and Antigravity IDE remain distinct host routes.

Required regressions:

1. Installer/host-kind test using the real Antigravity IDE application and
   settings layout.
2. Detector test using the observed
   `~/.gemini/antigravity/brain/<id>/.system_generated/logs/transcript.jsonl`
   path.
3. End-to-end real-shaped payload test with two Write calls and exact model.
4. Same-conversation Gemini → Claude/GPT model-switch test.

Live acceptance must use the actual IDE. Manually invoking
`git-ai checkpoint antigravity` is not acceptance.

## F3 — E17 historical PR #9 merged model projection is stale

**Verdict:** 🟡 current aggregate mismatch; bounded recovery needed.

Live evidence:

- code Merged 399, model Merged 400;
- code Merged proxy 399, model Merged proxy 400;
- source `e0c66a6436f284c06eb6c561149110f773030464` has code 19 but
  Claude model 20 for both stages;
- its rework row is one AI deletion;
- the origin model is correctly Codex and deleting actor model is correctly
  Claude: model key `codex::gpt-6-sol`, actor model
  `claude::claude-opus-5-5`.

The current reviewed planning logic now shares source allocations:

- `apps/api/src/features/telemetry/lifecycle.ts:346-370`
- `apps/api/src/features/telemetry/model-lifecycle.ts:78-120`

The remaining issue is historical data created before that correction. Do not
change model origin to Claude merely because Claude performed the deletion.

Expected behavior:

- code and model retained totals use the same ordered source allocation;
- origin model describes deleted-line provenance;
- actor model describes who deleted it;
- aggregate and per-source Merged/Merged proxy reconcile;
- unrelated PR and deployment rows remain unchanged.

Required regression:

`IT-T2MODEL-PR9-replay-aligns-code-and-model-source-allocation`

Create Codex source lines, a later Claude commit that deletes one Codex line,
then merge. Assert identical code/model totals and source allocations, with
Codex as origin and Claude as actor. Reordered timestamps must not change PR
commit order.

Recovery requirement: provide an exact PR #9 dry run, repository-wide before
snapshots, expected per-row deltas, transactional apply, rollback assertions
and a zero-change second dry run. Separate Task2 review is required before live
apply.

## F4 — E17 one-line rework has no proven commit/model projection

**Verdict:** 🟡 honest Partial, not a row to guess.

Evidence:

- one unlinked code Reworked line;
- evidence `checkpoint-delete:f8615a94-41ed-4894-ab39-906c38338b1d`;
- external Codex conversation `01a15fd1-51be-7492-83a0-358b788e6f0a`;
- no causally proven commit;
- code Reworked 518, model Reworked 517.

Expected behavior: retain the code evidence, expose model projection as Partial,
and link it only if exact Note/session/model/file evidence proves one commit.
Multiple candidates must remain unresolved.

Required regression: checkpoint deletion with a real session but zero and two
exact commit candidates; both remain unlinked. One exact candidate may link
atomically to code and model.

## F5 — E11 Company B full lifecycle fixture is missing

**Verdict:** 🟡 read isolation green; signed telemetry/webhook/PR route blocked.

Fresh evidence:

- B sessions, commits, PRs and all lifecycle values: zero;
- B findings 0, coverage 0;
- B request for A finding: 404;
- B machine list excludes A machine;
- B admin controls work; B auditor is read-only;
- A has 36 findings and one machine.

The setup creates two tenants and four roles but only one Company A machine:
`apps/api/src/features/security/testing/task20j-week-setup.ts:95-108`.

Required fixture, not a production-code shortcut:

- distinct B machine and credential;
- distinct real GitHub test repository;
- B GitHub App installation and active enrollment;
- signed B telemetry, push and PR webhook;
- wrong-tenant enrollment attempt that fails closed;
- A and B admin/auditor reads after delivery.

Never reuse Company A's machine credential, repository or installation for B.

## Contract gaps for the next Task2/Task13 work

### B1 Churned

Still open. `lifecycle.ts:133` reads `churned`, but no writer exists. Add a
defined churn event and acceptance before showing a number. Until then use
`churned_unavailable`.

### G1 repository denominator

Still open. Per-commit changed lines exist, but no repository/path line-count
snapshot as of a date exists. Do not describe changed-line share as whole-repo
share.

### G3 PR reviews

Still open and time-sensitive. `parser.ts:175` accepts only `pull_request` after
the push/deployment branches; `pull_request_review` is unsupported. Add an
immutable tenant-scoped review record keyed by provider review ID, reviewer
pseudonymous identity, state, submitted time, reviewed SHA and dismissal/update
state. Historical rejected events cannot be recovered.

### B18 bot authors

Still open. No `automation` author label exists. Dependabot, release bots and
formatters must be automation, neither human nor AI agent. Task13 owns the
agent/surface taxonomy; Task2 owns lifecycle meaning.

### G4 merged_by backfill

Capture is implemented and G4 is closed for new webhooks. The dry-run-first
retained-delivery backfill exists at
`apps/api/src/features/scm/task19g-merged-by-backfill.ts:42-80`, but the Task19g
handoff says the production dry run waits for migration/deployment work. Do not
claim historical completion until its dry run and confirm are separately
recorded.

## Review and rollout order

1. Claude implements F1 and F2 in isolated GitAI work.
2. Claude prepares F3 recovery without applying it.
3. F4 remains Partial unless new exact evidence exists.
4. Provision the F5 fixture separately; do not alter the kept A stack.
5. Task2 reviews exact ranges read-only.
6. Run focused tests, isolated migrated PostgreSQL acceptance, then real-host
   gates.
7. Only after all named acceptances may E13, E17, E20 and final E15 be green.

## Instructions for the implementing Claude session

Use this file as the single implementation handoff. Do not require the founder
to copy individual findings from chat or from the older standalone E20 note.

Implement the applicable product corrections in isolated worktrees and return
one review bundle containing:

1. the exact base and head commit SHAs for every repository changed;
2. the changed files and a concise `file:line` explanation for each fix;
3. the regression-test names and exact results for every implemented section;
4. explicit sections left Partial, unavailable or fixture-blocked;
5. a dry-run-only recovery plan for F3, including before/after row snapshots,
   expected deltas, transaction/rollback assertions and a zero-change second
   dry run;
6. confirmation that the kept API, database, Endpoint, lease, enrollment,
   credentials and provider objects were not mutated;
7. any owner review required before installation or live acceptance.

Additional constraints:

- Do not apply the F3 recovery. Task2 must review and the founder must authorize
  its exact dry run and apply separately.
- Do not manually relabel F4 or synthesize a commit/model link.
- Do not provision F5 by reusing Company A identity or credentials.
- Preserve honest `unknown`, `Partial` and `Unavailable` states.
- Do not push, open a PR, merge or install a build unless the founder separately
  asks for that action.

Task2 will review the returned exact ranges read-only. After review, Task2 will
provide one live acceptance gate at a time using
`docs/agents/EVIDENCE_TESTING_STYLE.md`.
