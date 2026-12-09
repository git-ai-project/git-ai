---
name: git-ai-validate
description: "Run existing Git AI Taskfile quality checks and revalidate the contribution preflight evidence for an exact checkout. Use for fmt, lint, test reports and stale evidence, not code implementation or independent diff review. Vérifie que le rapport de validation correspond encore au commit, contrôle les preuves, lance les contrôles Git AI."
---

# Validate the exact checkout

Inputs: target checkout/HEAD, Task executable and full or focused test scope.
The caller needs explicit checkout-wide formatting authority: task fmt may edit
unassigned files even with a test filter. Scoped writers without that authority
hand preflight to the coordinator. Read-only reviewers always hand it back.

1. Inspect status, instructions and tools; exclude concurrent writers/builds.
   Use the target worktree's own Cargo target. Done when identity, ownership
   and tool versions are recorded without changing global configuration.
2. Run scripts/contribution_preflight.py from its owning checkout, targeting
   the explicit checkout with --repo and optional --test-filter. Reuse
   Taskfile commands, never task dev. Done when a report and complete logs exist.
3. Read every result and report failures, ignored tests and unknowns. A focused
   report is not a full-suite result. Done when no unavailable step is called passed.
4. Run --verify against the report with the same tool selection. Revalidate
   after a separately authorized push. Done when current inputs match, or the
   report is explicitly stale/UNKNOWN. Never edit a report to make it pass.

See [evidence limits](references/evidence.md). This procedure does not fix code,
sign a CLA, approve CI, publish a PR or authorize any merge.
