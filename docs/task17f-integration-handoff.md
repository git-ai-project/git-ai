# Task17f integration handoff — 2026-11-22

**Verdict: changes required before the later E20/PR gate.** The bounded real-hook regression is written and independently reviewed, but this sandbox cannot bind test daemon sockets, the pinned Rust toolchain is unavailable, the full suite stopped in its library phase, and fork remote freshness cannot be checked. No package, live account, server, PR or upstream main was changed. Task17 is not complete.

The test and handoff are **uncommitted** because this mounted worktree's Git metadata is outside the writable roots. The cached HEAD therefore remains Task17d; none of the local attempts is represented as a final-HEAD green result. The founder should inspect and commit this diff in the named branch after normal Mac execution and review, then run the full combined suite on that committed final HEAD. A production fix or fork-main integration requires a new full run.

## Branch and source boundary

- Worktree `Task17-upstream-sync-gitai`, branch `task/Task17-upstream-sync-gitai`, Task17f commit `601c0ae699fcc5c5e3059e376926c83e6d05d3ed` atop Task17d `4ec873325a9573a4f9df673895e04e621b8ee62b`. Founder fetched `origin` successfully on the Mac on 2026-11-26: fork `origin/main` is `e6bfe77b66ee70396a08632a23868030b208b16c` (Task9f MDM-b merge and prior baseline CI merge), remote integration tracking ref was `4ec873325a9573a4f9df673895e04e621b8ee62b`, and merge base before integration was `83f36736611d82b507158ce90a1bab6a326098f3`. `git merge --no-ff --no-commit origin/main` is **in progress**. The single conflict in `tests/mdm_scripts.rs` contained two independent tests inserted at the same location; the working-tree resolution preserves both Task17's daemon/offboarding test and Task9f's root-only receipt test. The existing MDM wrapper fixture also needed a disposable admin directory and fixed fake UID so an installed Numbat or privileged test runner cannot exit before the fake `git-ai` call. No production MDM code was edited in the conflict resolution. Formatting and `git diff --check` passed; local `mdm_scripts` passed 19/19. Founder Mac rerun, final merge commit and owner review remain pending. Never merge public upstream main.
- This session changes only `tests/integration/daemon_commit_carryover.rs` and `tests/integration/repos/test_repo.rs`, plus this handoff. The real Git pre-commit hook signals entry, holds the first commit longer than the default one-second causal grace, and bounds itself at ten seconds. A separate real Codex checkpoint process edits the same file while the commit remains in the hook; it has a three-second deadline, with hook release and child cleanup on timeout. The test rejects the later identity and line from the earlier commit's note. On the later commit, the line must carry that checkpoint's identity or remain unknown. It prints elapsed hook hold and compares both local fence-release counters before and after. Git and daemon use the TestRepo Trace2 socket, not a modeled root or synthetic reflog. Founder Mac focused execution passed; the combined final-HEAD suite remains open.
- No new upstream series or dependency. The agent-kit reuse catalogue and read-only SushiCorp plan sources contain no applicable component for this narrow GitAI hook regression. The already adapted Task17b/c/d source and Apache-2.0 attribution remain in their handoffs. No new upload fields, prompt, command, path, family, secret or customer content was added to an uploadable event or fixture.
- Task14b's current handoff records live 0029 applied on 2026-11-21: ledger 30, seven legacy policies removed, RLS and anonymous login unchanged; founder reported fresh Company A Okta dashboard data. The Task20j stack is the **separate** kept `trackai_task20h_founder` local database/API, not the live Supabase origin (web 3002/API 8082) used for Task14b smoke.

## Local gate evidence (host Rust/Cargo 1.97.1; CI pin 1.93.0 unavailable)

| Command | Result |
| --- | --- |
| `cargo test --test integration long_pre_commit_hook_keeps_later_checkpoint_off_earlier_commit -- --nocapture --test-threads=1` | Original founder Mac run: **0/1 passed** in 234.18 s because it incorrectly demanded an AI attestation on the second commit. Revised founder Mac run: **1/1 passed**, 3377 filtered, 217.78 s. Real hook held **1.659926616 s**; local grace/hard-cap release counters **(0, 0) → (0, 0)**. Founder-reported output; no saved machine transcript. Earlier sandbox run failed before the hook because daemon socket bind returned EPERM. |
| `cargo test --test integration codex_commit_is_durably_bound_before_daemon_restart_when_delivery_is_offline -- --nocapture --test-threads=1` | Founder Mac: **1/1 passed**, 3377 filtered, 214.40 s. Confirms focused Task4 durable-queue restart behavior; founder-reported output, no saved machine transcript. |
| Focused `usage_period_`, `test_range_authorship_`, rebase second-commit note, VS Code Copilot selected model, library `metadata_backfill`, and library `copilot` filters | Founder reports all **six commands passed individually** on the Mac. Exact per-filter counts, toolchain and transcripts were not supplied; record as founder-reported focused evidence, not a full-suite pass. |
| `cargo test --test mdm_scripts -- --test-threads=1` during fork-main merge | Founder Mac before fixture isolation: **18 passed, 1 failed** (`macos_cleanup_wrapper_runs_cleanup_and_reports_each_half`, fake `calls.log` missing). After test-only isolation of admin directory and UID, local run: **19 passed, 0 failed** in 4.84 s, including Task17 offboarding and Task9f root receipt. Founder Mac rerun and final merge commit pending. |
| `task test` | Full final source attempt stopped at library phase: **2,344 passed, 18 failed, 0 ignored** in 26.91 s; test runner did not advance to integration binaries. Failures include localhost reference servers and notes/CI cases whose server or socket bind returned EPERM. Not a final-head green suite. |
| `cargo test --lib security -- --test-threads=1` | **71 passed**, including the two-second policy refresh → shipper poll → status → inventory → flush → day-one scan wiring and minimized shipper/upload tests. |
| `cargo test --lib fleet -- --test-threads=1` | **39 passed**. |
| `cargo test --test security_v2_contract -- --test-threads=1` | **5 passed**; frozen upload shape and valid/invalid fixture checks. |
| `cargo test --test mdm_scripts -- --test-threads=1` | **13 passed, 1 failed** (`macos_cleanup_wrapper_runs_cleanup_and_reports_each_half`: fake `calls.log` absent at line 463). The Task17 macOS offboarding shutdown/status refusal dry run passed. Repeat the full suite in a normal Mac shell before deciding whether the remaining failure is environmental. |
| `task build`; `cargo fmt --check`; `git diff --check` | Passed after the final test code change. |
| `task lint` | Failed on 11 inherited source-line Clippy findings under host 1.97.1, before test-target lint; run with CI 1.93.0. No Task17f source production line changed. |

The TestRepo real hook, Task4 durable offline daemon-restart and six focused route/period/authorship/note/backfill/library filters passed on the founder's Mac as recorded above. Other Task17c route/config and Task17d locale or note fixtures remain subject to the combined suite. Task17b/c/d handoffs contain earlier focused results, not a final combined pass. The full run does not establish those integration results. The security-worker, fleet and upload-contract focused results above are current source results. The `bg status` offboarding dry run was one of the 13 passing MDM tests. No Task5 server evidence behavior was changed in Task17f; the Task17d changed local `stats <range>` human/unknown counts remain a Task19 answer-owner notification through the founder.

## Integrated Lab and live gates

- **GitAI→TrackAI synthetic Lifecycle Lab replay on one restored migrated baseline: open, Task17 lead decision required before PR.** Task17d separately verified migrated PostgreSQL 17 lifecycle reads and isolated GitAI TestRepo scenarios, not the end-to-end captured replay. No changed Task17f metric or lifecycle meaning triggers an extra migration comparison; Task17d's local range human/unknown correction remains. Do not substitute isolated Rust tests for this named gate.
- **Task20j owner:** finish the status-gap check and joint sitting; keep the recorded Nov 19 reboot/login-start E20-06 mismatch. Complete E20-07's real lease expiry with the kept stack afterward. E20-W safe noise collection remains every 2–3 days. Neither has been claimed here.
- **Task17f/founder after the sitting:** coordinate a final Task17 Endpoint candidate with Task20 lead; rerun E20-01, E20-02, E20-06 and Intel Mac hook p95 ≤50 ms. Record `IT-T20e-01` (real Numbat tail, Endpoint shipper, restart and file rotation, exactly once) and `IT-M20-02` (real Endpoint and local server ingestion) as separate verdicts. E20-06/02 evidence counts only where each original condition matches. No Task17 package was installed on the everyday account.
- **Task17c/founder separate macOS account:** prove account daemon and database first; record actual agent/version, host, model, capture channel and observed/unknown for Claude Code mixed-case tool, Codex rollout plus fork/subagent, and Copilot VS Code selected/Auto. All route rows pending. Native macOS release, signed trust and Task9f #3/#4/#5 remain Task9f/Task15n gates.

## Owner review and integration test impact

An independent read-only reviewer examined the earlier Task17f test diff against cached fork `origin/main` and reviewed the timeout and same-file assertions. Verdict: **ready for focused execution**, with no production/privacy issue identified; the later correction to distinct Codex checkpoint identity and accepted unknown provenance still needs independent review. The combined range from cached fork main includes `src/daemon.rs`, `src/daemon/telemetry_worker.rs`, attribution and metrics meaning changes, local status and limited uploadable warning context. It has no production diff in `src/security/`, `src/fleet/`, `packaging/` or `mdm/` (there is a `tests/mdm_scripts.rs` fixture). **Founder relay to Claude/Task20 lead is pending** for the exact final combined daemon/telemetry, Trace2 and upload-shape range. Earlier wave reviews do not approve a fresh combined diff. No separate security-worker production edit was made in Task17f.

Blocking integration impact: final-HEAD full Cargo and affected route/metric/note fixtures, synthetic integrated Lifecycle Lab decision/replay, Task20 owner review, separate-account routes and post-sitting E20/IT/latency evidence. The single fork PR follows Task17 lead review of these results and is founder-run. No push, PR, merge or install occurred.

## Founder run sheet

Run in this exact worktree in a normal Mac shell after fetching fork refs and resolving any fork-main advancement. Keep package reruns for the coordinated post-sitting candidate. Save safe command summaries and counts; omit private record contents.

```sh
cd /Users/manishmahajan/AIProjects/TrackAI-wt/Task17-upstream-sync-gitai
git fetch origin --prune
git rev-parse HEAD origin/main origin/task/Task17-upstream-sync-gitai
git merge-base HEAD origin/main
rustc --version  # CI expects 1.93.0
cargo test --test integration long_pre_commit_hook_keeps_later_checkpoint_off_earlier_commit -- --nocapture --test-threads=1
cargo test --test integration codex_commit_is_durably_bound_before_daemon_restart_when_delivery_is_offline -- --test-threads=1
cargo test --test integration usage_period_ -- --test-threads=1
cargo test --test integration test_range_authorship_ -- --test-threads=1
cargo test --test integration test_rebase_second_commit_note_attributes_its_own_ai_lines -- --test-threads=1
cargo test --test integration test_vscode_copilot_uses_selected_model_in_authorship -- --test-threads=1
task test
task build
cargo fmt --check
task lint
cargo test --lib security
cargo test --lib fleet
cargo test --test security_v2_contract
cargo test --test mdm_scripts
git diff --check
git status --short
```

After reviewing the test and handoff and reconciling fork main, commit the named Task17f files on this existing branch (`Task17f: add real long-hook attribution regression`); do not push or open the combined PR until the Task17 lead has reviewed every remaining gate. A newly changed production file requires focused regression, Task20 owner relay where applicable and a fresh full suite.

Run the current `Task20j-acceptance/docs/plan/TASK20_ACCEPTANCE.md` E20-01/02/06 and E20-07 commands with its saved private stack variables only at the stated phase; its loopback API requires stopping the API process to simulate offline delivery. For rotation, preserve the synthetic prior record file and compare local IDs with Company A received IDs. Use `packaging/numbat/measure.sh` for the Intel p95 gate. Record the candidate package digest, installed receipt and each agent's separate-account route evidence. The Task20j runbook's E20-W collection continues every 2–3 days.

**Effort:** estimated about 0.30× T6 excluding founder-live wait; this source/test attempt remained bounded. A production defect or semantic change requires a bounded fix and review impact to the Task17 lead before expanding scope.
