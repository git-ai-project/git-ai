//! Core types for transcript processing.

use super::model_extraction::observed_model;
use super::watermark::{ByteOffsetWatermark, WatermarkStrategy};
use std::fs::File;
use std::io::{BufRead, BufReader, Read, Seek, SeekFrom};
use std::path::Path;
use std::time::Duration;

/// Result of reading a single line from a JSONL reader.
pub enum JsonlLineState {
    /// End of file reached.
    Eof,
    /// Incomplete line (no trailing newline) — writer still appending.
    Partial,
    /// Complete line ready for processing. Contains bytes read.
    Complete(usize),
}

/// Read a line from a BufReader, detecting partial writes from concurrent writers.
///
/// Returns `Eof` if no more data, `Partial` if the line lacks a trailing newline,
/// or `Complete(bytes)` on success.
pub fn read_jsonl_line(
    reader: &mut impl BufRead,
    line: &mut String,
) -> std::io::Result<JsonlLineState> {
    line.clear();
    let bytes_read = reader.read_line(line)?;
    if bytes_read == 0 {
        return Ok(JsonlLineState::Eof);
    }
    if !line.ends_with('\n') {
        return Ok(JsonlLineState::Partial);
    }
    Ok(JsonlLineState::Complete(bytes_read))
}

/// Errors that can occur during transcript processing.
#[derive(Debug, Clone)]
pub enum StreamError {
    /// Transient errors that should be retried (file locked, network timeout).
    Transient {
        message: String,
        retry_after: Duration,
    },
    /// Parse errors from malformed data (bad JSON, unexpected format).
    Parse { line: usize, message: String },
    /// Fatal errors that cannot be recovered (file deleted, permissions denied).
    Fatal { message: String },
}

impl std::fmt::Display for StreamError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            StreamError::Transient {
                message,
                retry_after,
            } => write!(
                f,
                "Transient error (retry after {:?}): {}",
                retry_after, message
            ),
            StreamError::Parse { line, message } => {
                write!(f, "Parse error at line {}: {}", line, message)
            }
            StreamError::Fatal { message } => write!(f, "Fatal error: {}", message),
        }
    }
}

impl std::error::Error for StreamError {}

/// Batch of transcript events returned by transcript readers after processing.
pub struct StreamBatch {
    /// Raw JSON events from the transcript.
    pub events: Vec<serde_json::Value>,
    /// Updated watermark position after processing this batch.
    pub new_watermark: Box<dyn crate::streams::WatermarkStrategy>,
}

/// The raw event for one turn's tokens, or `None` when none were observed.
///
/// A field the agent didn't report is left out, never sent as zero.
pub fn turn_usage_event(
    kind: &str,
    turn_id: &str,
    model: Option<&str>,
    tokens: &[(&str, Option<u64>)],
) -> Option<serde_json::Value> {
    let used_any = tokens
        .iter()
        .any(|(_, count)| count.is_some_and(|count| count > 0));
    if turn_id.is_empty() || !used_any {
        return None;
    }
    let mut event = serde_json::json!({"type": kind, "turn_id": turn_id});
    if let Some(model) = model.and_then(observed_model) {
        event["model"] = model.into();
    }
    for (name, count) in tokens {
        if let Some(count) = count {
            event[*name] = (*count).into();
        }
    }
    Some(event)
}

/// Read up to `batch_limit` complete JSONL records, starting at a byte offset.
///
/// A line still being written is left for the next read. Errors and log lines
/// never name the file: its path can hold a conversation ID.
pub fn read_jsonl_from_offset(
    path: &Path,
    watermark: &dyn WatermarkStrategy,
    batch_limit: usize,
) -> Result<StreamBatch, StreamError> {
    read_jsonl(path, watermark, batch_limit, false).map(|(batch, _)| batch)
}

/// `read_jsonl_from_offset`, with each event's line number in the file, from 1.
pub fn read_numbered_jsonl_from_offset(
    path: &Path,
    watermark: &dyn WatermarkStrategy,
    batch_limit: usize,
) -> Result<(StreamBatch, Vec<usize>), StreamError> {
    read_jsonl(path, watermark, batch_limit, true)
}

/// Line numbers count from the start of the file only if `number_from_start`,
/// because that reads the lines before the offset again.
fn read_jsonl(
    path: &Path,
    watermark: &dyn WatermarkStrategy,
    batch_limit: usize,
    number_from_start: bool,
) -> Result<(StreamBatch, Vec<usize>), StreamError> {
    let byte_watermark = watermark
        .as_any()
        .downcast_ref::<ByteOffsetWatermark>()
        .ok_or_else(|| StreamError::Fatal {
            message: "JSONL reader requires ByteOffsetWatermark".to_string(),
        })?;

    let start_offset = byte_watermark.0;

    let file = File::open(path).map_err(|e| {
        if e.kind() == std::io::ErrorKind::NotFound {
            StreamError::Fatal {
                message: "Transcript file not found".to_string(),
            }
        } else if e.kind() == std::io::ErrorKind::PermissionDenied {
            StreamError::Fatal {
                message: "Permission denied reading transcript".to_string(),
            }
        } else {
            StreamError::Transient {
                message: format!("Failed to open transcript file: {}", e),
                retry_after: Duration::from_secs(5),
            }
        }
    })?;

    let mut reader = BufReader::new(file);

    let mut line_number = 0;
    if number_from_start {
        line_number =
            count_lines((&mut reader).take(start_offset)).map_err(|e| StreamError::Transient {
                message: format!("I/O error counting lines: {}", e),
                retry_after: Duration::from_secs(5),
            })?;
    }

    reader
        .seek(SeekFrom::Start(start_offset))
        .map_err(|e| StreamError::Transient {
            message: format!("Failed to seek to offset {}: {}", start_offset, e),
            retry_after: Duration::from_secs(5),
        })?;

    let mut events = Vec::with_capacity(batch_limit);
    let mut line_numbers = Vec::with_capacity(batch_limit);
    let mut current_offset = start_offset;

    let mut line = String::new();
    loop {
        match read_jsonl_line(&mut reader, &mut line).map_err(|e| StreamError::Transient {
            message: format!("I/O error reading line: {}", e),
            retry_after: Duration::from_secs(5),
        })? {
            JsonlLineState::Eof => break,
            JsonlLineState::Partial => break,
            JsonlLineState::Complete(bytes_read) => {
                line_number += 1;
                current_offset += bytes_read as u64;
            }
        }

        if line.trim().is_empty() {
            continue;
        }

        let entry: serde_json::Value = match serde_json::from_str(&line) {
            Ok(v) => v,
            Err(e) => {
                tracing::warn!(
                    line = line_number,
                    error = %e,
                    "skipping malformed JSON line"
                );
                continue;
            }
        };

        events.push(entry);
        line_numbers.push(line_number);
        if events.len() >= batch_limit {
            break;
        }
    }

    let new_watermark = Box::new(ByteOffsetWatermark::new(current_offset));

    let batch = StreamBatch {
        events,
        new_watermark,
    };
    Ok((batch, line_numbers))
}

fn count_lines(mut reader: impl BufRead) -> std::io::Result<usize> {
    let mut count = 0;
    loop {
        let buffer = reader.fill_buf()?;
        if buffer.is_empty() {
            return Ok(count);
        }
        count += buffer.iter().filter(|byte| **byte == b'\n').count();
        let length = buffer.len();
        reader.consume(length);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_transient_error_display() {
        let err = StreamError::Transient {
            message: "file locked".to_string(),
            retry_after: Duration::from_secs(5),
        };
        let display = format!("{}", err);
        assert!(display.contains("Transient error"));
        assert!(display.contains("5s"));
        assert!(display.contains("file locked"));
    }

    #[test]
    fn test_parse_error_display() {
        let err = StreamError::Parse {
            line: 42,
            message: "invalid JSON".to_string(),
        };
        let display = format!("{}", err);
        assert!(display.contains("Parse error at line 42"));
        assert!(display.contains("invalid JSON"));
    }

    #[test]
    fn test_fatal_error_display() {
        let err = StreamError::Fatal {
            message: "file deleted".to_string(),
        };
        let display = format!("{}", err);
        assert!(display.contains("Fatal error"));
        assert!(display.contains("file deleted"));
    }

    #[test]
    fn test_error_is_std_error() {
        let err = StreamError::Fatal {
            message: "test".to_string(),
        };
        let _: &dyn std::error::Error = &err;
    }

    #[test]
    fn test_error_clone() {
        let err = StreamError::Transient {
            message: "test".to_string(),
            retry_after: Duration::from_secs(10),
        };
        let cloned = err.clone();
        match cloned {
            StreamError::Transient {
                message,
                retry_after,
            } => {
                assert_eq!(message, "test");
                assert_eq!(retry_after, Duration::from_secs(10));
            }
            _ => panic!("Expected Transient variant"),
        }
    }

    #[test]
    fn test_read_jsonl_line_eof() {
        let data = b"";
        let mut reader = std::io::BufReader::new(&data[..]);
        let mut line = String::new();
        let result = read_jsonl_line(&mut reader, &mut line).unwrap();
        assert!(matches!(result, JsonlLineState::Eof));
    }

    #[test]
    fn test_read_jsonl_line_complete() {
        let data = b"{\"id\":1}\n";
        let mut reader = std::io::BufReader::new(&data[..]);
        let mut line = String::new();
        let result = read_jsonl_line(&mut reader, &mut line).unwrap();
        assert!(matches!(result, JsonlLineState::Complete(9)));
        assert_eq!(line, "{\"id\":1}\n");
    }

    #[test]
    fn test_read_jsonl_line_partial() {
        let data = b"{\"id\":1}";
        let mut reader = std::io::BufReader::new(&data[..]);
        let mut line = String::new();
        let result = read_jsonl_line(&mut reader, &mut line).unwrap();
        assert!(matches!(result, JsonlLineState::Partial));
    }

    #[test]
    fn test_read_jsonl_line_multiple_lines() {
        let data = b"{\"a\":1}\n{\"b\":2}\n";
        let mut reader = std::io::BufReader::new(&data[..]);
        let mut line = String::new();

        let r1 = read_jsonl_line(&mut reader, &mut line).unwrap();
        assert!(matches!(r1, JsonlLineState::Complete(8)));

        let r2 = read_jsonl_line(&mut reader, &mut line).unwrap();
        assert!(matches!(r2, JsonlLineState::Complete(8)));

        let r3 = read_jsonl_line(&mut reader, &mut line).unwrap();
        assert!(matches!(r3, JsonlLineState::Eof));
    }

    #[test]
    fn test_read_jsonl_line_complete_then_partial() {
        let data = b"{\"a\":1}\n{\"b\":2}";
        let mut reader = std::io::BufReader::new(&data[..]);
        let mut line = String::new();

        let r1 = read_jsonl_line(&mut reader, &mut line).unwrap();
        assert!(matches!(r1, JsonlLineState::Complete(8)));

        let r2 = read_jsonl_line(&mut reader, &mut line).unwrap();
        assert!(matches!(r2, JsonlLineState::Partial));
    }
}
