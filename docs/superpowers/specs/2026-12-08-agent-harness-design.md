# Git AI contribution agents and skills

Approved by the contributor on 2026-12-08. Optional project tooling, stacked on
the contribution preflight (#2525). No product Rust changes or global setup.

Three roles: `git-ai-rust-developer` owns assigned product/tests;
`git-ai-test-engineer` owns assigned tests/fixtures; `git-ai-rust-reviewer` is
read-only and never implements its findings. The coordinator integrates work.

Three procedures: `git-ai-change` implements a scoped TDD change,
`git-ai-review` reviews a frozen diff, `git-ai-validate` runs existing Taskfile
checks and revalidates evidence. Skills carry inputs, non-triggers, ordered
steps and observable completion criteria. Rust references load only as needed.
Existing AGENTS.md, CONTRIBUTING.md and Taskfile remain authoritative. Preserve
trace2 async processing, constant Git batches, TestRepo and GitAiError.

`harness/manifest.json`, agents and skill bundles are canonical. A Python 3.11+
stdlib generator produces Claude Markdown, Codex TOML and identical skill
bundles for both hosts. Models inherit. Never rewrite upstream instructions,
install hooks, change trust/permissions globally, add MCP configuration or
depend on product crates. Explicit generation must preflight all owned paths,
refuse unsafe paths/symlinks/drift, preserve foreign files and be idempotent.
This is cooperative per-file generation, not a multi-file backup transaction.

Each skill has at least eight positive and two negative FR/EN routing prompts.
Portable CI validates structure, parity and behavioral fixtures. A reference
retrieval score is distinct from native implicit routing. Native canaries in
fresh Claude/Codex sessions must separately record discovery, role invocation,
skill loading, allowed reads and refused reviewer edits. Missing evidence is
UNKNOWN. A draft can show UNKNOWN; it cannot claim full native qualification.
Native calls are explicit and bounded, never run automatically on every push.

Use seeded cache-counter, repository-revision and evidence-integrity defects
with clean controls, deterministic oracles, and comparable baseline/harness
conditions. They are harness fixtures, not proof of product integration.
Record attempts, outcomes, false positives, usage classes when available and
latency with host/model/version/source identity. Do not retain conversations
in tracked results or treat absent counters as zero. Reviewer self-reports do
not establish invocation. No merge or automatic publication.
