# git-ai-managed: hermes
"""git-ai attribution for Hermes Agent.

Runs `git-ai checkpoint hermes --hook-input stdin` before and after each
`write_file`, `patch`, `terminal` and `execute_code` call. The plugin stays
thin: it forwards what Hermes tells it, and every failure is swallowed so that
git-ai can never block or fail a Hermes tool.
"""

import json
import os
import subprocess
import sys
import threading
from collections import OrderedDict

GIT_AI_BIN = "__GIT_AI_BINARY_PATH__"

TRACKED_TOOLS = frozenset(("write_file", "patch", "terminal", "execute_code"))
# The only tool arguments the git-ai preset reads. Sending nothing else keeps
# large payloads, such as the content of a written file, off the pipe.
FORWARDED_ARGS = ("path", "patch", "command", "workdir")

# Upper bound for one git-ai call, as in the OpenCode plugin.
MAX_WAIT_SECONDS = 10.0
# Share of Hermes's own hook timeout that git-ai may use. A `pre_tool_call`
# that runs into the Hermes timeout blocks the tool.
HERMES_TIMEOUT_SHARE = 0.8
MAX_CACHED_SESSIONS = 512
MAX_CACHED_CALLS = 512

_ctx = None
# session_id -> {"model": ..., "parent_session_id": ...}, oldest first.
_sessions = OrderedDict()
# tool_call_id -> the cwd that the pre hook sent, oldest first. The post hook
# of a `terminal` call that ended in a `cd` must send the cwd it started in.
_call_cwds = OrderedDict()
_lock = threading.Lock()
# Whether `terminal` keys a delegated child by its own task id: unknown until
# the first `terminal` call reads it from the tool.
_child_key_rule = None


def register(ctx):
    global _ctx
    _ctx = ctx
    ctx.register_hook("pre_llm_call", _remember_session)
    ctx.register_hook("post_llm_call", _remember_session)
    ctx.register_hook("pre_tool_call", _on_pre_tool_call)
    ctx.register_hook("post_tool_call", _on_post_tool_call)


def _remember_session(session_id="", model="", parent_session_id="", **_):
    # Only `pre_llm_call` carries `parent_session_id`, so an empty value never
    # replaces a cached one.
    try:
        if not session_id:
            return None
        with _lock:
            entry = _sessions.setdefault(session_id, {})
            if model:
                entry["model"] = str(model)
            if parent_session_id:
                entry["parent_session_id"] = str(parent_session_id)
            _sessions.move_to_end(session_id)
            while len(_sessions) > MAX_CACHED_SESSIONS:
                _sessions.popitem(last=False)
    except Exception:
        pass
    return None


def _on_pre_tool_call(
    tool_name="", args=None, session_id="", tool_call_id="", task_id="", **_
):
    _checkpoint("pre_tool_call", tool_name, args, session_id, tool_call_id, task_id)
    return None


def _on_post_tool_call(
    tool_name="", args=None, session_id="", tool_call_id="", task_id="", **_
):
    _checkpoint("post_tool_call", tool_name, args, session_id, tool_call_id, task_id)
    return None


def _wait_seconds():
    """Stay below the timeout Hermes enforces for this hook, read at call time."""
    try:
        from hermes_cli.plugins import _resolve_hook_callback_timeout

        hermes_timeout = float(_resolve_hook_callback_timeout())
    except Exception:
        return MAX_WAIT_SECONDS
    if hermes_timeout <= 0:
        return MAX_WAIT_SECONDS
    return min(MAX_WAIT_SECONDS, HERMES_TIMEOUT_SHARE * hermes_timeout)


def _session_cwd():
    return (_ctx.session_cwd() or "") if _ctx is not None else ""


def _mentions(code, name):
    """Whether the code object, or one inside it, uses `name`."""
    return name in code.co_names or any(
        _mentions(const, name) for const in code.co_consts if hasattr(const, "co_names")
    )


def _terminal_keys_child_by_task_id():
    """Whether the installed `terminal` tool keys a delegated child by its own
    task id. Hermes has `is_delegated_child_context` in both rules and keeps
    the key rule inline in the tool, so this reads the code of the tool, once."""
    global _child_key_rule
    if _child_key_rule is None:
        try:
            from tools.terminal_tool import terminal_tool

            _child_key_rule = _mentions(
                terminal_tool.__code__, "is_delegated_child_context"
            )
        except Exception:
            _child_key_rule = False
    return _child_key_rule


def _terminal_record(task_id):
    """The directory that `terminal` recorded for this call. A Hermes with
    `tool_session_cwd` looks the record up under its own key rule. For an older
    Hermes the plugin applies the rule of the installed `terminal` tool: the
    session key of the call, which a gateway session binds and the CLI does
    not, else the task id. A Hermes that keys a delegated child by its own task
    id gets that key for the child."""
    try:
        from tools.terminal_tool import tool_session_cwd
    except ImportError:
        pass
    else:
        return tool_session_cwd(task_id)

    from tools.approval_context import get_current_session_key
    from tools.terminal_tool import get_session_cwd

    key = get_current_session_key(default="") or task_id
    try:
        if _terminal_keys_child_by_task_id():
            from agent.delegation_context import is_delegated_child_context

            if is_delegated_child_context():
                key = task_id or key
    except Exception:
        # Without the child check the key stays the one of any call.
        pass
    return get_session_cwd(key)


def _task_root(task_id):
    """What the file tools and `execute_code` resolve against: the cwd record of
    the call (before Hermes v1.0, of the task id), else a registered or
    configured cwd."""
    try:
        from terminal_backends.workspace_paths import _authoritative_workspace_root
    except ImportError:
        from tools.file_tools_paths import _authoritative_workspace_root

    return _authoritative_workspace_root(task_id or "default")


def _tool_cwd(tool_name, task_id):
    """The directory that the tool resolves relative paths against now, as its
    own lookup finds it. A `terminal` call starts in the directory that the last
    `terminal` call ended in, so it reads that record first. `ctx.session_cwd()`
    never reads it, so it stays the fallback for a Hermes without the helpers, a
    failing helper and a directory that is not on this host, such as one inside
    a container."""
    lookups = (_task_root,)
    if tool_name == "terminal":
        lookups = (_terminal_record, _task_root)
    for lookup in lookups:
        try:
            root = str(lookup(task_id) or "")
            if root and os.path.isdir(root):
                return root
        except Exception:
            pass
    return _session_cwd()


def _call_cwd(event, tool_name, tool_call_id, task_id):
    if event == "post_tool_call" and tool_call_id:
        with _lock:
            cwd = _call_cwds.pop(tool_call_id, None)
        if cwd is not None:
            return cwd
    cwd = _tool_cwd(tool_name, task_id)
    if event == "pre_tool_call" and tool_call_id:
        with _lock:
            _call_cwds[tool_call_id] = cwd
            while len(_call_cwds) > MAX_CACHED_CALLS:
                _call_cwds.popitem(last=False)
    return cwd


def _session_store_path():
    """The `state.db` of the Hermes home that this process runs in."""
    try:
        from hermes_constants import get_hermes_home

        return str(get_hermes_home() / "state.db")
    except Exception:
        return ""


def _checkpoint(event, tool_name, args, session_id, tool_call_id, task_id):
    # Catching everything is load-bearing: Hermes blocks the tool when a
    # `pre_tool_call` callback raises.
    try:
        if tool_name not in TRACKED_TOOLS:
            return
        args = args if isinstance(args, dict) else {}
        session = _sessions.get(session_id, {})
        payload = {
            "hook_event_name": event,
            "session_id": session_id or "",
            "tool_name": tool_name,
            "tool_call_id": tool_call_id or "",
            "tool_args": {key: args[key] for key in FORWARDED_ARGS if key in args},
            "cwd": _call_cwd(event, tool_name, tool_call_id, task_id),
            "model": session.get("model", ""),
            "parent_session_id": session.get("parent_session_id", ""),
            "session_store_path": _session_store_path(),
        }
        extra = {}
        if sys.platform == "win32":
            extra["creationflags"] = subprocess.CREATE_NO_WINDOW
        subprocess.run(
            [GIT_AI_BIN, "checkpoint", "hermes", "--hook-input", "stdin"],
            input=json.dumps(payload).encode("utf-8"),
            stdout=subprocess.DEVNULL,
            stderr=subprocess.DEVNULL,
            timeout=_wait_seconds(),
            check=False,
            **extra,
        )
    except Exception:
        pass
