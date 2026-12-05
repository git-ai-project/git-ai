# Git AI in cloud agents (TrackAI)

Files a customer commits to a repository so that cloud agents run Git AI.
Outside the named cloud agent, every file here does nothing.

| Route | Copy into the repository |
|---|---|
| Claude Code on the web | `claude-web/.claude/settings.json` → `.claude/settings.json` (merge with existing hooks); `trackai-cloud.sh` → `.claude/hooks/trackai-cloud.sh` (keep it executable) |
| Cursor cloud agents | `cursor-background/.cursor/hooks.json`, `cursor-background/.cursor/environment.json` → `.cursor/`; `trackai-cloud.sh` → `.cursor/trackai-cloud.sh` |

## Before committing: pin the release

Fill in the three values at the top of `trackai-cloud.sh` from the Git AI release you
deploy: `GIT_AI_TAG`, `INSTALLER_URL` (that release's `install.sh`) and
`INSTALLER_SHA256` (its SHA-256). The script refuses to install while any value is
unpinned, or when the downloaded installer does not match the SHA-256. The installer
then checks the binary's own checksum.

## What runs

| When | Claude Code on the web | Cursor cloud agents |
|---|---|---|
| Session start | `SessionStart` hook installs Git AI once (only when `CLAUDE_CODE_REMOTE=true`) | `environment.json` install step (only when `HOSTNAME=cursor` and `CURSOR_AGENT=1`) |
| Each edit | the hooks `git-ai install` writes for Claude Code | `preToolUse` / `postToolUse` → `git-ai checkpoint cursor-background` |
| Turn end | `Stop` hook: `git-ai await --timeout 10` | `stop` hook: transcript catch-up, then `git-ai await --timeout 10` |

Checkpoints from these runners carry `host_surface` `claude-web` or `cursor-agent`.

## Credential

Not set up yet. Delivery to TrackAI from a cloud runner needs a cloud-runner key
(pending Task4 and Task20). Until then Git AI records attribution in git notes only.
Never commit a key to these files.
