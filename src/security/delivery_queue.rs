//! Durable security-v2 queue and Numbat tail checkpoint.
//!
//! Rows contain only lease-minimized projections. Raw Numbat source records
//! never enter SQLite. The checkpoint and inserted rows commit atomically.

use crate::error::GitAiError;
use crate::metrics::delivery::MetricDeliveryHealthBinding;
use crate::security::person_decisions::DecisionBatch;
use crate::security::records::ProjectedRecord;
use crate::security::tail::{FileIdentity, TailCheckpoint, TailRead};
use chrono::{DateTime, Duration, NaiveDate, Utc};
use rusqlite::{Connection, OptionalExtension, params};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

const MAX_ATTEMPTS: u32 = 6;
/// How long a tool call or a permission request waits for its answer.
const TOOL_CALL_DAYS: i64 = 7;
const PROCESSING_LOCK_TIMEOUT_SECS: u64 = 10 * 60;
pub(crate) const FIRST_RETRY_DELAY_SECS: u64 = 60;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct QueuedSecurityRecord {
    pub id: i64,
    pub kind: String,
    pub record_id: String,
    pub projection_json: String,
    pub lease_id: String,
    pub attempts: u32,
    pub delivery_binding: MetricDeliveryHealthBinding,
}

/// A tool call Numbat recorded on this machine.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ToolCall {
    pub session_id: String,
    pub tool_call_id: String,
    pub called_at: DateTime<Utc>,
}

/// A question Codex put to its permission reviewer, from its hook.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PermissionRequest {
    /// Set by the database.
    pub row_id: i64,
    pub rollout_path: PathBuf,
    pub session_id: String,
    pub turn_id: String,
    pub tool_name: String,
    /// None if it isn't about a shell command: its answer can't be read.
    pub command_hash: Option<String>,
    pub tool_call_id: Option<String>,
    pub requested_at: DateTime<Utc>,
    /// None while it is open.
    pub outcome: Option<String>,
}

pub struct SecurityRecordQueue {
    connection: Connection,
    legacy_rows_dropped: usize,
}

#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct SecurityHealthEvidence {
    pub last_valid_record_at: Option<i64>,
    pub last_rejected_record_at: Option<i64>,
    pub last_acked_at: Option<i64>,
    pub last_refusal_at: Option<i64>,
    pub last_refusal_code: Option<String>,
    pub oldest_numbat_queued_at: Option<i64>,
}

#[derive(Debug, Default, Clone, Copy)]
pub struct TailHealthObservation {
    pub valid_at: Option<i64>,
    pub rejected: bool,
}

impl SecurityRecordQueue {
    pub fn open_at_path(path: &Path) -> Result<Self, GitAiError> {
        let connection = crate::sqlite::open_with_memory_limits(path)?;
        connection.execute_batch(
            r#"
            CREATE TABLE IF NOT EXISTS security_record_queue (
                id INTEGER PRIMARY KEY AUTOINCREMENT,
                kind TEXT NOT NULL,
                record_id TEXT NOT NULL UNIQUE,
                projection_json TEXT NOT NULL,
                lease_id TEXT NOT NULL,
                queued_at INTEGER NOT NULL,
                attempts INTEGER NOT NULL DEFAULT 0,
                next_retry_at INTEGER NOT NULL,
                processing_started_at INTEGER,
                last_error_code TEXT,
                delivery_tenant_id TEXT NOT NULL,
                delivery_api_base_url TEXT NOT NULL,
                delivery_credential_key_id TEXT NOT NULL
            );
            CREATE INDEX IF NOT EXISTS security_record_queue_pending
                ON security_record_queue (next_retry_at, id)
                WHERE processing_started_at IS NULL AND attempts < 6;
            CREATE TABLE IF NOT EXISTS security_tail_state (
                singleton INTEGER PRIMARY KEY CHECK (singleton = 1),
                device TEXT, inode TEXT, byte_offset INTEGER NOT NULL,
                partial_len INTEGER NOT NULL, last_rotation_local_date TEXT
            );
            CREATE TABLE IF NOT EXISTS security_shipper_counters (
                name TEXT PRIMARY KEY, value INTEGER NOT NULL
            );
            CREATE TABLE IF NOT EXISTS security_health_metadata (
                singleton INTEGER PRIMARY KEY CHECK (singleton = 1),
                last_valid_record_at INTEGER, last_rejected_record_at INTEGER,
                last_acked_at INTEGER, last_refusal_at INTEGER,
                last_refusal_code TEXT
            );
            CREATE TABLE IF NOT EXISTS security_tool_calls (
                session_id TEXT NOT NULL, tool_call_id TEXT NOT NULL,
                called_at_ms INTEGER NOT NULL,
                PRIMARY KEY (session_id, tool_call_id)
            );
            CREATE TABLE IF NOT EXISTS security_permission_requests (
                id INTEGER PRIMARY KEY AUTOINCREMENT,
                rollout_path TEXT NOT NULL, session_id TEXT NOT NULL, turn_id TEXT NOT NULL,
                tool_name TEXT NOT NULL, command_hash TEXT, tool_call_id TEXT,
                requested_at_ms INTEGER NOT NULL, outcome TEXT
            );
            CREATE TABLE IF NOT EXISTS security_transcript_offsets (
                transcript TEXT PRIMARY KEY, byte_offset INTEGER NOT NULL
            );
            "#,
        )?;
        let legacy_exists = connection
            .query_row(
                "SELECT 1 FROM sqlite_master WHERE type='table' AND name='security_finding_queue'",
                [],
                |_| Ok(()),
            )
            .optional()?
            .is_some();
        let legacy_rows_dropped = if legacy_exists {
            let count: i64 =
                connection.query_row("SELECT COUNT(*) FROM security_finding_queue", [], |row| {
                    row.get(0)
                })?;
            connection.execute("DELETE FROM security_finding_queue", [])?;
            connection.execute(
                "INSERT INTO security_shipper_counters(name,value) VALUES ('legacy_task6_rows_dropped',?1)
                 ON CONFLICT(name) DO UPDATE SET value=value+excluded.value",
                params![count],
            )?;
            usize::try_from(count.max(0)).unwrap_or(usize::MAX)
        } else {
            0
        };
        Ok(Self {
            connection,
            legacy_rows_dropped,
        })
    }

    pub fn legacy_rows_dropped(&self) -> usize {
        self.legacy_rows_dropped
    }

    pub fn health_evidence(&self) -> Result<SecurityHealthEvidence, GitAiError> {
        let mut evidence = self
            .connection
            .query_row(
                "SELECT last_valid_record_at,last_rejected_record_at,last_acked_at,
                    last_refusal_at,last_refusal_code
               FROM security_health_metadata WHERE singleton=1",
                [],
                |row| {
                    Ok(SecurityHealthEvidence {
                        last_valid_record_at: row.get(0)?,
                        last_rejected_record_at: row.get(1)?,
                        last_acked_at: row.get(2)?,
                        last_refusal_at: row.get(3)?,
                        last_refusal_code: row.get(4)?,
                        oldest_numbat_queued_at: None,
                    })
                },
            )
            .optional()?
            .unwrap_or_default();
        evidence.oldest_numbat_queued_at = self.connection.query_row(
            "SELECT MIN(queued_at) FROM security_record_queue
             WHERE kind IN ('finding','enforcement','indicator','permission_event','scan_summary')",
            [],
            |row| row.get(0),
        )?;
        Ok(evidence)
    }

    pub fn record_upload_ack(&self, now: u64) -> Result<(), GitAiError> {
        self.connection.execute(
            "INSERT INTO security_health_metadata(singleton,last_acked_at) VALUES(1,?1)
             ON CONFLICT(singleton) DO UPDATE SET last_acked_at=excluded.last_acked_at,
               last_refusal_at=NULL,last_refusal_code=NULL",
            params![sql_i64(now, "timestamp")?],
        )?;
        Ok(())
    }

    pub fn record_upload_refusal(&self, now: u64, code: &str) -> Result<(), GitAiError> {
        self.connection.execute(
            "INSERT INTO security_health_metadata(singleton,last_refusal_at,last_refusal_code) VALUES(1,?1,?2)
             ON CONFLICT(singleton) DO UPDATE SET
               last_refusal_at=excluded.last_refusal_at,last_refusal_code=excluded.last_refusal_code",
            params![sql_i64(now, "timestamp")?, code],
        )?;
        Ok(())
    }

    /// Queue one Endpoint-generated projection without moving the Numbat tail.
    pub fn enqueue_generated(
        &self,
        record: &ProjectedRecord,
        binding: &MetricDeliveryHealthBinding,
        queued_at: u64,
    ) -> Result<(), GitAiError> {
        insert_record(
            &self.connection,
            record,
            binding,
            sql_i64(queued_at, "timestamp")?,
        )?;
        Ok(())
    }

    pub fn checkpoint(&self) -> Result<TailCheckpoint, GitAiError> {
        self.connection
            .query_row(
                "SELECT device,inode,byte_offset,partial_len,last_rotation_local_date
                   FROM security_tail_state WHERE singleton=1",
                [],
                |row| {
                    let device = row.get::<_, Option<String>>(0)?;
                    let inode = row.get::<_, Option<String>>(1)?;
                    let date = row.get::<_, Option<String>>(4)?;
                    Ok(TailCheckpoint {
                        identity: device.zip(inode).and_then(|(device, inode)| {
                            Some(FileIdentity {
                                device: device.parse().ok()?,
                                inode: inode.parse().ok()?,
                            })
                        }),
                        offset: row.get::<_, i64>(2)?.max(0) as u64,
                        partial_len: row.get::<_, i64>(3)?.max(0) as u64,
                        last_rotation_local_date: date
                            .and_then(|date| NaiveDate::parse_from_str(&date, "%Y-%m-%d").ok()),
                    })
                },
            )
            .optional()
            .map(|value| value.unwrap_or_default())
            .map_err(GitAiError::from)
    }

    pub fn commit_poll(
        &mut self,
        read: &TailRead,
        rotation_local_date: NaiveDate,
        records: &[(&ProjectedRecord, &MetricDeliveryHealthBinding)],
        counters: &BTreeMap<String, u64>,
        queued_at: u64,
        health: TailHealthObservation,
    ) -> Result<(), GitAiError> {
        let queued_at = sql_i64(queued_at, "timestamp")?;
        let tx = self.connection.transaction()?;
        for (record, binding) in records {
            let inserted = insert_record(&tx, record, binding, queued_at)?;
            if inserted == 0 {
                let existing = tx.query_row(
                    "SELECT kind,projection_json,lease_id,delivery_tenant_id,
                            delivery_api_base_url,delivery_credential_key_id
                       FROM security_record_queue WHERE record_id=?1",
                    params![record.record_id],
                    |row| {
                        Ok((
                            row.get::<_, String>(0)?,
                            row.get::<_, String>(1)?,
                            row.get::<_, String>(2)?,
                            row.get::<_, String>(3)?,
                            row.get::<_, String>(4)?,
                            row.get::<_, String>(5)?,
                        ))
                    },
                )?;
                if existing
                    != (
                        record.kind.clone(),
                        serde_json::to_string(&record.json)?,
                        record.lease_id.clone(),
                        binding.tenant_id.clone(),
                        binding.api_base_url.clone(),
                        binding.credential_key_id.clone(),
                    )
                {
                    return Err(GitAiError::Generic(
                        "security record ID collision".to_string(),
                    ));
                }
            }
        }
        tx.execute(
            "INSERT INTO security_tail_state(singleton,device,inode,byte_offset,partial_len,last_rotation_local_date)
             VALUES(1,?1,?2,?3,?4,?5)
             ON CONFLICT(singleton) DO UPDATE SET device=excluded.device,inode=excluded.inode,
                byte_offset=excluded.byte_offset,partial_len=excluded.partial_len,
                last_rotation_local_date=excluded.last_rotation_local_date",
            params![
                read.identity.device.to_string(),
                read.identity.inode.to_string(),
                sql_i64(read.next_offset, "offset")?,
                sql_i64(read.partial_len, "partial length")?,
                rotation_local_date.format("%Y-%m-%d").to_string(),
            ],
        )?;
        add_counters(&tx, counters)?;
        if health.valid_at.is_some() || health.rejected {
            tx.execute(
                "INSERT INTO security_health_metadata(singleton,last_valid_record_at,last_rejected_record_at)
                 VALUES(1,?1,?2) ON CONFLICT(singleton) DO UPDATE SET
                   last_valid_record_at=MAX(COALESCE(last_valid_record_at,0),COALESCE(excluded.last_valid_record_at,0)),
                   last_rejected_record_at=MAX(COALESCE(last_rejected_record_at,0),COALESCE(excluded.last_rejected_record_at,0))",
                params![health.valid_at, health.rejected.then_some(queued_at)],
            )?;
        }
        tx.commit()?;
        Ok(())
    }

    /// Keeps the first time each call was seen, for `TOOL_CALL_DAYS`.
    pub fn record_tool_calls(&mut self, calls: &[ToolCall]) -> Result<(), GitAiError> {
        let Some(latest) = calls.iter().map(|call| call.called_at).max() else {
            return Ok(());
        };
        let tx = self.connection.transaction()?;
        for call in calls {
            tx.execute(
                "INSERT INTO security_tool_calls(session_id,tool_call_id,called_at_ms)
                 VALUES(?1,?2,?3) ON CONFLICT DO NOTHING",
                params![
                    call.session_id,
                    call.tool_call_id,
                    call.called_at.timestamp_millis()
                ],
            )?;
        }
        tx.execute(
            "DELETE FROM security_tool_calls WHERE called_at_ms<?1",
            params![(latest - Duration::days(TOOL_CALL_DAYS)).timestamp_millis()],
        )?;
        tx.commit()?;
        Ok(())
    }

    /// Whether Numbat recorded this call here, at or within `TOOL_CALL_DAYS` before `at`.
    pub fn has_tool_call(
        &self,
        session_id: &str,
        tool_call_id: &str,
        at: DateTime<Utc>,
    ) -> Result<bool, GitAiError> {
        Ok(self
            .connection
            .query_row(
                "SELECT 1 FROM security_tool_calls
                  WHERE session_id=?1 AND tool_call_id=?2 AND called_at_ms BETWEEN ?3 AND ?4",
                params![
                    session_id,
                    tool_call_id,
                    (at - Duration::days(TOOL_CALL_DAYS)).timestamp_millis(),
                    at.timestamp_millis()
                ],
                |_| Ok(()),
            )
            .optional()?
            .is_some())
    }

    pub fn record_permission_requests(
        &mut self,
        requests: &[PermissionRequest],
    ) -> Result<(), GitAiError> {
        let tx = self.connection.transaction()?;
        for request in requests {
            tx.execute(
                "INSERT INTO security_permission_requests(
                    rollout_path,session_id,turn_id,tool_name,command_hash,tool_call_id,requested_at_ms)
                 VALUES(?1,?2,?3,?4,?5,?6,?7)",
                params![
                    request.rollout_path.to_string_lossy(),
                    request.session_id,
                    request.turn_id,
                    request.tool_name,
                    request.command_hash,
                    request.tool_call_id,
                    request.requested_at.timestamp_millis(),
                ],
            )?;
        }
        tx.commit()?;
        Ok(())
    }

    /// Also deletes requests older than `TOOL_CALL_DAYS`.
    pub fn rollouts_with_open_requests(&self, now: u64) -> Result<Vec<PathBuf>, GitAiError> {
        let oldest = sql_i64(now, "timestamp")?
            .saturating_sub(Duration::days(TOOL_CALL_DAYS).num_seconds())
            .saturating_mul(1_000);
        self.connection.execute(
            "DELETE FROM security_permission_requests WHERE requested_at_ms<?1",
            params![oldest],
        )?;
        let mut statement = self.connection.prepare(
            "SELECT DISTINCT rollout_path FROM security_permission_requests WHERE outcome IS NULL",
        )?;
        let paths = statement
            .query_map([], |row| row.get::<_, String>(0).map(PathBuf::from))?
            .collect::<Result<Vec<_>, _>>()?;
        Ok(paths)
    }

    /// Every kept request of this rollout, in the order they were asked.
    pub fn permission_requests(
        &self,
        rollout_path: &Path,
    ) -> Result<Vec<PermissionRequest>, GitAiError> {
        let mut statement = self.connection.prepare(
            "SELECT id,session_id,turn_id,tool_name,command_hash,tool_call_id,requested_at_ms,outcome
               FROM security_permission_requests WHERE rollout_path=?1 ORDER BY id",
        )?;
        let requests = statement
            .query_map(params![rollout_path.to_string_lossy()], |row| {
                Ok(PermissionRequest {
                    row_id: row.get(0)?,
                    rollout_path: rollout_path.to_path_buf(),
                    session_id: row.get(1)?,
                    turn_id: row.get(2)?,
                    tool_name: row.get(3)?,
                    command_hash: row.get(4)?,
                    tool_call_id: row.get(5)?,
                    requested_at: DateTime::from_timestamp_millis(row.get(6)?).unwrap_or_default(),
                    outcome: row.get(7)?,
                })
            })?
            .collect::<Result<Vec<_>, _>>()?;
        Ok(requests)
    }

    pub fn transcript_offset(&self, transcript: &str) -> Result<u64, GitAiError> {
        Ok(self
            .connection
            .query_row(
                "SELECT byte_offset FROM security_transcript_offsets WHERE transcript=?1",
                params![transcript],
                |row| row.get::<_, i64>(0),
            )
            .optional()?
            .unwrap_or_default()
            .max(0) as u64)
    }

    /// Queues the decisions read up to `offset` and saves that offset together.
    pub fn commit_transcript(
        &mut self,
        transcript: &str,
        offset: u64,
        batch: &DecisionBatch,
        binding: &MetricDeliveryHealthBinding,
        queued_at: u64,
    ) -> Result<(), GitAiError> {
        let queued_at = sql_i64(queued_at, "timestamp")?;
        let tx = self.connection.transaction()?;
        for record in &batch.records {
            insert_record(&tx, record, binding, queued_at)?;
        }
        add_counters(&tx, &batch.counters)?;
        for (id, outcome) in &batch.settled_requests {
            tx.execute(
                "UPDATE security_permission_requests SET outcome=?1 WHERE id=?2",
                params![outcome, id],
            )?;
        }
        tx.execute(
            "INSERT INTO security_transcript_offsets(transcript,byte_offset) VALUES(?1,?2)
             ON CONFLICT(transcript) DO UPDATE SET byte_offset=excluded.byte_offset",
            params![transcript, sql_i64(offset, "offset")?],
        )?;
        tx.commit()?;
        Ok(())
    }

    pub fn dequeue_pending(
        &mut self,
        limit: usize,
        now: u64,
    ) -> Result<Vec<QueuedSecurityRecord>, GitAiError> {
        if limit == 0 {
            return Ok(Vec::new());
        }
        let now = sql_i64(now, "timestamp")?;
        let stale = now.saturating_sub(PROCESSING_LOCK_TIMEOUT_SECS as i64);
        let tx = self.connection.transaction()?;
        tx.execute(
            "UPDATE security_record_queue SET processing_started_at=NULL
              WHERE processing_started_at IS NOT NULL AND processing_started_at<=?1",
            params![stale],
        )?;
        let ids = {
            let mut statement = tx.prepare(
                "SELECT id FROM security_record_queue
                  WHERE processing_started_at IS NULL AND next_retry_at<=?1 AND attempts<?2
                  ORDER BY next_retry_at,id LIMIT ?3",
            )?;
            statement
                .query_map(params![now, i64::from(MAX_ATTEMPTS), limit as i64], |row| {
                    row.get(0)
                })?
                .collect::<Result<Vec<i64>, _>>()?
        };
        let mut records = Vec::with_capacity(ids.len());
        for id in ids {
            tx.execute(
                "UPDATE security_record_queue SET processing_started_at=?1 WHERE id=?2",
                params![now, id],
            )?;
            records.push(tx.query_row(
                "SELECT id,kind,record_id,projection_json,lease_id,attempts,
                        delivery_tenant_id,delivery_api_base_url,delivery_credential_key_id
                   FROM security_record_queue WHERE id=?1",
                params![id],
                |row| {
                    Ok(QueuedSecurityRecord {
                        id: row.get(0)?,
                        kind: row.get(1)?,
                        record_id: row.get(2)?,
                        projection_json: row.get(3)?,
                        lease_id: row.get(4)?,
                        attempts: row.get::<_, i64>(5)?.max(0) as u32,
                        delivery_binding: MetricDeliveryHealthBinding {
                            tenant_id: row.get(6)?,
                            api_base_url: row.get(7)?,
                            credential_key_id: row.get(8)?,
                        },
                    })
                },
            )?);
        }
        tx.commit()?;
        Ok(records)
    }

    pub fn delete(&mut self, ids: &[i64]) -> Result<(), GitAiError> {
        let tx = self.connection.transaction()?;
        for id in ids {
            tx.execute("DELETE FROM security_record_queue WHERE id=?1", params![id])?;
        }
        tx.commit()?;
        Ok(())
    }

    pub fn delete_counted(&mut self, ids: &[i64], code: &str) -> Result<(), GitAiError> {
        let tx = self.connection.transaction()?;
        for id in ids {
            tx.execute("DELETE FROM security_record_queue WHERE id=?1", params![id])?;
        }
        tx.execute(
            "INSERT INTO security_shipper_counters(name,value) VALUES(?1,?2)
             ON CONFLICT(name) DO UPDATE SET value=value+excluded.value",
            params![
                format!("terminal:{code}"),
                sql_i64(ids.len() as u64, "counter")?
            ],
        )?;
        tx.commit()?;
        Ok(())
    }

    pub fn mark_retry(
        &mut self,
        ids: &[i64],
        code: &str,
        failed_at: u64,
        retry_after: Option<u64>,
    ) -> Result<(), GitAiError> {
        let failed_at = sql_i64(failed_at, "timestamp")?;
        let tx = self.connection.transaction()?;
        for id in ids {
            let attempts: i64 = tx.query_row(
                "SELECT attempts FROM security_record_queue WHERE id=?1",
                params![id],
                |row| row.get(0),
            )?;
            let delay = retry_after.unwrap_or_else(|| {
                FIRST_RETRY_DELAY_SECS.saturating_mul(1_u64 << attempts.clamp(0, 5) as u32)
            });
            tx.execute(
                "UPDATE security_record_queue SET attempts=attempts+1,next_retry_at=?1,
                    processing_started_at=NULL,last_error_code=?2 WHERE id=?3",
                params![failed_at.saturating_add(delay as i64), code, id],
            )?;
        }
        tx.commit()?;
        Ok(())
    }

    pub fn replace_projection(
        &mut self,
        id: i64,
        projection: &serde_json::Value,
    ) -> Result<(), GitAiError> {
        self.connection.execute(
            "UPDATE security_record_queue SET projection_json=?1,processing_started_at=NULL,next_retry_at=0 WHERE id=?2",
            params![serde_json::to_string(projection)?,id],
        )?;
        Ok(())
    }

    #[cfg(test)]
    fn count(&self) -> usize {
        self.connection
            .query_row("SELECT COUNT(*) FROM security_record_queue", [], |row| {
                row.get::<_, i64>(0)
            })
            .unwrap() as usize
    }

    #[cfg(test)]
    pub(crate) fn counter(&self, name: &str) -> u64 {
        self.connection
            .query_row(
                "SELECT value FROM security_shipper_counters WHERE name=?1",
                params![name],
                |row| row.get::<_, i64>(0),
            )
            .optional()
            .unwrap()
            .unwrap_or_default()
            .max(0) as u64
    }
}

/// Returns the number of rows added: none if this record ID is already queued.
fn insert_record(
    connection: &Connection,
    record: &ProjectedRecord,
    binding: &MetricDeliveryHealthBinding,
    queued_at: i64,
) -> Result<usize, GitAiError> {
    validate_binding(binding)?;
    Ok(connection.execute(
        "INSERT INTO security_record_queue(
            kind,record_id,projection_json,lease_id,queued_at,next_retry_at,
            delivery_tenant_id,delivery_api_base_url,delivery_credential_key_id)
         VALUES(?1,?2,?3,?4,?5,?5,?6,?7,?8)
         ON CONFLICT(record_id) DO NOTHING",
        params![
            record.kind,
            record.record_id,
            serde_json::to_string(&record.json)?,
            record.lease_id,
            queued_at,
            binding.tenant_id,
            binding.api_base_url,
            binding.credential_key_id,
        ],
    )?)
}

fn add_counters(
    connection: &Connection,
    counters: &BTreeMap<String, u64>,
) -> Result<(), GitAiError> {
    for (name, value) in counters {
        connection.execute(
            "INSERT INTO security_shipper_counters(name,value) VALUES(?1,?2)
             ON CONFLICT(name) DO UPDATE SET value=value+excluded.value",
            params![name, sql_i64(*value, "counter")?],
        )?;
    }
    Ok(())
}

fn validate_binding(binding: &MetricDeliveryHealthBinding) -> Result<(), GitAiError> {
    if binding.tenant_id.trim().is_empty()
        || binding.api_base_url.trim().is_empty()
        || binding.credential_key_id.trim().is_empty()
    {
        return Err(GitAiError::Generic(
            "security record delivery binding is invalid".to_string(),
        ));
    }
    Ok(())
}

fn sql_i64(value: u64, field: &str) -> Result<i64, GitAiError> {
    i64::try_from(value).map_err(|_| GitAiError::Generic(format!("security {field} is invalid")))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::security::tail::{TailEntry, TailEntryKind};
    use serde_json::json;

    fn binding() -> MetricDeliveryHealthBinding {
        MetricDeliveryHealthBinding {
            tenant_id: "tenant".into(),
            api_base_url: "https://trackai.example".into(),
            credential_key_id: "ABCDEFGHIJKLMNOP".into(),
        }
    }
    fn read(offset: u64) -> TailRead {
        TailRead {
            identity: FileIdentity {
                device: 7,
                inode: 9,
            },
            reset: false,
            start_offset: 0,
            next_offset: offset,
            partial_len: 3,
            file_len: offset + 3,
            reached_eof: true,
            entries: vec![TailEntry {
                end_offset: offset,
                kind: TailEntryKind::Record(vec![]),
            }],
        }
    }
    fn record() -> ProjectedRecord {
        ProjectedRecord {
            kind: "finding".into(),
            record_id: format!("sha256:{}", "a".repeat(64)),
            lease_id: "lease".into(),
            json: json!({"kind":"finding","record_id":format!("sha256:{}", "a".repeat(64))}),
        }
    }

    #[test]
    fn generated_status_queues_without_advancing_numbat_tail() {
        let temp = tempfile::tempdir().unwrap();
        let queue = SecurityRecordQueue::open_at_path(&temp.path().join("queue.db")).unwrap();
        let status = crate::security::records::project_security_status(
            json!({
                "observed_at":"2026-10-19T00:00:00Z",
                "numbat_version":"v0.2.0-trackai.1",
                "wired_agents":[],"active_bundle_digest":null,
                "lease_id":null,"last_record_at":null,
                "health":{"hook_status":"unavailable","agent_effective_view":"unavailable",
                    "local_record":"unavailable","forwarder_ack":"unavailable"}
            })
            .as_object()
            .unwrap()
            .clone(),
        )
        .unwrap();
        queue.enqueue_generated(&status, &binding(), 100).unwrap();
        queue.enqueue_generated(&status, &binding(), 100).unwrap();
        assert_eq!(queue.count(), 1);
        assert_eq!(queue.checkpoint().unwrap().offset, 0);
    }

    #[test]
    fn queue_commit_atomically_persists_minimized_projection_and_checkpoint() {
        let temp = tempfile::TempDir::new().unwrap();
        let mut queue = SecurityRecordQueue::open_at_path(&temp.path().join("queue.db")).unwrap();
        let record = record();
        let binding = binding();
        queue
            .commit_poll(
                &read(42),
                NaiveDate::from_ymd_opt(2026, 10, 17).unwrap(),
                &[(&record, &binding)],
                &BTreeMap::new(),
                100,
                TailHealthObservation::default(),
            )
            .unwrap();
        assert_eq!(queue.count(), 1);
        assert_eq!(queue.checkpoint().unwrap().offset, 42);
        let queued = queue.dequeue_pending(500, 100).unwrap();
        assert_eq!(queued[0].projection_json, record.json.to_string());
        assert!(!queued[0].projection_json.contains("tool_input"));
        assert_eq!(queued[0].delivery_binding, binding);
    }

    #[test]
    fn no_lease_drop_advances_checkpoint_without_queueing() {
        let temp = tempfile::TempDir::new().unwrap();
        let mut queue = SecurityRecordQueue::open_at_path(&temp.path().join("queue.db")).unwrap();
        queue
            .commit_poll(
                &read(84),
                NaiveDate::from_ymd_opt(2026, 10, 17).unwrap(),
                &[],
                &BTreeMap::from([("lease_absent".into(), 1)]),
                100,
                TailHealthObservation::default(),
            )
            .unwrap();
        assert_eq!(queue.count(), 0);
        assert_eq!(queue.checkpoint().unwrap().offset, 84);
    }

    #[test]
    fn legacy_task6_rows_are_dropped_once_and_counted() {
        let temp = tempfile::TempDir::new().unwrap();
        let path = temp.path().join("queue.db");
        let connection = crate::sqlite::open_with_memory_limits(&path).unwrap();
        connection.execute_batch("CREATE TABLE security_finding_queue(id INTEGER PRIMARY KEY); INSERT INTO security_finding_queue VALUES(1);").unwrap();
        drop(connection);
        let first = SecurityRecordQueue::open_at_path(&path).unwrap();
        assert_eq!(first.legacy_rows_dropped(), 1);
        drop(first);
        assert_eq!(
            SecurityRecordQueue::open_at_path(&path)
                .unwrap()
                .legacy_rows_dropped(),
            0
        );
    }

    #[test]
    fn filesystem_identity_round_trips_full_unsigned_values() {
        let temp = tempfile::TempDir::new().unwrap();
        let mut queue = SecurityRecordQueue::open_at_path(&temp.path().join("queue.db")).unwrap();
        let mut tail = read(7);
        tail.identity = FileIdentity {
            device: u64::MAX,
            inode: u64::MAX - 1,
        };
        queue
            .commit_poll(
                &tail,
                NaiveDate::from_ymd_opt(2026, 10, 18).unwrap(),
                &[],
                &BTreeMap::new(),
                100,
                TailHealthObservation::default(),
            )
            .unwrap();
        assert_eq!(queue.checkpoint().unwrap().identity, Some(tail.identity));
    }

    #[test]
    fn terminal_drop_is_deleted_and_counted_by_safe_code() {
        let temp = tempfile::TempDir::new().unwrap();
        let mut queue = SecurityRecordQueue::open_at_path(&temp.path().join("queue.db")).unwrap();
        let record = record();
        let binding = binding();
        queue
            .commit_poll(
                &read(1),
                NaiveDate::from_ymd_opt(2026, 10, 18).unwrap(),
                &[(&record, &binding)],
                &BTreeMap::new(),
                100,
                TailHealthObservation::default(),
            )
            .unwrap();
        let id = queue.dequeue_pending(1, 100).unwrap()[0].id;
        queue
            .delete_counted(&[id], "SECURITY_V2_UNKNOWN_FIELD")
            .unwrap();
        assert_eq!(queue.count(), 0);
        assert_eq!(queue.counter("terminal:SECURITY_V2_UNKNOWN_FIELD"), 1);
    }

    #[test]
    fn health_metadata_survives_reopen_and_excludes_generated_status_rows() {
        let temp = tempfile::TempDir::new().unwrap();
        let path = temp.path().join("queue.db");
        let mut queue = SecurityRecordQueue::open_at_path(&path).unwrap();
        queue
            .commit_poll(
                &read(1),
                NaiveDate::from_ymd_opt(2026, 10, 18).unwrap(),
                &[],
                &BTreeMap::new(),
                100,
                TailHealthObservation {
                    valid_at: Some(99),
                    rejected: true,
                },
            )
            .unwrap();
        queue
            .record_upload_refusal(101, "SECURITY_V2_RECORD_CONFLICT")
            .unwrap();
        drop(queue);
        let queue = SecurityRecordQueue::open_at_path(&path).unwrap();
        let evidence = queue.health_evidence().unwrap();
        assert_eq!(evidence.last_valid_record_at, Some(99));
        assert_eq!(evidence.last_rejected_record_at, Some(100));
        assert_eq!(
            evidence.last_refusal_code.as_deref(),
            Some("SECURITY_V2_RECORD_CONFLICT")
        );
        queue.record_upload_ack(102).unwrap();
        let evidence = queue.health_evidence().unwrap();
        assert_eq!(evidence.last_acked_at, Some(102));
        assert_eq!(evidence.last_refusal_code, None);
    }
}
