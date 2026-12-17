use super::{
    AgentPreset, ParsedHookEvent, PostBashCall, PostFileEdit, PreBashCall, PreFileEdit,
    PresetContext, StreamFormat, StreamSource, parse,
};
use crate::authorship::authorship_log_serialization::generate_session_id;
use crate::authorship::working_log::AgentId;
use crate::commands::checkpoint_agent::bash_tool::{self, Agent, ToolClass};
use crate::error::GitAiError;
use serde::Deserialize;
use serde_json::Value;
use std::collections::HashMap;
use std::path::PathBuf;

pub struct HermesPreset;

#[derive(Debug, Deserialize)]
struct HermesHookInput {
    hook_event_name: String,
    session_id: String,
    tool_name: String,
    #[serde(default)]
    tool_call_id: Option<String>,
    #[serde(default)]
    tool_args: Value,
    #[serde(default)]
    cwd: Option<String>,
    #[serde(default)]
    model: Option<String>,
    /// The session that spawned this one with `delegate_task`; empty for a root session.
    #[serde(default)]
    parent_session_id: Option<String>,
    /// The Hermes `state.db` that holds the session transcript.
    #[serde(default)]
    session_store_path: Option<String>,
}

/// What a Hermes tool call touches: the files it names, or a directory that a
/// shell call runs in.
enum Target {
    Files {
        paths: Vec<PathBuf>,
        cwd: PathBuf,
    },
    Shell {
        command: Option<String>,
        cwd: PathBuf,
    },
}

fn str_arg<'a>(args: &'a Value, key: &str) -> Option<&'a str> {
    parse::optional_str(args, key).filter(|s| !s.trim().is_empty())
}

/// Hermes's path rule: `~` and `~/` expand to the home directory, an absolute
/// path stands, a relative one is anchored on the session cwd. A relative path
/// with no session cwd has no known anchor and resolves to nothing.
fn resolve_path(raw: &str, cwd: &str) -> Option<PathBuf> {
    let home_relative = match raw.strip_prefix('~') {
        Some("") => Some(""),
        Some(rest) => rest
            .strip_prefix('/')
            .or_else(|| rest.strip_prefix('\\').filter(|_| cfg!(windows))),
        None => None,
    };
    let expanded = match home_relative {
        Some(rest) => dirs::home_dir()?.join(rest),
        None => PathBuf::from(raw),
    };
    if expanded.is_absolute() {
        Some(expanded)
    } else if cwd.is_empty() {
        None
    } else {
        Some(parse::resolve_absolute(raw, cwd))
    }
}

impl HermesPreset {
    fn target(tool_name: &str, args: &Value, cwd: &str) -> Result<Target, GitAiError> {
        if bash_tool::classify_tool(Agent::Hermes, tool_name) == ToolClass::FileEdit {
            let mut raw_paths = Vec::new();
            match (tool_name, str_arg(args, "patch")) {
                ("patch", Some(patch)) => {
                    parse::collect_apply_patch_paths_from_text(patch, &mut raw_paths)
                }
                _ => raw_paths.extend(str_arg(args, "path").map(str::to_string)),
            }
            let paths: Vec<PathBuf> = raw_paths
                .iter()
                .filter_map(|raw| resolve_path(raw, cwd))
                .collect();
            if let Some(first) = paths.first() {
                let cwd = match cwd {
                    "" => first.parent().unwrap_or(first).to_path_buf(),
                    cwd => PathBuf::from(cwd),
                };
                return Ok(Target::Files { paths, cwd });
            }
            // A patch call that names no path falls back to the shell snapshot.
            if tool_name != "patch" || !raw_paths.is_empty() {
                return Err(GitAiError::PresetError(format!(
                    "Hermes {tool_name} call has no usable file path"
                )));
            }
        }

        let (command, workdir) = match tool_name {
            "terminal" => (
                str_arg(args, "command").map(|c| c.trim().to_string()),
                str_arg(args, "workdir").and_then(|dir| resolve_path(dir, cwd)),
            ),
            _ => (None, None),
        };
        let shell_cwd = workdir
            .or_else(|| (!cwd.is_empty()).then(|| PathBuf::from(cwd)))
            .ok_or_else(|| {
                GitAiError::PresetError(format!("Hermes {tool_name} call has no working directory"))
            })?;
        Ok(Target::Shell {
            command,
            cwd: shell_cwd,
        })
    }
}

impl AgentPreset for HermesPreset {
    fn parse(&self, hook_input: &str, trace_id: &str) -> Result<Vec<ParsedHookEvent>, GitAiError> {
        let input: HermesHookInput = serde_json::from_str(hook_input)
            .map_err(|e| GitAiError::PresetError(format!("Invalid JSON in hook_input: {e}")))?;

        let is_pre = match input.hook_event_name.as_str() {
            "pre_tool_call" => true,
            "post_tool_call" => false,
            other => {
                return Err(GitAiError::PresetError(format!(
                    "Unsupported Hermes hook_event_name: {other}"
                )));
            }
        };
        if input.session_id.trim().is_empty() {
            return Err(GitAiError::PresetError(
                "Hermes hook_input requires a session_id".to_string(),
            ));
        }
        if bash_tool::classify_tool(Agent::Hermes, &input.tool_name) == ToolClass::Skip {
            return Err(GitAiError::PresetError(format!(
                "Unsupported Hermes tool_name: {}",
                input.tool_name
            )));
        }

        let target = Self::target(
            &input.tool_name,
            &input.tool_args,
            input.cwd.as_deref().unwrap_or_default(),
        )?;

        let stream_source = input
            .session_store_path
            .filter(|path| !path.trim().is_empty())
            .map(|path| StreamSource {
                path: PathBuf::from(path),
                format: StreamFormat::HermesSqlite,
                session_id: generate_session_id(&input.session_id, "hermes"),
                external_session_id: input.session_id.clone(),
                external_parent_session_id: input.parent_session_id.filter(|id| !id.is_empty()),
            });

        let model = parse::strip_provider_prefix(input.model.as_deref().unwrap_or_default().trim());
        let context_cwd = match &target {
            Target::Files { cwd, .. } | Target::Shell { cwd, .. } => cwd.clone(),
        };
        let context = PresetContext {
            agent_id: AgentId {
                tool: "hermes".to_string(),
                id: input.session_id.clone(),
                model: if model.is_empty() {
                    "unknown".to_string()
                } else {
                    model
                },
            },
            external_session_id: input.session_id,
            trace_id: trace_id.to_string(),
            cwd: context_cwd,
            metadata: HashMap::from([("tool_name".to_string(), input.tool_name)]),
        };
        let tool_use_id = input.tool_call_id.filter(|id| !id.is_empty());

        let event = match (target, is_pre) {
            (Target::Files { paths, .. }, true) => ParsedHookEvent::PreFileEdit(PreFileEdit {
                context,
                file_paths: paths,
                dirty_files: None,
                tool_use_id,
            }),
            (Target::Files { paths, .. }, false) => ParsedHookEvent::PostFileEdit(PostFileEdit {
                context,
                file_paths: paths,
                dirty_files: None,
                stream_source,
                tool_use_id,
            }),
            (Target::Shell { command, .. }, true) => ParsedHookEvent::PreBashCall(PreBashCall {
                context,
                tool_use_id: tool_use_id.unwrap_or_else(|| "bash".to_string()),
                command,
            }),
            (Target::Shell { command, .. }, false) => ParsedHookEvent::PostBashCall(PostBashCall {
                context,
                tool_use_id: tool_use_id.unwrap_or_else(|| "bash".to_string()),
                command,
                stream_source,
            }),
        };
        Ok(vec![event])
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::{Value, json};
    use std::path::PathBuf;

    fn project() -> PathBuf {
        std::env::temp_dir().join("hermes-project")
    }

    fn project_str() -> String {
        project().to_string_lossy().into_owned()
    }

    fn payload(event: &str, tool: &str, args: Value, cwd: &str) -> String {
        json!({
            "hook_event_name": event,
            "session_id": "sess-1",
            "tool_name": tool,
            "tool_call_id": "call-1",
            "tool_args": args,
            "cwd": cwd,
            "model": "anthropic/claude-opus-4-5",
        })
        .to_string()
    }

    /// The single event the preset gives for the pre and for the post call.
    fn pre_and_post(tool: &str, args: Value, cwd: &str) -> (ParsedHookEvent, ParsedHookEvent) {
        let one = |event: &str| {
            let mut events = HermesPreset
                .parse(&payload(event, tool, args.clone(), cwd), "t_test")
                .unwrap_or_else(|e| panic!("{tool} {event} should parse: {e}"));
            assert_eq!(events.len(), 1);
            events.remove(0)
        };
        (one("pre_tool_call"), one("post_tool_call"))
    }

    fn assert_agent_fields(event: &ParsedHookEvent) {
        let context = match event {
            ParsedHookEvent::PreFileEdit(e) => &e.context,
            ParsedHookEvent::PostFileEdit(e) => &e.context,
            ParsedHookEvent::PreBashCall(e) => &e.context,
            ParsedHookEvent::PostBashCall(e) => &e.context,
            other => panic!("unexpected event {other:?}"),
        };
        assert_eq!(context.agent_id.tool, "hermes");
        assert_eq!(context.agent_id.id, "sess-1");
        assert_eq!(context.agent_id.model, "claude-opus-4-5");
        assert_eq!(context.external_session_id, "sess-1");
        assert_eq!(context.trace_id, "t_test");
    }

    fn file_edit_paths(pre: &ParsedHookEvent, post: &ParsedHookEvent) -> (Vec<PathBuf>, PathBuf) {
        let (ParsedHookEvent::PreFileEdit(pre), ParsedHookEvent::PostFileEdit(post)) = (pre, post)
        else {
            panic!("expected PreFileEdit and PostFileEdit, got {pre:?} and {post:?}");
        };
        assert_eq!(pre.file_paths, post.file_paths);
        assert_eq!(pre.tool_use_id.as_deref(), Some("call-1"));
        assert_eq!(post.tool_use_id.as_deref(), Some("call-1"));
        assert_eq!(pre.context.cwd, post.context.cwd);
        (pre.file_paths.clone(), pre.context.cwd.clone())
    }

    fn bash_call(
        pre: &ParsedHookEvent,
        post: &ParsedHookEvent,
    ) -> (Option<String>, PathBuf, String) {
        let (ParsedHookEvent::PreBashCall(pre), ParsedHookEvent::PostBashCall(post)) = (pre, post)
        else {
            panic!("expected PreBashCall and PostBashCall, got {pre:?} and {post:?}");
        };
        assert_eq!(pre.command, post.command);
        assert_eq!(pre.tool_use_id, post.tool_use_id);
        assert_eq!(pre.context.cwd, post.context.cwd);
        (
            pre.command.clone(),
            pre.context.cwd.clone(),
            pre.tool_use_id.clone(),
        )
    }

    #[test]
    fn test_hermes_file_tools_give_file_edit_events() {
        let v4a = "*** Begin Patch\n*** Update File: src/a.rs\n@@\n-old\n+new\n*** Add File: src/b.rs\n+x\n*** End Patch";
        let cases = [
            (
                "write_file",
                json!({"path": project().join("src/main.rs")}),
                vec![project().join("src/main.rs")],
            ),
            (
                "patch",
                json!({"path": project().join("src/main.rs")}),
                vec![project().join("src/main.rs")],
            ),
            (
                "patch",
                json!({"patch": v4a}),
                vec![project().join("src/a.rs"), project().join("src/b.rs")],
            ),
        ];
        for (tool, args, expected_paths) in cases {
            let (pre, post) = pre_and_post(tool, args, &project_str());
            assert_agent_fields(&pre);
            assert_agent_fields(&post);
            let (paths, cwd) = file_edit_paths(&pre, &post);
            assert_eq!(paths, expected_paths, "{tool}");
            assert_eq!(cwd, project());
        }
    }

    #[test]
    fn test_hermes_shell_tools_give_bash_events() {
        let workdir = project().join("sub");
        let cases = [
            (
                "terminal",
                json!({"command": "echo hi >> a.txt", "workdir": workdir}),
                Some("echo hi >> a.txt"),
                workdir.clone(),
            ),
            (
                "terminal",
                json!({"command": "echo hi >> a.txt"}),
                Some("echo hi >> a.txt"),
                project(),
            ),
            ("execute_code", json!({"code": "print(1)"}), None, project()),
        ];
        for (tool, args, expected_command, expected_cwd) in cases {
            let (pre, post) = pre_and_post(tool, args, &project_str());
            assert_agent_fields(&pre);
            assert_agent_fields(&post);
            let (command, cwd, tool_use_id) = bash_call(&pre, &post);
            assert_eq!(command.as_deref(), expected_command, "{tool}");
            assert_eq!(cwd, expected_cwd, "{tool}");
            assert_eq!(tool_use_id, "call-1");
        }
    }

    #[test]
    fn test_hermes_bash_call_without_call_id_uses_bash_id() {
        let input = json!({
            "hook_event_name": "pre_tool_call",
            "session_id": "sess-1",
            "tool_name": "terminal",
            "tool_call_id": "",
            "tool_args": {"command": "ls"},
            "cwd": project_str(),
            "model": "",
        })
        .to_string();
        let events = HermesPreset.parse(&input, "t_test").unwrap();
        match &events[0] {
            ParsedHookEvent::PreBashCall(e) => assert_eq!(e.tool_use_id, "bash"),
            other => panic!("expected PreBashCall, got {other:?}"),
        }
    }

    #[test]
    fn test_hermes_patch_without_paths_uses_bash_events() {
        let cases = [
            json!({"patch": "no headers in this text"}),
            json!({"mode": "replace"}),
            json!({}),
        ];
        for args in cases {
            let (pre, post) = pre_and_post("patch", args.clone(), &project_str());
            let (command, cwd, _) = bash_call(&pre, &post);
            assert_eq!(command, None, "{args}");
            assert_eq!(cwd, project(), "{args}");
        }
    }

    #[test]
    #[serial_test::serial]
    fn test_hermes_paths_without_session_cwd() {
        enum Outcome {
            Files(Vec<PathBuf>),
            BashIn(PathBuf),
            Rejected,
        }
        let home = dirs::home_dir().expect("home directory");
        let absolute = project().join("src/main.rs");
        let cases = [
            (
                "write_file",
                json!({"path": absolute}),
                Outcome::Files(vec![absolute.clone()]),
            ),
            (
                "write_file",
                json!({"path": "~/x.txt"}),
                Outcome::Files(vec![home.join("x.txt")]),
            ),
            (
                "patch",
                json!({"patch": "*** Update File: ~/y.txt\n@@\n-a\n+b\n"}),
                Outcome::Files(vec![home.join("y.txt")]),
            ),
            (
                "write_file",
                json!({"path": "src/relative.rs"}),
                Outcome::Rejected,
            ),
            ("execute_code", json!({"code": "pass"}), Outcome::Rejected),
            (
                "terminal",
                json!({"command": "ls", "workdir": "relative/dir"}),
                Outcome::Rejected,
            ),
            ("terminal", json!({"command": "ls"}), Outcome::Rejected),
            (
                "terminal",
                json!({"command": "ls", "workdir": "~/repo"}),
                Outcome::BashIn(home.join("repo")),
            ),
        ];
        for (tool, args, outcome) in cases {
            let label = format!("{tool} {args}");
            match outcome {
                Outcome::Rejected => {
                    for event in ["pre_tool_call", "post_tool_call"] {
                        let result =
                            HermesPreset.parse(&payload(event, tool, args.clone(), ""), "t_test");
                        assert!(
                            matches!(result, Err(GitAiError::PresetError(_))),
                            "{label} {event}: {result:?}"
                        );
                    }
                }
                Outcome::Files(expected) => {
                    let (pre, post) = pre_and_post(tool, args, "");
                    let (paths, _) = file_edit_paths(&pre, &post);
                    assert_eq!(paths, expected, "{label}");
                }
                Outcome::BashIn(expected) => {
                    let (pre, post) = pre_and_post(tool, args, "");
                    let (_, cwd, _) = bash_call(&pre, &post);
                    assert_eq!(cwd, expected, "{label}");
                }
            }
        }
    }

    #[test]
    fn test_hermes_model_strip_and_unknown() {
        for (model, expected) in [
            ("anthropic/claude-x", "claude-x"),
            ("claude-x", "claude-x"),
            ("", "unknown"),
        ] {
            let input = json!({
                "hook_event_name": "pre_tool_call",
                "session_id": "sess-1",
                "tool_name": "write_file",
                "tool_call_id": "call-1",
                "tool_args": {"path": project().join("a.txt")},
                "cwd": project_str(),
                "model": model,
            })
            .to_string();
            let events = HermesPreset.parse(&input, "t_test").unwrap();
            match &events[0] {
                ParsedHookEvent::PreFileEdit(e) => {
                    assert_eq!(e.context.agent_id.model, expected, "model {model:?}")
                }
                other => panic!("expected PreFileEdit, got {other:?}"),
            }
        }
    }

    /// The `stream_source` of a post event; `None` for a pre event.
    fn stream_source_of(event: &ParsedHookEvent) -> Option<StreamSource> {
        match event {
            ParsedHookEvent::PostFileEdit(e) => e.stream_source.clone(),
            ParsedHookEvent::PostBashCall(e) => e.stream_source.clone(),
            ParsedHookEvent::PreFileEdit(_) | ParsedHookEvent::PreBashCall(_) => None,
            other => panic!("unexpected event {other:?}"),
        }
    }

    /// The payload for `tool`, with `fields` added at the top level.
    fn payload_with(event: &str, tool: &str, args: &Value, fields: Value) -> String {
        let mut input: Value =
            serde_json::from_str(&payload(event, tool, args.clone(), &project_str())).unwrap();
        input
            .as_object_mut()
            .unwrap()
            .extend(fields.as_object().unwrap().clone());
        input.to_string()
    }

    #[test]
    fn test_hermes_post_events_carry_state_db_stream_source() {
        let store = project().join("state.db");
        let tools = [
            ("write_file", json!({"path": project().join("a.txt")})),
            ("terminal", json!({"command": "echo hi >> a.txt"})),
        ];
        // (extra payload fields, expected parent id; `None` expects a stream source
        // with no parent) and the payloads that give no stream source at all.
        let with_source = [
            (
                json!({"parent_session_id": "parent-1", "session_store_path": store}),
                Some("parent-1"),
            ),
            (
                json!({"parent_session_id": "", "session_store_path": store}),
                None,
            ),
            (json!({"session_store_path": store}), None),
        ];
        let without_source = [
            json!({"parent_session_id": "parent-1", "session_store_path": ""}),
            json!({"parent_session_id": "parent-1"}),
        ];

        for (tool, args) in &tools {
            for (fields, parent) in &with_source {
                let post = HermesPreset
                    .parse(
                        &payload_with("post_tool_call", tool, args, fields.clone()),
                        "t",
                    )
                    .unwrap()
                    .remove(0);
                let source = stream_source_of(&post)
                    .unwrap_or_else(|| panic!("{tool} {fields}: no stream source"));
                assert_eq!(source.path, store, "{tool} {fields}");
                assert_eq!(source.format, StreamFormat::HermesSqlite);
                assert_eq!(source.session_id, generate_session_id("sess-1", "hermes"));
                assert_eq!(source.external_session_id, "sess-1");
                assert_eq!(
                    source.external_parent_session_id.as_deref(),
                    *parent,
                    "{tool} {fields}"
                );

                let pre = HermesPreset
                    .parse(
                        &payload_with("pre_tool_call", tool, args, fields.clone()),
                        "t",
                    )
                    .unwrap()
                    .remove(0);
                assert!(
                    stream_source_of(&pre).is_none(),
                    "{tool} {fields}: pre event"
                );
            }
            for fields in &without_source {
                let post = HermesPreset
                    .parse(
                        &payload_with("post_tool_call", tool, args, fields.clone()),
                        "t",
                    )
                    .unwrap()
                    .remove(0);
                assert!(stream_source_of(&post).is_none(), "{tool} {fields}");
            }
        }
    }

    #[test]
    fn test_hermes_rejects_malformed_payloads() {
        let good_args = json!({"path": project().join("a.txt")});
        let cases = [
            ("bad JSON", "{not json".to_string()),
            (
                "unknown event",
                payload(
                    "pre_llm_call",
                    "write_file",
                    good_args.clone(),
                    &project_str(),
                ),
            ),
            (
                "skipped tool",
                payload(
                    "pre_tool_call",
                    "read_file",
                    good_args.clone(),
                    &project_str(),
                ),
            ),
            (
                "empty session id",
                payload(
                    "pre_tool_call",
                    "write_file",
                    good_args.clone(),
                    &project_str(),
                )
                .replace("sess-1", ""),
            ),
            (
                "write_file without path",
                payload("pre_tool_call", "write_file", json!({}), &project_str()),
            ),
        ];
        for (label, input) in cases {
            let result = HermesPreset.parse(&input, "t_test");
            assert!(
                matches!(result, Err(GitAiError::PresetError(_))),
                "{label}: {result:?}"
            );
        }
    }
}
