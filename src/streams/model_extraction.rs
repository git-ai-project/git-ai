use crate::authorship::working_log::AgentId;
use crate::streams::sweep::StreamFormat;
use crate::streams::types::StreamError;
use serde::Deserialize;
use std::collections::{HashMap, VecDeque};
use std::fs::File;
use std::io::{BufRead, BufReader, Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

const CODEX_HEAD_LINE_BYTES: usize = 50 * 1024;
const CODEX_HEAD_BYTES: u64 = 1024 * 1024;
const CODEX_HEAD_LINES: usize = 20;
const CODEX_CONFIG_BYTES: u64 = 1024 * 1024;
const MAX_COPILOT_SESSION_SCAN_BYTES: u64 = 1024 * 1024;
const MAX_COPILOT_SESSION_JSON_BYTES: u64 = 8 * 1024 * 1024;
const COPILOT_MODEL_CACHE_CAPACITY: usize = 1024;
const COPILOT_MODEL_RETRY_INTERVAL: Duration = Duration::from_secs(5);

pub fn extract_model(
    path: &Path,
    format: StreamFormat,
    session_id: Option<&str>,
) -> Result<Option<String>, StreamError> {
    let model = match format {
        StreamFormat::ClaudeJsonl | StreamFormat::GeminiJsonl => {
            extract_model_from_jsonl_tail(path)
        }
        StreamFormat::CopilotEventStreamJsonl => extract_copilot_cli_model(path),
        StreamFormat::CopilotSessionJson => extract_model_from_copilot_session_json(path),
        StreamFormat::CodexJsonl => Ok(extract_codex_model(path)),
        StreamFormat::AmpThreadJson => extract_model_from_amp_thread_json(path),
        StreamFormat::OpenCodeSqlite => extract_model_from_opencode_sqlite(path, session_id),
        StreamFormat::CopilotOtelSqlite => extract_model_from_copilot_otel_sqlite(path, session_id),
        // Droid uses extract_model_from_droid_settings() with the settings path instead
        _ => Ok(None),
    }?;
    Ok(model.filter(|model| observed_model(model).is_some()))
}

/// Lead rule R-M1: agents send these words when they don't name a model. A closed
/// list of exact words, so a real model name can never be dropped by accident.
const MODE_WORDS: &[&str] = &["", "auto", "copilot/auto", "default", "headless"];

/// `name` if it is a real model name, `None` if it is a mode word.
pub fn observed_model(name: &str) -> Option<&str> {
    let name = name.trim();
    (!MODE_WORDS.contains(&name)).then_some(name)
}

/// The model on the Antigravity transcript record that made the call at `step`.
///
/// Records have no call ID, but steps are numbered: a response at `step_index` N
/// that makes k calls runs them as steps N+1 to N+k, in order. Only that record
/// can answer; a neighbouring record's model is never used.
pub fn antigravity_model_for_step(path: &Path, step: u64, tool_name: &str) -> Option<String> {
    let model_of_call = |line: &[u8]| {
        let record: serde_json::Value = serde_json::from_slice(line).ok()?;
        let position = step.checked_sub(record.get("step_index")?.as_u64()? + 1)?;
        let call = record
            .get("tool_calls")?
            .get(usize::try_from(position).ok()?)?;
        if call.get("name")?.as_str()? != tool_name {
            return None;
        }
        let model = record.get("model").and_then(|model| model.as_str());
        Some(model.unwrap_or_default().to_string())
    };
    let mut file = File::open(path).ok()?;
    let file_size = file.metadata().ok()?.len();
    match scan_jsonl_backward_for_model(
        &mut file,
        file_size,
        JSONL_SCAN_CHUNK_BYTES,
        JSONL_SCAN_MAX_BYTES,
        model_of_call,
    ) {
        BackwardScan::Found(model) => observed_model(&model).map(str::to_string),
        _ => None,
    }
}

pub fn extract_model_from_droid_settings(
    settings_path: &Path,
) -> Result<Option<String>, StreamError> {
    let content = match std::fs::read_to_string(settings_path) {
        Ok(c) => c,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) if e.kind() == std::io::ErrorKind::PermissionDenied => return Ok(None),
        Err(_) => return Ok(None),
    };

    let json: serde_json::Value = match serde_json::from_str(&content) {
        Ok(v) => v,
        Err(_) => return Ok(None),
    };

    Ok(json.get("model").and_then(|v| v.as_str()).map(String::from))
}

fn extract_model_from_jsonl_tail(path: &Path) -> Result<Option<String>, StreamError> {
    let mut file = match File::open(path) {
        Ok(f) => f,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) if e.kind() == std::io::ErrorKind::PermissionDenied => return Ok(None),
        Err(_) => return Ok(None),
    };

    let file_size = match file.metadata() {
        Ok(m) => m.len(),
        Err(_) => return Ok(None),
    };

    if file_size == 0 {
        return Ok(None);
    }

    match scan_jsonl_backward_for_model(
        &mut file,
        file_size,
        JSONL_SCAN_CHUNK_BYTES,
        JSONL_SCAN_MAX_BYTES,
        model_from_jsonl_bytes,
    ) {
        BackwardScan::Found(model) => Ok(Some(model)),
        BackwardScan::ReachedStart => Ok(None),
        // The cap stopped the scan before the file start. Copilot CLI writes
        // `session.model_change` only at session start, so only that event is
        // taken from the head; any other model there could be stale, so it stays
        // unknown rather than guessed.
        BackwardScan::CapReached => Ok(extract_copilot_model_change_from_jsonl_head(path)),
    }
}

/// Claude Code writes large non-message entries (attachments, request blobs,
/// tool lists) that can push the last model line far from the end of the file,
/// so the whole file is scanned backward, bounded by `JSONL_SCAN_MAX_BYTES`.
const JSONL_SCAN_CHUNK_BYTES: u64 = 64 * 1024;
const JSONL_SCAN_MAX_BYTES: u64 = 16 * 1024 * 1024;

#[derive(Debug, PartialEq)]
enum BackwardScan {
    Found(String),
    ReachedStart,
    CapReached,
}

/// Read `file` backward in `chunk` byte steps and return the model of the last
/// line for which `parse` returns one. Lines crossing a chunk boundary are reassembled. After
/// `cap` bytes without a model the scan stops: the partial line at the cut is
/// never parsed, so a cut can never produce a model.
fn scan_jsonl_backward_for_model(
    file: &mut File,
    file_size: u64,
    chunk: u64,
    cap: u64,
    parse: impl Fn(&[u8]) -> Option<String>,
) -> BackwardScan {
    let mut pos = file_size;
    let mut read_total = 0u64;
    // Pieces of the earliest line seen so far, whose start is not read yet, in
    // reverse file order. Kept as pieces so a long line is joined only once.
    let mut pending: Vec<Vec<u8>> = Vec::new();

    while pos > 0 {
        if read_total >= cap {
            return BackwardScan::CapReached;
        }
        let step = chunk.min(pos).min(cap - read_total);
        let start = pos - step;
        let mut buf = vec![0u8; step as usize];
        if file.seek(SeekFrom::Start(start)).is_err() || file.read_exact(&mut buf).is_err() {
            return BackwardScan::ReachedStart;
        }
        read_total += step;
        pos = start;

        let (Some(first_nl), Some(last_nl)) = (
            buf.iter().position(|b| *b == b'\n'),
            buf.iter().rposition(|b| *b == b'\n'),
        ) else {
            pending.push(buf);
            continue;
        };

        // The line that starts after this chunk's last newline is now complete
        // (at the end of the file it may still be being written; it then fails
        // to parse and is skipped, as before).
        let line = join_pending(&buf[last_nl + 1..], &pending);
        if let Some(model) = parse(&line) {
            return BackwardScan::Found(model);
        }
        if first_nl < last_nl
            && let Some(model) = buf[first_nl + 1..last_nl]
                .split(|b| *b == b'\n')
                .rev()
                .find_map(&parse)
        {
            return BackwardScan::Found(model);
        }
        pending = vec![buf[..first_nl].to_vec()];
    }

    // At the file start the pending pieces form the first line, complete.
    match parse(&join_pending(&[], &pending)) {
        Some(model) => BackwardScan::Found(model),
        None => BackwardScan::ReachedStart,
    }
}

fn join_pending(first: &[u8], pending: &[Vec<u8>]) -> Vec<u8> {
    let mut line = Vec::with_capacity(first.len() + pending.iter().map(Vec::len).sum::<usize>());
    line.extend_from_slice(first);
    for piece in pending.iter().rev() {
        line.extend_from_slice(piece);
    }
    line
}

/// Cheap filter: every accepted shape (Claude/Copilot/Gemini `model`,
/// `newModel`; Codex `model`, `model_id`, `modelId`) has one of these bytes.
fn may_hold_model(line: &[u8]) -> bool {
    line.windows(5).any(|w| w == b"model" || w == b"Model")
}

fn model_from_jsonl_bytes(line: &[u8]) -> Option<String> {
    if !may_hold_model(line) {
        return None;
    }
    extract_model_from_jsonl_line(std::str::from_utf8(line).ok()?)
}

fn codex_model_from_bytes(line: &[u8]) -> Option<String> {
    if !may_hold_model(line) {
        return None;
    }
    codex_model_from_line(std::str::from_utf8(line).ok()?)
}

fn extract_model_from_jsonl_line(line: &str) -> Option<String> {
    let trimmed = line.trim();
    if trimmed.is_empty() {
        return None;
    }
    let json: serde_json::Value = serde_json::from_str(trimmed).ok()?;

    if json.get("type").and_then(|v| v.as_str()) == Some("session.model_change")
        && let Some(model) = json
            .get("data")
            .and_then(|d| d.get("newModel"))
            .and_then(|v| v.as_str())
    {
        return Some(model.to_string());
    }

    let candidate = json
        .get("message")
        .and_then(|m| m.get("model"))
        .and_then(|v| v.as_str())
        .or_else(|| json.get("model").and_then(|v| v.as_str()));

    if let Some(model) = candidate
        && model != "<synthetic>"
    {
        return Some(model.to_string());
    }

    None
}

/// Copilot CLI opens a session with `session.model_change` = `auto` and names
/// the model it resolved to in later events. Those resolved models win (newest
/// first). `auto` itself is never a model (rule R-M1).
fn extract_copilot_cli_model(path: &Path) -> Result<Option<String>, StreamError> {
    let Ok(mut file) = File::open(path) else {
        return Ok(None);
    };
    let file_size = file.metadata().map(|m| m.len()).unwrap_or(0);
    if file_size > 0
        && let BackwardScan::Found(model) = scan_jsonl_backward_for_model(
            &mut file,
            file_size,
            JSONL_SCAN_CHUNK_BYTES,
            JSONL_SCAN_MAX_BYTES,
            copilot_cli_resolved_model_from_bytes,
        )
    {
        return Ok(Some(model));
    }
    extract_model_from_jsonl_tail(path)
}

fn copilot_cli_resolved_model_from_bytes(line: &[u8]) -> Option<String> {
    if !may_hold_model(line) {
        return None;
    }
    let json: serde_json::Value = serde_json::from_slice(line).ok()?;
    let data = json.get("data");
    let field = |path: &[&str]| {
        path.iter()
            .try_fold(data?, |value, key| value.get(*key))
            .and_then(|v| v.as_str())
    };
    let model = match json.get("type").and_then(|v| v.as_str())? {
        "assistant.message" | "tool.execution_start" | "tool.execution_complete" => {
            field(&["model"])
        }
        "session.auto_mode_resolved" => field(&["chosenModel"]),
        "session.usage_record" => field(&["usage", "model"]),
        "session.shutdown" | "session.usage_checkpoint" => field(&["currentModel"]),
        "session.model_change" => field(&["newModel"]),
        _ => None,
    }?;
    observed_model(model).map(str::to_string)
}

fn extract_copilot_model_change_from_jsonl_head(path: &Path) -> Option<String> {
    let file = File::open(path).ok()?;
    let reader = BufReader::new(file);
    for line in reader.lines().map_while(Result::ok).take(20) {
        let Ok(json) = serde_json::from_str::<serde_json::Value>(line.trim()) else {
            continue;
        };
        if json.get("type").and_then(|v| v.as_str()) == Some("session.model_change")
            && let Some(model) = extract_model_from_jsonl_line(&line)
        {
            return Some(model);
        }
    }
    None
}

/// Read only bounded transcript windows and the selected local config model.
/// Prompt and response content are never returned or logged.
fn extract_codex_model(path: &Path) -> Option<String> {
    let mut file = match File::open(path) {
        Ok(file) => file,
        Err(_) => return codex_config_model(path),
    };
    let size = file.metadata().ok()?.len();
    match scan_jsonl_backward_for_model(
        &mut file,
        size,
        JSONL_SCAN_CHUNK_BYTES,
        JSONL_SCAN_MAX_BYTES,
        codex_model_from_bytes,
    ) {
        BackwardScan::Found(model) => return Some(model),
        // The whole rollout holds no model: only the selected config is left.
        BackwardScan::ReachedStart => return codex_config_model(path),
        // The cap stopped the scan: try the rollout head, then the config.
        BackwardScan::CapReached => {}
    }

    let mut head = Vec::new();
    File::open(path)
        .ok()?
        .take(CODEX_HEAD_BYTES)
        .read_to_end(&mut head)
        .ok()?;
    if let Some(complete_end) = head.iter().rposition(|byte| *byte == b'\n')
        && let Some(model) = head[..complete_end]
            .split(|byte| *byte == b'\n')
            .take(CODEX_HEAD_LINES)
            .filter(|line| line.len() <= CODEX_HEAD_LINE_BYTES)
            .filter_map(|line| std::str::from_utf8(line).ok())
            .find_map(codex_model_from_line)
    {
        return Some(model);
    }

    codex_config_model(path)
}

fn codex_model_from_line(line: &str) -> Option<String> {
    let value: serde_json::Value = serde_json::from_str(line).ok()?;
    if !matches!(
        value.get("type").and_then(|field| field.as_str()),
        Some("turn_context" | "session_meta")
    ) {
        return None;
    }
    let payload = value.get("payload")?;
    ["model", "model_id", "modelId"].iter().find_map(|key| {
        payload
            .get(*key)
            .and_then(|model| model.as_str())
            .and_then(codex_model_candidate)
    })
}

fn codex_model_candidate(model: &str) -> Option<String> {
    let model = model.trim();
    if model.is_empty()
        || model.eq_ignore_ascii_case("unknown")
        || model.eq_ignore_ascii_case("auto")
        || model == "<synthetic>"
    {
        return None;
    }
    Some(model.to_string())
}

fn codex_config_model(path: &Path) -> Option<String> {
    let configured_home = crate::mdm::utils::codex_home_dir();
    let home = if path.starts_with(&configured_home) {
        configured_home
    } else {
        path.ancestors()
            .find(|ancestor| ancestor.file_name().and_then(|name| name.to_str()) == Some(".codex"))?
            .to_path_buf()
    };
    let file = File::open(home.join("config.toml")).ok()?;
    let mut content = String::new();
    file.take(CODEX_CONFIG_BYTES + 1)
        .read_to_string(&mut content)
        .ok()?;
    if content.len() as u64 > CODEX_CONFIG_BYTES {
        return None;
    }
    let config: toml::Value = toml::from_str(&content).ok()?;
    config
        .get("profile")
        .and_then(toml::Value::as_str)
        .and_then(|profile| config.get("profiles")?.get(profile)?.get("model"))
        .and_then(toml::Value::as_str)
        .and_then(codex_model_candidate)
        .or_else(|| {
            config
                .get("model")
                .and_then(toml::Value::as_str)
                .and_then(codex_model_candidate)
        })
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum CopilotModelEvidence {
    Concrete(String),
    Auto,
}

impl CopilotModelEvidence {
    fn from_model(model: &str) -> Option<Self> {
        let model = model.trim();
        // A model id is a short token. Reject free text before it can become
        // an event field, including malformed session-state prompt content.
        if model.is_empty()
            || model.len() > 128
            || !model
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || b"/._:-".contains(&byte))
        {
            return None;
        }
        let model = model.to_string();
        if model.eq_ignore_ascii_case("copilot/auto") {
            Some(Self::Auto)
        } else if model.eq_ignore_ascii_case("unknown") {
            None
        } else {
            Some(Self::Concrete(model))
        }
    }

    fn model(&self) -> &str {
        match self {
            Self::Concrete(model) => model,
            Self::Auto => "copilot/auto",
        }
    }

    fn is_concrete(&self) -> bool {
        matches!(self, Self::Concrete(_))
    }
}

#[derive(Default)]
struct CopilotModelCandidates {
    latest_request: Option<CopilotModelEvidence>,
    selected: Option<CopilotModelEvidence>,
}

impl CopilotModelCandidates {
    fn record_request(&mut self, request: CopilotRequestModel) {
        let request_model = request
            .model_id
            .as_deref()
            .and_then(CopilotModelEvidence::from_model);
        let resolved_model = request
            .result
            .metadata
            .resolved_model
            .as_deref()
            .and_then(CopilotModelEvidence::from_model);

        let latest_request = match request_model {
            Some(CopilotModelEvidence::Auto) => resolved_model.or(Some(CopilotModelEvidence::Auto)),
            Some(model) => Some(model),
            None => resolved_model,
        };
        if latest_request.is_some() {
            self.latest_request = latest_request;
        }
    }

    fn record_selected(&mut self, model: Option<&str>) {
        if let Some(model) = model.and_then(CopilotModelEvidence::from_model) {
            self.selected = Some(model);
        }
    }

    fn best(self) -> Option<CopilotModelEvidence> {
        self.latest_request.or(self.selected)
    }
}

#[derive(Default, Deserialize)]
#[serde(default, rename_all = "camelCase")]
struct CopilotChatSessionState {
    input_state: CopilotInputState,
    requests: CopilotRequestCandidates,
}

#[derive(Default, Deserialize)]
#[serde(default, rename_all = "camelCase")]
struct CopilotInputState {
    selected_model: CopilotSelectedModel,
}

#[derive(Default, Deserialize)]
#[serde(default)]
struct CopilotSelectedModel {
    identifier: Option<String>,
}

#[derive(Default, Deserialize)]
#[serde(default, rename_all = "camelCase")]
struct CopilotRequestModel {
    model_id: Option<String>,
    result: CopilotRequestResult,
}

#[derive(Default, Deserialize)]
#[serde(default)]
struct CopilotRequestResult {
    metadata: CopilotRequestMetadata,
}

#[derive(Default, Deserialize)]
#[serde(default, rename_all = "camelCase")]
struct CopilotRequestMetadata {
    resolved_model: Option<String>,
}

#[derive(Default)]
struct CopilotRequestCandidates {
    latest: Option<CopilotModelEvidence>,
}

impl<'de> Deserialize<'de> for CopilotRequestCandidates {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        struct RequestVisitor;

        impl<'de> serde::de::Visitor<'de> for RequestVisitor {
            type Value = CopilotRequestCandidates;

            fn expecting(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                formatter.write_str("a Copilot request array")
            }

            fn visit_seq<A>(self, mut sequence: A) -> Result<Self::Value, A::Error>
            where
                A: serde::de::SeqAccess<'de>,
            {
                let mut candidates = CopilotModelCandidates::default();
                while let Some(request) = sequence.next_element::<CopilotRequestModel>()? {
                    candidates.record_request(request);
                }
                Ok(CopilotRequestCandidates {
                    latest: candidates.latest_request,
                })
            }
        }

        deserializer.deserialize_seq(RequestVisitor)
    }
}

#[derive(Default, Deserialize)]
#[serde(default)]
struct CopilotPatchHeader {
    kind: Option<u8>,
    k: Vec<serde_json::Value>,
}

#[derive(Deserialize)]
struct CopilotPatchValue<T> {
    v: T,
}

fn collect_copilot_session_state(
    state: CopilotChatSessionState,
    candidates: &mut CopilotModelCandidates,
) {
    candidates.record_selected(state.input_state.selected_model.identifier.as_deref());
    if state.requests.latest.is_some() {
        candidates.latest_request = state.requests.latest;
    }
}

fn copilot_patch_path_matches(path: &[serde_json::Value], expected: &[&str]) -> bool {
    path.len() == expected.len()
        && path
            .iter()
            .zip(expected)
            .all(|(actual, expected)| actual.as_str() == Some(*expected))
}

fn collect_copilot_jsonl_line(line: &str, candidates: &mut CopilotModelCandidates) {
    let Ok(header) = serde_json::from_str::<CopilotPatchHeader>(line) else {
        return;
    };

    match header.kind {
        Some(0) => {
            if let Ok(patch) =
                serde_json::from_str::<CopilotPatchValue<CopilotChatSessionState>>(line)
            {
                collect_copilot_session_state(patch.v, candidates);
            }
        }
        Some(2) if copilot_patch_path_matches(&header.k, &["requests"]) => {
            if let Ok(patch) =
                serde_json::from_str::<CopilotPatchValue<CopilotRequestCandidates>>(line)
                && patch.v.latest.is_some()
            {
                candidates.latest_request = patch.v.latest;
            }
        }
        Some(1)
            if copilot_patch_path_matches(
                &header.k,
                &["inputState", "selectedModel", "identifier"],
            ) =>
        {
            if let Ok(patch) = serde_json::from_str::<CopilotPatchValue<String>>(line) {
                candidates.record_selected(Some(&patch.v));
            }
        }
        Some(1) if copilot_patch_path_matches(&header.k, &["inputState", "selectedModel"]) => {
            if let Ok(patch) = serde_json::from_str::<CopilotPatchValue<CopilotSelectedModel>>(line)
            {
                candidates.record_selected(patch.v.identifier.as_deref());
            }
        }
        Some(1) if header.k.last().and_then(serde_json::Value::as_str) == Some("modelId") => {
            if let Ok(patch) = serde_json::from_str::<CopilotPatchValue<String>>(line) {
                candidates.record_request(CopilotRequestModel {
                    model_id: Some(patch.v),
                    ..Default::default()
                });
            }
        }
        Some(1) if header.k.last().and_then(serde_json::Value::as_str) == Some("resolvedModel") => {
            if let Ok(patch) = serde_json::from_str::<CopilotPatchValue<String>>(line) {
                candidates.record_request(CopilotRequestModel {
                    result: CopilotRequestResult {
                        metadata: CopilotRequestMetadata {
                            resolved_model: Some(patch.v),
                        },
                    },
                    ..Default::default()
                });
            }
        }
        None => {
            if let Ok(state) = serde_json::from_str::<CopilotChatSessionState>(line) {
                collect_copilot_session_state(state, candidates);
            }
        }
        _ => {}
    }
}

fn extract_model_from_copilot_chat_session(
    path: &Path,
) -> Result<Option<CopilotModelEvidence>, StreamError> {
    let mut file = match File::open(path) {
        Ok(file) => file,
        Err(_) => return Ok(None),
    };
    let mut candidates = CopilotModelCandidates::default();

    if path.extension().and_then(|extension| extension.to_str()) == Some("json") {
        if file.metadata().map_or(true, |metadata| {
            metadata.len() > MAX_COPILOT_SESSION_JSON_BYTES
        }) {
            return Ok(None);
        }
        if let Ok(state) = serde_json::from_reader::<_, CopilotChatSessionState>(BufReader::new(
            file.take(MAX_COPILOT_SESSION_JSON_BYTES + 1),
        )) {
            collect_copilot_session_state(state, &mut candidates);
        }
        return Ok(candidates.best());
    }

    let file_size = match file.metadata() {
        Ok(metadata) => metadata.len(),
        Err(_) => return Ok(None),
    };
    let read_size = file_size.min(MAX_COPILOT_SESSION_SCAN_BYTES);
    let seek_pos = file_size.saturating_sub(read_size);
    if file.seek(SeekFrom::Start(seek_pos)).is_err() {
        return Ok(None);
    }
    let mut tail = Vec::with_capacity(read_size as usize);
    if file.take(read_size).read_to_end(&mut tail).is_err() {
        return Ok(None);
    }
    let tail = if seek_pos > 0 {
        let Some(first_newline) = tail.iter().position(|byte| *byte == b'\n') else {
            return Ok(None);
        };
        &tail[first_newline + 1..]
    } else {
        &tail
    };
    let Ok(tail) = std::str::from_utf8(tail) else {
        return Ok(None);
    };
    for line in tail.lines() {
        let line = line.trim();
        if !line.is_empty() {
            collect_copilot_jsonl_line(line, &mut candidates);
        }
    }

    Ok(candidates.best())
}

fn copilot_chat_session_paths(
    stream_path: &Path,
    chat_session_id: &str,
) -> Option<(PathBuf, PathBuf)> {
    let session_component = Path::new(chat_session_id);
    if chat_session_id.is_empty()
        || session_component.file_name().and_then(|name| name.to_str()) != Some(chat_session_id)
    {
        return None;
    }

    let transcripts_dir = stream_path.parent()?;
    if !transcripts_dir
        .file_name()
        .and_then(|name| name.to_str())
        .is_some_and(|name| name.eq_ignore_ascii_case("transcripts"))
    {
        return None;
    }
    let copilot_dir = transcripts_dir.parent()?;
    if !copilot_dir
        .file_name()
        .and_then(|name| name.to_str())
        .is_some_and(|name| name.eq_ignore_ascii_case("github.copilot-chat"))
    {
        return None;
    }

    let chat_sessions_dir = copilot_dir.parent()?.join("chatSessions");
    Some((
        chat_sessions_dir.join(format!("{chat_session_id}.jsonl")),
        chat_sessions_dir.join(format!("{chat_session_id}.json")),
    ))
}

fn load_copilot_vscode_model(
    stream_path: &Path,
    format: StreamFormat,
    chat_session_id: &str,
) -> Result<Option<CopilotModelEvidence>, StreamError> {
    let session_evidence = if let Some((jsonl_path, json_path)) =
        copilot_chat_session_paths(stream_path, chat_session_id)
    {
        extract_model_from_copilot_chat_session(&jsonl_path)?
            .or(extract_model_from_copilot_chat_session(&json_path)?)
    } else {
        None
    };

    if session_evidence
        .as_ref()
        .is_some_and(CopilotModelEvidence::is_concrete)
    {
        return Ok(session_evidence);
    }

    if let Some(model) = extract_model(stream_path, format, None)?
        .as_deref()
        .and_then(CopilotModelEvidence::from_model)
        && model.is_concrete()
    {
        return Ok(Some(model));
    }

    if let Some(model) =
        extract_model_from_copilot_otel_for_transcript(stream_path, chat_session_id)?
            .as_deref()
            .and_then(CopilotModelEvidence::from_model)
        && model.is_concrete()
    {
        return Ok(Some(model));
    }

    Ok(session_evidence)
}

#[derive(Clone, Debug, Hash, PartialEq, Eq)]
struct CopilotModelCacheKey {
    chat_session_id: String,
    stream_path: PathBuf,
}

#[derive(Default)]
struct CopilotModelCacheEntry {
    concrete_model: Option<String>,
    retryable_model: Option<String>,
    retry_after: Option<Instant>,
}

impl CopilotModelCacheEntry {
    fn cached_model(&self, now: Instant) -> Option<Option<String>> {
        if let Some(model) = &self.concrete_model {
            return Some(Some(model.clone()));
        }
        self.retry_after
            .filter(|retry_after| *retry_after > now)
            .map(|_| self.retryable_model.clone())
    }

    fn store(&mut self, model: Option<CopilotModelEvidence>, now: Instant) -> Option<String> {
        match model {
            Some(CopilotModelEvidence::Concrete(model)) => {
                self.concrete_model = Some(model.clone());
                self.retryable_model = None;
                self.retry_after = None;
                Some(model)
            }
            retryable => {
                let model = retryable.map(|model| model.model().to_string());
                self.retryable_model = model.clone();
                self.retry_after = Some(now + COPILOT_MODEL_RETRY_INTERVAL);
                model
            }
        }
    }
}

struct CopilotModelCache {
    capacity: usize,
    entries: HashMap<CopilotModelCacheKey, Arc<Mutex<CopilotModelCacheEntry>>>,
    insertion_order: VecDeque<CopilotModelCacheKey>,
}

impl CopilotModelCache {
    fn new(capacity: usize) -> Self {
        Self {
            capacity,
            entries: HashMap::with_capacity(capacity),
            insertion_order: VecDeque::with_capacity(capacity),
        }
    }

    fn entry(&mut self, key: CopilotModelCacheKey) -> Arc<Mutex<CopilotModelCacheEntry>> {
        if let Some(entry) = self.entries.get(&key) {
            return Arc::clone(entry);
        }

        while self.entries.len() >= self.capacity.max(1) {
            let Some(oldest) = self.insertion_order.pop_front() else {
                self.entries.clear();
                break;
            };
            self.entries.remove(&oldest);
        }

        let entry = Arc::new(Mutex::new(CopilotModelCacheEntry::default()));
        self.entries.insert(key.clone(), Arc::clone(&entry));
        self.insertion_order.push_back(key);
        entry
    }
}

static COPILOT_MODEL_CACHE: OnceLock<Mutex<CopilotModelCache>> = OnceLock::new();

fn copilot_model_cache_entry(
    stream_path: &Path,
    chat_session_id: &str,
) -> Arc<Mutex<CopilotModelCacheEntry>> {
    let key = CopilotModelCacheKey {
        chat_session_id: chat_session_id.to_string(),
        stream_path: stream_path.to_path_buf(),
    };
    let cache = COPILOT_MODEL_CACHE
        .get_or_init(|| Mutex::new(CopilotModelCache::new(COPILOT_MODEL_CACHE_CAPACITY)));
    cache.lock().map_or_else(
        |_| Arc::new(Mutex::new(CopilotModelCacheEntry::default())),
        |mut cache| cache.entry(key),
    )
}

fn copilot_vscode_transcript_format(stream_path: &Path) -> StreamFormat {
    let path = stream_path.to_string_lossy();
    if stream_path
        .extension()
        .and_then(|extension| extension.to_str())
        == Some("json")
    {
        StreamFormat::CopilotSessionJson
    } else if stream_path
        .extension()
        .and_then(|extension| extension.to_str())
        == Some("jsonl")
        || path.contains("/workspaceStorage/")
        || path.contains("\\workspaceStorage\\")
    {
        StreamFormat::CopilotEventStreamJsonl
    } else {
        StreamFormat::CopilotSessionJson
    }
}

pub(crate) fn extract_cached_copilot_vscode_model(
    stream_path: &Path,
    chat_session_id: &str,
) -> Result<Option<String>, StreamError> {
    let entry = copilot_model_cache_entry(stream_path, chat_session_id);
    let format = copilot_vscode_transcript_format(stream_path);
    let Ok(mut entry) = entry.lock() else {
        return load_copilot_vscode_model(stream_path, format, chat_session_id)
            .map(|model| model.map(|model| model.model().to_string()));
    };
    let now = Instant::now();
    if let Some(model) = entry.cached_model(now) {
        return Ok(model);
    }

    let model = load_copilot_vscode_model(stream_path, format, chat_session_id)?;
    Ok(entry.store(model, now))
}

pub(crate) fn enrich_copilot_agent_model(
    agent_id: &mut AgentId,
    metadata: &HashMap<String, String>,
) {
    if agent_id.tool != "github-copilot"
        || !matches!(
            agent_id.model.trim().to_ascii_lowercase().as_str(),
            "" | "unknown" | "copilot/auto"
        )
    {
        return;
    }
    let Some(stream_path) = metadata
        .get("transcript_path")
        .or_else(|| metadata.get("chat_session_path"))
    else {
        return;
    };
    if let Ok(Some(model)) =
        extract_cached_copilot_vscode_model(Path::new(stream_path), &agent_id.id)
        && let Some(model) = observed_model(&model)
    {
        agent_id.model = model.to_string();
    }
}

/// Extracts the model from VS Code Copilot's `models.json` debug log.
/// Given a transcript path like `.../transcripts/{session_id}.jsonl`,
/// derives `.../debug-logs/{session_id}/models.json` and reads the default model.
pub fn extract_model_from_copilot_models_json(
    stream_path: &Path,
) -> Result<Option<String>, StreamError> {
    let session_id = stream_path
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or("");
    if session_id.is_empty() {
        return Ok(None);
    }

    // transcript: .../transcripts/{session_id}.jsonl
    // models:     .../debug-logs/{session_id}/models.json
    let transcripts_dir = match stream_path.parent() {
        Some(p) => p,
        None => return Ok(None),
    };
    let copilot_chat_dir = match transcripts_dir.parent() {
        Some(p) => p,
        None => return Ok(None),
    };
    let models_path = copilot_chat_dir
        .join("debug-logs")
        .join(session_id)
        .join("models.json");

    let content = match std::fs::read_to_string(&models_path) {
        Ok(c) => c,
        Err(_) => return Ok(None),
    };

    let models: Vec<serde_json::Value> = match serde_json::from_str(&content) {
        Ok(v) => v,
        Err(_) => return Ok(None),
    };

    let model = models.iter().find_map(|m| {
        if m.get("is_chat_default").and_then(|v| v.as_bool()) == Some(true) {
            m.get("id").and_then(|v| v.as_str()).map(String::from)
        } else {
            None
        }
    });

    Ok(model)
}

pub fn extract_model_from_copilot_vscode_transcript(
    stream_path: &Path,
    format: StreamFormat,
    chat_session_id: &str,
) -> Result<Option<String>, StreamError> {
    load_copilot_vscode_model(stream_path, format, chat_session_id)
        .map(|model| model.map(|model| model.model().to_string()))
}

pub fn extract_model_from_copilot_otel_for_transcript(
    stream_path: &Path,
    chat_session_id: &str,
) -> Result<Option<String>, StreamError> {
    let Some(db_path) = resolve_copilot_otel_db_path(stream_path) else {
        return Ok(None);
    };
    extract_model_from_copilot_otel_sqlite(&db_path, Some(chat_session_id))
}

fn resolve_copilot_otel_db_path(stream_path: &Path) -> Option<PathBuf> {
    if let Ok(path) = std::env::var("GIT_AI_COPILOT_OTEL_DB_PATH") {
        let p = PathBuf::from(path);
        if p.exists() {
            return Some(p);
        }
    }

    // transcript: .../User/workspaceStorage/{hash}/GitHub.copilot-chat/transcripts/{id}.jsonl
    // OTEL DB:    .../User/globalStorage/github.copilot-chat/agent-traces.db
    let workspace_storage_root = stream_path.parent()?.parent()?.parent()?.parent()?;
    let user_dir = workspace_storage_root.parent()?;
    let otel_db = user_dir
        .join("globalStorage")
        .join("github.copilot-chat")
        .join("agent-traces.db");

    otel_db.exists().then_some(otel_db)
}

fn extract_model_from_copilot_otel_sqlite(
    path: &Path,
    chat_session_id: Option<&str>,
) -> Result<Option<String>, StreamError> {
    let Some(chat_session_id) = chat_session_id.filter(|s| !s.is_empty()) else {
        return Ok(None);
    };

    let conn = match crate::streams::agents::opencode::open_sqlite_readonly(path) {
        Ok(c) => c,
        Err(_) => return Ok(None),
    };

    let newest_request_model: Option<String> = conn
        .query_row(
            "SELECT request_model FROM spans \
             WHERE chat_session_id = ?1 AND request_model IS NOT NULL AND request_model != '' \
             ORDER BY end_time_ms DESC, span_id DESC LIMIT 1",
            rusqlite::params![chat_session_id],
            |row| row.get(0),
        )
        .ok();

    if newest_request_model.is_some() {
        return Ok(newest_request_model);
    }

    let newest_response_model: Option<String> = conn
        .query_row(
            "SELECT response_model FROM spans \
             WHERE chat_session_id = ?1 AND response_model IS NOT NULL AND response_model != '' \
             ORDER BY end_time_ms DESC, span_id DESC LIMIT 1",
            rusqlite::params![chat_session_id],
            |row| row.get(0),
        )
        .ok();

    Ok(newest_response_model)
}

fn extract_model_from_copilot_session_json(path: &Path) -> Result<Option<String>, StreamError> {
    let file = match File::open(path) {
        Ok(file) => file,
        Err(_) => return Ok(None),
    };
    if file.metadata().map_or(true, |metadata| {
        metadata.len() > MAX_COPILOT_SESSION_JSON_BYTES
    }) {
        return Ok(None);
    }
    let state: CopilotChatSessionState = match serde_json::from_reader(BufReader::new(
        file.take(MAX_COPILOT_SESSION_JSON_BYTES + 1),
    )) {
        Ok(state) => state,
        Err(_) => return Ok(None),
    };
    let mut candidates = CopilotModelCandidates::default();
    collect_copilot_session_state(state, &mut candidates);
    Ok(candidates.best().map(|model| model.model().to_string()))
}

fn extract_model_from_amp_thread_json(path: &Path) -> Result<Option<String>, StreamError> {
    let content = match std::fs::read_to_string(path) {
        Ok(c) => c,
        Err(_) => return Ok(None),
    };

    let json: serde_json::Value = match serde_json::from_str(&content) {
        Ok(v) => v,
        Err(_) => return Ok(None),
    };

    let model = json
        .get("messages")
        .and_then(|v| v.as_array())
        .and_then(|arr| {
            arr.iter().find_map(|msg| {
                msg.get("usage")
                    .and_then(|u| u.get("model"))
                    .and_then(|v| v.as_str())
                    .map(String::from)
            })
        });

    Ok(model)
}

fn extract_model_from_opencode_sqlite(
    path: &Path,
    session_id: Option<&str>,
) -> Result<Option<String>, StreamError> {
    let conn = match crate::streams::agents::opencode::open_sqlite_readonly(path) {
        Ok(c) => c,
        Err(_) => return Ok(None),
    };

    // V2 publishes the assistant's model before executing its tools. Only that model is
    // evidence. Fork rule: never fall back to `session_v2.model`, which is the selection
    // (possibly a configured default) and can change while a tool runs.
    // V1 and V2 sessions can coexist in the same database.
    if let Some(session_id) = session_id
        && crate::streams::agents::opencode::is_v2_session(&conn, session_id)
    {
        let model = conn
            .query_row(
                "SELECT json_extract(data, '$.model.id') FROM session_message \
                 WHERE session_id = ?1 AND type = 'assistant' ORDER BY seq DESC LIMIT 1",
                [session_id],
                |row| row.get::<_, Option<String>>(0),
            )
            .ok()
            .flatten();
        return Ok(model);
    }

    // OpenCode stores model info in two places depending on message role:
    //   User messages:     data.model.modelID  (nested object)
    //   Assistant messages: data.modelID        (top-level string)
    let (query, params): (&str, Vec<Box<dyn rusqlite::types::ToSql>>) = match session_id {
        Some(sid) => (
            "SELECT data FROM message WHERE session_id = ? AND (data LIKE '%\"modelID\"%' OR data LIKE '%\"model\"%') ORDER BY time_updated DESC, id DESC LIMIT 1",
            vec![Box::new(sid.to_string())],
        ),
        None => (
            "SELECT data FROM message WHERE (data LIKE '%\"modelID\"%' OR data LIKE '%\"model\"%') ORDER BY time_updated DESC, id DESC LIMIT 1",
            vec![],
        ),
    };

    let result: Option<String> = conn
        .query_row(query, rusqlite::params_from_iter(params.iter()), |row| {
            row.get::<_, String>(0)
        })
        .ok()
        .and_then(|data| {
            let json: serde_json::Value = serde_json::from_str(&data).ok()?;
            // Try user message format: data.model.modelID
            if let Some(model) = json
                .get("model")
                .and_then(|m| m.get("modelID"))
                .and_then(|v| v.as_str())
            {
                return Some(model.to_string());
            }
            // Try assistant message format: data.modelID
            json.get("modelID")
                .and_then(|v| v.as_str())
                .map(String::from)
        });

    Ok(result)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::{Path, PathBuf};

    fn fixture_path(name: &str) -> PathBuf {
        PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("tests")
            .join("fixtures")
            .join(name)
    }

    fn create_copilot_otel_db(path: &Path) -> rusqlite::Connection {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).unwrap();
        }
        let conn = crate::sqlite::open_with_memory_limits(path).unwrap();
        conn.execute_batch(
            "CREATE TABLE spans (
                span_id TEXT PRIMARY KEY,
                chat_session_id TEXT,
                request_model TEXT,
                response_model TEXT,
                end_time_ms REAL NOT NULL
            );",
        )
        .unwrap();
        conn
    }

    fn insert_copilot_otel_model(
        conn: &rusqlite::Connection,
        span_id: &str,
        chat_session_id: &str,
        request_model: Option<&str>,
        response_model: Option<&str>,
        end_time_ms: f64,
    ) {
        conn.execute(
            "INSERT INTO spans (span_id, chat_session_id, request_model, response_model, end_time_ms)
             VALUES (?1, ?2, ?3, ?4, ?5)",
            rusqlite::params![
                span_id,
                chat_session_id,
                request_model,
                response_model,
                end_time_ms
            ],
        )
        .unwrap();
    }

    fn create_copilot_vscode_workspace() -> (tempfile::TempDir, PathBuf, PathBuf) {
        let dir = tempfile::tempdir().unwrap();
        let user_dir = dir.path().join("User");
        let transcript_path = user_dir
            .join("workspaceStorage")
            .join("workspace-1")
            .join("GitHub.copilot-chat")
            .join("transcripts")
            .join("session-abc.jsonl");
        std::fs::create_dir_all(transcript_path.parent().unwrap()).unwrap();
        std::fs::write(
            &transcript_path,
            r#"{"type":"session.start","data":{"sessionId":"session-abc"}}"#,
        )
        .unwrap();

        let models_path = user_dir
            .join("workspaceStorage")
            .join("workspace-1")
            .join("GitHub.copilot-chat")
            .join("debug-logs")
            .join("session-abc")
            .join("models.json");
        std::fs::create_dir_all(models_path.parent().unwrap()).unwrap();
        std::fs::write(
            &models_path,
            r#"[
                {"id":"claude-sonnet-4","is_chat_default":false},
                {"id":"gpt-4.1","is_chat_default":true}
            ]"#,
        )
        .unwrap();

        let otel_db_path = user_dir
            .join("globalStorage")
            .join("github.copilot-chat")
            .join("agent-traces.db");

        (dir, transcript_path, otel_db_path)
    }

    #[test]
    fn test_extract_model_claude() {
        let path = fixture_path("example-claude-code.jsonl");
        let result = extract_model(&path, StreamFormat::ClaudeJsonl, None).unwrap();
        assert_eq!(result, Some("claude-sonnet-4-20250514".to_string()));
    }

    #[test]
    fn test_extract_model_droid_settings() {
        let path = fixture_path("droid-session.settings.json");
        let result = extract_model_from_droid_settings(&path).unwrap();
        assert_eq!(result, Some("custom:BYOK-GPT-5-MINI-0".to_string()));
    }

    #[test]
    fn test_extract_model_copilot_session() {
        let path = fixture_path("copilot_session_simple.json");
        let result = extract_model(&path, StreamFormat::CopilotSessionJson, None).unwrap();
        assert_eq!(result, Some("copilot/claude-sonnet-4".to_string()));
    }

    #[test]
    fn test_extract_model_copilot_event_stream() {
        let path = fixture_path("copilot_session_event_stream.jsonl");
        let result = extract_model(&path, StreamFormat::CopilotEventStreamJsonl, None).unwrap();
        // No model field in this fixture
        assert_eq!(result, None);
    }

    #[test]
    fn test_extract_model_gemini() {
        let path = fixture_path("gemini-session-simple.jsonl");
        let result = extract_model(&path, StreamFormat::GeminiJsonl, None).unwrap();
        assert_eq!(result, Some("gemini-2.5-flash".to_string()));
    }

    #[test]
    fn test_extract_model_amp() {
        let path = fixture_path("amp-threads/T-019ca1ce-3ae2-7686-a41e-ccc078837f8a.json");
        let result = extract_model(&path, StreamFormat::AmpThreadJson, None).unwrap();
        assert_eq!(result, Some("claude-opus-4-6".to_string()));
    }

    #[test]
    fn test_extract_model_opencode() {
        let path = fixture_path("opencode-sqlite/opencode.db");
        let result = extract_model(
            &path,
            StreamFormat::OpenCodeSqlite,
            Some("test-session-123"),
        )
        .unwrap();
        assert_eq!(result, Some("gpt-5".to_string()));
    }

    #[test]
    fn test_extract_model_opencode_assistant_message_format() {
        let dir = tempfile::TempDir::new().unwrap();
        let db_path = dir.path().join("opencode.db");
        let conn = crate::sqlite::open_with_memory_limits(&db_path).unwrap();
        conn.execute_batch(
            "CREATE TABLE message (id TEXT PRIMARY KEY, session_id TEXT, time_created INTEGER, time_updated INTEGER, data TEXT);
             INSERT INTO message VALUES ('msg-1', 'sess-1', 1000, 1000, '{\"role\":\"assistant\",\"modelID\":\"claude-opus-4-6\",\"providerID\":\"anthropic\"}');",
        ).unwrap();
        drop(conn);

        let result = extract_model(&db_path, StreamFormat::OpenCodeSqlite, Some("sess-1")).unwrap();
        assert_eq!(result, Some("claude-opus-4-6".to_string()));
    }

    #[test]
    fn test_extract_model_opencode_uses_latest_model_after_switch() {
        let dir = tempfile::TempDir::new().unwrap();
        let db_path = dir.path().join("opencode.db");
        let conn = crate::sqlite::open_with_memory_limits(&db_path).unwrap();
        conn.execute_batch(
            "CREATE TABLE message (id TEXT PRIMARY KEY, session_id TEXT, time_created INTEGER, time_updated INTEGER, data TEXT);
             INSERT INTO message VALUES ('msg-1', 'sess-1', 1000, 1000, '{\"role\":\"assistant\",\"modelID\":\"nemotron\"}');
             INSERT INTO message VALUES ('msg-2', 'sess-1', 2000, 2000, '{\"role\":\"assistant\",\"modelID\":\"deepseek-v4\"}');",
        ).unwrap();
        drop(conn);

        let result = extract_model(&db_path, StreamFormat::OpenCodeSqlite, Some("sess-1")).unwrap();
        assert_eq!(result, Some("deepseek-v4".to_string()));
    }

    #[test]
    fn test_extract_model_opencode_v2_ignores_selection_before_first_assistant() {
        let dir = tempfile::TempDir::new().unwrap();
        let db_path = dir.path().join("opencode.db");
        let conn = crate::sqlite::open_with_memory_limits(&db_path).unwrap();
        conn.execute_batch(
            "CREATE TABLE session_v2 (id TEXT PRIMARY KEY, model TEXT);
             CREATE TABLE session_message (session_id TEXT, type TEXT, seq INTEGER, data TEXT);
             INSERT INTO session_v2 VALUES ('sess-1', '{\"providerID\":\"openai\",\"id\":\"selected-model\"}');",
        )
        .unwrap();
        let model =
            || extract_model(&db_path, StreamFormat::OpenCodeSqlite, Some("sess-1")).unwrap();
        assert_eq!(model(), None, "a selected model has not produced anything");

        conn.execute(
            "INSERT INTO session_message VALUES ('sess-1', 'assistant', 1, '{\"model\":{\"id\":\"used-model\"}}')",
            [],
        )
        .unwrap();
        assert_eq!(model(), Some("used-model".into()));
    }

    #[test]
    fn test_extract_model_copilot_cli() {
        let path = fixture_path("copilot_cli_session_events.jsonl");
        let result = extract_model(&path, StreamFormat::CopilotEventStreamJsonl, None).unwrap();
        assert_eq!(result, Some("gpt-4.1".to_string()));
    }

    #[test]
    fn test_extract_model_copilot_cli_no_model() {
        let path = fixture_path("copilot_cli_session_no_model.jsonl");
        let result = extract_model(&path, StreamFormat::CopilotEventStreamJsonl, None).unwrap();
        assert_eq!(result, None);
    }

    #[test]
    fn test_extract_model_missing_file() {
        let path = PathBuf::from("/nonexistent/path/to/file.jsonl");
        let result = extract_model(&path, StreamFormat::ClaudeJsonl, None).unwrap();
        assert_eq!(result, None);
    }

    #[test]
    fn test_extract_model_empty_file() {
        let file = tempfile::NamedTempFile::new().unwrap();
        let result = extract_model(file.path(), StreamFormat::ClaudeJsonl, None).unwrap();
        assert_eq!(result, None);
    }

    // --- Task13b: backward JSONL scan ---

    fn jsonl_header(count: usize) -> String {
        (0..count)
            .map(|i| {
                format!(
                    "{}\n",
                    serde_json::json!({"type": "queue-operation", "seq": i})
                )
            })
            .collect()
    }

    fn assistant_with_model(model: &str) -> String {
        format!(
            "{}\n",
            serde_json::json!({"type": "assistant", "message": {"role": "assistant", "model": model,
                "content": [{"type": "tool_use", "id": "toolu_1", "name": "Bash", "input": {"command": "ls"}}]}})
        )
    }

    fn tool_result() -> String {
        format!(
            "{}\n",
            serde_json::json!({"type": "user", "message": {"role": "user",
                "content": [{"type": "tool_result", "tool_use_id": "toolu_1", "content": "ok"}]}})
        )
    }

    fn attachment(bytes: usize) -> String {
        format!(
            "{}\n",
            serde_json::json!({"type": "attachment", "attachment": {"content": "x".repeat(bytes)}})
        )
    }

    fn jsonl_file(content: &str) -> tempfile::NamedTempFile {
        let mut file = tempfile::NamedTempFile::new().unwrap();
        file.write_all(content.as_bytes()).unwrap();
        file.flush().unwrap();
        file
    }

    fn claude_model(file: &tempfile::NamedTempFile) -> Option<String> {
        extract_model(file.path(), StreamFormat::ClaudeJsonl, None).unwrap()
    }

    use std::io::Write as _;

    #[test]
    fn jsonl_model_found_behind_large_attachment_and_deep_header() {
        // Task13 gate A1 shape: the first model is at line 26 (outside the old
        // 20-line head) and a 60,000-byte attachment pushes it out of the old
        // 51,200-byte tail.
        let content = format!(
            "{}{}{}{}",
            jsonl_header(25),
            assistant_with_model("claude-haiku-5-5"),
            tool_result(),
            attachment(60_000)
        );
        let file = jsonl_file(&content);
        assert_eq!(claude_model(&file).as_deref(), Some("claude-haiku-5-5"));
        for format in [
            StreamFormat::CopilotEventStreamJsonl,
            StreamFormat::GeminiJsonl,
        ] {
            assert_eq!(
                extract_model(file.path(), format, None).unwrap().as_deref(),
                Some("claude-haiku-5-5")
            );
        }
    }

    #[test]
    fn jsonl_returns_last_model_not_first() {
        let content = format!(
            "{}{}{}{}",
            assistant_with_model("claude-opus-5-5"),
            attachment(70_000),
            assistant_with_model("claude-sonnet-5-5"),
            attachment(70_000)
        );
        assert_eq!(
            claude_model(&jsonl_file(&content)).as_deref(),
            Some("claude-sonnet-5-5")
        );
    }

    #[test]
    fn jsonl_without_model_stays_unknown() {
        let content = format!(
            "{}{}{}",
            jsonl_header(30),
            tool_result(),
            attachment(70_000)
        );
        assert_eq!(claude_model(&jsonl_file(&content)), None);
    }

    #[test]
    fn jsonl_with_only_synthetic_model_stays_unknown() {
        let content = format!(
            "{}{}{}{}",
            jsonl_header(3),
            assistant_with_model("<synthetic>"),
            attachment(70_000),
            assistant_with_model("<synthetic>")
        );
        assert_eq!(claude_model(&jsonl_file(&content)), None);
    }

    #[test]
    fn jsonl_attachment_text_mentioning_model_is_not_a_model() {
        // A model name inside content is not a `model` field.
        let line = format!(
            "{}\n",
            serde_json::json!({"type": "attachment", "attachment": {"content": "\"model\":\"gpt-5\""}})
        );
        assert_eq!(claude_model(&jsonl_file(&line)), None);
    }

    #[test]
    fn jsonl_model_beyond_16_mib_cap_stays_unknown() {
        let mut content = assistant_with_model("claude-haiku-5-5");
        // Many lines, so the cut falls mid-file between ordinary lines.
        let filler = attachment(1024 * 1024 - 64);
        for _ in 0..18 {
            content.push_str(&filler);
        }
        assert!(content.len() as u64 > JSONL_SCAN_MAX_BYTES + 1024 * 1024);
        assert_eq!(claude_model(&jsonl_file(&content)), None);
    }

    #[test]
    fn jsonl_copilot_model_change_at_head_survives_cap() {
        // Copilot CLI writes session.model_change only at session start: it is
        // the one head record still taken when the cap stops the scan.
        let model_change = format!(
            "{}\n",
            serde_json::json!({"type": "session.model_change", "data": {"newModel": "gpt-5.5"}})
        );
        let mut content = model_change;
        let filler = attachment(1024 * 1024 - 64);
        for _ in 0..18 {
            content.push_str(&filler);
        }
        let file = jsonl_file(&content);
        assert_eq!(
            extract_model(file.path(), StreamFormat::CopilotEventStreamJsonl, None)
                .unwrap()
                .as_deref(),
            Some("gpt-5.5")
        );
    }

    #[test]
    fn jsonl_line_crossing_chunk_boundaries_is_parsed() {
        let model_line = assistant_with_model("claude-haiku-5-5");
        let content = format!("{}{}{}", jsonl_header(4), model_line, attachment(300));
        let file = jsonl_file(&content);
        let size = content.len() as u64;
        // Every chunk size from 1 byte up to beyond the file: each one cuts the
        // model line, or the lines around it, at a different place.
        for chunk in 1..=size + 1 {
            let mut handle = File::open(file.path()).unwrap();
            assert_eq!(
                scan_jsonl_backward_for_model(
                    &mut handle,
                    size,
                    chunk,
                    JSONL_SCAN_MAX_BYTES,
                    model_from_jsonl_bytes,
                ),
                BackwardScan::Found("claude-haiku-5-5".to_string()),
                "chunk size {chunk}"
            );
        }
    }

    #[test]
    fn jsonl_cap_cutting_the_model_line_never_returns_it() {
        let model_line = assistant_with_model("claude-haiku-5-5");
        let tail = attachment(200);
        let content = format!("{}{}", model_line, tail);
        let file = jsonl_file(&content);
        let size = content.len() as u64;
        // A cap that ends inside the model line must not parse the partial line.
        for cap in (tail.len() as u64 + 1)..size {
            let mut handle = File::open(file.path()).unwrap();
            assert_eq!(
                scan_jsonl_backward_for_model(&mut handle, size, 16, cap, model_from_jsonl_bytes),
                BackwardScan::CapReached,
                "cap {cap}"
            );
        }
        let mut handle = File::open(file.path()).unwrap();
        assert_eq!(
            scan_jsonl_backward_for_model(&mut handle, size, 16, size, model_from_jsonl_bytes),
            BackwardScan::Found("claude-haiku-5-5".to_string())
        );
    }

    // --- Task13c W26: Copilot CLI resolves `auto` to a real model later ---

    fn copilot_jsonl(events: &[serde_json::Value]) -> tempfile::NamedTempFile {
        let content: String = events.iter().map(|event| format!("{event}\n")).collect();
        jsonl_file(&content)
    }

    fn copilot_cli_model(file: &tempfile::NamedTempFile) -> Option<String> {
        extract_model(file.path(), StreamFormat::CopilotEventStreamJsonl, None).unwrap()
    }

    #[test]
    fn copilot_cli_auto_is_replaced_by_the_resolved_model() {
        let file = copilot_jsonl(&[
            serde_json::json!({"type": "session.model_change", "data": {"newModel": "auto"}}),
            serde_json::json!({"type": "session.auto_mode_resolved", "data": {"chosenModel": "mai-code-2-flash"}}),
            serde_json::json!({"type": "assistant.message", "data": {"model": "mai-code-2-flash", "content": "SENTINEL_PRIVATE_REPLY"}}),
            serde_json::json!({"type": "user.message", "data": {"content": "SENTINEL_PRIVATE_PROMPT"}}),
        ]);
        assert_eq!(
            copilot_cli_model(&file).as_deref(),
            Some("mai-code-2-flash")
        );
    }

    #[test]
    fn copilot_cli_each_resolved_field_is_read() {
        let cases = [
            (
                "assistant.message",
                serde_json::json!({"model": "m1"}),
                "m1",
            ),
            (
                "tool.execution_start",
                serde_json::json!({"model": "m2"}),
                "m2",
            ),
            (
                "tool.execution_complete",
                serde_json::json!({"model": "m3"}),
                "m3",
            ),
            (
                "session.auto_mode_resolved",
                serde_json::json!({"chosenModel": "m4"}),
                "m4",
            ),
            (
                "session.usage_record",
                serde_json::json!({"usage": {"model": "m5"}}),
                "m5",
            ),
            (
                "session.shutdown",
                serde_json::json!({"currentModel": "m6"}),
                "m6",
            ),
            (
                "session.usage_checkpoint",
                serde_json::json!({"currentModel": "m7"}),
                "m7",
            ),
        ];
        for (event_type, data, expected) in cases {
            let file = copilot_jsonl(&[
                serde_json::json!({"type": "session.model_change", "data": {"newModel": "auto"}}),
                serde_json::json!({"type": event_type, "data": data}),
            ]);
            assert_eq!(
                copilot_cli_model(&file).as_deref(),
                Some(expected),
                "{event_type}"
            );
        }
    }

    #[test]
    fn observed_model_drops_only_the_exact_mode_words() {
        for word in ["", "  ", "auto", "copilot/auto", "default", "headless"] {
            assert_eq!(observed_model(word), None, "{word:?}");
        }
        for model in [
            "copilot/auto-1",
            "gpt-auto",
            "Auto-Pilot-1",
            "default-model",
            "headless2",
        ] {
            assert_eq!(observed_model(model), Some(model));
        }
    }

    #[test]
    fn copilot_cli_only_auto_is_unknown() {
        // Was `auto` (W26). Lead rule R-M1: a mode word is not a model, so a
        // session that never resolves one has no model.
        let file = copilot_jsonl(&[
            serde_json::json!({"type": "session.model_change", "data": {"newModel": "auto"}}),
            serde_json::json!({"type": "user.message", "data": {"content": "hi"}}),
        ]);
        assert_eq!(copilot_cli_model(&file), None);
    }

    #[test]
    fn copilot_cli_newest_model_change_wins() {
        let file = copilot_jsonl(&[
            serde_json::json!({"type": "session.model_change", "data": {"newModel": "auto"}}),
            serde_json::json!({"type": "assistant.message", "data": {"model": "mai-code-2-flash"}}),
            serde_json::json!({"type": "session.model_change", "data": {"newModel": "gpt-5.5"}}),
        ]);
        assert_eq!(copilot_cli_model(&file).as_deref(), Some("gpt-5.5"));
    }

    #[test]
    fn copilot_fields_do_not_change_claude_parsing() {
        // A Claude transcript line shaped like a Copilot event keeps the old result.
        let file = jsonl_file(&format!(
            "{}\n",
            serde_json::json!({"type": "assistant.message", "data": {"model": "not-claude"}})
        ));
        assert_eq!(claude_model(&file), None);
    }

    #[test]
    fn codex_model_prefers_latest_turn_context_and_ignores_prompt_content() {
        let file = tempfile::NamedTempFile::new().unwrap();
        std::fs::write(
            file.path(),
            "{\"type\":\"session_meta\",\"payload\":{\"model\":\"old-model\",\"prompt\":\"SENTINEL_PRIVATE_PROMPT\"}}\n{\"type\":\"turn_context\",\"payload\":{\"model\":\"actual-model\"}}\n",
        )
        .unwrap();
        assert_eq!(
            extract_model(file.path(), StreamFormat::CodexJsonl, None).unwrap(),
            Some("actual-model".to_string())
        );
    }

    #[test]
    fn codex_model_falls_back_to_selected_profile_and_keeps_absence_unknown() {
        let dir = tempfile::tempdir().unwrap();
        let home = dir.path().join(".codex");
        let session = home.join("sessions/2026/10/23/rollout-test.jsonl");
        std::fs::create_dir_all(session.parent().unwrap()).unwrap();
        std::fs::write(&session, "{\"type\":\"session_meta\",\"payload\":{}}\n").unwrap();
        assert_eq!(
            extract_model(&session, StreamFormat::CodexJsonl, None).unwrap(),
            None
        );
        std::fs::write(
            home.join("config.toml"),
            "model = \"root-model\"\nprofile = \"selected\"\n[profiles.selected]\nmodel = \"profile-model\"\n",
        )
        .unwrap();
        assert_eq!(
            extract_model(&session, StreamFormat::CodexJsonl, None).unwrap(),
            Some("profile-model".to_string())
        );
        std::fs::remove_file(&session).unwrap();
        assert_eq!(
            extract_model(&session, StreamFormat::CodexJsonl, None).unwrap(),
            Some("profile-model".to_string())
        );
    }

    #[test]
    fn codex_model_skips_oversized_head_record_with_bounded_scan() {
        let file = tempfile::NamedTempFile::new().unwrap();
        let mut content = format!("{{\"prompt\":\"{}\"}}\n", "x".repeat(70_000));
        content.push_str("{\"type\":\"session_meta\",\"payload\":{\"model\":\"head-model\"}}\n");
        content.push_str(&"{\"type\":\"other\"}\n".repeat(5000));
        std::fs::write(file.path(), content).unwrap();
        assert_eq!(
            extract_model(file.path(), StreamFormat::CodexJsonl, None).unwrap(),
            Some("head-model".to_string())
        );
    }

    /// Task13b M2: a Codex rollout whose model line sits past the first 20
    /// lines and is followed by more than 50 KB of non-model lines. `main` read
    /// only the last 50 KB plus 20 head lines and returned no model.
    #[test]
    fn codex_model_found_behind_more_than_50_kb_of_later_lines() {
        let dir = tempfile::tempdir().unwrap();
        let rollout = dir.path().join("rollout-task13b.jsonl");
        let mut content = "{\"type\":\"event_msg\",\"payload\":{}}\n".repeat(30);
        content
            .push_str("{\"type\":\"turn_context\",\"payload\":{\"model\":\"codex-deep-model\"}}\n");
        let filler = format!(
            "{{\"type\":\"response_item\",\"payload\":{{\"text\":\"{}\"}}}}\n",
            "x".repeat(1_000)
        );
        content.push_str(&filler.repeat(60));
        assert!(content.len() > 60_000);
        std::fs::write(&rollout, content).unwrap();
        assert_eq!(
            extract_model(&rollout, StreamFormat::CodexJsonl, None).unwrap(),
            Some("codex-deep-model".to_string())
        );
    }

    /// The cap stops the Codex scan; a model only in the rollout head is still
    /// found through the head fallback.
    #[test]
    fn codex_model_at_head_survives_cap() {
        let file = tempfile::NamedTempFile::new().unwrap();
        let mut content =
            "{\"type\":\"session_meta\",\"payload\":{\"model\":\"codex-head-model\"}}\n"
                .to_string();
        let block = format!("{{\"prompt\":\"{}\"}}\n", "x".repeat(1024 * 1024));
        content.push_str(&block.repeat(18));
        std::fs::write(file.path(), content).unwrap();
        assert_eq!(
            extract_model(file.path(), StreamFormat::CodexJsonl, None).unwrap(),
            Some("codex-head-model".to_string())
        );
    }

    #[test]
    fn test_extract_model_droid_settings_missing_file() {
        let path = PathBuf::from("/nonexistent/settings.json");
        let result = extract_model_from_droid_settings(&path).unwrap();
        assert_eq!(result, None);
    }

    #[test]
    fn test_extract_model_unsupported_format_returns_none() {
        let path = fixture_path("example-claude-code.jsonl");
        let result = extract_model(&path, StreamFormat::DroidJsonl, None).unwrap();
        assert_eq!(result, None);
    }

    #[test]
    fn test_extract_model_claude_model_not_on_last_line() {
        let path = fixture_path("claude-model-not-last.jsonl");
        let result = extract_model(&path, StreamFormat::ClaudeJsonl, None).unwrap();
        assert_eq!(result, Some("claude-opus-4-6".to_string()));
    }

    #[test]
    fn test_extract_model_skips_synthetic_model() {
        use std::io::Write;
        let mut file = tempfile::NamedTempFile::new().unwrap();
        writeln!(file, r#"{{"type":"user","message":{{"content":"hello"}}}}"#).unwrap();
        writeln!(file, r#"{{"type":"assistant","message":{{"model":"claude-opus-4-6","content":[{{"type":"text","text":"hi"}}]}}}}"#).unwrap();
        writeln!(file, r#"{{"type":"assistant","message":{{"model":"<synthetic>","content":[{{"type":"text","text":"bye"}}]}}}}"#).unwrap();
        file.flush().unwrap();

        let result = extract_model(file.path(), StreamFormat::ClaudeJsonl, None).unwrap();
        assert_eq!(result, Some("claude-opus-4-6".to_string()));
    }

    #[test]
    fn test_extract_model_copilot_vscode_models_json() {
        let path = fixture_path(
            "copilot_vscode_workspace/GitHub.copilot-chat/transcripts/test-session-abc.jsonl",
        );
        let result = extract_model_from_copilot_models_json(&path).unwrap();
        assert_eq!(result, Some("gpt-4.1".to_string()));
    }

    #[test]
    fn test_extract_model_copilot_vscode_models_json_missing() {
        let path = PathBuf::from("/nonexistent/transcripts/fake-session.jsonl");
        let result = extract_model_from_copilot_models_json(&path).unwrap();
        assert_eq!(result, None);
    }

    #[test]
    fn test_extract_model_copilot_otel_newest_request_model_wins() {
        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("agent-traces.db");
        let conn = create_copilot_otel_db(&db_path);
        insert_copilot_otel_model(
            &conn,
            "span-1",
            "session-abc",
            Some("gpt-4.1"),
            Some("gpt-4.1-2025-04-14"),
            1000.0,
        );
        insert_copilot_otel_model(
            &conn,
            "span-2",
            "session-abc",
            Some("claude-sonnet-4"),
            Some("claude-sonnet-4-20250514"),
            2000.0,
        );
        insert_copilot_otel_model(
            &conn,
            "span-3",
            "session-abc",
            None,
            Some("response-only-newer"),
            3000.0,
        );
        insert_copilot_otel_model(
            &conn,
            "span-4",
            "other-session",
            Some("gpt-5"),
            Some("gpt-5-2026-01-01"),
            4000.0,
        );
        drop(conn);

        let result = extract_model(
            &db_path,
            StreamFormat::CopilotOtelSqlite,
            Some("session-abc"),
        )
        .unwrap();
        assert_eq!(result, Some("claude-sonnet-4".to_string()));
    }

    #[test]
    fn test_extract_model_copilot_otel_falls_back_to_response_model() {
        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("agent-traces.db");
        let conn = create_copilot_otel_db(&db_path);
        insert_copilot_otel_model(
            &conn,
            "span-1",
            "session-abc",
            None,
            Some("gpt-4.1-2025-04-14"),
            1000.0,
        );
        insert_copilot_otel_model(
            &conn,
            "span-2",
            "session-abc",
            None,
            Some("gpt-5-2026-01-01"),
            2000.0,
        );
        drop(conn);

        let result = extract_model(
            &db_path,
            StreamFormat::CopilotOtelSqlite,
            Some("session-abc"),
        )
        .unwrap();
        assert_eq!(result, Some("gpt-5-2026-01-01".to_string()));
    }

    #[test]
    fn test_copilot_chat_session_jsonl_skips_oversized_snapshot() {
        let dir = tempfile::tempdir().unwrap();
        let transcript_path = dir.path().join("large-session.jsonl");
        let oversized_snapshot = serde_json::json!({
            "kind": 0,
            "v": {"padding": "x".repeat(MAX_COPILOT_SESSION_SCAN_BYTES as usize)}
        });
        let request = serde_json::json!({
            "kind": 2,
            "k": ["requests"],
            "v": [{"modelId": "copilot/claude-sonnet-5"}]
        });
        std::fs::write(
            &transcript_path,
            format!("{oversized_snapshot}\n{request}\n"),
        )
        .unwrap();

        let result = extract_model_from_copilot_chat_session(&transcript_path).unwrap();
        assert_eq!(
            result,
            Some(CopilotModelEvidence::Concrete(
                "copilot/claude-sonnet-5".to_string()
            ))
        );
    }

    #[test]
    fn test_copilot_chat_session_jsonl_handles_utf8_at_tail_boundary() {
        let dir = tempfile::tempdir().unwrap();
        let transcript_path = dir.path().join("unicode-session.jsonl");
        let request = format!(
            "{}\n",
            serde_json::json!({
                "kind": 2,
                "k": ["requests"],
                "v": [{"modelId": "copilot/claude-sonnet-5"}]
            })
        );
        let oversized_line_len = MAX_COPILOT_SESSION_SCAN_BYTES as usize + 10 - request.len();
        let mut oversized_line = vec![b'x'; oversized_line_len];
        oversized_line[8..12].copy_from_slice("😀".as_bytes());
        oversized_line.push(b'\n');
        oversized_line.extend_from_slice(request.as_bytes());
        std::fs::write(&transcript_path, oversized_line).unwrap();

        let result = extract_model_from_copilot_chat_session(&transcript_path).unwrap();
        assert_eq!(
            result,
            Some(CopilotModelEvidence::Concrete(
                "copilot/claude-sonnet-5".to_string()
            ))
        );
    }

    #[test]
    fn test_extract_model_copilot_vscode_transcript_prefers_otel_over_models_json() {
        let (_dir, transcript_path, otel_db_path) = create_copilot_vscode_workspace();
        let conn = create_copilot_otel_db(&otel_db_path);
        insert_copilot_otel_model(
            &conn,
            "span-1",
            "session-abc",
            Some("claude-sonnet-4"),
            Some("claude-sonnet-4-20250514"),
            1000.0,
        );
        drop(conn);

        let result = extract_model_from_copilot_vscode_transcript(
            &transcript_path,
            StreamFormat::CopilotEventStreamJsonl,
            "session-abc",
        )
        .unwrap();
        assert_eq!(result, Some("claude-sonnet-4".to_string()));
    }

    #[test]
    fn test_extract_model_copilot_vscode_transcript_ignores_availability_default() {
        let (_dir, transcript_path, _otel_db_path) = create_copilot_vscode_workspace();

        let result = extract_model_from_copilot_vscode_transcript(
            &transcript_path,
            StreamFormat::CopilotEventStreamJsonl,
            "session-abc",
        )
        .unwrap();
        assert_eq!(result, None);
    }

    #[test]
    fn copilot_session_selected_auto_unknown_and_prompt_sentinel() {
        let (_dir, transcript, _otel) = create_copilot_vscode_workspace();
        let session = transcript
            .parent()
            .unwrap()
            .parent()
            .unwrap()
            .parent()
            .unwrap()
            .join("chatSessions/session-abc.jsonl");
        std::fs::create_dir_all(session.parent().unwrap()).unwrap();
        let sentinel = "PRIVATE_PROMPT_SENTINEL_do_not_upload";
        std::fs::write(&session, format!(
            "{}\n",
            serde_json::json!({"kind":0,"v":{"inputState":{"selectedModel":{"identifier":"copilot/claude-sonnet-5"}},"requests":[],"prompt":sentinel,"response":sentinel}})
        )).unwrap();
        let selected = extract_model_from_copilot_vscode_transcript(
            &transcript,
            StreamFormat::CopilotEventStreamJsonl,
            "session-abc",
        )
        .unwrap();
        assert_eq!(selected.as_deref(), Some("copilot/claude-sonnet-5"));
        assert!(!selected.unwrap().contains(sentinel));

        std::fs::write(&session, format!(
            "{}\n",
            serde_json::json!({"kind":0,"v":{"inputState":{"selectedModel":{"identifier":"copilot/auto"}},"requests":[{"modelId":"copilot/auto","result":{"metadata":{"resolvedModel":"gpt-5"}}}],"prompt":sentinel}})
        )).unwrap();
        assert_eq!(
            extract_model_from_copilot_vscode_transcript(
                &transcript,
                StreamFormat::CopilotEventStreamJsonl,
                "session-abc"
            )
            .unwrap()
            .as_deref(),
            Some("gpt-5")
        );

        std::fs::write(&session, format!(
            "{}\n",
            serde_json::json!({"kind":0,"v":{"inputState":{"selectedModel":{"identifier":"unknown"}},"requests":[],"prompt":sentinel}})
        )).unwrap();
        assert_eq!(
            extract_model_from_copilot_vscode_transcript(
                &transcript,
                StreamFormat::CopilotEventStreamJsonl,
                "session-abc"
            )
            .unwrap(),
            None
        );
    }

    #[test]
    fn copilot_session_json_read_is_bounded() {
        let (_dir, transcript, _otel) = create_copilot_vscode_workspace();
        let session = transcript
            .parent()
            .unwrap()
            .parent()
            .unwrap()
            .parent()
            .unwrap()
            .join("chatSessions/session-abc.json");
        std::fs::create_dir_all(session.parent().unwrap()).unwrap();
        let large = serde_json::json!({"inputState":{"selectedModel":{"identifier":"gpt-5"}},"prompt":"x".repeat(MAX_COPILOT_SESSION_SCAN_BYTES as usize)});
        std::fs::write(&session, large.to_string()).unwrap();
        assert_eq!(
            extract_model_from_copilot_vscode_transcript(
                &transcript,
                StreamFormat::CopilotEventStreamJsonl,
                "session-abc"
            )
            .unwrap()
            .as_deref(),
            Some("gpt-5")
        );
        let oversized = serde_json::json!({"inputState":{"selectedModel":{"identifier":"gpt-5"}},"prompt":"x".repeat(MAX_COPILOT_SESSION_JSON_BYTES as usize)});
        std::fs::write(&session, oversized.to_string()).unwrap();
        assert_eq!(
            extract_model_from_copilot_vscode_transcript(
                &transcript,
                StreamFormat::CopilotEventStreamJsonl,
                "session-abc"
            )
            .unwrap(),
            None
        );
    }

    #[test]
    fn test_extract_model_head_fallback_for_large_file() {
        use std::io::Write;
        let mut file = tempfile::NamedTempFile::with_suffix(".jsonl").unwrap();
        // model_change at the start
        writeln!(file, r#"{{"type":"session.start","data":{{"sessionId":"s1"}},"id":"e1","timestamp":"2026-01-01T00:00:00Z","parentId":null}}"#).unwrap();
        writeln!(file, r#"{{"type":"session.model_change","data":{{"newModel":"gpt-4.1"}},"id":"e2","timestamp":"2026-01-01T00:00:01Z","parentId":"e1"}}"#).unwrap();
        // Pad with >50KB of filler events so the model_change falls outside the tail window
        for i in 0..600 {
            writeln!(file, r#"{{"type":"user.message","data":{{"content":"padding message number {} with extra text to make the line longer and push past the fifty kilobyte tail read window boundary"}},"id":"pad-{}","timestamp":"2026-01-01T00:01:{:02}Z","parentId":null}}"#, i, i, i % 60).unwrap();
        }
        file.flush().unwrap();

        let size = std::fs::metadata(file.path()).unwrap().len();
        assert!(
            size > 51200,
            "file must exceed 50KB tail window, got {}",
            size
        );

        let result =
            extract_model(file.path(), StreamFormat::CopilotEventStreamJsonl, None).unwrap();
        assert_eq!(result, Some("gpt-4.1".to_string()));
    }
}
