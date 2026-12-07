//! Explicit offline maintenance. Never use the global metrics connection:
//! do not create or migrate a database while checking or reclaiming it.
use crate::daemon::{DaemonConfig, DaemonLock};
use crate::error::GitAiError;
use crate::metrics::db::{
    MAX_AUTO_RECLAIM_PAGES, MetricsDatabase, Pending, Retention, SCHEMA_VERSION, free_pages,
    incremental, prune_metrics_now,
};
use crate::sqlite::open_for_maintenance;
use rusqlite::Connection;
use std::fs;
use std::path::Path;
use std::time::Duration;

const HELP: &str = "Usage: git-ai metrics-db [status | compact [--discard-unsent-events]]

status (default): show policy, database, WAL, SHM and reusable space.
The service prunes daily and returns free pages to disk in
small idle batches. Readers can delay reclamation. Older databases reuse
free pages but need one offline compact to enable automatic disk reclaim.
An unusually large backlog of free pages (over 65,536) also requires compact.

  git-ai config set metrics_retention_days 30
  git-ai config set metrics_max_size_mb 1024
GIT_AI_METRICS_RETENTION_DAYS and GIT_AI_METRICS_MAX_SIZE_MB override config.
Age (1-365 days; default 365) expires uploaded events of any kind first.
Size (MiB, off by default) then removes eligible events older than 7 days
in insertion order. This soft target estimates live pages, not the WAL.
Recent or protected rows and bookkeeping may exceed it. If the event and
its last upload error exceed 1 MiB together, only offline compact can remove
the row. Events over 1 MiB on their own need a cached timestamp.

Unsynced and locally skipped events never expire by default. Older versions
marked excluded or malformed events as delivered, so those historical rows
cannot be distinguished from uploads. To apply these limits to unsynced rows
in the background while signed out (off by default):
  git-ai config set metrics_discard_unsent_events true
Discard skips retries, active uploads, unknown ages, accounts, keyring and
private endpoints. Reingesting manually clears retry state. Deleted events
are unavailable for future uploads, local usage and attribution recovery.
Committed Git notes and bookkeeping tables are unaffected.

compact: apply retention and rebuild, packing partially empty pages too.
Always keeps unsynced events unless you pass --discard-unsent-events each
time. Back up first; run only while repositories are idle. Tracking pauses:
  git-ai bg shutdown
  git-ai metrics-db compact
  git-ai bg start

Do not change credentials or policy during compaction. Policy deletions are
permanent even if compaction fails. A full disk can prevent cleanup and
lose new events. Free space first and retry. VACUUM may need up to twice
the database size in free space.";

pub fn handle(args: &[String]) -> Result<(), GitAiError> {
    let (compact, discard_unsent) = match args {
        [] => (false, false),
        [cmd] if cmd == "status" => (false, false),
        [cmd] if cmd == "compact" => (true, false),
        [cmd, flag] if cmd == "compact" && flag == "--discard-unsent-events" => (true, true),
        [cmd] if matches!(cmd.as_str(), "help" | "-h" | "--help") => {
            println!("{HELP}");
            return Ok(());
        }
        _ => return Err(GitAiError::Generic(HELP.into())),
    };
    let mode = if !compact {
        Pending::Automatic
    } else if discard_unsent {
        Pending::DiscardEvents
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
            "Background discard of unsent events: {}",
            policy.pending == Pending::DiscardEvents
        );
    }
    if policy.pending == Pending::DiscardEvents {
        println!(
            "Unsent events without retry state can be permanently lost, even for future uploads."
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
        let conn = open_for_maintenance(&path, false)?;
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
    // Exclusive mode retains the lock across pruning transactions and VACUUM.
    let mut conn = open_for_maintenance(&path, true)?;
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
    conn.execute_batch("PRAGMA auto_vacuum=INCREMENTAL; VACUUM")
        .inspect_err(|_| {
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

fn report(path: &Path, conn: &Connection) -> Result<(), GitAiError> {
    let free = free_pages(conn)?;
    let page_size: u64 = conn.pragma_query_value(None, "page_size", |r| r.get(0))?;
    if !incremental(conn)? {
        println!("Automatic disk reclaim: run git-ai metrics-db compact once to enable.");
    } else if free > MAX_AUTO_RECLAIM_PAGES {
        println!("Too many free pages for automatic reclaim. Run git-ai metrics-db compact.");
    } else {
        println!("Automatic disk reclaim: enabled");
    }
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
        free * page_size
    );
    Ok(())
}
