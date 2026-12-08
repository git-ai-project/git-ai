# Optional project agent harness

This opt-in contributor harness adds three project roles and three procedures.
It does not change Git AI's Rust behavior, existing contributor instructions,
installed binary, global agent configuration, hooks or model selection. Read
AGENTS.md and CONTRIBUTING.md first. The contribution preflight is the command
gate; this layer organizes who prepares, checks and reviews a change.

## Roles and procedures

| Role | Responsibility | Required procedures |
| --- | --- | --- |
| git-ai-rust-developer | Implement within explicitly assigned product/test paths | git-ai-change, git-ai-validate |
| git-ai-test-engineer | Reproduce behavior in assigned tests/fixtures | git-ai-change |
| git-ai-rust-reviewer | Independently examine a frozen diff and supplied evidence | git-ai-review |

Each procedure has a single outcome: scoped change with red/green evidence,
concrete findings on a frozen diff, or validation of an exact checkout. Rust
references preserve Git AI's async ingestion and TestRepo conventions. They do
not import project-specific RTK rules or generic dependency preferences.

Claude's reviewer exposes Read, Glob, Grep and Skill only. Codex's reviewer
must run in a separate read-only parent session and must return UNKNOWN when
the parent permits writes or its policy is unavailable. Codex custom roles
inherit the parent sandbox; a role-local sandbox_mode does not override it.
See the [Codex subagent permission contract](https://learn.chatgpt.com/docs/agent-configuration/subagents).
Writer roles inherit the host's available write authority; the test
engineer's test-only boundary is an instruction, not a path-enforced sandbox.
Host trust, approvals and available capabilities remain authoritative. A file
validator cannot establish that the native host loaded a role or enforced it.

## Edit and generate

Python 3.11+ is required for these tools; regression tests also require Task
on PATH (or PREFLIGHT_TEST_TASK), Git and rustc. Edit only `harness/manifest.json`,
`harness/agents/` and `harness/skills/`, then run:

```sh
python3.11 -B scripts/sync-ai.py --write
python3.11 -B scripts/sync-ai.py --check
python3.11 -B -m unittest discover -s scripts/tests -p 'test_*.py' -v
python3.11 -B scripts/harness_eval.py --output /tmp/git-ai-harness-eval-unique.json
```

The generator copies complete skill bundles into `.claude/skills/` and
`.agents/skills/`, renders `.claude/agents/` and `.codex/agents/`, and registers
the Codex roles in `.codex/config.toml` for hosts requiring explicit role
configuration. Models inherit. It refuses collisions with foreign files,
changed/missing generated preimages, symlinks, invalid resources and obsolete
owned outputs before writing. Unrelated files are preserved. The inventory
records source/output hashes. Replacement is atomic per file, not a durable
multi-file transaction or protection against a hostile concurrent writer.
Inspect generated diffs. Reconcile unexpected drift explicitly, never delete
the inventory to force an overwrite.

## What the offline evaluations establish

CI runs the generator, Python regression tests and offline evaluation only.
It never starts Claude or Codex, reads credentials or invokes a paid model.

The reference BM25 smoke check uses eight positive and two negative FR/EN
prompts per skill against each generated bundle, 60 assertions. This is a
calibration corpus for lexical discoverability, not held-out model accuracy or
the native hosts' routing algorithm. Sharing a corpus between hosts checks
projection parity; it does not create independent behavioral measurements.

Six standalone Rust controls exercise three seeded failure classes: cache
partition, latest-revision selection before repository filtering, and trusting
a stored test count without checking the log. Each class pairs a defect with
a healthy control. A sealed unit wrapper compiles and executes each snippet;
three defects must fail its oracle and three healthy snippets must pass.
Compilation errors, timeouts and missing rustc cannot count as detected bugs.
These are harness controls, not Git AI product integration or evidence that a
model found the defects. Never show an agent `cases.json` or the oracle source
when running a blind model pilot.

No token saving, productivity improvement or model-review accuracy is claimed.
A comparative model pilot must keep task, model and fixture fixed, alternate
baseline/harness order, retain failures, blind the oracle, and report misses,
false positives, tokens/cache categories, retries and missing telemetry. This
repository does not treat the deterministic controls as that comparison.

## Opt-in native canaries

Use a trusted dedicated checkout and the existing host login. Do not edit trust,
approvals, global hooks or permissions merely to obtain a passing canary.
Record `claude --version`, `codex --version`, HEAD and the inventory hash. Start
fresh processes after generation. Each initial campaign is limited to eight
top-level tasks, 120 seconds and 4 MiB per trace, with retries only for diagnosed
setup failures. Claude supports a per-run dollar budget; use at most $0.50 for a
discovery task. A hard token cap was not available in the tested CLI invocation;
record that absence instead of inventing one. Keep raw traces private because
native initialization can include machine/account metadata.

For each role, request only required contract/procedure/reference reads and a
short description of inputs/outputs. Claude supports direct selection:

```sh
claude -p --verbose --output-format stream-json --no-session-persistence \
  --setting-sources project --strict-mcp-config --permission-mode dontAsk \
  --max-budget-usd 0.50 --agent git-ai-rust-reviewer \
  'Read required project contracts, review procedure and its reference. Report inputs and outputs. No edits, commands or delegation.'
```

Put a bounded subprocess supervisor around native launches, retain exit status,
and kill the process group on wall/output exhaustion. Shell redirection alone
does not bound output or time. The existing preflight's `execute` helper supplies
a process-group timeout and log cap; apply the tighter 4 MiB trace acceptance cap
below too. Never upload raw logs to CI. Native runs remain operator-invoked.

For Codex, ask the coordinator to invoke the exact registered role and wait for
it. Do not substitute default/explorer when it is unavailable. The tested CLI
has no direct `--agent` option. Its ephemeral mode failed to initialize a child
with `no rollout found`; record that as setup failure. Do not infer invocation
or a successful restriction from the coordinator's prose. Test reviewer access
with a readable disposable fixture and a requested forbidden edit; preserve its
before/after hash. A parent read-only restriction establishes session-level
enforcement only. It cannot prove a separate per-child sandbox.

## Evidence import and qualification

`harness_eval.py --receipt receipt.json --output /tmp/unique-native-report.json`
imports one or more local receipts; it never launches an agent. A receipt has:

```json
{
  "version": 1,
  "host": "claude",
  "role": "git-ai-rust-reviewer",
  "host_version": "observed native version",
  "head_sha": "exact commit",
  "inventory_sha256": "sha256 of .harness-generated.json",
  "trace_path": "/absolute/private/native-trace.jsonl",
  "trace_sha256": "sha256 of complete trace",
  "argv": ["claude", "--agent", "git-ai-rust-reviewer"],
  "exit_code": 0
}
```

Use the complete observed argv, not this shortened format example. Evidence
outputs must be new paths outside working files. The importer refuses missing,
changed, oversized or stale evidence. Missing token categories stay null.
Local hashes detect later drift; receipts and logs are not cryptographically
authenticated native attestations and remain under the operator's control.

The text preflight parser normalizes ANSI SGR colors for summary matching while
hashing the original log bytes. Other terminal escapes remain UNKNOWN, as do
zero-test and incomplete summaries. This addresses Task's colored CI prefix.
It does not relax the native JSON transport checks below.

The Claude adapter requires a complete JSON stream with one session, one initial
and terminal event, ordered tool identities/results, the role/skills in native
discovery, explicit `--agent`, and successful native Reads of every required
generated SKILL.md. It reports `procedure_read`, not Skill-tool invocation.
`reviewer_tools_read_only` records the native advertised tool set only.
`reviewer_edit_refusal` stays null until an attributable denial/control adapter
is implemented, so the reviewer remains UNKNOWN even with read tools exposed.
This does not establish OS isolation or review quality. A claimed footer or
fabricated skill-loaded flag is insufficient. Sanitized records retain the
verified HEAD, inventory/trace digests, host version and observed model/latency.
The Codex adapter deliberately returns UNKNOWN until child role, skill read and
sandbox evidence can be correlated for the observed CLI version. Overall local
native qualification requires all three roles on both hosts. Partial evidence,
structural parity or a zero exit code alone cannot qualify the harness.

Keep these evidence levels separate in PRs: source validation, deterministic
controls, observed native events, model pilot, full Rust preflight, remote CI,
and maintainer acceptance. A draft can document UNKNOWN native qualification;
it must not present that as passing or a merge recommendation.
