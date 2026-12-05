# Antigravity (CLI, App, and IDE) Support

`git-ai` integrates with Google Antigravity (`agy` CLI, Antigravity App, and Antigravity IDE) through Antigravity's shared global lifecycle hooks file (`~/.gemini/config/hooks.json`).

## Setup

1. Install or upgrade `git-ai` hooks:

   ```bash
   git-ai install
   ```

   `git-ai` detects Antigravity if `agy`, `agy-ide`, or `antigravity` is on `PATH`, `/Applications/Antigravity.app` or `/Applications/Antigravity IDE.app` (macOS) exists, or any Antigravity app-data directory (`~/.gemini/antigravity-cli/`, `~/.gemini/antigravity/`, `~/.gemini/antigravity-ide/`) exists.

2. The installer adds a `"git-ai"` hook group in `~/.gemini/config/hooks.json` for `PreToolUse` and `PostToolUse` (`"matcher": "*"`) while preserving other named hooks, user-defined handlers, and an explicit `"enabled": false` opt-out.

3. To inspect or remove hooks:

   ```bash
   git-ai install --dry-run
   git-ai uninstall
   ```

### Coexistence with Gemini CLI

Antigravity and Gemini CLI both use `~/.gemini/`, but they read different hook files:

- **Antigravity**: `~/.gemini/config/hooks.json` (`checkpoint antigravity`)
- **Gemini CLI**: `~/.gemini/settings.json` (`checkpoint gemini`)

Having Antigravity files under `~/.gemini/` (`config/`, `AGENTS.md`, `GEMINI.md`, `skills/`, `antigravity-cli/`, `antigravity/`, `antigravity-ide/`) does not cause `git-ai install` to create Gemini CLI hooks.

## Verification

- **Antigravity CLI (`agy`)**: Run `/hooks` inside an `agy` session (or inspect `~/.gemini/config/hooks.json`) to confirm the `git-ai` `PreToolUse` and `PostToolUse` hooks are loaded.
- **Antigravity App / IDE**: Confirm `~/.gemini/config/hooks.json` contains the `git-ai` entry and restart or open a new conversation so the hook configuration is reloaded.
- **Attribution check**:
  1. Have Antigravity edit a tracked file or run a command that creates/modifies a file in a Git repository.
  2. Run `git ai status` before committing to verify pending `antigravity` checkpoints.
  3. Commit the changes and run `git ai blame <file>` and `git ai stats --json` (entries appear under `antigravity::<model>`).

## Known Limitations

- **Older Antigravity versions (< `1.5.4`)**: Older versions omit `hookEventName`, `cwd`, and `toolCall.id` from stdin payloads. File edits (`write_file`, `edit_file`, `write_to_file`, `replace_file_content`, `multi_replace_file_content` via `Path` or `TargetFile`) continue to work via the installed `--hook-event` flag and explicit file paths, while `run_command` attribution requires `toolCall.id` and an unambiguous working directory (explicit `cwd` or a single workspace).
- **Background `run_command` writes**: Commands that move to the background and write files *after* `PostToolUse` fires cannot be captured by the synchronous `PostToolUse` bash snapshot.
- **Transcript streaming**: Because Antigravity's `transcript.jsonl` stores an entire conversation without per-turn repository provenance and may be rewritten in place during compaction, `git-ai` provides full line-level attribution (`blame` / `stats`) and bounded local model extraction from `transcript.jsonl`, but intentionally does not stream Antigravity transcripts to telemetry (matching `cline` and `firebender`) so prompts from other repositories or excluded setups cannot leak across repository boundaries.
