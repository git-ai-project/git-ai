use super::parse;
use super::{
    AgentPreset, ParsedHookEvent, PostBashCall, PostFileEdit, PreBashCall, PreFileEdit,
    PresetContext, StreamFormat, StreamSource, TranscriptCatchUp,
};
use crate::authorship::authorship_log_serialization::generate_session_id;
use crate::authorship::working_log::AgentId;
use crate::commands::checkpoint_agent::bash_tool::{self, Agent, ToolClass};
use crate::error::GitAiError;
use crate::streams::model_extraction::{antigravity_model_for_step, observed_model};
use serde_json::Value;
use std::collections::HashMap;
use std::path::{Path, PathBuf};

/// Antigravity's `hooks.json` hooks, the same for its CLI, desktop app and IDE.
pub struct AntigravityPreset;

impl AgentPreset for AntigravityPreset {
    fn parse(&self, hook_input: &str, trace_id: &str) -> Result<Vec<ParsedHookEvent>, GitAiError> {
        let data: Value = serde_json::from_str(hook_input)
            .map_err(|e| GitAiError::PresetError(format!("Invalid JSON in hook_input: {}", e)))?;

        let is_pre = match parse::required_str(&data, "hookEventName")? {
            "PreToolUse" => true,
            "PostToolUse" => false,
            "Stop" => {
                return Ok(vec![ParsedHookEvent::TranscriptCatchUp(
                    TranscriptCatchUp {
                        transcript_path: PathBuf::from(parse::required_str(
                            &data,
                            "transcriptPath",
                        )?),
                        session_id: None,
                        turn_usage: None,
                        permission_decisions: false,
                    },
                )]);
            }
            _ => return Ok(vec![]),
        };

        let call = data.get("toolCall").unwrap_or(&Value::Null);
        let tool_name = parse::str_or_default(call, "name", "");
        let tool_class = bash_tool::classify_tool(Agent::Antigravity, tool_name);
        if tool_class == ToolClass::Skip {
            return Ok(vec![]);
        }

        let cwd = parse::required_str(&data, "cwd")?;
        let conversation_id = parse::required_str(&data, "conversationId")?;
        let transcript_path = parse::required_str(&data, "transcriptPath")?;
        let tool_use_id = parse::str_or_default(call, "id", "bash").to_string();
        let argument = |key| {
            call.get("args")
                .and_then(|args| parse::optional_str(args, key))
                .filter(|value| !value.trim().is_empty())
        };

        let mut metadata =
            HashMap::from([("transcript_path".to_string(), transcript_path.to_string())]);
        if let Some(step) = data.get("stepIdx").and_then(Value::as_u64) {
            metadata.insert("step".to_string(), format!("step:{step}"));
        }
        let in_ide = std::env::var_os("ANTIGRAVITY_VSCODE_HOST").is_some();
        if let Some(surface) = host_surface(Path::new(transcript_path), in_ide) {
            metadata.insert("host_surface".to_string(), surface.to_string());
        }

        let context = PresetContext {
            agent_id: AgentId {
                tool: "antigravity".to_string(),
                id: conversation_id.to_string(),
                model: model_for_call(&data, Path::new(transcript_path), tool_name),
            },
            external_session_id: conversation_id.to_string(),
            trace_id: trace_id.to_string(),
            cwd: PathBuf::from(cwd),
            metadata,
        };

        let stream_source = Some(StreamSource {
            path: PathBuf::from(transcript_path),
            format: StreamFormat::AntigravityJsonl,
            session_id: generate_session_id(conversation_id, "antigravity"),
            external_session_id: conversation_id.to_string(),
            external_parent_session_id: None,
        });

        if tool_class == ToolClass::Bash {
            let command = argument("CommandLine").map(str::to_string);
            // A command that fails may still have changed files, so `error` is not checked.
            return Ok(vec![if is_pre {
                ParsedHookEvent::PreBashCall(PreBashCall {
                    context,
                    tool_use_id,
                    command,
                })
            } else {
                ParsedHookEvent::PostBashCall(PostBashCall {
                    context,
                    tool_use_id,
                    command,
                    stream_source,
                })
            }]);
        }

        let path = argument("Path").ok_or_else(|| {
            GitAiError::PresetError("Path not found in toolCall.args".to_string())
        })?;
        let file_path = parse::resolve_absolute(path, cwd);
        if has_error(&data) || is_antigravity_brain_file(&file_path) {
            return Ok(vec![]);
        }
        let file_paths = vec![file_path];
        Ok(vec![if is_pre {
            ParsedHookEvent::PreFileEdit(PreFileEdit {
                context,
                file_paths,
                dirty_files: None,
                tool_use_id: Some(tool_use_id),
            })
        } else {
            ParsedHookEvent::PostFileEdit(PostFileEdit {
                context,
                file_paths,
                dirty_files: None,
                stream_source,
                tool_use_id: Some(tool_use_id),
            })
        }])
    }
}

/// The hook's own model, else the model on this call's transcript record.
fn model_for_call(data: &Value, transcript_path: &Path, tool_name: &str) -> String {
    parse::optional_str(data, "modelName")
        .and_then(observed_model)
        .map(str::to_string)
        .or_else(|| {
            let step = data.get("stepIdx")?.as_u64()?;
            antigravity_model_for_step(transcript_path, step, tool_name)
        })
        .unwrap_or_else(|| "unknown".to_string())
}

/// `PostToolUse` always has an `error` key; it is empty when the tool succeeded.
fn has_error(data: &Value) -> bool {
    data.get("error")
        .is_some_and(|error| !error.is_null() && error.as_str() != Some(""))
}

/// Antigravity's own notes: `~/.gemini/antigravity*/brain/...`.
fn is_antigravity_brain_file(path: &Path) -> bool {
    brain_owner(path).is_some_and(|owner| owner.starts_with("antigravity"))
}

/// Where the agent runs. The desktop app and the IDE share one folder, and only
/// the IDE sets `ANTIGRAVITY_VSCODE_HOST`.
fn host_surface(transcript_path: &Path, in_ide: bool) -> Option<&'static str> {
    match brain_owner(transcript_path)?.as_str() {
        "antigravity-cli" => Some("terminal"),
        "antigravity" if in_ide => Some("antigravity-ide"),
        "antigravity" => Some("antigravity-desktop"),
        _ => None,
    }
}

/// `<owner>` in `.gemini/<owner>/brain/...`.
fn brain_owner(path: &Path) -> Option<String> {
    let parts: Vec<_> = path
        .components()
        .map(|part| part.as_os_str().to_string_lossy())
        .collect();
    parts
        .windows(3)
        .find(|window| window[0] == ".gemini" && window[2] == "brain")
        .map(|window| window[1].to_string())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn parse_call(event: &str, tool: &str, args: Value) -> Vec<ParsedHookEvent> {
        let input = json!({
            "hookEventName": event,
            "conversationId": "conv",
            "cwd": "/open/folder",
            "transcriptPath": "/home/u/.gemini/antigravity/brain/conv/transcript.jsonl",
            "modelName": "gemini-4-hydrogen-medium",
            "stepIdx": 2,
            "error": "",
            "toolCall": {"id": "call-1", "name": tool, "args": args},
        })
        .to_string();
        AntigravityPreset.parse(&input, "trace").unwrap()
    }

    #[test]
    fn edits_and_commands_map_to_their_events() {
        for tool in ["write_file", "edit_file"] {
            let pre = parse_call("PreToolUse", tool, json!({"Path": "/repo/a.rs"}));
            let [ParsedHookEvent::PreFileEdit(event)] = pre.as_slice() else {
                panic!("{pre:?}");
            };
            assert_eq!(event.file_paths, [PathBuf::from("/repo/a.rs")]);
            assert_eq!(event.tool_use_id.as_deref(), Some("call-1"));
            assert_eq!(event.context.agent_id.tool, "antigravity");
            assert_eq!(event.context.agent_id.id, "conv");
            assert_eq!(event.context.agent_id.model, "gemini-4-hydrogen-medium");

            let post = parse_call("PostToolUse", tool, json!({"Path": "/repo/a.rs"}));
            assert!(matches!(
                post.as_slice(),
                [ParsedHookEvent::PostFileEdit(_)]
            ));
        }
        let args = json!({"CommandLine": "make"});
        let pre = parse_call("PreToolUse", "run_command", args.clone());
        let [ParsedHookEvent::PreBashCall(event)] = pre.as_slice() else {
            panic!("{pre:?}");
        };
        assert_eq!(event.tool_use_id, "call-1");
        assert_eq!(event.command.as_deref(), Some("make"));
        let post = parse_call("PostToolUse", "run_command", args);
        assert!(matches!(
            post.as_slice(),
            [ParsedHookEvent::PostBashCall(_)]
        ));
    }

    #[test]
    fn other_tools_events_and_brain_files_are_ignored() {
        assert!(parse_call("PostToolUse", "read_file", json!({"Path": "/repo/a"})).is_empty());
        assert!(parse_call("SessionStart", "write_file", json!({"Path": "/repo/a"})).is_empty());
        for dir in ["antigravity", "antigravity-cli", "antigravity-ide"] {
            let path = format!("/home/u/.gemini/{dir}/brain/conv/plan.md");
            assert!(parse_call("PostToolUse", "write_file", json!({"Path": path})).is_empty());
        }
        // A project that merely has a `brain` folder is not Antigravity's.
        let path = json!({"Path": "/repo/antigravity/brain/plan.md"});
        assert_eq!(parse_call("PostToolUse", "write_file", path).len(), 1);
    }

    /// The old VS Code detector's payload. Its model came from a selected setting,
    /// and accepting it would record one edit twice.
    #[test]
    fn the_old_vscode_detector_payload_is_rejected() {
        let input = json!({
            "cwd": "/repo",
            "conversation_id": "conv",
            "model": "Gemini 3.5 Flash (Low)",
            "transcript_path": "/home/u/transcript.jsonl",
            "edited_filepaths": ["a.py"],
        })
        .to_string();
        assert!(AntigravityPreset.parse(&input, "trace").is_err());
    }
}
