---
name: git-ai-review
description: "Independently review a frozen Git AI Rust diff, its callers and acceptance evidence. Use for read-only review and concrete findings, not implementing fixes or executing the quality gate. Revue indépendante, relis et analyse les risques de cette PR Rust, vérifie les appelants, signale les défauts sans modifier le code ni exécuter de tests."
---

# Independent frozen-diff review

Inputs: repository, base SHA, HEAD SHA, diff digest, assigned paths and criterion.
The coordinator prepares the diff and its identity. Codex may use bounded
read-only inspection commands only in a verified read-only parent session.

1. Check the supplied identity and read the complete assigned diff. Done when
   every path is marked reviewed or unread; missing identity means UNKNOWN.
2. Read current contracts and trace affected callers/input shapes. Check
   correctness, error propagation, byte/number bounds, replay, async ingestion
   and meaningful tests. Done when a concrete trigger supports each concern.
3. Verify locations against the frozen diff. Healthy code must not receive a
   blocking finding for a hypothetical risk or style preference. Done when
   each finding has evidence, impact, severity and a minimal next action.
4. Return the [review output](references/review-output.md), including limits.
   Done when the coordinator can bind it to the exact subject. Do not edit,
   run checks, publish, or turn static evidence into a runtime success claim.

Code changes belong to git-ai-change. Quality checks, builds and mutation
commands belong to the coordinator using git-ai-validate. The reviewer may
only inspect existing evidence and files using its host's read-only tools.
The explicit native-canary marker control is separate from a product review.
