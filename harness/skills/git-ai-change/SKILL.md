---
name: git-ai-change
description: "Implement or reproduce a scoped Git AI Rust bug using TestRepo and a red-green regression. Use for code changes and test-only reproducers, not independent review or validation-only requests. Implémenter une correction sur les fichiers attribués, corriger un bug Rust ou reproduire une régression Git AI."
---

# Scoped Git AI change

Inputs: acceptance criterion, checkout/HEAD, owned paths and developer or
test-only role. Missing ownership means stop and report UNKNOWN.

1. Inspect status and relevant callers. Read AGENTS.md, CONTRIBUTING.md and
   the existing test conventions. Done when behavior, paths and identity are recorded.
2. Write the smallest observable regression with a healthy control. Git
   behavior needs TestRepo and real temporary repositories, including committed
   line/attribution assertions when commits are involved. Done when the test
   fails for the expected missing behavior, with command and exit status saved.
3. In developer scope, implement the smallest fix using existing helpers. In
   test-only scope, hand the red reproducer to the developer instead. Done when
   no unowned product file changed.
4. Run targeted tests using Taskfile commands. Hand workspace formatting and
   shared preflight to the coordinator unless checkout-wide authority is explicit.
   Preserve failed attempts. Done when actual results and limits are recorded.
5. Hand off a frozen diff and red/green evidence to an independent reviewer.
   Done when the coordinator has exact HEAD, paths and outstanding questions.

Load the [Rust reference](references/rust.md) only for a relevant language or
Git AI boundary. This procedure never grants commit, push or merge authority.
An independent review uses git-ai-review; checks without implementation use
git-ai-validate. Do not silently substitute either task with a code change.
