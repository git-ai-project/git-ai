"""Runs the git-ai Hermes plugin the way Hermes does, without Hermes.

usage: hermes-plugin-harness.py <plugin __init__.py> <json spec>

The spec holds:
  ctx_cwd  what `ctx.session_cwd()` returns, the session's launch directory
  helper   how the stub of `_authoritative_workspace_root` behaves:
           "present" returns the directory recorded for the task id, or
           under the "tool_session_cwd" rule the one that `terminal` recorded,
           "raises" raises, "missing" is not importable
  session_key  optional: the value of the session key context variable, as a
           gateway session sets it. Without it the variable is empty, as in
           the CLI
  terminal_helpers  optional: "raises" makes the stubs of `tools.terminal_tool`
           and `tools.approval_context` raise
  terminal_rule  optional: the key rule of the stubbed `terminal` tool.
           "per_child" (default) is `terminal_tool_of_v0_23`, "session_key"
           is `terminal_tool_of_v0_22`, "tool_session_cwd" is
           `terminal_tool_of_v1_0` with the `tool_session_cwd` lookup,
           which the file tools use too
  delegated_child  optional: true marks the calls as those of a delegated
           child, which inherits the session key of its parent
  delegation_helper  optional: how `agent.delegation_context` behaves.
           "raises" makes `is_delegated_child_context` raise, "missing"
           makes the module not importable
  checkpoint  optional: false starts no `git-ai` process for a hook
  steps    run in order, each one of
             {"set_base": {"key": ..., "dir": ...}}  Hermes records a new cwd
                 under the key, as it does after a `terminal` `cd`
             {"write": {"path": ..., "content": ...}}  the edit of the tool
             {"hook": "pre_tool_call" | "post_tool_call", "tool_name": ...,
              "args": {...}, "tool_call_id": ..., "task_id": ...}
"""

import contextvars
import importlib.util
import json
import sys
import types
import uuid
from pathlib import Path

# The daemon keys a bash call by session id and tool-use id alone, and every
# test on one daemon reaches the same map. A run of its own keeps its calls
# apart from those of the other runs.
SESSION_ID = f"hermes-session-{uuid.uuid4().hex}"
MODEL = "anthropic/claude-opus-4-5"

plugin_path, spec = sys.argv[1], json.loads(sys.argv[2])

# key -> the directory that Hermes recorded for it
recorded = {}
session_key_var = contextvars.ContextVar("approval_session_key", default="")


delegated_child_var = contextvars.ContextVar("hermes_delegated_child_context", default=False)


def get_session_cwd(session_key):
    if spec.get("terminal_helpers") == "raises":
        raise RuntimeError("helper failed")
    return recorded.get(session_key or "default")


def get_current_session_key(default="default"):
    if spec.get("terminal_helpers") == "raises":
        raise RuntimeError("helper failed")
    return session_key_var.get() or default


def is_delegated_child_context():
    if spec.get("delegation_helper") == "raises":
        raise RuntimeError("helper failed")
    return bool(delegated_child_var.get())


def terminal_tool_of_v0_23(task_id=None):
    """The key rule of the `terminal` tool at Hermes v0.23.2: a delegated
    child keys its cwd record by its own task id. The plugin reads the rule
    from the code of this function, which it never calls."""
    session_key = get_current_session_key(default="") or (task_id or "")
    from agent.delegation_context import is_delegated_child_context

    return (task_id or session_key) if is_delegated_child_context() else session_key


def terminal_tool_of_v0_22(task_id=None):
    """The key rule at Hermes v0.22.3: every call keys by the session key,
    delegated child or not. The module still has `is_delegated_child_context`."""
    return get_current_session_key(default="") or (task_id or "")


def session_cwd_key_of_v1_0(task_id):
    """The key rule at Hermes v1.0.4, in `session_cwd_key` outside the tool: a
    delegated child keys its cwd record by its own task id."""
    session_key = get_current_session_key(default="")
    from agent.delegation_context import is_delegated_child_context

    if is_delegated_child_context():
        return task_id or session_key
    return session_key or task_id or ""


def tool_session_cwd(task_id):
    return get_session_cwd(session_cwd_key_of_v1_0(task_id))


def terminal_tool_of_v1_0(task_id=None):
    """The `terminal` tool at Hermes v1.0.4 calls `session_cwd_key`, so its own
    code names no delegation helper."""
    return session_cwd_key_of_v1_0(task_id)


def authoritative_workspace_root(task_id="default"):
    if spec["helper"] == "raises":
        raise RuntimeError("helper failed")
    try:
        # From v1.0 the file tools read the record of the `terminal` tool.
        if terminal_rule == "tool_session_cwd":
            return tool_session_cwd(task_id)
        return get_session_cwd(task_id)
    except Exception:
        return None


def stub_module(name, **members):
    module = types.ModuleType(name)
    module.__dict__.update(members)
    sys.modules[name] = module
    return module


stub_module("tools", __path__=[])
terminal_rule = spec.get("terminal_rule", "per_child")
terminal_tool = {
    "per_child": terminal_tool_of_v0_23,
    "session_key": terminal_tool_of_v0_22,
    "tool_session_cwd": terminal_tool_of_v1_0,
}[terminal_rule]
terminal_members = {"get_session_cwd": get_session_cwd, "terminal_tool": terminal_tool}
if terminal_rule == "tool_session_cwd":
    terminal_members["tool_session_cwd"] = tool_session_cwd
stub_module("tools.terminal_tool", **terminal_members)
stub_module("tools.approval_context", get_current_session_key=get_current_session_key)
stub_module("agent", __path__=[])
if spec.get("delegation_helper") == "missing":
    # A `None` entry makes the import raise ImportError.
    sys.modules["agent.delegation_context"] = None
else:
    stub_module("agent.delegation_context", is_delegated_child_context=is_delegated_child_context)
# From v0.23.6 the helper lives in `terminal_backends`, and the old module name
# is a compatibility alias. The stub of v1.0 leaves the alias out.
paths_module = "tools.file_tools_paths"
if terminal_rule == "tool_session_cwd":
    stub_module("terminal_backends", __path__=[])
    paths_module = "terminal_backends.workspace_paths"
if spec["helper"] == "missing":
    sys.modules[paths_module] = None
else:
    stub_module(paths_module, _authoritative_workspace_root=authoritative_workspace_root)


class Ctx:
    def __init__(self):
        self.hooks = {}

    def session_cwd(self):
        return spec["ctx_cwd"]

    def register_hook(self, name, callback):
        self.hooks[name] = callback


module_spec = importlib.util.spec_from_file_location("git_ai_hermes_plugin", plugin_path)
plugin = importlib.util.module_from_spec(module_spec)
module_spec.loader.exec_module(plugin)
ctx = Ctx()
plugin.register(ctx)
if spec.get("checkpoint") is False:
    # A test of the plugin's own state needs no `git-ai` process per call.
    plugin.subprocess.run = lambda *args, **kwargs: None
ctx.hooks["pre_llm_call"](session_id=SESSION_ID, model=MODEL)
session_key_var.set(spec.get("session_key", ""))
delegated_child_var.set(spec.get("delegated_child", False))

for step in spec["steps"]:
    if "set_base" in step:
        recorded[step["set_base"]["key"]] = step["set_base"]["dir"]
    elif "write" in step:
        Path(step["write"]["path"]).write_text(step["write"]["content"])
    else:
        # Hermes runs a hook under a copy of the context of the tool call.
        contextvars.copy_context().run(
            ctx.hooks[step["hook"]],
            tool_name=step["tool_name"],
            args=step["args"],
            session_id=SESSION_ID,
            tool_call_id=step["tool_call_id"],
            task_id=step["task_id"],
        )

# What the plugin still holds once every call has its post hook. A plugin
# without the cache holds nothing.
held = getattr(plugin, "_call_cwds", None)
print(json.dumps({"cached_calls": len(held) if held is not None else 0}))
