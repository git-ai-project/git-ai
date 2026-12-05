//! A person's answers to Claude Code's permission prompts.
//!
//! Claude Code's hooks report no answers, but its transcript records each one on
//! the result line of the tool call. Only the transcript that the `Stop` hook
//! reports is read, and only the call's IDs, tool name, time and answer are kept.

use crate::error::GitAiError;
use crate::metrics::delivery::MetricDeliveryHealthBinding;
use crate::security::activation::SecurityLeaseContext;
use crate::security::delivery_queue::SecurityRecordQueue;
use crate::security::person_decisions::{DecisionBatch, PersonAnswer};
use crate::security::records::{PermissionJoinTracker, record_id};
use crate::streams::types::read_jsonl_from_offset;
use crate::streams::watermark::ByteOffsetWatermark;
use serde_json::Value;
use std::collections::{BTreeSet, HashMap};
use std::path::{Path, PathBuf};
use std::sync::Mutex;

pub(crate) const CLAUDE_CODE: &str = "claude-code";
const LINES_PER_BATCH: usize = 1_000;

static NOTED_TRANSCRIPTS: Mutex<BTreeSet<PathBuf>> = Mutex::new(BTreeSet::new());

/// Remembers a transcript whose turn ended, for the next security poll.
pub fn note_transcript(path: PathBuf) {
    if let Ok(mut noted) = NOTED_TRANSCRIPTS.lock() {
        noted.insert(path);
    }
}

pub(crate) fn poll_noted_transcripts(
    queue: &mut SecurityRecordQueue,
    leases: &dyn SecurityLeaseContext,
    binding: Option<&MetricDeliveryHealthBinding>,
    joins: &mut PermissionJoinTracker,
    now: u64,
) -> Result<(), GitAiError> {
    let noted = NOTED_TRANSCRIPTS
        .lock()
        .map(|mut noted| std::mem::take(&mut *noted))
        .unwrap_or_default();
    for path in noted {
        // One unreadable transcript must not stop the others. Its offset is kept.
        if poll_claude_decisions(&path, queue, leases, binding, joins, now).is_err() {
            tracing::warn!("reading permission decisions failed");
        }
    }
    Ok(())
}

/// Queues the decisions added to one transcript since it was last read.
pub fn poll_claude_decisions(
    path: &Path,
    queue: &mut SecurityRecordQueue,
    leases: &dyn SecurityLeaseContext,
    binding: Option<&MetricDeliveryHealthBinding>,
    joins: &mut PermissionJoinTracker,
    now: u64,
) -> Result<(), GitAiError> {
    let (Some(_), Some(binding)) = (leases.current(), binding) else {
        return Ok(());
    };
    let transcript = record_id("transcript", &[&path.to_string_lossy()]);
    loop {
        let start = ByteOffsetWatermark::new(queue.transcript_offset(&transcript)?);
        let read = |limit| {
            read_jsonl_from_offset(path, &start, limit)
                .map_err(|error| GitAiError::Generic(error.to_string()))
        };
        let mut batch = read(LINES_PER_BATCH)?;
        let at_end = batch.events.len() < LINES_PER_BATCH;
        let settled = settled_lines(&batch.events, at_end);
        if settled == 0 {
            return Ok(());
        }
        if settled < batch.events.len() {
            batch = read(settled)?;
        }

        let mut found = DecisionBatch::default();
        for decision in decisions(&batch.events) {
            match decision {
                Decision::Person(answer) => found.add(&answer, queue, leases, joins)?,
                Decision::Automatic => found.count(CLAUDE_CODE, "automatic"),
                Decision::Unproven => found.count(CLAUDE_CODE, "unproven"),
            }
        }
        let offset = batch
            .new_watermark
            .as_any()
            .downcast_ref::<ByteOffsetWatermark>()
            .map_or(start.0, |offset| offset.0);
        queue.commit_transcript(&transcript, offset, &found, binding, now)?;
        if at_end {
            return Ok(());
        }
    }
}

/// How many lines can be decided now. The last reply that called tools waits until
/// all its results are there, because a refusal depends on the other calls in it.
fn settled_lines(lines: &[Value], at_end: bool) -> usize {
    let Some(last) = lines
        .iter()
        .rev()
        .find(|line| tool_uses(line).next().is_some())
        .and_then(message_id)
    else {
        return lines.len();
    };
    let of_last = || lines.iter().filter(|line| message_id(line) == Some(last));
    let finished = of_last().flat_map(tool_uses).all(|call| {
        lines
            .iter()
            .filter_map(tool_result_id)
            .any(|id| text(call, "id") == Some(id))
    });
    if at_end && finished {
        return lines.len();
    }
    let first = lines
        .iter()
        .position(|line| message_id(line) == Some(last))
        .unwrap_or(0);
    // A single reply longer than a batch can't be held back.
    if first == 0 && !at_end {
        lines.len()
    } else {
        first
    }
}

enum Decision<'a> {
    Person(PersonAnswer<'a>),
    /// A rule, mode, hook or classifier answered.
    Automatic,
    /// Nothing proves that a person answered this call.
    Unproven,
}

fn decisions(lines: &[Value]) -> Vec<Decision<'_>> {
    // Tool call ID -> (the reply it is in, tool name)
    let calls = lines
        .iter()
        .flat_map(|line| tool_uses(line).map(move |call| (line, call)))
        .filter_map(|(line, call)| {
            Some((text(call, "id")?, (message_id(line)?, text(call, "name")?)))
        })
        .collect::<HashMap<_, _>>();
    let mut stopped = HashMap::<&str, usize>::new();
    for line in lines.iter().filter(|line| is_stopped(line)) {
        if let Some((message, _)) = tool_result_id(line).and_then(|id| calls.get(id)) {
            *stopped.entry(message).or_default() += 1;
        }
    }

    lines
        .iter()
        .filter(|line| {
            line.get("permissionDecision").is_some() || line.get("toolDenialKind").is_some()
        })
        .filter_map(|line| {
            // A branched session repeats the lines of the one it came from.
            if line.get("forkedFrom").is_some() {
                return None;
            }
            let id = tool_result_id(line)?;
            let Some((message, tool_name)) = calls.get(id) else {
                return Some(Decision::Unproven);
            };
            // Answering a question gives no permission.
            if *tool_name == "AskUserQuestion" {
                return None;
            }
            let only_one_stopped = stopped.get(message) == Some(&1);
            Some(match answer(line, only_one_stopped) {
                Answer::Automatic => Decision::Automatic,
                Answer::Unproven => Decision::Unproven,
                Answer::Approved => person(line, id, tool_name, true),
                Answer::Denied => person(line, id, tool_name, false),
            })
        })
        .collect()
}

enum Answer {
    Approved,
    Denied,
    Automatic,
    Unproven,
}

/// `only_one_stopped`: no other call in the same reply was refused or stopped.
/// Esc marks every waiting call as `user-rejected`, also those nobody was asked about.
fn answer(line: &Value, only_one_stopped: bool) -> Answer {
    if !has_person_at_prompt(line) {
        return Answer::Unproven;
    }
    if let Some(decision) = line.get("permissionDecision") {
        let by_rule = decision.get("reasonType").is_some() || decision.get("ruleSource").is_some();
        return match (text(decision, "decision"), text(decision, "source")) {
            (_, Some("config" | "hook" | "classifier")) => Answer::Automatic,
            (_, Some("user_temporary" | "user_permanent" | "user_reject")) if by_rule => {
                Answer::Automatic
            }
            (Some("accept"), Some("user_temporary")) => Answer::Approved,
            (Some("reject"), Some("user_reject")) => Answer::Denied,
            // The person stopped the turn while this call's question was open.
            (Some("reject"), Some("user_abort"))
                if only_one_stopped && line.get("toolDenialAfterRun").is_none() =>
            {
                Answer::Denied
            }
            // `user_permanent` is also recorded when a saved answer is used again.
            _ => Answer::Unproven,
        };
    }
    match text(line, "toolDenialKind") {
        Some("user-rejected")
            if only_one_stopped
                && line.get("toolDenialBeforeRun") == Some(&Value::Bool(true))
                && [
                    "toolDenialAfterRun",
                    "toolDenialFromHost",
                    "toolDenialUnanswered",
                ]
                .iter()
                .all(|flag| line.get(*flag).is_none()) =>
        {
            Answer::Denied
        }
        Some("user-rejected" | "interrupted" | "cancelled") => Answer::Unproven,
        _ => Answer::Automatic,
    }
}

/// `claude -p`, SDK programs, CI and background sessions record the same words
/// when there was nobody to ask.
fn has_person_at_prompt(line: &Value) -> bool {
    matches!(
        text(line, "entrypoint"),
        Some("cli" | "claude-vscode" | "claude-desktop")
    ) && line.get("entrypointInherited").is_none()
        && line.get("sessionKind").is_none()
}

fn person<'a>(
    line: &'a Value,
    tool_call_id: &'a str,
    tool_name: &'a str,
    approved: bool,
) -> Decision<'a> {
    Decision::Person(PersonAnswer {
        source_agent: CLAUDE_CODE,
        key: tool_call_id.to_string(),
        approved,
        session_id: text(line, "sessionId").unwrap_or_default(),
        tool_call_id: Some(tool_call_id),
        tool_name,
        timestamp: text(line, "timestamp").unwrap_or_default(),
    })
}

fn is_stopped(line: &Value) -> bool {
    matches!(
        text(line, "toolDenialKind"),
        Some("user-rejected" | "interrupted" | "cancelled")
    )
}

fn text<'a>(value: &'a Value, key: &str) -> Option<&'a str> {
    value.get(key).and_then(Value::as_str)
}

fn message_id(line: &Value) -> Option<&str> {
    line.pointer("/message/id").and_then(Value::as_str)
}

fn blocks<'a>(line: &'a Value, kind: &'static str) -> impl Iterator<Item = &'a Value> {
    line.pointer("/message/content")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter(move |block| text(block, "type") == Some(kind))
}

fn tool_uses(line: &Value) -> impl Iterator<Item = &Value> {
    blocks(line, "tool_use")
}

fn tool_result_id(line: &Value) -> Option<&str> {
    blocks(line, "tool_result")
        .next()
        .and_then(|block| text(block, "tool_use_id"))
}
