#!/usr/bin/env bash
# TrackAI: install Git AI in a cloud agent's runner, and flush it at the end of a turn.
#
#   trackai-cloud.sh <route>          install the pinned Git AI release (once)
#   trackai-cloud.sh <route> await    wait for Git AI to deliver what it recorded
#
# Routes: claude-web (Claude Code on the web), cursor-background (Cursor cloud agents).
# Outside that cloud agent the script does nothing and exits 0.
# Before committing, pin the three values below from the Git AI release page.
set -euo pipefail

GIT_AI_TAG="__GIT_AI_TAG__"
INSTALLER_URL="__INSTALLER_URL__"
INSTALLER_SHA256="__INSTALLER_SHA256__"

route="${1:-}"
action="${2:-install}"

case "$route" in
    claude-web) in_cloud() { [ "${CLAUDE_CODE_REMOTE:-}" = "true" ]; } ;;
    cursor-background) in_cloud() { [ "${HOSTNAME:-}" = "cursor" ] && [ "${CURSOR_AGENT:-}" = "1" ]; } ;;
    *)
        echo "trackai-cloud: unknown route '$route'" >&2
        exit 2
        ;;
esac
in_cloud || exit 0

git_ai="$HOME/.git-ai/bin/git-ai"

if [ "$action" = "await" ]; then
    # Never hold up or fail the agent's turn.
    [ -x "$git_ai" ] && "$git_ai" await --timeout 10 >/dev/null 2>&1 || true
    exit 0
fi

for pin in "$GIT_AI_TAG" "$INSTALLER_URL" "$INSTALLER_SHA256"; do
    case "$pin" in
        __*__)
            echo "trackai-cloud: pin GIT_AI_TAG, INSTALLER_URL and INSTALLER_SHA256 first" >&2
            exit 1
            ;;
    esac
done

if [ ! -x "$git_ai" ]; then
    installer="$(mktemp)"
    trap 'rm -f "$installer"' EXIT
    curl -fsSL "$INSTALLER_URL" -o "$installer"
    if command -v sha256sum >/dev/null 2>&1; then
        actual="$(sha256sum "$installer")"
    else
        actual="$(shasum -a 256 "$installer")"
    fi
    if [ "${actual%% *}" != "$INSTALLER_SHA256" ]; then
        echo "trackai-cloud: installer checksum does not match the pin; not installing" >&2
        exit 1
    fi
    # Cloud runners often run as root; the installer refuses root without this.
    GIT_AI_ALLOW_SUPERUSER=1 GIT_AI_RELEASE_TAG="$GIT_AI_TAG" bash "$installer" >&2
fi

# Claude Code on the web: put Git AI on the session's PATH.
if [ -n "${CLAUDE_ENV_FILE:-}" ]; then
    echo 'export PATH="$HOME/.git-ai/bin:$PATH"' >> "$CLAUDE_ENV_FILE"
fi
