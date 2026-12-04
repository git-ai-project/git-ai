//! Reader for Antigravity's `transcript.jsonl` (CLI, desktop app and IDE).

use crate::streams::agent::{Agent, PathResolverKind, StreamDescriptor, file_time_fallback};
use crate::streams::sweep::{DiscoveredSession, StreamFormat, SweepStrategy};
use crate::streams::types::{StreamBatch, StreamError, read_jsonl_from_offset};
use crate::streams::watermark::WatermarkStrategy;
use std::path::Path;

pub struct AntigravityAgent;

impl Agent for AntigravityAgent {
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
        _session_id: &str,
    ) -> Result<StreamBatch, StreamError> {
        read_jsonl_from_offset(path, watermark.as_ref(), self.batch_size_hint())
    }

    fn extract_event_timestamp(
        &self,
        event: &serde_json::Value,
        file_meta: &std::fs::Metadata,
        is_first_event: bool,
    ) -> u32 {
        event
            .get("created_at")
            .and_then(|value| value.as_str())
            .and_then(|value| chrono::DateTime::parse_from_rfc3339(value).ok())
            .map(|time| time.timestamp() as u32)
            .unwrap_or_else(|| file_time_fallback(file_meta, is_first_event))
    }

    fn streams(&self) -> Vec<StreamDescriptor> {
        let format = StreamFormat::AntigravityJsonl;
        vec![StreamDescriptor {
            stream_kind: "transcript",
            format,
            watermark_type: format.watermark_type(),
            path_resolver: PathResolverKind::Identity,
            shared: false,
            watermark_type_resolver: None,
            format_resolver: None,
        }]
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::streams::watermark::ByteOffsetWatermark;
    use std::io::Write;

    #[test]
    fn reads_whole_records_with_their_own_time_and_leaves_a_partial_line() {
        let mut file = tempfile::NamedTempFile::new().unwrap();
        let line = r#"{"step_index":0,"type":"USER_INPUT","created_at":"2026-12-03T08:40:28Z"}"#;
        write!(file, "{line}\n{{\"step_index\":1,").unwrap();

        let start = Box::new(ByteOffsetWatermark::new(0));
        let batch = AntigravityAgent
            .read_incremental(file.path(), start, "s")
            .unwrap();
        assert_eq!(batch.events.len(), 1);
        assert_eq!(
            batch.new_watermark.serialize(),
            (line.len() + 1).to_string()
        );
        let meta = file.as_file().metadata().unwrap();
        assert_eq!(
            AntigravityAgent.extract_event_timestamp(&batch.events[0], &meta, true),
            1_796_287_228
        );

        writeln!(file, "\"type\":\"GENERIC\"}}").unwrap();
        let rest = AntigravityAgent
            .read_incremental(file.path(), batch.new_watermark, "s")
            .unwrap();
        assert_eq!(rest.events.len(), 1);
        assert_eq!(rest.events[0]["type"], "GENERIC");
    }
}
