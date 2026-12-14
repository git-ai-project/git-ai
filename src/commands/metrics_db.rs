use crate::error::GitAiError;
use crate::metrics::db::MetricsDatabase;
use clap::{Parser, Subcommand};

#[derive(Parser)]
#[command(
    name = "git-ai metrics-db",
    about = "Maintain the local metrics database offline"
)]
struct Args {
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// Apply configured retention and reclaim disk space in place
    #[command(
        after_help = "Stop the background service (git-ai bg shutdown) and other Git AI processes first.\n\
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
            let pruned = MetricsDatabase::compact().map_err(|error| match &error {
                GitAiError::SqliteError(sqlite)
                    if sqlite.sqlite_error_code() == Some(rusqlite::ErrorCode::DiskFull) =>
                {
                    GitAiError::Generic(format!("{error}. Free disk space and retry; retention deletions may already have been applied."))
                }
                _ => error,
            })?;
            println!(
                "Compacted metrics database and enabled auto-vacuum. Deleted {pruned} expired event(s)."
            );
        }
    }
    Ok(())
}
