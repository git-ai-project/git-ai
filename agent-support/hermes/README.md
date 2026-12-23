# Hermes support

Supported: Hermes Agent v0.22.3 or later, with the local terminal backend.

`git-ai install-hooks` installs a managed Hermes plugin, `git-ai`, into each Hermes home:

- the default home: `~/.hermes`, or `%LOCALAPPDATA%\hermes` on Windows
- each profile: `<home>/profiles/<name>`
- `$HERMES_HOME`, where it points to a home outside the two above

The install does not read `HERMES_DATA_DIR_SUFFIX`, so it finds a suffixed home only through `$HERMES_HOME`.

Where `hermes` is on the `PATH` and none of these homes exists yet, the install creates the plugin folder in `$HERMES_HOME` where it is set, else in the default home.

The install trims `$HERMES_HOME`, expands `$NAME`, `${NAME}` and a leading `~` (alone, or followed by a separator), and takes a blank value as unset. It skips a `$HERMES_HOME` where one of these holds:

- The expanded value is not an absolute path. That covers a relative path, `$NAME` of an unset variable, `~user`, and a Windows value that starts with `%NAME%`.
- The expanded value changes when it is expanded again. The install hands the expanded value to `hermes`, which expands it a second time. An example is a variable whose value holds `$OTHER`.
- The value names `<root>/profiles/<name>`, and that folder does not exist. Hermes refuses such a home where it knows `<root>` (a `.hermes` folder, or one with a `config.yaml`, `.env` or `state.db`) and asks for the profile to be created first. The install skips it at any root. It checks only the last folder of the value, so a value below a missing profile, such as `<root>/profiles/<name>/sub`, is not skipped, and the install creates `profiles/<name>`.
- The value names a deleted profile, which has an entry in `<root>/profiles/.deleted`, since no `hermes` call runs in that home. A home below a deleted profile, such as `<root>/profiles/<gone>/sub`, is not skipped. The install writes the plugin files there, but Hermes refuses the enable call and the printed command, and `uninstall-hooks` deletes only git-ai's marked folder.

For a skipped value, the install creates nothing, `uninstall-hooks` deletes nothing, and neither runs `hermes`. A skip prints no message of its own. Where the skips leave no home to install and `hermes` is on the `PATH`, `install-hooks` prints `Hooks already up to date` and writes nothing.

On Windows, the install does not expand `%NAME%`, `$$` or quotes, and it does not skip an absolute value that holds one of them. It writes the plugin into that folder as written, but Hermes expands such a value, so the `hermes` call can reach another folder.

A home gets two files:

- `<home>/plugins/git-ai/plugin.yaml`
- `<home>/plugins/git-ai/__init__.py`

Before and after each `write_file`, `patch`, `terminal` and `execute_code` call, the plugin runs:

```bash
git-ai checkpoint hermes --hook-input stdin
```

The JSON payload on stdin holds the tool name, the tool call id, the session id, the working directory of the call, the cached model and parent session id, the path of the session store (`state.db`), and the tool arguments that git-ai reads (`path`, `patch`, `command`, `workdir`). It never holds file content. The plugin tracks no other tool, such as `skill_manage`, `cronjob` or an MCP tool, and starts no process for one.

## Enable and remove

After the files are written, `install-hooks` enables the plugin in each home it wrote:

```bash
hermes -p <profile> plugins enable git-ai
```

It sets `HERMES_HOME` to that home on each call, so an inherited `HERMES_HOME` cannot send the call to another home. It passes `-p default` for a home that is not a child of a folder named `profiles`, such as the usual default home and a custom `$HERMES_HOME`. It passes `-p <name>` for a live profile whose id `hermes -p` accepts, which excludes a reserved name such as `test`. For any other child of a `profiles` folder it passes no `-p`, and `HERMES_HOME` alone names the home: `profiles/default`, a name that is no profile id such as `profiles/Work`, a reserved name, a profile folder without an identity file, and a default home whose parent folder is named `profiles`. Restart the Hermes gateway and open sessions after the install to load the plugin.

Where `hermes` is not on the `PATH`, or the call fails or runs longer than 120 seconds, `install-hooks` prints the command to run by hand:

```bash
hermes -p <default|name> plugins enable git-ai    # run with HERMES_HOME unset
HERMES_HOME=<home> hermes -p <default|name> plugins enable git-ai    # for a custom $HERMES_HOME
HERMES_HOME=<home> hermes plugins enable git-ai    # for a home that -p cannot name
```

In the first line, `<default|name>` is `default` for the default home, else the name of one of its profiles. The second line is for any other home that `-p` can name, and its `-p` follows the rule above.

`git-ai uninstall-hooks` runs `hermes plugins remove git-ai` for each home with a marked plugin, with the same `-p` and `HERMES_HOME` as the enable call, then deletes the folder if it is still there. Where `hermes` is not on the `PATH`, it deletes the folder and prints that `plugins.enabled` in `<home>/config.yaml` still names `git-ai`. That entry loads nothing once the folder is gone.

`--dry-run` writes nothing and starts no `hermes` process.

## Marker and foreign plugins

Line 1 of `__init__.py` is the marker `# git-ai-managed: hermes`. A `plugins/git-ai` folder is git-ai's when that line is present.

A folder with the name `git-ai` and no marker, such as a community plugin, is foreign. For that home, `install-hooks` refuses with `Refusing to overwrite unmanaged Hermes plugin: <folder>` and does not change the folder. Other homes still install. `uninstall-hooks` does not touch a foreign folder. Remove the foreign plugin first, to install this one in that home.

## Transcript

From each checkpoint, git-ai learns the path of the session store, `<home>/state.db`. It opens the store read-only and reads the `messages` rows of that session, in the order Hermes wrote them. Each row becomes one transcript event. The rows of other sessions in the same store are not read. Besides `messages`, git-ai reads only the `schema_version` table, for the version check below. The checkpoint payload gives the model and the parent session id, so no other table is read. A child session of `delegate_task` carries its parent session id.

git-ai reads new rows on post-tool checkpoints only. The rows after the last tool call of a session are not read.

The session in the authorship note and the transcript stream use the same session key, so the note and the transcript of a commit belong together.

git-ai reads a store when both of these hold:

- its `schema_version` is 32 or later;
- the `messages` table has the columns that the reader selects: `id`, `session_id`, `role`, `content`, `tool_call_id`, `tool_calls`, `tool_name`, `timestamp` and `message_uid`.

Hermes adds columns without a version bump, so git-ai checks the columns as well as the version. Where a store fails either check, the checkpoint still records and the edit is attributed. Only the transcript is skipped, and the stream keeps the cause, such as the version number or the missing column, as its last error.

## Timeout

Hermes blocks a tool when a `pre_tool_call` callback fails or runs past `plugins.hook_callback_timeout` (30 seconds by default). The plugin never raises, so a missing or failing `git-ai` binary never blocks or fails a tool. It waits at most `min(10 s, 0.8 * hook_callback_timeout)` for git-ai. It reads the Hermes value at call time. Where that read fails, the wait is 10 seconds. In that case keep `plugins.hook_callback_timeout` above 10 seconds, or a slow git-ai can reach the Hermes limit.

## Limits

- A `terminal` call with `background=true` can write after the call returns. Those writes are not attributed.
- Hermes gives the plugin the directory that the tool resolves relative paths against. For `terminal` it is the directory where the last `terminal` call of the session ended. Hermes v1.0 and later looks that record up itself, with `tool_session_cwd`, and the plugin uses that lookup. For an older Hermes, the plugin applies the key rule of the installed `terminal` tool: Hermes records the directory under the session key of the call, else under the task id. For a delegated child, the key is the child's own task id where the installed `terminal` tool keys it so. Else the child keys like any other call, by the session key it inherits, else by its own task id. The plugin reads from the tool only whether the tool keys a delegated child by its own task id. For the file tools and `execute_code` it is the workspace root that Hermes gives for the task id: from v1.0 the record of the `terminal` tool, before v1.0 the record under the task id. A `terminal` call with a `workdir` and a background call record none. Where Hermes has no record, the plugin sends the working directory that Hermes has registered or configured for the task, and where there is none, `ctx.session_cwd()`, the session working directory. A directory that is not on the host, such as one inside a container, counts as none. Where that is empty too, git-ai records only edits with an absolute path, `~`, or a path that starts with `~/`, and `terminal` calls with a `workdir` of any of those forms. Other calls record nothing.
- `execute_code` runs in a Python process that Hermes keeps for the session. After a cell changes the directory with `os.chdir`, the plugin still sends the directory that Hermes started the process in. git-ai checks only the repository that holds that directory, so edits in another repository are not attributed.
- An edit by the user between two tool calls stays human, except where a run of user lines directly touches a line that the agent wrote. git-ai's edge recovery can then give up to 3 lines of that run at each such edge to the AI at commit time, for every agent.
- Where Hermes deletes the row of a session while the session runs, it writes the whole transcript again under new row ids, and git-ai may read those messages again as new events. This comes from a read of the Hermes code and has no test.

## Troubleshooting

Check the installed files:

```bash
head -n 1 ~/.hermes/plugins/git-ai/__init__.py
```

Check that Hermes lists the plugin:

```bash
hermes -p <default|name> plugins list --enabled --user --plain    # run with HERMES_HOME unset
HERMES_HOME=<home> hermes -p <default|name> plugins list --enabled --user --plain    # for a custom $HERMES_HOME
HERMES_HOME=<home> hermes plugins list --enabled --user --plain    # for a home that -p cannot name
```

Check tracked checkpoints in a repo:

```bash
cat .git/ai/working_logs/*/checkpoints.jsonl
```

Check the authorship note on the latest commit:

```bash
git notes --ref=ai show HEAD
```
