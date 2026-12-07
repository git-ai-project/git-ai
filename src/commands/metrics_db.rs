//! Explicit offline maintenance. Never use the global metrics connection:
//! its schema migration and fallback database are inappropriate for reclaim.
use crate::daemon::{DaemonConfig, DaemonLock};
use crate::error::GitAiError;
use crate::metrics::db::{MetricsDatabase, Pending, Retention, SCHEMA_VERSION, prune_metrics_now};
use rusqlite::{Connection, OpenFlags};
use std::fs;
use std::path::Path;
use std::time::Duration;

const HELP: &str = "Usage: git-ai metrics-db [status | compact [--discard-unsent-sessions]]

status (default): show the active policy, database, WAL, SHM and reusable space.
compact: apply retention, then VACUUM and truncate the WAL to reclaim disk space.
Policy deletions are permanent, even if compaction is interrupted or fails.
Back up first. VACUUM may need up to twice the database size in free disk space.

Run only while your repositories are idle. Tracking is unavailable while stopped:
  git-ai bg shutdown
  git-ai metrics-db compact
  git-ai bg start

Optional policy settings:
  git-ai config set metrics_retention_days 30
  git-ai config set metrics_max_size_mb 1024
GIT_AI_METRICS_RETENTION_DAYS and GIT_AI_METRICS_MAX_SIZE_MB override config.
Age (1-365 days) prunes delivered history first. Size (MiB) targets live pages
and can remove session events older than 7 days in insertion order.
Protected history can exceed the target. After metrics writes, the service
checks retention daily in small batches. By default, pending events keep
their existing 365-day expiry. In-progress uploads are always skipped.
Events larger than 1 MiB require offline cleanup and a cached timestamp.

Signed out and keeping only local history? To apply the configured limits
to unsent session events in the background (off by default):
  git-ai config set metrics_discard_unsent_sessions true
Background deletion makes space reusable but does not shrink the file.
To also delete unsent sessions during compact, pass --discard-unsent-sessions
each time. Without this flag compact always preserves unsent events.

Discarded sessions are lost from local history and future uploads. Both
discard options protect other pending events, retries, accounts, keyring
and private endpoints. Reingesting manually clears retry state. Do not
change credentials or policy while compacting.";

pub fn handle(args: &[String]) -> Result<(), GitAiError> {
    let (compact, discard_unsent) = match args {
        [] => (false, false),
        [cmd] if cmd == "status" => (false, false),
        [cmd] if cmd == "compact" => (true, false),
        [cmd, flag] if cmd == "compact" && flag == "--discard-unsent-sessions" => (true, true),
        [cmd] if matches!(cmd.as_str(), "help" | "-h" | "--help") => {
            println!("{HELP}");
            return Ok(());
        }
        _ => return Err(GitAiError::Generic(HELP.into())),
    };
    let mode = if !compact {
        Pending::Automatic
    } else if discard_unsent {
        Pending::DiscardSessions
    } else {
        Pending::Protect
    };
    let policy = Retention::load(mode)?;
    let size = policy
        .size_mb
        .map_or_else(|| "unset".into(), |mb| format!("{mb} MiB"));
    println!("Retention: {} days; size target: {size}", policy.days);
    if !compact {
        println!(
            "Background discard of unsent sessions: {}",
            policy.pending == Pending::DiscardSessions
        );
    }
    if policy.pending == Pending::DiscardSessions {
        println!(
            "Unsent sessions without retry state can be permanently lost, even for future uploads."
        );
    } else {
        println!("Compaction will preserve undelivered metrics.");
    }
    let path = MetricsDatabase::database_path()?;
    if !path.try_exists()? {
        println!("No metrics database yet.");
        return Ok(());
    }
    if !compact {
        let conn = Connection::open_with_flags(&path, OpenFlags::SQLITE_OPEN_READ_ONLY)?;
        conn.busy_timeout(Duration::ZERO)?;
        report(&path, &conn)?;
        println!("For retention settings and offline reclaim, see git-ai metrics-db --help.");
        return Ok(());
    }

    // Hold the service's nonblocking lock until the connection is closed.
    let lock = DaemonConfig::from_env_or_default_paths()?.lock_path;
    // bg shutdown acknowledges before releasing the lock. Give it one
    // brief chance to finish; never stop or interrupt a running service.
    let _guard = DaemonLock::acquire(&lock).or_else(|_| {
        std::thread::sleep(Duration::from_millis(500));
        DaemonLock::acquire(&lock)
    }).map_err(|_| GitAiError::Generic(
        "Cannot acquire background service lock. Run git-ai bg shutdown when idle, wait for it to exit, retry compact, then git-ai bg start.".into()
    ))?;
    eprintln!("Tracking is offline. Start it again with git-ai bg start after maintenance.");
    let mut conn = Connection::open_with_flags(&path, OpenFlags::SQLITE_OPEN_READ_WRITE)?;
    conn.busy_timeout(Duration::ZERO)?;
    // Exclusive mode retains the lock across pruning transactions and VACUUM.
    // Refuse a competing connection before pruning anything.
    conn.execute_batch("PRAGMA locking_mode=EXCLUSIVE; PRAGMA temp_store=FILE;")?;
    crate::sqlite::apply_memory_limits(&conn)?;
    let version: String = conn.query_row(
        "SELECT value FROM schema_metadata WHERE key='version'",
        [],
        |row| row.get(0),
    )?;
    if version.parse::<usize>().ok() != Some(SCHEMA_VERSION) {
        return Err(GitAiError::Generic("Unsupported metrics schema. Update git-ai and run git-ai bg start to migrate older databases.".into()));
    }
    conn.execute_batch("BEGIN EXCLUSIVE; COMMIT;")?;
    report(&path, &conn)?;
    truncate_wal(&conn)?;
    eprintln!("Applying retention. Deleted rows cannot be recovered if maintenance fails.");
    eprintln!("VACUUM can require twice the database size in free space.");
    let removed = prune_metrics_now(&mut conn, &policy).inspect_err(|_| {
        eprintln!("Pruning stopped. Earlier batches may have committed; fix the error and retry.");
    })?;
    println!("Removed {removed} rows.");
    truncate_wal(&conn)?;
    // Earlier pruning may leave partly empty pages but no freelist entries.
    eprintln!("Rebuilding the database...");
    conn.execute_batch("VACUUM").inspect_err(|_| {
        eprintln!("VACUUM failed. Retention changes remain; check free disk space and retry.");
    })?;
    truncate_wal(&conn)?;
    report(&path, &conn)?;
    if let Some(mb) = policy.size_mb
        && fs::metadata(&path)?.len() > u64::from(mb) * 1024 * 1024
    {
        println!(
            "Above the soft target. Recent or protected history and database overhead remain."
        );
    }
    Ok(())
}

fn truncate_wal(conn: &Connection) -> Result<(), GitAiError> {
    let busy: i64 = conn.query_row("PRAGMA wal_checkpoint(TRUNCATE)", [], |row| row.get(0))?;
    if busy != 0 {
        return Err(GitAiError::Generic(
            "Metrics database busy; close other users and retry.".into(),
        ));
    }
    Ok(())
}

fn free_bytes(conn: &Connection) -> rusqlite::Result<u64> {
    let pages: u64 = conn.pragma_query_value(None, "freelist_count", |r| r.get(0))?;
    let page_size: u64 = conn.pragma_query_value(None, "page_size", |r| r.get(0))?;
    Ok(pages * page_size)
}

fn report(path: &Path, conn: &Connection) -> Result<(), GitAiError> {
    let sidecar_bytes = |suffix: &str| {
        let mut name = path.as_os_str().to_owned();
        name.push(suffix);
        match fs::metadata(name) {
            Ok(file) => Ok(file.len()),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(0),
            Err(e) => Err(e),
        }
    };
    let wal_bytes = sidecar_bytes("-wal")?;
    let shm_bytes = sidecar_bytes("-shm")?;
    let db_bytes = fs::metadata(path)?.len();
    let mib = (db_bytes + wal_bytes + shm_bytes) as f64 / (1024.0 * 1024.0);
    println!(
        "Total: {mib:.2} MiB; database: {db_bytes} bytes; WAL: {wal_bytes} bytes; SHM: {shm_bytes} bytes; reusable: {} bytes",
        free_bytes(conn)?
    );
    Ok(())
}
