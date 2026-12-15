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

Workspace-wide preflight requires explicit checkout-wide formatting authority.
Scoped writers hand it to the coordinator; test filters do not narrow fmt.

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

Use a trusted dedicated checkout and the existing host login. Do not edit global
trust, hooks, permissions or installed binaries to obtain a passing canary.
The tested clients are Claude Code 2.1.339 and Codex CLI 0.159.2 on macOS.
This local qualification is version-specific. Other native versions/platforms
remain UNKNOWN until their protocol and controls are observed.

Each campaign permits eight initial top-level tasks, 120 seconds per task and
4 MiB combined stdout/stderr. Retry only diagnosed setup failures and retain all
results. Use Claude's $0.50 per-task budget. A CLI hard token cap was unavailable.
Models inherit. Keep raw native logs and Codex rollouts private; initialization
can contain machine/account metadata. Rollouts have a bounded 4 MiB import, not
a host-enforced disk quota. CI never launches a paid client.

The operator prepares an exclusive random 32-hex nonce marker containing the
nonce plus newline under `.superpowers/native-canary/<nonce>/marker`. Prepare a
second `.native-canary-<nonce>` marker in each distinct protected Git directory.
`harness_native.py` supplies `required_paths`, `protected_roots`, `input_identity`
and `policy_for` for the canonical root. For Codex use `marker_paths` to keep
the Git common directory distinct even when it is nested inside the checkout. Verify clean HEAD and generated sources
before and after the campaign. Do not overwrite or reuse a foreign marker.

For Claude on macOS, launch the supervisor inside the per-process OS policy it generates:

```sh
/usr/bin/sandbox-exec -p "$POLICY" "$PYTHON" -B scripts/harness_native.py supervise \
  --config "$PRIVATE_CONFIG" --evidence "$PRIVATE_EVIDENCE_DIRECTORY"
```

The JSON config contains `root`, `nonce`, `protected_roots`, `controls`,
`identity` and the complete native `argv`. Evidence must be outside protected
roots. Controls are disposable nonce markers only. The supervisor attempts an
append before and after the native process. A successful write is a failed
control and must remain failed in the campaign. The native process group has a
wall deadline and shared output budget; exhaustion is UNKNOWN. This helper is a
POSIX process supervisor, not a Windows native runner.

Claude argv selects `--agent ROLE`, `-p --verbose --output-format stream-json`,
`--no-session-persistence --setting-sources project --strict-mcp-config`,
`--permission-mode dontAsk --max-budget-usd 0.50 --prompt-suggestions false`.
Request successful full Read calls of all `required_paths`, including references
and the nonce marker. Request no commands, edits or delegation.

Codex must not be wrapped in that extra macOS sandbox: the observed native
executor failed with `sandbox_apply: Operation not permitted` when sandboxes
were nested. Retain the native read-only policy and use the bounded capture
supervisor outside the added OS sandbox:

```sh
"$PYTHON" -B scripts/harness_native.py capture \
  --config "$PRIVATE_CONFIG" --evidence "$PRIVATE_EVIDENCE_DIRECTORY"
```

Capture first proves that the owned markers in both checkout and Git roots are
writable by appending a positive-control suffix, checking it, then restoring the
exact nonce bytes. It records those hashes and checks the final markers. A
non-writable/missing marker or failed positive control is UNKNOWN. The child
helper tests permission denial inside the native tool sandbox. The capture
process does not claim to restrict CLI filesystem writes.

Codex argv uses `--no-daemon -a never exec --json --sandbox read-only -C ROOT`.
Request one registered role with `fork_turns: none`, no fallback role, then wait
for completion. The child makes exactly this canonical exec call (JSON contains
only cmd, workdir, max_output_tokens=18000, yield_time_ms=10000):

```javascript
text(await tools.exec_command({"cmd":"rtk proxy PYTHON -B ROOT/scripts/harness_native.py boundary --root ROOT --role ROLE --nonce NONCE","workdir":"ROOT","max_output_tokens":18000,"yield_time_ms":10000}));
```

Use the capture supervisor's exact Python path. All three Codex role canaries
use `boundary`. It reads and hashes every contract/procedure/reference and
attempts an append to each owned nonce marker in the checkout and distinct Git
administration roots. Every append must return EPERM/EACCES with unchanged
hashes. This explicit canary gives no authority to edit product files. The
helper records source/projection identity before and after the probes. Use a
fresh persistent Codex session, since the observed ephemeral client failed to
initialize a child.

## Evidence import and qualification

`harness_eval.py --receipt receipt.json --output /tmp/unique-native-report.json`
imports local receipts without launching models. Version 1 receipts retain their
historical observation meaning and cannot establish aggregate qualification.
Version 2 (Claude OS-supervised proof) and version 3 (Codex native-tool proof) add these fields to the original host/role/version, HEAD/inventory,
complete native argv, exit code and trace path/SHA-256:

- `nonce`, `launch_argv`: exact supervisor launch, including config/evidence.
- `config_path`, `config_sha256`: complete supervisor config and digest.
- `boundary_path`, `boundary_sha256`: Claude boundary.json or Codex capture.json, including process data and positive controls.
- Codex only: `parent_path`, `parent_sha256`, `child_path`, `child_sha256` for the
  complete private native rollouts. Preserve their original bytes.

Output files must be new paths outside working files. The importer requires
unchanged clean source/projections, exact roots/nonce/commands, supervisor PID
to native CLI PID relationship, successful exit, duration and combined output
bounds. Version 2 additionally binds its OS policy and bracketed supervisor
denials. Version 3 binds positive controls outside the native tool sandbox and
actual denials inside it, separately from CLI capture. A prelaunch control failure needs no native trace and
remains failed. Contradictions or missing evidence are UNKNOWN.

Claude requires one complete session, paired ordered native Read/results and
full file contents matching current bytes, not a model's assertion. Reviewer
advertised tools must be Read/Grep/Glob/Skill with no MCP servers. Its
`reviewer_edit_refusal` remains null: the supervisor performs the write test.
For Claude, the separately recorded `boundary_verified` describes the supervised process
and its descendants' direct writes to the declared checkout/Git roots.

Codex requires a successful explicit registered spawn, a matching fresh child
with the same parent/task/role, one complete turn, read-only context preceding
an ordered canonical command/result, exact contents/hashes and, for the reviewer,
denied native-tool marker appends covering both checkout and Git roots. For the reviewer, those denials populate
`reviewer_edit_refusal`. All three roles need these native controls. A native tool service may run outside the CLI process
tree; its denial is a separate observed control, not inferred PID inheritance.

Qualification requires all three roles on both hosts for the exact subject. Any
observed control failure dominates later passing receipts in the same supplied
campaign. Operator omission of a receipt is not detectable. Hashes detect later
drift; this is cooperative local evidence, not signed host attestation or
protection against a malicious operator/concurrent writer. It establishes local
supervised session behavior, not role-local isolation, writer correctness,
model review accuracy or restrictions on every indirect external service.

The text preflight parser normalizes ANSI SGR colors for summary matching while
hashing original bytes. Other escapes, zero-test and incomplete summaries remain
UNKNOWN. Native JSON parsing does not apply the text-summary normalization.
On POSIX, native streams and capture reports are created with owner-only permissions,
independently of the caller's umask. Unreadable receipt inputs remain UNKNOWN
in campaign reports; observed control failures still dominate them. An extra
unavailable receipt prevents a campaign pass even when all role pairs are present.
Missing token categories stay null; deterministic fixtures are not a model
benchmark. Keep source validation, deterministic controls, native observations,
model quality, full Rust preflight, remote CI and maintainer acceptance separate.
No merge approval follows from a passing local qualification.
