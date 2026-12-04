//! Reader for the Grok agent host (`~/.grok/agent-host`).
//!
//! Its transcript has Cursor's shape: no line IDs, no times and no model. The model
//! and the tokens are in two small files of the same conversation. Only those two
//! are read, by exact path; the folder also holds the system prompt and a database.

use crate::streams::agent::{Agent, PathResolverKind, StreamDescriptor, file_time_fallback};
use crate::streams::model_extraction::observed_model;
use crate::streams::sweep::{DiscoveredSession, StreamFormat, SweepStrategy};
use crate::streams::types::{
    StreamBatch, StreamError, read_numbered_jsonl_from_offset, turn_usage_event,
};
use crate::streams::watermark::{RecordIndexWatermark, WatermarkStrategy};
use serde_json::Value;
use std::fs::File;
use std::io::Read;
use std::path::{Path, PathBuf};

const USAGE_FILE: &str = "usage.json";
const USAGE_MAX_BYTES: u64 = 4 * 1024 * 1024;
const SELECTED_MODEL_FILE: &str = "grok-session-model";
const SELECTED_MODEL_MAX_BYTES: u64 = 256;

/// The model this conversation used, if Grok's usage file names exactly one.
pub fn used_model(transcript: &Path) -> Option<String> {
    let usage = read_usage(&session_file(transcript, USAGE_FILE)?)?;
    only_model(usage.get("session")?)
}

/// The model selected for this conversation: a setting, so only a fallback.
pub fn selected_model(transcript: &Path) -> Option<String> {
    let path = session_file(transcript, SELECTED_MODEL_FILE)?;
    let name = read_limited(&path, SELECTED_MODEL_MAX_BYTES)?;
    observed_model(&name).map(str::to_string)
}

/// `<host>/projects/<project>/agent-transcripts/<id>/<id>.jsonl` to
/// `<host>/sessions/<id>/<name>`.
fn session_file(transcript: &Path, name: &str) -> Option<PathBuf> {
    let host = transcript
        .ancestors()
        .find(|dir| dir.file_name().is_some_and(|name| name == "projects"))?
        .parent()?;
    Some(
        host.join("sessions")
            .join(transcript.file_stem()?)
            .join(name),
    )
}

/// The usage file, if it is complete and belongs to the conversation of its folder.
fn read_usage(path: &Path) -> Option<Value> {
    let usage: Value = serde_json::from_str(&read_limited(path, USAGE_MAX_BYTES)?).ok()?;
    let conversation = path.parent()?.file_name()?.to_str()?;
    (usage.get("sessionId")?.as_str()? == conversation).then_some(usage)
}

fn read_limited(path: &Path, max_bytes: u64) -> Option<String> {
    let mut text = String::new();
    let file = File::open(path).ok()?;
    file.take(max_bytes + 1).read_to_string(&mut text).ok()?;
    (text.len() as u64 <= max_bytes).then_some(text)
}

fn only_model(totals: &Value) -> Option<String> {
    let mut models = totals.get("modelUsage")?.as_object()?.keys();
    let model = models.next()?;
    models.next().is_none().then_some(())?;
    observed_model(model).map(str::to_string)
}

/// The finished turns numbered from the watermark on. Grok rewrites the whole file,
/// so a half-written one gives no events and is read again later.
fn read_turns(path: &Path, next_turn: u64) -> StreamBatch {
    let usage = read_usage(path);
    let turns = usage
        .as_ref()
        .and_then(|usage| usage.get("turns")?.as_array());
    let mut events = Vec::new();
    let mut new_next_turn = next_turn;
    for turn in turns.into_iter().flatten() {
        let Some((number, ended_at)) = finished_turn(turn) else {
            continue;
        };
        if number < next_turn {
            continue;
        }
        new_next_turn = new_next_turn.max(number + 1);
        let count = |key| turn.get(key).and_then(Value::as_u64);
        let turn_id = turn.get("turnId").and_then(Value::as_str);
        let event = turn_usage_event(
            "grok.turn_usage",
            turn_id.unwrap_or_default(),
            only_model(turn).as_deref(),
            &[
                ("input_tokens", count("inputTokens")),
                ("output_tokens", count("outputTokens")),
                ("cache_read_tokens", count("cachedReadTokens")),
                ("cache_write_tokens", count("cacheCreationTokens")),
                ("reasoning_tokens", count("reasoningTokens")),
            ],
        );
        if let Some(mut event) = event {
            event["ended_at"] = ended_at.into();
            events.push(event);
        }
    }
    StreamBatch {
        events,
        new_watermark: Box::new(RecordIndexWatermark::new(new_next_turn)),
    }
}

/// A finished turn's number and end time, in seconds.
fn finished_turn(turn: &Value) -> Option<(u64, u32)> {
    let ended_at = chrono::DateTime::parse_from_rfc3339(turn.get("endedAt")?.as_str()?).ok()?;
    let seconds = u32::try_from(ended_at.timestamp()).ok()?;
    Some((turn.get("turnNumber")?.as_u64()?, seconds))
}

pub struct GrokAgent;

impl Agent for GrokAgent {
    /// Only transcripts that a hook reported are read; folders are never scanned.
    fn sweep_strategy(&self) -> SweepStrategy {
        SweepStrategy::None
    }

    fn discover_sessions(&self) -> Result<Vec<DiscoveredSession>, StreamError> {
        Ok(Vec::new())
    }

    fn read_incremental(
        &self,
        path: &Path,
        watermark: Box<dyn WatermarkStrategy>,
        session_id: &str,
    ) -> Result<StreamBatch, StreamError> {
        self.read_with_line_numbers(path, watermark, session_id)
            .map(|(batch, _)| batch)
    }

    fn read_with_line_numbers(
        &self,
        path: &Path,
        watermark: Box<dyn WatermarkStrategy>,
        _session_id: &str,
    ) -> Result<(StreamBatch, Vec<usize>), StreamError> {
        match watermark.as_any().downcast_ref::<RecordIndexWatermark>() {
            Some(next_turn) => Ok((read_turns(path, next_turn.0), Vec::new())),
            None => {
                read_numbered_jsonl_from_offset(path, watermark.as_ref(), self.batch_size_hint())
            }
        }
    }

    fn extract_event_ids(&self, event: &Value) -> (Option<String>, Option<String>, Option<String>) {
        let turn_id = event.get("turn_id").and_then(Value::as_str);
        (turn_id.map(str::to_string), None, None)
    }

    fn extract_event_timestamp(
        &self,
        event: &Value,
        file_meta: &std::fs::Metadata,
        is_first_event: bool,
    ) -> u32 {
        event
            .get("ended_at")
            .and_then(Value::as_u64)
            .and_then(|seconds| u32::try_from(seconds).ok())
            .unwrap_or_else(|| file_time_fallback(file_meta, is_first_event))
    }

    fn streams(&self) -> Vec<StreamDescriptor> {
        let descriptor = |stream_kind, format: StreamFormat, path_resolver| StreamDescriptor {
            stream_kind,
            format,
            watermark_type: format.watermark_type(),
            path_resolver,
            shared: false,
            watermark_type_resolver: None,
            format_resolver: None,
        };
        let usage_path = |transcript: &Path| session_file(transcript, USAGE_FILE);
        vec![
            descriptor(
                "transcript",
                StreamFormat::CursorJsonl,
                PathResolverKind::Identity,
            ),
            descriptor(
                "turn_usage",
                StreamFormat::GrokUsageJson,
                PathResolverKind::Custom(Box::new(usage_path)),
            ),
        ]
    }
}
