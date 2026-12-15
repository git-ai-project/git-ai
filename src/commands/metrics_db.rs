use crate::config::Config;
use crate::daemon::{ControlRequest, DaemonConfig, DaemonLock, send_control_request};
use crate::error::GitAiError;
use crate::metrics::db::MetricsDatabase;
use clap::{Parser, Subcommand};
use serde::Deserialize;

#[derive(Parser)]
#[command(
    name = "git-ai metrics-db",
    about = "Maintain the local metrics database"
)]
struct Args {
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// Apply configured retention and reclaim disk space in place
    #[command(
        after_help = "The background service handles compaction using its own retention setting if it is running.\n\
        Events older than metrics_retention_days are deleted even if not uploaded.\n\
        VACUUM may need up to twice the database size in free disk space."
    )]
    Compact,
}

pub fn handle(args: &[String]) -> Result<(), GitAiError> {
    let args = Args::try_parse_from(
        std::iter::once("git-ai metrics-db").chain(args.iter().map(String::as_str)),
    )
    .unwrap_or_else(|error| error.exit());
    match args.command {
        Command::Compact => {
            let CompactResponse {
                deleted,
                retention_days,
            } = compact()?;
            println!(
                "Compacted metrics database and enabled auto-vacuum. Deleted {deleted} expired event(s). Retention: {retention_days} days."
            );
        }
    }
    Ok(())
}

#[derive(Deserialize)]
struct CompactResponse {
    deleted: usize,
    retention_days: u32,
}

fn compact() -> Result<CompactResponse, GitAiError> {
    let config = DaemonConfig::from_env_or_default_paths()?;
    if let Ok(_lock) = DaemonLock::acquire(&config.lock_path) {
        let retention_days =
            Config::metrics_retention_days_for_prune().map_err(GitAiError::Generic)?;
        let deleted = MetricsDatabase::compact_without_daemon(retention_days)?;
        return Ok(CompactResponse {
            deleted,
            retention_days,
        });
    }

    let response =
        send_control_request(&config.control_socket_path, &ControlRequest::CompactMetrics)?;
    if !response.ok {
        let error = response.error.unwrap_or_else(|| "compaction failed".into());
        if error.contains("invalid control request") && error.contains("metrics.compact") {
            return Err(GitAiError::Generic(
                "The running background service does not support compaction; run `git-ai bg restart` and retry.".into(),
            ));
        }
        return Err(GitAiError::Generic(error));
    }
    response
        .data
        .and_then(|data| serde_json::from_value(data).ok())
        .ok_or_else(|| {
            GitAiError::Generic("background service returned an invalid response".into())
        })
}
