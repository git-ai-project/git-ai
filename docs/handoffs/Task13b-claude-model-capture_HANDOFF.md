# Task13b-claude-model-capture — Handoff

Branch `task/Task13b-claude-model-capture` (GitAI) rebased onto `main` @ `d71f993bc` (PR #19). Author: Claude. No TrackAI change.

## At a glance

| Item | Status |
|---|---|
| Part A: JSONL model reader scans backward through the whole file (64 KiB chunks, 16 MiB cap) | ✅ sandbox, red on `main` / green here |
| Codex fallback (review M2): same backward scan when the hook payload has no model | ✅ sandbox, red on `main` / green here |
| Part B: `unknown` session record takes the same session's later known model | ✅ already on `main`; locked by new tests (no code change) |
| Task13 gate A1 rerun (Haiku) with the installed build | ⬜ FOUNDER, blocking Task13 A1 |
| Full `cargo test` | ⬜ FOUNDER, blocking merge |

## Cause

1. **Reader window (fixed).** `extract_model_from_jsonl_tail` read the last 51,200 bytes, then the first 20 lines. In the A1 Haiku transcript (`_task13/evidence/f04dd246….jsonl`) the model first appears at line 28. A 50,406-byte `attachment` follows at line 31, and the next model line is line 44. Replaying every prefix through the real `extract_model`: on `main`, prefixes ending at lines 31–43 give `None`. On this branch only lines 1–27 do, and those genuinely have no model yet.
2. **Part B location.** The unknown-to-known merge already exists: `VirtualAttributions::collapse_unambiguous_unknown_model_sessions` (`src/authorship/virtual_attribution.rs`, about line 2998). The commit path runs it through `from_persisted_working_log` (`post_commit.rs` → `from_working_log_for_commit_snapshot`). It never replaces one known model with another, and never crosses sessions. **It was not the A1 cause.** The A1 lab's archived working log (`lab-a1-1202-0342/.git/ai/working_logs/old-1e0398f…/checkpoints.jsonl`) holds exactly one checkpoint for the Haiku session (`f04dd246`). Its model is `unknown` and it carries all 6 lines. No checkpoint of that session ever had a known model, so there was nothing to merge. The only hook that read Haiku (PreToolUse Bash at line 28) writes no checkpoint. The checkpoint that captured the file read a prefix inside lines 31–43; Claude Code flushes transcript lines after its hooks run. Part A alone closes A1.

## Implemented interfaces

- `src/streams/model_extraction.rs`: the private `scan_jsonl_backward_for_model(file, size, chunk, cap) -> BackwardScan {Found, ReachedStart, CapReached}`. It reads backward in 64 KiB chunks and keeps a split line as pieces, joined once (linear in bytes read). It returns the **last** line with a model, under the same rules as before. A line cut by the cap is never parsed. A cheap byte prefilter (`model`/`Model`) skips the JSON parse for lines that cannot match.
- Head fallback narrowed: `extract_copilot_model_change_from_jsonl_head` runs **only** when the cap stops the scan, and accepts **only** `session.model_change` in the first 20 lines. Before, it ran whenever the 51,200-byte tail missed, and accepted any model.
- The scan takes a line parser: `model_from_jsonl_bytes` (Claude, Copilot, Gemini) or `codex_model_from_bytes` (Codex `turn_context`/`session_meta`), each behind the shared `model` byte prefilter.
- Codex (`extract_codex_model`): the 50 KB tail (`CODEX_SCAN_BYTES`) is gone. The head fallback (20 lines, each ≤ 50 KB) runs only on cap. The `config.toml` fallback runs when the whole rollout has no model (as before; `codex_model_falls_back_to_selected_profile…` needs it) or after the head misses on cap.
- No new log lines. Callers (Claude, Copilot event stream, Gemini, Codex) are unchanged.

## Deviations

- The prompt expected Part B to be red on `main`. It is green on `main`: the behaviour exists and the A1 cause was elsewhere (see Cause 2). The Part B tests were added as regressions, not as a fix.
- When the cap is hit, a Copilot `session.model_change` from the head is still returned, as the prompt asks. A later `model_change` beyond the cap could exist; that risk was already in `main`.

## Known limitations

- Copilot CLI hooks read up to 16 MiB per hook (was 50 KB plus 20 lines), measured as milliseconds. The Attribution lead accepted this cost in review; watch hook latency in the A-gates.
- Codex hooks with no model in the payload now read up to 16 MiB too (same cost profile).
- A session whose transcript holds more than 16 MiB after its last model line stays `unknown` (by design).
- Lines written by a hook that fires before Claude Code's first model line (prefixes 1–27 in A1) stay `unknown`. The existing merge fixes them only if a later checkpoint of the same session reads a model.

## Test coverage

| Test | `main` | branch |
|---|---|---|
| `jsonl_model_found_behind_large_attachment_and_deep_header` (25 header lines, model, tool result, 60,000-byte attachment; Claude, Copilot, Gemini formats) | red | green |
| `jsonl_returns_last_model_not_first` | red | green |
| `jsonl_model_beyond_16_mib_cap_stays_unknown` | red (head returned it) | green |
| `jsonl_without_model_stays_unknown`, `…only_synthetic…`, `…attachment_text_mentioning_model…`, `…copilot_model_change_at_head_survives_cap` | green | green |
| `jsonl_line_crossing_chunk_boundaries_is_parsed` (every chunk size 1..file+1), `jsonl_cap_cutting_the_model_line_never_returns_it` | n/a (new fn) | green |
| `codex_model_found_behind_more_than_50_kb_of_later_lines` (model at line 31, then 60 KB of non-model lines) | red: `None` | green |
| `codex_model_at_head_survives_cap` (model at line 1, then 18 MiB) | guard | green |
| `virtual_attribution::tests::unknown_session_record_takes_later_known_model_of_same_session`, `known_model_is_never_replaced_by_another_known_model`, `unknown_session_never_takes_a_model_from_another_session`, `unknown_session_with_two_known_models_stays_unknown` | green | green |
| Integration `claude_model_capture::claude_model_survives_large_attachment_after_model_line` (real `checkpoint claude --hook-input stdin`, Bash then Write, commit, `stats`) | red: session `["unknown"]` | green: `claude::claude-haiku-5-5 = 6` |
| Integration `claude_model_capture::claude_unknown_session_record_takes_later_known_model` (a Bash write before any model line, then a Haiku Write; 9 lines) | green | green; red with the merge disabled (`["claude-haiku-5-5", "unknown"]`) |

Also green on the branch after the rebase: `cargo fmt --check`, `git diff --check`, `cargo test --lib -- streams:: authorship::virtual_attribution` (263 passed), and `cargo test --test integration -- claude model gemini copilot codex` (277 passed). Attribution lead review @ `d610b54`: NOT READY, with M1 (rebase onto `d71f993`) and M2 (Codex fallback); both are done here. Independent review (a review subagent): no must-fix. Should-fix 1 (the Part B integration test had no `unknown`-owned lines) was fixed and proven against a disabled merge. Should-fix 2 (Copilot CLI hooks now scan up to 16 MiB backward, because their model sits only at the head) is accepted as a trade-off: an 18 MiB scan runs in milliseconds in the unit suite, and the latest `model_change` now wins over the first. Nit 3 (a cap landing exactly on a line start drops that line) is kept, because it is conservative.

## Integration test impact

- Added: the two `claude_model_capture` tests above, in `cargo test --test integration`. They need no external services; non-blocking.
- Founder live gate: Task13 A1 rerun for `haiku` (commands in the final reply). Expect `claude::claude-haiku-5-5 = 6`. **Blocking** for the Task13 A1 Agent/Model cell.
- B24 (two `commit_tree_update_ref` failures) predates this work.

## Integration notes

- No change to `src/mdm/`, `src/config.rs`, F1 code, or any preset.
- The archived A1 working log and transcripts were read only for model positions, line sizes and line types. No content was copied.

## Effort

Estimate about 0.13× T6; actual about 0.14× (0.12× first pass plus about 0.02× for M1/M2). The Part B investigation ended at evidence, not code: the A1 working log showed the merge had nothing to merge.
