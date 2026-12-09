# Git AI Agent Harness Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:executing-plans. Steps use checkbox syntax.

**Goal:** Add portable project roles, focused skills and evidence-bounded evals.
**Architecture:** Canonical JSON/Markdown renders native host files. Independent
eval tooling reads those sources and native evidence without launching paid
agents automatically. Existing preflight remains the command gate.
**Tech Stack:** Python 3.11 stdlib, JSON, Markdown, TOML, existing Taskfile.
**Spec:** docs/superpowers/specs/2026-12-08-agent-harness-design.md

## Global Constraints

- Exactly three roles and three skills in the pilot; no global installation.
- Preserve existing instructions, files, product code and host authority.
- Python 3.11+ for the new tools; preflight remains Python 3.9+.
- A draft may retain native UNKNOWN; it must not claim native qualification.
- Sources are generated explicitly into both clients; models inherit.

## Review Focus

- Unknown or malicious manifest fields must be refused before any write.
- Changed/missing/symlinked preimages must not trigger partial replacement.
- Procedure or tool metadata alone must not become native activation proof.
- Buggy and healthy controls must both be exercised, preventing always-refuse.
- Truncated or stale evidence must stay UNKNOWN, including missing usage.

### Task 1: Canonical bundles and safe projections

**Files:** harness/manifest.json, harness/agents/*.md,
harness/skills/*/{SKILL.md,references/*.md,evals/scenarios.json},
scripts/sync-ai.py, scripts/tests/test_agent_harness.py.
**Interfaces:** `synchronize(root: Path, write: bool)` emits only declared
outputs and `.harness-generated.json`; `expected_outputs(root)` returns bytes.

- [ ] Write real temporary-directory CLI tests for generation/parity, unchanged
  second generation, foreign preservation, drift, unsafe names, symlinks,
  missing resources, invalid scenarios and obsolete owned paths.
- [ ] Run tests against missing implementation; assertions must fail.
- [ ] Implement bounded strict manifest validation and preflight all outputs
  before replacing files. Include all resources in generated bundles.
- [ ] Run `python3.11 -B -m unittest discover -s scripts/tests -p 'test_agent_harness.py' -v`.
  Expected: PASS; `python3.11 -B scripts/sync-ai.py --check` passes after generation.
- [ ] Commit only the task's paths and generated projections.

### Task 2: Portable evals and native-evidence qualification

**Files:** scripts/harness_eval.py, scripts/tests/test_harness_eval.py,
harness/evals/*, docs/agent-harness.md, .github/workflows/agent-harness.yml.
**Interfaces:** eval CLI writes JSON outside source files, exposes routing,
fixture and qualification modes. Qualification consumes normalized trace
records plus source/host identity and cannot infer missing fields.

- [ ] Write failing tests for bug/clean controls, held-out routing boundaries,
  stale/incomplete native evidence, self-approval and fabricated skill claims.
- [ ] Implement deterministic fixtures, bounded readers and comparison output.
- [ ] Add CI for structural/Python/fixture checks only; native runs stay opt-in.
- [ ] Run `python3.11 -B -m unittest discover -s scripts/tests -p 'test_*harness*.py' -v`.
  Expected: PASS; execute eval CLI and read all failed/unknown cases.
- [ ] Commit only the task's paths and regenerated projections if necessary.

### Task 3: Native canaries, review and delivery

**Files:** documentation and sanitized evidence summary only; raw logs remain
in the worktree Git administration directory.
**Interfaces:** explicit native host launches, frozen review pack and complete
preflight report bind to final HEAD and canonical/projection hashes.

- [ ] Run at most eight initial bounded native host tasks, plus retries only
  for diagnosed setup failures. Record versions, role/skill trace evidence,
  positive/negative controls and unknowns. Never bypass trust or permissions.
- [ ] Run all Python checks and the complete existing Taskfile preflight.
- [ ] Obtain one fresh-context whole-branch review; fix material findings with
  red/green tests and a green suite. Preserve failed attempts.
- [ ] Commit evidence/docs, revalidate final reports, push the dedicated branch
  and open a draft stacked on #2525 without repeating its diff. No merge.
