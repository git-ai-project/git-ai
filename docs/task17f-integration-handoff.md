# Task17f integration handoff — updated 2026-11-26

**Verdict: changes required before the later E20/PR gate.** The real-hook regression and fork-main merge passed focused Mac checks and independent code review. The final-HEAD full suite hung on unbounded installed Cursor CLI probes in a library test. The Task17 lead approved a bounded Task17f fix to version and extension-list checks. Task9f approved the narrow diff; Task20 requested that the new subprocesses explicitly keep the old empty stdin. That correction and a test-only Rust 1.93 lint correction are uncommitted. Founder reports the Mac focused reruns passed on these final corrections; the committed full suite remains pending. No package, live account, server, PR or public upstream main was changed. Task17 is not complete.

Task17f regression is committed at `601c0ae699fcc5c5e3059e376926c83e6d05d3ed`; fork main is integrated at `785882745e074b72653a2b68a7e0f2ffacab82f8`. The bounded Cursor probes and this handoff update are uncommitted. No final-HEAD full-suite green result exists. The reviewed production fix requires a new final-HEAD full run.

## Branch and source boundary

- Worktree `Task17-upstream-sync-gitai`, branch `task/Task17-upstream-sync-gitai`, current HEAD `785882745e074b72653a2b68a7e0f2ffacab82f8` has parents Task17f `601c0ae699fcc5c5e3059e376926c83e6d05d3ed` and fork `origin/main` `e6bfe77b66ee70396a08632a23868030b208b16c` (Task9f MDM-b and prior baseline CI merges). Task17d `4ec873325a9573a4f9df673895e04e621b8ee62b` remains in ancestry. The `tests/mdm_scripts.rs` merge preserves both Task17's daemon/offboarding test and Task9f's root-only receipt test; its existing fixture now uses a disposable admin directory and fake UID. No production MDM code was edited during conflict resolution. Founder Mac MDM rerun passed 19/19 after the merge. Never merge public upstream main.
- This session changed the real-hook fixtures in `tests/integration/daemon_commit_carryover.rs` and `tests/integration/repos/test_repo.rs`, reconciled Task9f's `tests/mdm_scripts.rs` merge, and is now fixing bounded editor CLI probes in `src/mdm/utils.rs` using `src/process_timeout.rs` (plus one `src/commands/debug.rs` test literal). The real Git pre-commit hook signals entry, holds the first commit longer than the default one-second causal grace, and bounds itself at ten seconds. A separate real Codex checkpoint process edits the same file while the commit remains in the hook; it has a three-second deadline, with hook release and child cleanup on timeout. The test rejects the later identity and line from the earlier commit's note. On the later commit, the line must carry that checkpoint's identity or remain unknown. It prints elapsed hook hold and compares both local fence-release counters before and after. Git and daemon use the TestRepo Trace2 socket, not a modeled root or synthetic reflog. Founder Mac focused execution passed; the combined final-HEAD suite remains open.
- No new upstream series or dependency. The agent-kit reuse catalogue and read-only SushiCorp plan sources contain no applicable component for this narrow GitAI hook regression. The already adapted Task17b/c/d source and Apache-2.0 attribution remain in their handoffs. No new upload fields, prompt, command, path, family, secret or customer content was added to an uploadable event or fixture.
- Task14b's current handoff records live 0029 applied on 2026-11-21: ledger 30, seven legacy policies removed, RLS and anonymous login unchanged; founder reported fresh Company A Okta dashboard data. The Task20j stack is the **separate** kept `trackai_task20h_founder` local database/API, not the live Supabase origin (web 3002/API 8082) used for Task14b smoke.

## Local gate evidence (host Homebrew Rust/Cargo 1.97.1; CI Rust 1.93.0 installed via rustup)

| Command | Result |
| --- | --- |
| `cargo test --test integration long_pre_commit_hook_keeps_later_checkpoint_off_earlier_commit -- --nocapture --test-threads=1` | Original founder Mac run: **0/1 passed** in 234.18 s because it incorrectly demanded an AI attestation on the second commit. Revised founder Mac run: **1/1 passed**, 3377 filtered, 217.78 s. Real hook held **1.659926616 s**; local grace/hard-cap release counters **(0, 0) → (0, 0)**. Founder-reported output; no saved machine transcript. Earlier sandbox run failed before the hook because daemon socket bind returned EPERM. |
| `cargo test --test integration codex_commit_is_durably_bound_before_daemon_restart_when_delivery_is_offline -- --nocapture --test-threads=1` | Founder Mac: **1/1 passed**, 3377 filtered, 214.40 s. Confirms focused Task4 durable-queue restart behavior; founder-reported output, no saved machine transcript. |
| Focused `usage_period_`, `test_range_authorship_`, rebase second-commit note, VS Code Copilot selected model, library `metadata_backfill`, and library `copilot` filters | Founder reports all **six commands passed individually** on the Mac. Exact per-filter counts, toolchain and transcripts were not supplied; record as founder-reported focused evidence, not a full-suite pass. |
| `cargo test --test mdm_scripts -- --test-threads=1` after fork-main merge | Founder Mac: **19 passed, 0 failed** in 7.56 s. Historical first Mac run before test-only isolation failed 18/1; local sandbox rerun passed 19/19 in 4.84 s. |
| `task test` at merged HEAD `785882745` | **Interrupted by founder after >29 minutes with 12 library tests waiting**. A five-second sample of PID 84982 identifies the active `install_reports_cline_hook_check_errors_as_failed` test in `CursorInstaller::check_hooks` → `get_editor_version` → `Command::output` → `poll`, waiting for an installed Cursor CLI `--version` child; other `#[serial]` tests wait for the same lock. This run is not a pass and did not reach integration binaries. Separate historical sandbox attempt failed at the library phase: 2,344 passed, 18 failed (localhost/socket EPERM). |
| New bounded Cursor probes (uncommitted source) | Local Unix synthetic version hang and CLI-JS argument/environment, extension-list hang and CLI-JS argument/environment, plus a wrapper whose descendant holds output pipes: combined `cargo test --lib editor_ -- --test-threads=1` **13/13 passed** after the final empty-stdin correction. Focused reader-error flag **1/1 passed** before that correction; Cline install/uninstall fixture filter **2/2 passed** in 34.64 s after it. A version-only interim change still hung in the list probe and was stopped. Founder reports Mac `editor_`, Cline and focused range-authorship fixture commands **all passed individually** on the final corrections; exact per-command counts/transcripts were not supplied. Earlier Mac reader-error and merged `mdm_scripts` commands passed before those corrections. Committed final-HEAD full test remains pending. |
| `cargo test --lib security -- --test-threads=1` | **71 passed**, including the two-second policy refresh → shipper poll → status → inventory → flush → day-one scan wiring and minimized shipper/upload tests. |
| `cargo test --lib fleet -- --test-threads=1` | **39 passed**. |
| `cargo test --test security_v2_contract -- --test-threads=1` | **5 passed**; frozen upload shape and valid/invalid fixture checks. |
| Historical sandbox `mdm_scripts` before fixture isolation | **13 passed, 1 failed** because its test host reached a different cleanup path; later local and founder Mac merged runs passed 19/19 as above. |
| `task build`; `cargo fmt --all -- --check`; `git diff --check` | Passed locally on the latest uncommitted bounded probe fix, including the final empty-stdin and test-fixture corrections; local `task build` finished in 26.23 s. Founder reports Mac `cargo fmt --all -- --check` and `git diff --check` passed after the corrections; Mac `task build` passed before them. Committed final-HEAD build remains pending. |
| `task lint` | Host Rust 1.97.1 failed on 11 inherited source-line Clippy findings, before test-target lint; none points to the bounded-probe diff. Founder installed CI Rust 1.93.0 and reported one test-fixture `field_reassign_with_default` lint error in `src/authorship/range_authorship.rs:563`; the fixture now initializes that field directly without changing production range logic. Its focused range-authorship test passed **1/1** locally. Local `PATH="$HOME/.cargo/bin:$PATH" RUSTUP_TOOLCHAIN=1.93.0 task lint` **passed** in 1m 33s; founder reports the same Mac command passed on the final uncommitted corrections. Committed final-HEAD lint remains pending. |

The TestRepo real hook, Task4 durable offline daemon-restart and six focused route/period/authorship/note/backfill/library filters passed on the founder's Mac as recorded above. Other Task17c route/config and Task17d locale or note fixtures remain subject to the combined suite. Task17b/c/d handoffs contain earlier focused results, not a final combined pass. The full run does not establish those integration results. The security-worker, fleet and upload-contract focused results above are current source results. The `bg status` offboarding dry run was one of the 13 passing MDM tests. No Task5 server evidence behavior was changed in Task17f; the Task17d changed local `stats <range>` human/unknown counts remain a Task19 answer-owner notification through the founder.

## Integrated Lab and live gates

- **GitAI→TrackAI synthetic Lifecycle Lab replay on one restored migrated baseline: open, Task17 lead decision required before PR.** Task17d separately verified migrated PostgreSQL 17 lifecycle reads and isolated GitAI TestRepo scenarios, not the end-to-end captured replay. No changed Task17f metric or lifecycle meaning triggers an extra migration comparison; Task17d's local range human/unknown correction remains. Do not substitute isolated Rust tests for this named gate.
- **Task20j owner:** finish the status-gap check and joint sitting; keep the recorded Nov 19 reboot/login-start E20-06 mismatch. Complete E20-07's real lease expiry with the kept stack afterward. E20-W safe noise collection remains every 2–3 days. Neither has been claimed here.
- **Task17f/founder after the sitting:** coordinate a final Task17 Endpoint candidate with Task20 lead; rerun E20-01, E20-02, E20-06 and Intel Mac hook p95 ≤50 ms. Record `IT-T20e-01` (real Numbat tail, Endpoint shipper, restart and file rotation, exactly once) and `IT-M20-02` (real Endpoint and local server ingestion) as separate verdicts. E20-06/02 evidence counts only where each original condition matches. No Task17 package was installed on the everyday account.
- **Task17c/founder separate macOS account:** prove account daemon and database first; record actual agent/version, host, model, capture channel and observed/unknown for Claude Code mixed-case tool, Codex rollout plus fork/subagent, and Copilot VS Code selected/Auto. All route rows pending. Native macOS release, signed trust and Task9f #3/#4/#5 remain Task9f/Task15n gates.

## Owner review and integration test impact

An independent read-only reviewer examined the exact committed combined range `e6bfe77b66ee70396a08632a23868030b208b16c...785882745e074b72653a2b68a7e0f2ffacab82f8`, including the corrected Task17f test and MDM fixture merge. **No actionable code defect found**. Task20 lead reviewed the combined integration at `785882745` and returned **ready for later live gates** with no new owner concern; this verdict predates the uncommitted Cursor probe fix. The combined committed range includes `src/daemon.rs`, `src/daemon/telemetry_worker.rs`, attribution and metrics meaning changes, local status and limited uploadable warning context; it had no production diff in `src/security/`, `src/fleet/`, `packaging/` or `mdm/` relative to fork main. The Task17 lead approved the uncommitted bounded version and extension-list probes in `src/mdm/utils.rs`, reusing `src/process_timeout.rs` while keeping CLI arguments/environment/Windows wrapper, a ten-second total list budget across three attempts, timeout errors and no extension-install change. Task9f reviewed that narrow diff and returned **ready**, explicitly without a full-suite claim. Task20 reviewed it and requested empty stdin for both probes, since the old `.output()` calls supplied an empty stream; both call sites now set `Stdio::null()`, with no change to other helper callers. Claude stated the one-line correction needs no re-review if it is the only production behavior change. His later process-group, fixture-isolation and extension-install proposals are follow-ups outside this bounded fix. The additional range-authorship edit is a test-only lint correction.

Blocking integration impact: commit the focused Mac verified corrections, pass final-HEAD full Cargo/build/format/lint, complete the synthetic integrated Lifecycle Lab decision/replay, separate-account routes and post-sitting E20/IT/latency evidence. The single fork PR follows Task17 lead review of these results and is founder-run. No push, PR or package install occurred; the local fork-main merge is committed.

## Founder run sheet

Run in this exact worktree after the bounded Cursor fix receives owner review and passes focused Mac tests. Keep package reruns for the coordinated post-sitting candidate. Save safe command summaries and counts; omit private record contents. Run the full suite on the committed final HEAD.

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

The Task17f test and fork-main merge are committed. This updated handoff still needs a docs-only commit after the remaining gates are recorded; do not push or open the combined PR until the Task17 lead has reviewed every remaining gate. A newly changed production file requires focused regression, Task20 owner relay where applicable and a fresh full suite.

Run the current `Task20j-acceptance/docs/plan/TASK20_ACCEPTANCE.md` E20-01/02/06 and E20-07 commands with its saved private stack variables only at the stated phase; its loopback API requires stopping the API process to simulate offline delivery. For rotation, preserve the synthetic prior record file and compare local IDs with Company A received IDs. Use `packaging/numbat/measure.sh` for the Intel p95 gate. Record the candidate package digest, installed receipt and each agent's separate-account route evidence. The Task20j runbook's E20-W collection continues every 2–3 days.

**Effort:** estimated about 0.30× T6 excluding founder-live wait; this source/test attempt remained bounded. A production defect or semantic change requires a bounded fix and review impact to the Task17 lead before expanding scope.
