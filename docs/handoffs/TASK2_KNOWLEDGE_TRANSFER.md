# Task2 lifecycle knowledge transfer

Date: 2026-12-01
Purpose: enable Claude to lead Task13 and remaining Task2 work while Task2 acts
as evidence coach and read-only reviewer.

## What Task2 owns

Task2 turns raw agent, Git and provider evidence into honest lifecycle
provenance. Its contract is not "AI guessed this code." It is a chain:

agent edit → checkpoint → Git Note → commit → PR → merge → deployment

Every transition must be tenant-scoped, deduplicated, causally linked and
explicit about missing evidence.

## Plain-language lifecycle

- **Generated:** gross physical lines emitted by an AI checkpoint. Replaced,
  discarded and later-deleted output still counts as generated work.
- **Committed:** AI-attributed lines recorded in a commit's Git Note.
- **In current PRs:** retained AI lines in the active head of an open PR.
- **Merged:** retained AI lines that reached the default branch through a
  proven merge lineage.
- **Merged proxy:** merged value shown only when Production is unavailable;
  never deployment evidence.
- **Production:** retained AI lines in a successful production deployment.
- **Reworked:** AI-authored lines removed or replaced, with the deleting actor
  recorded as AI, human or unknown.
- **Churned:** intended lifecycle concept, but no writer exists today.
- **Final AI:** retained AI lines after rework for the selected artifact/scope.
- **Unknown:** changed lines for which neither AI nor KnownHuman attribution is
  proven.

## Provenance identities

Keep these orthogonal:

- agent family;
- exact model;
- host surface;
- host mode;
- external provider conversation;
- internal GitAI session/segment;
- repository, commit and PR;
- tenant and machine.

Model provider does not redefine agent family. An OpenAI model in Antigravity
is still an Antigravity route.

## Current protected setup

- TrackAI API: `http://127.0.0.1:8080`
- dashboard: `http://127.0.0.1:3000`
- local auth: `http://127.0.0.1:54321`
- PostgreSQL container: `trackai-task20j-pg`
- database: `trackai_task20h_founder`, port `55432`
- private directory:
  `/Users/manishmahajan/AIProjects/TrackAI-wt/_task20j-week-private`
- Company A: `task20j-a.acceptance.invalid`
- Company B: `task20j-b.acceptance.invalid`
- lab repository: `github.com/mahamannu-ai/git-ai-teamz-lab`
- current installed GitAI family: TrackAI 1.6.19 debug lineage

Never print `private/auth.json`, machine credentials, webhook secrets or signing
keys. Do not reset the database or change the Endpoint binding/lease.

## This rerun's fresh evidence

| Area | Current result |
|---|---|
| Codex CLI lifecycle | 🟢 commit, push, PR, amend, force-push, squash/merge observed |
| Claude lifecycle | 🟢 generation, rename, deletion, reset/recommit, revert observed |
| Copilot + human IDE interleave | 🟢 199 Final AI, 17 Human; exact model unavailable |
| Cursor close-without-merge | 🟢 closed PR contributed no Merged |
| E9 deployment | 🟢 failure kept Production unavailable; success produced 199 |
| E11 API/role isolation | 🟢 A/B admin and auditor; B cannot read A |
| E11 B lifecycle route | 🟡 blocked by missing B machine/repo/App fixture |
| E12a deletion/rework | 🟢 AI, human and complete-file deletion observed |
| E12b reset/recommit | 🟢 soft, mixed and agent-backed hard successor observed |
| E12c revert | 🟢 230-line deletion-only revert rework observed |
| E13 Antigravity | 🔴 real IDE edits produced no GitAI checkpoint |
| E17 code/model | 🟡 Generated/Committed/Production reconcile; merge +1 model, rework -1 model |
| E20 two-commit rebase | 🔴 commit two has 266 AI + 4 Unknown for 270 additions |
| Final E15 | 🟡 cannot close until E13/E17/E20 named acceptances pass |

## E-register checkpoint

| Row | Historical | 2026-12-01 rerun |
|---|---|---|
| E1–E5 | green | 🟢 ordinary Codex/Claude/Cursor/Copilot lifecycle covered |
| E6 | green | 🟢 PR #9 synchronize added a new Claude session plus rename/edit after the Codex commit |
| E7 | green | 🟢 amend, human change and force-push |
| E8 | green | 🟢 PR #9 squash merge preserved both sources and exact result lineage |
| E9 | green | 🟢 failed then successful production deployment |
| E10 | green | 🟢 PR #10 closed unmerged |
| E11 | green | 🟡 read/role isolation green; B signed route blocked |
| E12a | green | 🟢 deletion and actor rework |
| E12b | green | 🟢 soft/mixed/hard reset-recommit |
| E12c | green | 🟢 deletion-only revert |
| E13a | green | 🔴 Antigravity model-switch route blocked |
| E13b | N/A | ⚪ remains N/A; host work belongs to Task13/E23 |
| E13c | green | 🔴 Antigravity adapter did not capture |
| E13d | red/deferred | 🔴 token/raw-content gap remains explicit |
| E14 | red/deferred | 🔴 unchanged |
| E15 | green | 🟡 broad reconciliation incomplete |
| E16 | red/deferred | 🔴 unchanged |
| E17 | green | 🟡 exact aggregate gaps documented |
| E18 | green | ⬜ prompt/response/tool ordering was not independently rerun in the customer view |
| E19 | green | 🟢 live KnownHuman edit produced 4 additions, 7 deletions and 0 Unknown |
| E20 | green | 🔴 blocked by four-line Bash attribution gap |
| E21–E25 | open/red | ⬜ retain their own named route requirements |

Historical green means earlier implementation acceptance, not a current pass.

## Regressions found and corrected during this run

1. Late checkpoint delivery did not reverse-link Generated to an existing
   commit. The fix became bounded, exact-session/model/file matched, ambiguous
   fail-closed and transactional across code/model projections.
2. Amend/reset rewrite replay originally moved Generated but missed model or
   Reworked links. Exact dry-run-first replay now moves both atomically.
3. KnownHuman status initially classified some additions as Unknown. The
   focused GitAI correction made 4 additions/7 deletions fully human.
4. Pre-commit deletion evidence was not linked after commit. Exact replay linked
   four rows/8 lines and generated an 8-line model projection.
5. Merge retention initially counted gross committed lines after deletions.
   Ordered source allocations and exact replay corrected PR #12 from 345 to 67.
6. Deletion-only revert lacked Reworked. Exact replay added one 230-line code
   and one 230-line Claude model row.

All live repairs used before snapshots, dry runs, exact confirm tokens,
transactional assertions and zero-change second dry runs.

## Known current gaps

### B1 Churned

`lifecycle.ts` reads `churned`; no path writes it. Customer output must remain
`Unavailable` with `churned_unavailable`.

### G1 whole-repository AI share

TrackAI knows changed-line attribution, not total repository/path line count as
of a date. It can answer share of changed lines, not share of all code.

### G3 PR review capture

GitHub `pull_request_review` is not captured. Add it before production because
past rejected review events cannot be reconstructed.

### B18 bot authors

No automation label exists. Dependabot, release bots and formatters currently
risk being treated as human. Task13 owns taxonomy; Task2 owns lifecycle meaning.

### G4 merged_by history

New merged webhooks capture merger identity. The retained-delivery backfill is
implemented and dry-run-first, but its production dry run/deployment is not
recorded as completed.

## Useful read-only queries

### Tenant totals without Cartesian multiplication

Use independent scalar subqueries per tenant for sessions, commits, PRs and
each lifecycle stage. Never join all four one-to-many tables into one count.

### Code/model reconciliation

Group `ai_code_lifecycle_events` and `ai_model_lifecycle_events` separately by
repository and stage, then full-join the aggregates. Follow any nonzero
difference down to `commit_id`, evidence type and model key.

### Rewrite inspection

Read:

- `scm_commits` reachability and operation kind;
- `scm_commit_lineage` predecessor/successor;
- `scm_merge_lineage` source/result/method/confidence;
- `scm_pull_request_commit_memberships.active`;
- code/model lifecycle rows for both predecessor and successor.

### Provider delivery inspection

Check provider delivery ID, event type, action, processing status, error code
and received time. An absent dashboard PR with no delivery row is a relay/event
gap, not a lifecycle-calculation result.

## Gotchas

- A webhook can arrive while smee is disconnected; close/reopen can create a
  fresh event for a safe test PR.
- `git fetch refs/notes/ai` can reject non-fast-forward when local and remote
  notes diverge. Do not force without reconciling both note histories.
- Git worktrees share a common Git directory. Hooks/config can point at another
  worktree family if installation is incomplete.
- Trace2 capture is required for reset/rebase lineage; missing hooks can produce
  a valid commit with no Git Note.
- A hard reset followed by shell patch application is Unknown unless a genuine
  agent checkpoint covers the restored lines.
- A byte-identical Write correctly creates no checkpoint and cannot repair old
  missing attribution.
- Raw lifecycle row sums include historical/superseded evidence and may exceed
  current dashboard state. Apply reachability and scope semantics.
- `merged_proxy` is not Production.
- Exact model can honestly be `unknown`, as with the current Copilot free-tier
  route.
- Rework model key is the origin model; actor model is the deleting model.

## Next ownership

Claude implements the consolidated fix bundle. Task2 reviews exact commit
ranges read-only and supplies focused rerun gates. Task13 should consume the
agent/surface evidence without weakening exact model or host provenance.
