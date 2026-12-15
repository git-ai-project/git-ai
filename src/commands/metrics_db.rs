use crate::daemon::{ControlRequest, DaemonConfig, send_control_request};
use crate::error::GitAiError;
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
        after_help = "Compaction requires the background service and uses its retention setting.\n\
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
    let response =
        send_control_request(&config.control_socket_path, &ControlRequest::CompactMetrics)
            .map_err(|error| {
                GitAiError::Generic(format!(
                    "Failed to reach the git-ai background service. If it is not running, run `git-ai bg start` and retry: {error}"
                ))
            })?;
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
