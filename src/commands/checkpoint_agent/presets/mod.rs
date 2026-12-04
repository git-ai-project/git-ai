pub mod parse;

mod agent_v1;
mod ai_tab;
mod amp;
mod antigravity;
mod claude;
mod cline;
mod codex;
mod continue_cli;
mod cursor;
mod droid;
mod firebender;
mod gemini;
mod github_copilot;
mod human;
mod known_human;
mod mock_ai;
mod mock_known_human;
mod opencode;
mod pi;
mod windsurf;

use crate::authorship::working_log::AgentId;
use crate::error::GitAiError;
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::path::PathBuf;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PresetContext {
    pub agent_id: AgentId,
    pub external_session_id: String,
    pub trace_id: String,
    pub cwd: PathBuf,
    pub metadata: HashMap<String, String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub enum ParsedHookEvent {
    PreFileEdit(PreFileEdit),
    PostFileEdit(PostFileEdit),
    PreBashCall(PreBashCall),
    PostBashCall(PostBashCall),
    KnownHumanEdit(KnownHumanEdit),
    UntrackedEdit(UntrackedEdit),
    /// The agent's turn ended: re-read the rest of its (already tracked)
    /// transcript. Attributes nothing.
    TranscriptCatchUp(TranscriptCatchUp),
    /// The agent is about to ask for permission. Attributes nothing.
    PermissionAsked(PermissionAsked),
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PreFileEdit {
    pub context: PresetContext,
    pub file_paths: Vec<PathBuf>,
    pub dirty_files: Option<HashMap<PathBuf, String>>,
    #[serde(default)]
    pub tool_use_id: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PostFileEdit {
    pub context: PresetContext,
    pub file_paths: Vec<PathBuf>,
    pub dirty_files: Option<HashMap<PathBuf, String>>,
    pub stream_source: Option<StreamSource>,
    #[serde(default)]
    pub tool_use_id: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct KnownHumanEdit {
    pub trace_id: String,
    pub cwd: PathBuf,
    pub file_paths: Vec<PathBuf>,
    pub dirty_files: Option<HashMap<PathBuf, String>>,
    pub editor_metadata: HashMap<String, String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TranscriptCatchUp {
    pub transcript_path: PathBuf,
    /// Set when the transcript may not be tracked yet: this session's edit hooks
    /// fired before its transcript was known.
    pub session_id: Option<String>,
    /// The ended turn's tokens, when the hook itself carries them.
    pub turn_usage: Option<serde_json::Value>,
    /// This transcript holds a person's answers to Claude Code's permission prompts.
    pub permission_decisions: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PermissionAsked {
    pub transcript_path: PathBuf,
    pub session_id: String,
    pub turn_id: String,
    pub tool_name: String,
    /// Only for a shell command.
    pub command: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct UntrackedEdit {
    pub trace_id: String,
    pub cwd: PathBuf,
    pub file_paths: Vec<PathBuf>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PreBashCall {
    pub context: PresetContext,
    pub tool_use_id: String,
    #[serde(default)]
    pub command: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PostBashCall {
    pub context: PresetContext,
    pub tool_use_id: String,
    #[serde(default)]
    pub command: Option<String>,
    pub stream_source: Option<StreamSource>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct StreamSource {
    pub path: PathBuf,
    pub format: StreamFormat,
    /// Session ID for this transcript (used to query/create session in DB).
    pub session_id: String,
    /// External thread/conversation ID (agent-specific identifier).
    pub external_session_id: String,
    /// Parent session ID for subagent transcripts.
    #[serde(default)]
    pub external_parent_session_id: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum StreamFormat {
    ClaudeJsonl,
    ContinueJson,
    GeminiJsonl,
    WindsurfJsonl,
    AntigravityJsonl,
    CodexJsonl,
    CursorJsonl,
    DroidJsonl,
    CopilotSessionJson,
    CopilotEventStreamJsonl,
    AmpThreadJson,
    OpenCodeSqlite,
    PiJsonl,
}

impl StreamFormat {
    pub fn watermark_type(self) -> crate::streams::watermark::WatermarkType {
        use crate::streams::watermark::WatermarkType;
        match self {
            Self::ClaudeJsonl
            | Self::CursorJsonl
            | Self::GeminiJsonl
            | Self::WindsurfJsonl
            | Self::AntigravityJsonl
            | Self::CodexJsonl
            | Self::PiJsonl
            | Self::CopilotEventStreamJsonl => WatermarkType::ByteOffset,
            Self::DroidJsonl => WatermarkType::Hybrid,
            Self::CopilotSessionJson | Self::ContinueJson | Self::AmpThreadJson => {
                WatermarkType::RecordIndex
            }
            Self::OpenCodeSqlite => WatermarkType::TimestampCursor,
        }
    }
}

pub trait AgentPreset {
    fn parse(&self, hook_input: &str, trace_id: &str) -> Result<Vec<ParsedHookEvent>, GitAiError>;
}

pub fn resolve_preset(name: &str) -> Result<Box<dyn AgentPreset>, GitAiError> {
    match name {
        "claude" => Ok(Box::new(claude::ClaudePreset)),
        "cline" => Ok(Box::new(cline::ClinePreset)),
        "codex" => Ok(Box::new(codex::CodexPreset)),
        "gemini" => Ok(Box::new(gemini::GeminiPreset)),
        "windsurf" => Ok(Box::new(windsurf::WindsurfPreset)),
        "continue-cli" => Ok(Box::new(continue_cli::ContinueCliPreset)),
        "cursor" => Ok(Box::new(cursor::CursorPreset)),
        "cursor-background" => Ok(Box::new(cursor::CursorBackgroundPreset)),
        "github-copilot" => Ok(Box::new(github_copilot::GithubCopilotPreset)),
        "amp" => Ok(Box::new(amp::AmpPreset)),
        "antigravity" => Ok(Box::new(antigravity::AntigravityPreset)),
        "ai_tab" => Ok(Box::new(ai_tab::AiTabPreset)),
        "firebender" => Ok(Box::new(firebender::FirebenderPreset)),
        "agent-v1" => Ok(Box::new(agent_v1::AgentV1Preset)),
        "droid" => Ok(Box::new(droid::DroidPreset)),
        "opencode" => Ok(Box::new(opencode::OpenCodePreset)),
        "pi" => Ok(Box::new(pi::PiPreset)),
        "human" => Ok(Box::new(human::HumanPreset)),
        "mock_ai" => Ok(Box::new(mock_ai::MockAiPreset)),
        "known_human" => Ok(Box::new(known_human::KnownHumanPreset)),
        "mock_known_human" => Ok(Box::new(mock_known_human::MockKnownHumanPreset)),
        _ => Err(GitAiError::PresetError(format!("Unknown preset: {}", name))),
    }
}
