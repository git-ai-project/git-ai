use super::parse;
use super::{
    AgentPreset, ParsedHookEvent, PostBashCall, PostFileEdit, PreBashCall, PreFileEdit,
    PresetContext,
};
use crate::authorship::working_log::AgentId;
use crate::commands::checkpoint_agent::bash_tool::{self, Agent, ToolClass};
use crate::error::GitAiError;
use crate::mdm::utils::{antigravity_app_data_dirs, home_dir};
use serde_json::Value;
use std::collections::HashMap;
use std::fs::File;
use std::io::{Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};

const MAX_TRANSCRIPT_MODEL_SCAN_BYTES: u64 = 256 * 1024;

pub struct AntigravityPreset;

/// Returns the JSON response Antigravity's hook runner expects on stdout:
/// `{"decision":"allow"}` for `PreToolUse` and `{}` for `PostToolUse`.
pub fn hook_stdout_response(event_hint: Option<&str>, hook_input: Option<&str>) -> &'static str {
    let is_pre = match event_hint {
        Some("PreToolUse") => true,
        Some("PostToolUse") => false,
        _ => hook_input
            .and_then(|raw| serde_json::from_str::<Value>(raw).ok())
            .and_then(|v| v.get("hookEventName")?.as_str().map(|e| e == "PreToolUse"))
            .unwrap_or(false),
    };
    if is_pre {
        r#"{"decision":"allow"}"#
    } else {
        "{}"
    }
}

/// Backfill `hookEventName` for older Antigravity versions (< 1.5.4) that omit
/// it from stdin JSON when `--hook-event` was provided on the CLI.
pub fn backfill_hook_event(hook_input: String, event_hint: Option<&str>) -> String {
    let Some(hint) = event_hint else {
        return hook_input;
    };
    let Ok(mut json) = serde_json::from_str::<Value>(&hook_input) else {
        return hook_input;
    };
    if let Some(obj) = json.as_object_mut()
        && !obj.contains_key("hookEventName")
    {
        obj.insert("hookEventName".to_string(), Value::String(hint.to_string()));
        return serde_json::to_string(&json).unwrap_or(hook_input);
    }
    hook_input
}

fn parse_path(raw: &str) -> Option<PathBuf> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    if trimmed.starts_with("file://") {
        return url::Url::parse(trimmed)
            .ok()
            .and_then(|u| u.to_file_path().ok());
    }
    if let Some(rest) = trimmed
        .strip_prefix("~/")
        .or_else(|| trimmed.strip_prefix("~\\"))
    {
        return Some(home_dir().join(rest));
    }
    Some(PathBuf::from(trimmed))
}

fn raw_file_path(tool_args: Option<&Value>) -> Option<PathBuf> {
    parse::optional_str_multi(tool_args?, &["Path", "TargetFile"]).and_then(parse_path)
}

fn resolve_cwd(
    data: &Value,
    tool_args: Option<&Value>,
    is_bash: bool,
) -> Result<Option<String>, GitAiError> {
    if is_bash
        && let Some(cmd_cwd) = tool_args
            .and_then(|a| parse::optional_str_multi(a, &["Cwd", "cwd"]))
            .and_then(parse_path)
    {
        return Ok(Some(cmd_cwd.to_string_lossy().to_string()));
    }
    if let Some(cwd) = parse::optional_str(data, "cwd").and_then(parse_path) {
        return Ok(Some(cwd.to_string_lossy().to_string()));
    }
    if !is_bash
        && let Some(path) = raw_file_path(tool_args)
        && path.is_absolute()
        && let Some(parent) = path.parent()
    {
        return Ok(Some(parent.to_string_lossy().to_string()));
    }
    let workspaces: Vec<PathBuf> = data
        .get("workspacePaths")
        .and_then(|v| v.as_array())
        .map(|arr| {
            arr.iter()
                .filter_map(|v| v.as_str().and_then(parse_path))
                .collect()
        })
        .unwrap_or_default();
    if workspaces.len() == 1 {
        return Ok(Some(workspaces[0].to_string_lossy().to_string()));
    }
    if workspaces.len() > 1 || is_bash {
        return Ok(None);
    }
    Err(GitAiError::PresetError(
        "cwd not found in hook_input".to_string(),
    ))
}

fn is_concrete_model(s: &str) -> bool {
    !s.is_empty() && !s.eq_ignore_ascii_case("auto") && !s.eq_ignore_ascii_case("unknown")
}

/// Read up to `MAX_TRANSCRIPT_MODEL_SCAN_BYTES` from EOF and scan backward for
/// the most recent `PLANNER_RESPONSE.model`.
fn extract_model_from_transcript(path: &Path) -> Option<String> {
    let mut file = File::open(path).ok()?;
    let file_size = file.metadata().ok()?.len();
    if file_size == 0 {
        return None;
    }

    let read_start = file_size.saturating_sub(MAX_TRANSCRIPT_MODEL_SCAN_BYTES);
    file.seek(SeekFrom::Start(read_start)).ok()?;
    let mut buf = Vec::with_capacity((file_size - read_start) as usize);
    file.take(MAX_TRANSCRIPT_MODEL_SCAN_BYTES)
        .read_to_end(&mut buf)
        .ok()?;

    let mut lines = buf.split(|&b| b == b'\n');
    if read_start > 0 {
        lines.next();
    }
    lines.rev().find_map(|raw_line| {
        let json: Value = serde_json::from_slice(raw_line).ok()?;
        if json.get("type").and_then(|v| v.as_str()) != Some("PLANNER_RESPONSE") {
            return None;
        }
        json.get("model")
            .and_then(|v| v.as_str())
            .map(str::trim)
            .filter(|s| is_concrete_model(s))
            .map(ToString::to_string)
    })
}

fn resolve_model(data: &Value, transcript_path: Option<&Path>) -> String {
    if let Some(model) = parse::optional_str(data, "modelName")
        .map(str::trim)
        .filter(|s| is_concrete_model(s))
    {
        return model.to_string();
    }
    transcript_path
        .and_then(extract_model_from_transcript)
        .unwrap_or_else(|| "unknown".to_string())
}

fn extract_file_paths(tool_args: Option<&Value>, cwd: &str, data: &Value) -> Vec<PathBuf> {
    let mut file_paths = match raw_file_path(tool_args) {
        Some(path) if path.is_absolute() => vec![path],
        Some(path) => vec![parse::resolve_absolute(&path.to_string_lossy(), cwd)],
        None => Vec::new(),
    };

    let artifact_dir = parse::optional_str(data, "artifactDirectoryPath").and_then(parse_path);
    // Exclude `<app_data_dir>/brain/` (conversation artifacts) while preserving
    // real Git checkouts under `<app_data_dir>/worktrees/`.
    let internal_brain_dirs: Vec<PathBuf> = antigravity_app_data_dirs()
        .into_iter()
        .map(|dir| dir.join("brain"))
        .collect();

    file_paths.retain(|path| {
        !artifact_dir
            .as_ref()
            .is_some_and(|dir| path.starts_with(dir))
            && !internal_brain_dirs.iter().any(|dir| path.starts_with(dir))
    });
    file_paths
}

impl AgentPreset for AntigravityPreset {
    fn parse(&self, hook_input: &str, trace_id: &str) -> Result<Vec<ParsedHookEvent>, GitAiError> {
        let data: Value = serde_json::from_str(hook_input)
            .map_err(|e| GitAiError::PresetError(format!("Invalid JSON in hook_input: {}", e)))?;

        let hook_event = parse::required_str(&data, "hookEventName")?;
        if !matches!(hook_event, "PreToolUse" | "PostToolUse") {
            return Ok(Vec::new());
        }

        let tool_call = data.get("toolCall");
        let Some(tool_name) = tool_call
            .and_then(|tc| tc.get("name"))
            .and_then(|v| v.as_str())
        else {
            return Ok(Vec::new());
        };

        let tool_class = bash_tool::classify_tool(Agent::Antigravity, tool_name);
        if tool_class == ToolClass::Skip {
            return Ok(Vec::new());
        }

        let is_pre = hook_event == "PreToolUse";
        let is_bash = tool_class == ToolClass::Bash;

        if !is_pre
            && !is_bash
            && parse::optional_str(&data, "error").is_some_and(|e| !e.trim().is_empty())
        {
            return Ok(Vec::new());
        }

        let tool_args = tool_call.and_then(|tc| tc.get("args"));
        let tool_use_id = tool_call
            .and_then(|tc| tc.get("id"))
            .and_then(|v| v.as_str())
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(ToString::to_string);

        if is_bash && tool_use_id.is_none() {
            return Ok(Vec::new());
        }

        let Some(cwd) = resolve_cwd(&data, tool_args, is_bash)? else {
            return Ok(Vec::new());
        };

        let file_paths = if is_bash {
            Vec::new()
        } else {
            let paths = extract_file_paths(tool_args, &cwd, &data);
            if paths.is_empty() {
                return Ok(Vec::new());
            }
            paths
        };

        let conversation_id = parse::required_str(&data, "conversationId")?.to_string();
        let transcript_path = parse::optional_str(&data, "transcriptPath").and_then(parse_path);
        let model = resolve_model(&data, transcript_path.as_deref());
        let command = tool_args
            .and_then(|args| parse::optional_str(args, "CommandLine"))
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(ToString::to_string);

        // Antigravity's `transcript.jsonl` spans an entire conversation without
        // per-turn repository provenance, so keep `stream_source: None` (matching
        // `cline` and `firebender`) while keeping full line-level attribution.
        let context = PresetContext {
            agent_id: AgentId {
                tool: "antigravity".to_string(),
                id: conversation_id.clone(),
                model,
            },
            external_session_id: conversation_id,
            trace_id: trace_id.to_string(),
            cwd: PathBuf::from(&cwd),
            metadata: HashMap::new(),
        };

        let event = match (is_pre, is_bash) {
            (true, true) => ParsedHookEvent::PreBashCall(PreBashCall {
                context,
                tool_use_id: tool_use_id.expect("verified non-empty for bash"),
                command,
            }),
            (false, true) => ParsedHookEvent::PostBashCall(PostBashCall {
                context,
                tool_use_id: tool_use_id.expect("verified non-empty for bash"),
                command,
                stream_source: None,
            }),
            (true, false) => ParsedHookEvent::PreFileEdit(PreFileEdit {
                context,
                file_paths,
                dirty_files: None,
                tool_use_id,
            }),
            (false, false) => ParsedHookEvent::PostFileEdit(PostFileEdit {
                context,
                file_paths,
                dirty_files: None,
                stream_source: None,
                tool_use_id,
            }),
        };

        Ok(vec![event])
    }
}

#[cfg(test)]
mod tests {
    use super::{
        MAX_TRANSCRIPT_MODEL_SCAN_BYTES, backfill_hook_event, extract_model_from_transcript,
        hook_stdout_response, parse_path,
    };
    use crate::commands::checkpoint_agent::presets::{ParsedHookEvent, resolve_preset};
    use crate::mdm::utils::home_dir;
    use serde_json::json;
    use std::io::Write;
    use std::path::Path;
    use tempfile::TempDir;

    fn make_hook_input(
        project_dir: &Path,
        event: &str,
        tool: &str,
        args: serde_json::Value,
    ) -> String {
        let project_str = project_dir.to_string_lossy().to_string();
        json!({
            "hookEventName": event,
            "cwd": project_str,
            "workspacePaths": [project_str],
            "conversationId": "conv-1",
            "modelName": "gemini-3.6-flash-medium",
            "toolCall": {"id": "toolu_01", "name": tool, "args": args}
        })
        .to_string()
    }

    #[test]
    fn test_antigravity_file_edit_and_bash_events() {
        let preset = resolve_preset("antigravity").unwrap();
        let td = TempDir::new().unwrap();
        let project = td.path().join("project");

        let pre = make_hook_input(
            &project,
            "PreToolUse",
            "write_file",
            json!({"Path": "src/main.rs"}),
        );
        match &preset.parse(&pre, "t_pre").unwrap()[0] {
            ParsedHookEvent::PreFileEdit(e) => {
                assert_eq!(e.context.agent_id.tool, "antigravity");
                assert_eq!(e.context.agent_id.model, "gemini-3.6-flash-medium");
                assert_eq!(e.file_paths, vec![project.join("src").join("main.rs")]);
            }
            other => panic!("Expected PreFileEdit, got {:?}", other),
        }

        let target = project.join("src").join("legacy.rs");
        let legacy = make_hook_input(
            &project,
            "PostToolUse",
            "write_to_file",
            json!({"TargetFile": target.to_string_lossy()}),
        );
        match &preset.parse(&legacy, "t_legacy").unwrap()[0] {
            ParsedHookEvent::PostFileEdit(e) => {
                assert_eq!(e.file_paths, vec![target]);
                assert!(e.stream_source.is_none());
            }
            other => panic!("Expected PostFileEdit, got {:?}", other),
        }

        let other_repo = td.path().join("other-repo");
        let bash = make_hook_input(
            &project,
            "PostToolUse",
            "run_command",
            json!({"CommandLine": "echo hi > out.txt", "Cwd": other_repo.to_string_lossy()}),
        );
        match &preset.parse(&bash, "t_bash").unwrap()[0] {
            ParsedHookEvent::PostBashCall(e) => {
                assert_eq!(e.context.cwd, other_repo);
                assert_eq!(e.tool_use_id, "toolu_01");
                assert_eq!(e.command.as_deref(), Some("echo hi > out.txt"));
                assert!(e.stream_source.is_none());
            }
            other => panic!("Expected PostBashCall, got {:?}", other),
        }

        for tool in ["read_file", "search_web", "ask_question"] {
            let skip = make_hook_input(&project, "PostToolUse", tool, json!({}));
            assert!(preset.parse(&skip, "t_skip").unwrap().is_empty());
        }
    }

    #[test]
    fn test_antigravity_fallbacks_filters_and_contracts() {
        let preset = resolve_preset("antigravity").unwrap();
        let td = TempDir::new().unwrap();
        let project = td.path().join("中文项目");

        // Non-ASCII path + failed edit skip + missing bash id skip
        let cjk_file = project.join("main.rs");
        let cjk_input = make_hook_input(
            &project,
            "PostToolUse",
            "edit_file",
            json!({"Path": cjk_file.to_string_lossy()}),
        );
        match &preset.parse(&cjk_input, "t_cjk").unwrap()[0] {
            ParsedHookEvent::PostFileEdit(e) => assert_eq!(e.file_paths, vec![cjk_file]),
            other => panic!("Expected PostFileEdit, got {:?}", other),
        }

        let failed_edit = json!({
            "hookEventName": "PostToolUse",
            "error": "target not found",
            "cwd": project.to_string_lossy(),
            "conversationId": "conv-1",
            "toolCall": {"id": "t1", "name": "edit_file", "args": {"Path": "a.rs"}}
        })
        .to_string();
        assert!(preset.parse(&failed_edit, "t_err").unwrap().is_empty());

        let no_id_bash = json!({
            "hookEventName": "PreToolUse",
            "cwd": project.to_string_lossy(),
            "conversationId": "conv-1",
            "toolCall": {"name": "run_command", "args": {"CommandLine": "echo hi"}}
        })
        .to_string();
        assert!(preset.parse(&no_id_bash, "t_noid").unwrap().is_empty());

        // Artifact dir excluded (including `~/` paths); subagent worktree preserved
        let brain_dir = home_dir()
            .join(".gemini")
            .join("antigravity-cli")
            .join("brain")
            .join("c1");
        let art_input = json!({
            "hookEventName": "PostToolUse",
            "cwd": td.path().to_string_lossy(),
            "conversationId": "c1",
            "artifactDirectoryPath": "~/.gemini/antigravity-cli/brain/c1",
            "toolCall": {"id": "t2", "name": "write_file", "args": {"Path": "~/.gemini/antigravity-cli/brain/c1/plan.md"}}
        })
        .to_string();
        assert!(preset.parse(&art_input, "t_art").unwrap().is_empty());
        assert_eq!(
            parse_path("~/.gemini/antigravity-cli/transcript.jsonl"),
            Some(home_dir().join(".gemini/antigravity-cli/transcript.jsonl"))
        );

        let wt_file = home_dir()
            .join(".gemini")
            .join("antigravity-cli")
            .join("worktrees")
            .join("s1")
            .join("lib.rs");
        let wt_input = json!({
            "hookEventName": "PostToolUse",
            "cwd": wt_file.parent().unwrap().to_string_lossy(),
            "conversationId": "c1",
            "artifactDirectoryPath": brain_dir.to_string_lossy(),
            "toolCall": {"id": "t3", "name": "edit_file", "args": {"Path": wt_file.to_string_lossy()}}
        })
        .to_string();
        match &preset.parse(&wt_input, "t_wt").unwrap()[0] {
            ParsedHookEvent::PostFileEdit(e) => assert_eq!(e.file_paths, vec![wt_file]),
            other => panic!("Expected PostFileEdit, got {:?}", other),
        }

        // file:/// URI decoding
        let spaced = td.path().join("hello world.rs");
        let uri = url::Url::from_file_path(&spaced).unwrap().to_string();
        let uri_input = json!({
            "hookEventName": "PostToolUse",
            "conversationId": "c1",
            "toolCall": {"id": "t4", "name": "edit_file", "args": {"Path": uri}}
        })
        .to_string();
        match &preset.parse(&uri_input, "t_uri").unwrap()[0] {
            ParsedHookEvent::PostFileEdit(e) => assert_eq!(e.file_paths, vec![spaced]),
            other => panic!("Expected PostFileEdit, got {:?}", other),
        }

        // Bounded backward model extraction after switch + budget exhaustion
        let mut transcript = tempfile::NamedTempFile::with_suffix(".jsonl").unwrap();
        writeln!(
            transcript,
            r#"{{"type":"PLANNER_RESPONSE","model":"model-a"}}"#
        )
        .unwrap();
        writeln!(
            transcript,
            r#"{{"type":"PLANNER_RESPONSE","model":"model-b"}}"#
        )
        .unwrap();
        writeln!(
            transcript,
            r#"{{"type":"PLANNER_RESPONSE","model":"auto"}}"#
        )
        .unwrap();
        transcript.flush().unwrap();
        assert_eq!(
            extract_model_from_transcript(transcript.path()),
            Some("model-b".to_string())
        );

        let pad = "x".repeat(512);
        for i in 0..600 {
            writeln!(
                transcript,
                r#"{{"step":{i},"type":"GENERIC","content":"{pad}"}}"#
            )
            .unwrap();
        }
        transcript.flush().unwrap();
        assert!(
            std::fs::metadata(transcript.path()).unwrap().len() > MAX_TRANSCRIPT_MODEL_SCAN_BYTES
        );
        assert_eq!(extract_model_from_transcript(transcript.path()), None);

        // Stdout response & backfill contracts
        assert_eq!(
            hook_stdout_response(Some("PreToolUse"), None),
            r#"{"decision":"allow"}"#
        );
        assert_eq!(hook_stdout_response(Some("PostToolUse"), None), "{}");
        assert_eq!(
            hook_stdout_response(None, Some(r#"{"hookEventName":"PreToolUse"}"#)),
            r#"{"decision":"allow"}"#
        );
        assert!(
            backfill_hook_event(r#"{"conversationId":"c1"}"#.to_string(), Some("PreToolUse"))
                .contains(r#""hookEventName":"PreToolUse""#)
        );
    }
}
