use crate::ci::ci_context::{CiContext, CiEvent, CiRunOptions, CiRunResult};
use crate::ci::github::{get_github_ci_context, install_github_ci_workflow};
use crate::ci::gitlab::{get_gitlab_ci_context, print_gitlab_ci_yaml};
use crate::git::repository::find_repository_in_path;

/// Print a human-readable message for a CiRunResult
fn print_ci_result(result: &CiRunResult, prefix: &str) {
    match result {
        CiRunResult::AuthorshipRewritten { .. } => {
            println!("{}: authorship rewritten successfully", prefix);
        }
        CiRunResult::AlreadyExists { .. } => {
            println!("{}: authorship already exists", prefix);
        }
        CiRunResult::SkippedSimpleMerge => {
            println!("{}: skipped simple merge (authorship preserved)", prefix);
        }
        CiRunResult::ForkNotesPreserved => {
            println!("{}: fork notes preserved", prefix);
        }
        CiRunResult::SkippedFastForward => {
            println!("{}: skipped fast-forward merge", prefix);
        }
        CiRunResult::SyncAuthorshipRewritten { commit_count } => {
            println!(
                "{}: authorship rewritten successfully for {} rebased commits",
                prefix, commit_count
            );
        }
        CiRunResult::SkippedNonRebaseSync => {
            println!("{}: skipped non-rebase PR sync", prefix);
        }
        CiRunResult::SkippedExistingSyncNotes => {
            println!("{}: skipped PR sync with existing authorship", prefix);
        }
        CiRunResult::NoAuthorshipAvailable => {
            println!(
                "{}: no AI authorship to track (pre-git-ai commits or human-only code)",
                prefix
            );
        }
    }
}

pub fn handle_ci(args: &[String]) {
    if args.is_empty() {
        print_ci_help_and_exit();
    }

    match args[0].as_str() {
        "github" => {
            handle_ci_github(&args[1..]);
        }
        "gitlab" => {
            handle_ci_gitlab(&args[1..]);
        }
        "local" => {
            handle_ci_local(&args[1..]);
        }
        _ => {
            eprintln!("Unknown ci subcommand: {}", args[0]);
            print_ci_help_and_exit();
        }
    }
}

fn handle_ci_github(args: &[String]) {
    if args.is_empty() {
        print_ci_github_help_and_exit();
    }
    // Subcommands: install | (default: run in CI context)
    match args[0].as_str() {
        "run" => {
            let no_cleanup = args[1..].iter().any(|a| a == "--no-cleanup");
            let ci_context = get_github_ci_context();
            match ci_context {
                Ok(Some(ci_context)) => {
                    tracing::debug!("GitHub CI context: {:?}", ci_context);
                    match ci_context.run_with_options(CiRunOptions {
                        skip_fetch_base: true,
                        ..Default::default()
                    }) {
                        Ok(result) => {
                            tracing::debug!("GitHub CI result: {:?}", result);
                            print_ci_result(&result, "GitHub CI");
                        }
                        Err(e) => {
                            eprintln!("Error running GitHub CI context: {}", e);
                            std::process::exit(1);
                        }
                    }
                    if !no_cleanup {
                        if let Err(e) = ci_context.teardown() {
                            eprintln!("Error tearing down GitHub CI context: {}", e);
                            std::process::exit(1);
                        }
                        tracing::debug!("GitHub CI context teared down");
                    } else {
                        tracing::debug!("Skipping teardown (--no-cleanup)");
                    }
                    std::process::exit(0);
                }
                Err(e) => {
                    eprintln!("Failed to get GitHub CI context: {}", e);
                    std::process::exit(1);
                }
                Ok(None) => {
                    // Not an actionable event (e.g. a `synchronize` that is not a
                    // rebased-PR-head sync). With the workflow now firing on every
                    // `synchronize`, this must be a graceful no-op, not a failure.
                    println!("No GitHub CI context found; nothing to do");
                    std::process::exit(0);
                }
            }
        }
        "install" => match install_github_ci_workflow() {
            Ok(path) => {
                println!("Installed GitHub Actions workflow to {}", path.display());
                std::process::exit(0);
            }
            Err(e) => {
                eprintln!("Failed to install GitHub CI workflow: {}", e);
                std::process::exit(1);
            }
        },
        other => {
            eprintln!("Unknown ci github subcommand: {}", other);
            print_ci_help_and_exit();
        }
    }
}

fn handle_ci_gitlab(args: &[String]) {
    if args.is_empty() {
        print_ci_gitlab_help_and_exit();
    }
    // Subcommands: install | run
    match args[0].as_str() {
        "run" => {
            let no_cleanup = args[1..].iter().any(|a| a == "--no-cleanup");
            let skip_push = args[1..].iter().any(|a| a == "--skip-push");
            let ci_context = get_gitlab_ci_context(skip_push);
            match ci_context {
                Ok(Some(ci_context)) => {
                    tracing::debug!("GitLab CI context: {:?}", ci_context);
                    match ci_context.run_with_options(CiRunOptions {
                        skip_push,
                        ..Default::default()
                    }) {
                        Ok(result) => {
                            tracing::debug!("GitLab CI result: {:?}", result);
                            print_ci_result(&result, "GitLab CI");
                        }
                        Err(e) => {
                            eprintln!("Error running GitLab CI context: {}", e);
                            std::process::exit(1);
                        }
                    }
                    if !no_cleanup {
                        if let Err(e) = ci_context.teardown() {
                            eprintln!("Error tearing down GitLab CI context: {}", e);
                            std::process::exit(1);
                        }
                        tracing::debug!("GitLab CI context teared down");
                    } else {
                        tracing::debug!("Skipping teardown (--no-cleanup)");
                    }
                    std::process::exit(0);
                }
                Err(e) => {
                    eprintln!("Failed to get GitLab CI context: {}", e);
                    std::process::exit(1);
                }
                Ok(None) => {
                    // No matching MR found - this is not an error, just nothing to do
                    std::process::exit(0);
                }
            }
        }
        "install" => {
            print_gitlab_ci_yaml();
            std::process::exit(0);
        }
        other => {
            eprintln!("Unknown ci gitlab subcommand: {}", other);
            print_ci_help_and_exit();
        }
    }
}

fn handle_ci_local(args: &[String]) {
    if args.is_empty() {
        print_ci_local_help_and_exit();
    }

    let event = args[0].as_str();
    let event_args: &[String] = &args[1..];
    let has_bool_flag = |name: &str| event_args.iter().any(|arg| arg == name);

    // Simple flag parser over remaining args: --key value
    let flag = |name: &str| -> Option<String> {
        let mut i = 0usize;
        while i < event_args.len() {
            if event_args[i] == name {
                if i + 1 < event_args.len() {
                    return Some(event_args[i + 1].clone());
                } else {
                    eprintln!("Missing value for flag {}", name);
                    std::process::exit(1);
                }
            }
            i += 1;
        }
        None
    };

    // Open current repo
    let repo = match find_repository_in_path(".") {
        Ok(r) => r,
        Err(e) => {
            eprintln!("Failed to open repository in current directory: {}", e);
            std::process::exit(1);
        }
    };

    match event {
        "merge" => {
            let skip_fetch_all = has_bool_flag("--skip-fetch");
            let skip_fetch_notes = skip_fetch_all || has_bool_flag("--skip-fetch-notes");
            let skip_fetch_base = skip_fetch_all || has_bool_flag("--skip-fetch-base");
            let skip_fetch_fork_notes = skip_fetch_all || has_bool_flag("--skip-fetch-fork-notes");
            let skip_push = has_bool_flag("--skip-push");

            // Required inputs for merge
            let merge_commit_sha = match flag("--merge-commit-sha") {
                Some(v) => v,
                None => {
                    eprintln!("--merge-commit-sha is required");
                    std::process::exit(1);
                }
            };

            let base_ref = match flag("--base-ref") {
                Some(v) => v,
                None => {
                    eprintln!("--base-ref is required (e.g., main)");
                    std::process::exit(1);
                }
            };

            // All flags required for merge
            let head_ref = match flag("--head-ref") {
                Some(v) => v,
                None => {
                    eprintln!("--head-ref is required");
                    std::process::exit(1);
                }
            };

            let head_sha = match flag("--head-sha") {
                Some(v) => v,
                None => {
                    eprintln!("--head-sha is required");
                    std::process::exit(1);
                }
            };

            let base_sha = match flag("--base-sha") {
                Some(v) => v,
                None => {
                    eprintln!("--base-sha is required");
                    std::process::exit(1);
                }
            };
            let fork_clone_url = flag("--fork-clone-url");

            let ctx = CiContext {
                repo,
                event: CiEvent::Merge {
                    merge_commit_sha,
                    head_ref,
                    head_sha,
                    base_ref,
                    base_sha,
                    fork_clone_url,
                },
                // Not used for local runs; teardown not invoked
                temp_dir: std::path::PathBuf::from("."),
            };

            tracing::debug!("Local CI context: {:?}", ctx);
            match ctx.run_with_options(CiRunOptions {
                skip_fetch_notes,
                skip_fetch_base,
                skip_fetch_fork_notes,
                skip_fetch_sync_refs: false,
                skip_push,
            }) {
                Ok(result) => {
                    tracing::debug!("Local CI result: {:?}", result);
                    print_ci_result(&result, "Local CI (merge)");
                }
                Err(e) => {
                    eprintln!("Error running local CI: {}", e);
                    std::process::exit(1);
                }
            }
            std::process::exit(0);
        }
        "sync" | "rebase" => {
            let skip_fetch_all = has_bool_flag("--skip-fetch");
            let skip_fetch_notes = skip_fetch_all || has_bool_flag("--skip-fetch-notes");
            let skip_fetch_sync_refs = skip_fetch_all || has_bool_flag("--skip-fetch-sync-refs");
            let skip_push = has_bool_flag("--skip-push");

            let previous_head_sha = match flag("--previous-head-sha") {
                Some(v) => v,
                None => {
                    eprintln!("--previous-head-sha is required");
                    std::process::exit(1);
                }
            };

            let previous_base_sha = flag("--previous-base-sha");

            let head_sha = match flag("--head-sha") {
                Some(v) => v,
                None => {
                    eprintln!("--head-sha is required");
                    std::process::exit(1);
                }
            };

            let base_sha = flag("--base-sha").unwrap_or_default();

            let base_ref = match flag("--base-ref") {
                Some(v) => v,
                None => {
                    if !base_sha.is_empty() {
                        base_sha.clone()
                    } else {
                        eprintln!("--base-ref is required");
                        std::process::exit(1);
                    }
                }
            };

            let previous_head_fetch_remote =
                flag("--previous-head-fetch-remote").or_else(|| flag("--remote"));

            let ctx = CiContext {
                repo,
                event: CiEvent::Sync {
                    previous_head_sha,
                    head_sha,
                    base_ref,
                    base_sha,
                    previous_base_sha,
                    previous_head_fetch_remote,
                },
                // Not used for local runs; teardown not invoked
                temp_dir: std::path::PathBuf::from("."),
            };

            tracing::debug!("Local CI context: {:?}", ctx);
            match ctx.run_with_options(CiRunOptions {
                skip_fetch_notes,
                skip_fetch_base: true,
                skip_fetch_fork_notes: false,
                skip_fetch_sync_refs,
                skip_push,
            }) {
                Ok(result) => {
                    tracing::debug!("Local CI result: {:?}", result);
                    print_ci_result(&result, "Local CI (sync)");
                }
                Err(e) => {
                    eprintln!("Error running local CI: {}", e);
                    std::process::exit(1);
                }
            }
            std::process::exit(0);
        }
        other => {
            eprintln!("Unknown local CI event: {}", other);
            print_ci_local_help_and_exit();
        }
    }
}

fn print_ci_help_and_exit() -> ! {
    eprintln!("git-ai ci - Continuous integration utilities");
    eprintln!();
    eprintln!("Usage: git-ai ci <subcommand> [args...]");
    eprintln!();
    eprintln!("Subcommands:");
    eprintln!("  github           GitHub CI");
    eprintln!("    run [--no-cleanup]  Run GitHub CI in current repo");
    eprintln!("    install        Install/update workflow in current repo");
    eprintln!("  gitlab           GitLab CI");
    eprintln!("    run [--no-cleanup] [--skip-push]");
    eprintln!("                   Run GitLab CI in current repo");
    eprintln!("    install        Print YAML snippet to add to .gitlab-ci.yml");
    eprintln!("  local            Run CI locally by event name and flags");
    eprintln!("                   Usage: git-ai ci local <event> [flags]");
    eprintln!("                   Events:");
    eprintln!(
        "                     merge  --merge-commit-sha <sha> --base-ref <ref> --head-ref <ref> --head-sha <sha> --base-sha <sha> [--fork-clone-url <url>]"
    );
    eprintln!(
        "                            [--skip-fetch-notes] [--skip-fetch-base] [--skip-fetch-fork-notes] [--skip-fetch] [--skip-push]"
    );
    eprintln!(
        "                     sync   --previous-head-sha <sha> --head-sha <sha> --base-ref <ref> [--base-sha <sha>]"
    );
    eprintln!(
        "                            [--remote <name-or-url>] [--skip-fetch-notes] [--skip-fetch-sync-refs] [--skip-fetch] [--skip-push]"
    );
    std::process::exit(1);
}

fn print_ci_local_help_and_exit() -> ! {
    eprintln!("git-ai ci local - Run CI locally by event name and flags");
    eprintln!();
    eprintln!("Usage: git-ai ci local <event> [flags]");
    eprintln!();
    eprintln!("Events:");
    eprintln!(
        "  merge  --merge-commit-sha <sha> --base-ref <ref> --head-ref <ref> --head-sha <sha> --base-sha <sha> [--fork-clone-url <url>]"
    );
    eprintln!(
        "         [--skip-fetch-notes] [--skip-fetch-base] [--skip-fetch-fork-notes] [--skip-fetch] [--skip-push]"
    );
    eprintln!(
        "  sync   --previous-head-sha <sha> --head-sha <sha> --base-ref <ref> [--base-sha <sha>]"
    );
    eprintln!(
        "         [--remote <name-or-url>] [--skip-fetch-notes] [--skip-fetch-sync-refs] [--skip-fetch] [--skip-push]"
    );
    std::process::exit(1);
}

fn print_ci_github_help_and_exit() -> ! {
    eprintln!("git-ai ci github - GitHub CI utilities");
    eprintln!();
    eprintln!("Usage: git-ai ci github <subcommand> [args...]");
    eprintln!();
    eprintln!("Subcommands:");
    eprintln!("  run [--no-cleanup]   Run GitHub CI in current repo");
    eprintln!("                       --no-cleanup  Skip teardown after run");
    eprintln!("  install              Install/update workflow in current repo");
    std::process::exit(1);
}

fn print_ci_gitlab_help_and_exit() -> ! {
    eprintln!("git-ai ci gitlab - GitLab CI utilities");
    eprintln!();
    eprintln!("Usage: git-ai ci gitlab <subcommand> [args...]");
    eprintln!();
    eprintln!("Subcommands:");
    eprintln!("  run [--no-cleanup] [--skip-push]");
    eprintln!("                       Run GitLab CI in current repo");
    eprintln!("                       --no-cleanup  Skip teardown after run");
    eprintln!("                       --skip-push   Compute authorship without pushing notes");
    eprintln!("  install              Print YAML snippet to add to .gitlab-ci.yml");
    std::process::exit(1);
}
