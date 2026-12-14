use crate::error::GitAiError;
use crate::metrics::db::MetricsDatabase;
use clap::{Parser, Subcommand};
use std::path::PathBuf;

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
    /// Build a verified compact copy without replacing the original
    #[command(
        after_help = "Run with the background service stopped and no other Git AI commands running.\n\
        Use a volume with free space for the output and optional archive.\n\
        If SQLite cannot open shared memory on the source volume, WAL recovery also needs\n\
        room for a temporary copy of the source database and WAL beside the archive (or output).\n\
        After success, while still offline, move the original database and its sidecars together\n\
        to a backup location before installing the compact copy at the original path."
    )]
    Compact {
        /// New database path; can be on another volume
        #[arg(long)]
        output: PathBuf,
        /// Save an unmodified snapshot here, then strip raw transcript payloads from delivered rows in the output
        #[arg(long)]
        archive: Option<PathBuf>,
    },
}

pub fn handle(args: &[String]) -> Result<(), GitAiError> {
    let args = Args::try_parse_from(
        std::iter::once("git-ai metrics-db").chain(args.iter().map(String::as_str)),
    )
    .unwrap_or_else(|error| error.exit());
    match args.command {
        Command::Compact { output, archive } => {
            let stripped = MetricsDatabase::compact(&output, archive.as_deref())?;
            println!("Verified compact metrics database: {}", output.display());
            if let Some(archive) = archive {
                println!("Archived original metrics: {}", archive.display());
                println!("Archived raw payloads from {stripped} session event(s).");
            }
            println!("The original database was not replaced.");
        }
    }
    Ok(())
}
