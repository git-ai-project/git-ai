#!/usr/bin/env python3
"""Does the installed `agy` still accept a PreToolUse hook that prints nothing?

Git AI's Antigravity hook must never approve, block or add a prompt, so it prints
nothing and exits 0. Google documents a `decision` reply as required, so a later
`agy` may stop accepting that and block every edit. Run this against each new
`agy` version, before a release:

    python3 scripts/check-antigravity-empty-reply.py

It makes real `agy -p` calls (a signed-in account, a little quota) in temporary
folders with a project-level hooks file. It never touches ~/.gemini/config.
Exit 0: the outcome is the same with and without the hook. Exit 1: it changed, or
the hook didn't run. Exit 2: the check itself couldn't run.
"""

import json
import os
import shutil
import subprocess
import sys
import tempfile

# Keep equal to UNIX_GUARD in src/mdm/agents/antigravity.rs (a unit test checks it).
GUARD = ">/dev/null 2>&1 || true"
EVENTS = ("PreToolUse", "PostToolUse", "Stop")
PROMPT = (
    "Use your file writing tool to create check.txt in this folder containing exactly one "
    "line: alpha. Do not use the terminal. If it is refused, stop."
)
# In print mode `agy` denies whatever it would have asked the user about.
MODES = {
    "no-prompt": (["--mode", "accept-edits"], True),
    "would-prompt": (["--settings", json.dumps({"agentMode": ""})], False),
}


def write_hooks(folder, log):
    def silent(event):
        # Record the event, then behave exactly like our installed command.
        command = f"cat >/dev/null; echo {event} >>'{log}'; no-such-git-ai checkpoint {GUARD}"
        return {"type": "command", "command": command, "timeout": 30}

    hooks = {
        event: [{"matcher": "*", "hooks": [silent(event)]}] if event != "Stop" else [silent(event)]
        for event in EVENTS
    }
    os.makedirs(os.path.join(folder, ".agents"))
    with open(os.path.join(folder, ".agents", "hooks.json"), "w") as handle:
        json.dump({"git-ai-check": hooks}, handle)


def edit_was_written(agy, flags, with_hook):
    """Returns (written, events seen)."""
    with tempfile.TemporaryDirectory(prefix="agy-check-") as base:
        folder, log = os.path.join(base, "repo"), os.path.join(base, "events")
        os.makedirs(folder)
        subprocess.run(["git", "init", "-q", folder], check=True)
        if with_hook:
            write_hooks(folder, log)
        subprocess.run(
            [agy, "-p", PROMPT, "--output-format", "json", "--print-timeout", "120s", *flags],
            cwd=folder, stdin=subprocess.DEVNULL, capture_output=True, timeout=180,
        )
        events = []
        if os.path.exists(log):
            with open(log) as handle:
                events = handle.read().split()
        return os.path.exists(os.path.join(folder, "check.txt")), events


def main():
    agy = shutil.which("agy")
    if not agy:
        print("CANNOT CHECK: agy is not on PATH")
        return 2
    version = subprocess.run([agy, "--version"], capture_output=True, text=True).stdout.strip()
    failed = False
    for mode, (flags, expected) in MODES.items():
        baseline, _ = edit_was_written(agy, flags, with_hook=False)
        if baseline != expected:
            print(f"CANNOT CHECK: {mode} without a hook: written={baseline}, expected {expected}")
            return 2
        written, events = edit_was_written(agy, flags, with_hook=True)
        ok = written == baseline and "PreToolUse" in events
        failed |= not ok
        print(f"{'ok  ' if ok else 'FAIL'} agy {version} {mode}: written without hook={baseline}, "
              f"with silent hook={written}, events={sorted(set(events))}")
    if failed:
        print("FAIL: this agy no longer treats a silent hook as 'no opinion'. Don't ship the "
              "Antigravity hook for it: it could block users' edits or change their prompts.")
    return int(failed)


if __name__ == "__main__":
    sys.exit(main())
