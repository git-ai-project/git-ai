use crate::git::refs::{
    AI_AUTHORSHIP_PUSH_REFSPEC, copy_ref, fallback_merge_notes_ours, merge_notes_from_ref,
    ref_exists, tracking_ref_for_remote,
};
use crate::{
    error::GitAiError,
    git::{cli_parser::ParsedGitInvocation, repository::exec_git},
};

use super::repository::{InternalGitProfile, Repository, exec_git_with_profile};

#[cfg(windows)]
fn disabled_hooks_config() -> &'static str {
    "core.hooksPath=NUL"
}

#[cfg(not(windows))]
fn disabled_hooks_config() -> &'static str {
    "core.hooksPath=/dev/null"
}

/// Result of checking for authorship notes on a remote
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NotesExistence {
    /// Notes were found and fetched from the remote
    Found,
    /// Confirmed that no notes exist on the remote
    NotFound,
}

pub fn fetch_remote_from_args(
    repository: &Repository,
    parsed_args: &ParsedGitInvocation,
) -> Result<String, GitAiError> {
    let remotes = repository.remotes().ok();
    let remote_names: Vec<String> = remotes
        .as_ref()
        .map(|r| {
            (0..r.len())
                .filter_map(|i| r.get(i).map(|s| s.to_string()))
                .collect()
        })
        .unwrap_or_default();

    // 2) Fetch authorship refs from the appropriate remote
    // Try to detect remote (named remote, URL, or local path) from args first
    let positional_remote = extract_repository_arg_from_args(&parsed_args.command_args);
    let specified_remote = positional_remote.or_else(|| {
        parsed_args
            .command_args
            .iter()
            .find(|a| remote_names.iter().any(|r| r == *a))
            .cloned()
    });

    let remote = specified_remote
        .or_else(|| repository.upstream_remote().ok().flatten())
        .or_else(|| repository.get_default_remote().ok().flatten());

    remote.map(|r| r.to_string()).ok_or_else(|| {
        GitAiError::Generic(
            "Could not determine a remote for fetch/push operation. \
                 No remote was specified in args, no upstream is configured, \
                 and no default remote was found."
                .to_string(),
        )
    })
}

pub fn push_remote_from_args(
    repository: &Repository,
    parsed_args: &ParsedGitInvocation,
) -> Result<String, GitAiError> {
    let remotes = repository.remotes().ok();
    let remote_names: Vec<String> = remotes
        .as_ref()
        .map(|r| {
            (0..r.len())
                .filter_map(|i| r.get(i).map(|s| s.to_string()))
                .collect()
        })
        .unwrap_or_default();

    let specified_remote =
        extract_repository_arg_from_args(&parsed_args.command_args).or_else(|| {
            parsed_args
                .command_args
                .iter()
                .find(|a| remote_names.iter().any(|r| r == *a))
                .cloned()
        });

    let remote = specified_remote
        .or_else(|| repository.upstream_remote().ok().flatten())
        .or_else(|| repository.get_default_remote().ok().flatten());

    remote.map(|r| r.to_string()).ok_or_else(|| {
        GitAiError::Generic(
            "Could not determine a remote for push operation. \
                 No remote was specified in args, no upstream is configured, \
                 and no default remote was found."
                .to_string(),
        )
    })
}

/// Try to fetch authorship notes from all remotes for source commits that are missing
/// local notes. Used before rewrite attribution so remote source notes are available
/// locally before we copy/shift them.
///
/// Uses the safe fetch pattern (tracking ref + merge with `-s ours`) so local notes
/// are never overwritten. If one or more fetches fail, keep trying the remaining
/// remotes; only return an error if the requested source notes are still missing
/// afterward.
pub fn fetch_missing_notes_for_commits(
    repository: &Repository,
    source_commits: &[String],
) -> Result<(), GitAiError> {
    use std::collections::HashSet;

    fn noted_commits(repository: &Repository, commit_shas: &[String]) -> HashSet<String> {
        // Backend-aware presence check: on the HTTP backend notes live in the
        // notes-db cache, not refs/notes/ai — without this, every rewrite of
        // cached-note commits triggered pointless notes fetches from all remotes.
        crate::git::notes_api::commits_with_notes(repository, commit_shas).unwrap_or_default()
    }

    let noted_before_fetch = noted_commits(repository, source_commits);

    let missing: Vec<&String> = source_commits
        .iter()
        .filter(|sha| !noted_before_fetch.contains(sha.as_str()))
        .collect();

    if missing.is_empty() {
        return Ok(());
    }

    // On the HTTP notes backend the server — not refs/notes/ai — is the
    // source of truth: pull the missing source notes straight from it into
    // the local cache first. The git refs fetch below requires working SSH
    // auth in the daemon's environment and only helps repos whose notes live
    // in refs; rewrites were stranding notes whenever that fetch failed
    // (e.g. `Permission denied (publickey)`) even though the backend held
    // every source note.
    if crate::config::Config::fresh().notes_backend_enabled() {
        let missing_owned: Vec<String> = missing.iter().map(|sha| sha.to_string()).collect();
        match crate::git::notes_api::warm_cache_for_commits(&missing_owned) {
            Ok(cached) => {
                let cached: HashSet<String> = cached.into_iter().collect();
                if missing_owned.iter().all(|sha| cached.contains(sha)) {
                    return Ok(());
                }
            }
            Err(e) => {
                tracing::debug!("HTTP backend fetch for missing source notes failed: {}", e);
            }
        }
    }

    tracing::debug!(
        "Source commits missing notes: {:?}, trying to fetch from remotes",
        missing
    );

    let mut first_fetch_error: Option<GitAiError> = None;
    if let Ok(remotes) = repository.remotes_with_urls() {
        for (remote_name, _) in remotes {
            tracing::debug!("Attempting safe notes fetch from remote {}", remote_name);
            match fetch_authorship_notes(repository, &remote_name) {
                Ok(_) => tracing::debug!("Fetched and merged notes from remote {}", remote_name),
                Err(e) => {
                    tracing::debug!("Notes fetch from remote {} failed: {}", remote_name, e);
                    if first_fetch_error.is_none() {
                        first_fetch_error = Some(e);
                    }
                }
            }
        }
    }

    if let Some(error) = first_fetch_error {
        let noted_after_fetch = noted_commits(repository, source_commits);
        let still_missing: Vec<&String> = source_commits
            .iter()
            .filter(|sha| !noted_after_fetch.contains(sha.as_str()))
            .collect();
        if !still_missing.is_empty() {
            return Err(GitAiError::Generic(format!(
                "failed to fetch authorship notes for source commits {:?}: {}",
                still_missing, error
            )));
        }
    }

    Ok(())
}

/// Best-effort variant of [`fetch_missing_notes_for_commits`] for rewrite
/// attribution. A failed fetch must not abort the note shift: sources whose
/// notes are available locally still deserve migration, and sources that stay
/// missing end up without a note either way — aborting only widens the loss
/// to every commit in the rewrite.
pub fn fetch_missing_notes_for_commits_best_effort(
    repository: &Repository,
    source_commits: &[String],
) {
    if let Err(error) = fetch_missing_notes_for_commits(repository, source_commits) {
        tracing::warn!(
            %error,
            "source-note fetch failed; shifting the notes that are available locally"
        );
    }
}

// for use with post-fetch and post-pull and post-clone hooks
// Returns Ok(NotesExistence::Found) if notes were found and fetched,
// Ok(NotesExistence::NotFound) if confirmed no notes exist on remote,
// Err(...) for actual errors (network, permissions, etc.)
pub fn fetch_authorship_notes(
    repository: &Repository,
    remote_name: &str,
) -> Result<NotesExistence, GitAiError> {
    // A rewrite needs its source note now; a later sync cannot repair credit
    // on the rewritten destination. Keep ordinary Git authentication here.
    fetch_notes(repository, remote_name, InternalGitProfile::General)
}

pub(crate) fn fetch_background_notes(
    repository: &Repository,
    remote_name: &str,
) -> Result<NotesExistence, GitAiError> {
    fetch_notes(repository, remote_name, InternalGitProfile::BackgroundNotes)
}

fn fetch_notes(
    repository: &Repository,
    remote_name: &str,
    profile: InternalGitProfile,
) -> Result<NotesExistence, GitAiError> {
    // Generate tracking ref for this remote
    let tracking_ref = tracking_ref_for_remote(remote_name);

    tracing::info!(backend = "git_notes", "fetching authorship notes");
    // Fetch notes to tracking ref with explicit refspec.
    // If the remote does not have refs/notes/ai yet, treat that as NotFound.
    let fetch_refspec = format!("+refs/notes/ai:{}", tracking_ref);

    // Build the internal authorship fetch with explicit flags and disabled hooks.
    // IMPORTANT: use repository.global_args_for_exec() to ensure -C flag is present for bare repos.
    let fetch_authorship = build_authorship_fetch_args(
        repository.global_args_for_exec(),
        remote_name,
        &fetch_refspec,
    );

    if let Err(error) = exec_git_with_profile(&fetch_authorship, profile) {
        if is_missing_remote_notes_ref_error(&error) {
            return Ok(NotesExistence::NotFound);
        }
        return Err(redact_notes_error(error));
    }

    // A successful fetch installed the tracking ref. Git's notes merge
    // initializes a missing local ref too, so the common path needs no
    // show-ref subprocesses. Retain the mixed-fanout fallback on failure.
    if merge_notes_from_ref(repository, &tracking_ref).is_err() {
        let local_notes_ref = "refs/notes/ai";
        if ref_exists(repository, local_notes_ref) {
            fallback_merge_notes_ours(repository, &tracking_ref).map_err(redact_notes_error)?;
        } else {
            copy_ref(repository, &tracking_ref, local_notes_ref).map_err(redact_notes_error)?;
        }
    }
    Ok(NotesExistence::Found)
}

fn is_missing_remote_notes_ref_error(error: &GitAiError) -> bool {
    let GitAiError::GitCliError { stderr, .. } = error else {
        return false;
    };

    let stderr_lower = stderr.to_ascii_lowercase();
    stderr_lower.contains("refs/notes/ai")
        && (stderr_lower.contains("couldn't find remote ref")
            || stderr_lower.contains("could not find remote ref")
            || stderr_lower.contains("remote ref does not exist")
            || stderr_lower.contains("not our ref"))
}
/// Maximum number of fetch-merge-push attempts before giving up.
/// On busy monorepos, concurrent pushers can cause non-fast-forward rejections
/// even after a successful merge, so we retry the full cycle.
const PUSH_NOTES_MAX_ATTEMPTS: usize = 3;

// for use with post-push hook
pub fn push_authorship_notes(repository: &Repository, remote_name: &str) -> Result<(), GitAiError> {
    // Belt-and-suspenders: when the HTTP backend is active, notes are not stored
    // in refs/notes/ai so there is nothing to push.
    if crate::config::Config::get().notes_backend_kind() == crate::config::NotesBackendKind::Http {
        tracing::debug!("push_authorship_notes: skipping refs/notes/ai push (Http backend active)");
        return Ok(());
    }

    let exec_git =
        |args: &[String]| exec_git_with_profile(args, InternalGitProfile::BackgroundNotes);
    let mut last_error = None;

    for attempt in 0..PUSH_NOTES_MAX_ATTEMPTS {
        if attempt > 0 {
            tracing::debug!(
                "retrying notes push (attempt {}/{})",
                attempt + 1,
                PUSH_NOTES_MAX_ATTEMPTS
            );
        }

        // The pre-push fetch remains best-effort, except when credentials are
        // unavailable: don't immediately prompt again. The next push retries
        // with current refs and credentials, not a detached stale operation.
        if let Err(error) = fetch_background_notes(repository, remote_name)
            && matches!(&error, GitAiError::Generic(s)
                if s == super::askpass::TIMEOUT_MARKER || s == super::askpass::UNAVAILABLE)
            && !has_distinct_push_url(repository, remote_name)
        {
            return Err(error);
        }

        // Push notes without force (requires fast-forward)
        let push_args = build_authorship_push_args(repository.global_args_for_exec(), remote_name);

        match exec_git(&push_args) {
            Ok(_) => return Ok(()),
            Err(e) => {
                if is_non_fast_forward_error(&e) && attempt + 1 < PUSH_NOTES_MAX_ATTEMPTS {
                    // Another pusher updated remote notes between our merge and push.
                    // Retry the full fetch-merge-push cycle.
                    last_error = Some(redact_notes_error(e));
                    continue;
                }
                return Err(redact_notes_error(e));
            }
        }
    }

    Err(last_error
        .unwrap_or_else(|| GitAiError::Generic("notes push exhausted retries".to_string())))
}

// A named remote can fetch and push with independent credentials. Only on
// credential failure, let Git resolve pushurl and insteadOf/pushInsteadOf.
fn has_distinct_push_url(repository: &Repository, remote: &str) -> bool {
    if remote.contains(':') || std::path::Path::new(remote).is_absolute() {
        return has_distinct_literal_push_url(repository, remote);
    }
    let get_url = |flags: &[&str]| {
        let mut args = repository.global_args_for_exec();
        args.extend(["remote".into(), "get-url".into()]);
        args.extend(flags.iter().map(|s| s.to_string()));
        args.extend(["--".into(), remote.to_owned()]);
        exec_git(&args).map(|output| output.stdout)
    };
    let Ok(fetch) = get_url(&[]) else {
        return has_distinct_literal_push_url(repository, remote);
    };
    get_url(&["--push", "--all"]).is_ok_and(|push| {
        push.split(|&b| b == b'\n')
            .any(|url| !url.is_empty() && url.trim_ascii_end() != fetch.trim_ascii_end())
    })
}

// get-url accepts named remotes only. Ask Git for the effective rewrite
// rules (including conditional includes), never passing a literal URL.
fn has_distinct_literal_push_url(repository: &Repository, remote: &str) -> bool {
    let mut args = repository.global_args_for_exec();
    let pattern = r"^url\..*\.(pushinsteadof|insteadof)$";
    args.extend(["config", "-z", "--get-regexp", pattern].map(str::to_owned));
    exec_git(&args).is_ok_and(|out| push_rewrite_differs(remote, &out.stdout))
}

fn push_rewrite_differs(remote: &str, rules: &[u8]) -> bool {
    let rewrite = |rule: &str| {
        rules
            .rsplit(|&byte| byte == 0)
            .filter_map(|record| {
                let (key, prefix) = std::str::from_utf8(record).ok()?.split_once('\n')?;
                let base = key.strip_prefix("url.")?.strip_suffix(rule)?;
                Some((prefix.len(), base, remote.strip_prefix(prefix)?))
            })
            // Longest prefix wins; preserve the first match on ties.
            .max_by_key(|(len, _, _)| *len)
            .map(|(_, base, rest)| format!("{base}{rest}"))
    };
    rewrite(".pushinsteadof")
        .is_some_and(|push| push != rewrite(".insteadof").as_deref().unwrap_or(remote))
}

// Remote URLs, Git argv and even successful stderr may contain credentials.
fn redact_notes_error(error: GitAiError) -> GitAiError {
    match error {
        GitAiError::GitCliError { code, .. } if crate::daemon::daemon_process_active() => {
            GitAiError::Generic(format!(
                "Git notes sync failed (exit {})",
                code.unwrap_or(-1)
            ))
        }
        other => other,
    }
}

fn is_non_fast_forward_error(error: &GitAiError) -> bool {
    let GitAiError::GitCliError { stderr, .. } = error else {
        return false;
    };
    stderr.contains("non-fast-forward")
}

fn extract_repository_arg_from_args(args: &[String]) -> Option<String> {
    let mut after_double_dash = false;

    for arg in args {
        if !after_double_dash {
            if arg == "--" {
                after_double_dash = true;
                continue;
            }
            if arg.starts_with('-') {
                // Option; skip
                continue;
            }
        }

        // Candidate positional arg; determine if it's a repository URL/path
        let s = arg.as_str();

        // 1) URL forms (https://, ssh://, file://, git://, etc.)
        if s.contains("://") || s.starts_with("file://") {
            return Some(arg.clone());
        }

        // 2) SCP-like syntax: user@host:path
        if s.contains('@') && s.contains(':') && !s.contains("://") {
            return Some(arg.clone());
        }

        // 3) Local path forms
        if s.starts_with('/') || s.starts_with("./") || s.starts_with("../") || s.starts_with("~/")
        {
            return Some(arg.clone());
        }

        // Heuristic: bare repo directories often end with .git
        if s.ends_with(".git") {
            return Some(arg.clone());
        }

        // 4) As a last resort, if the path exists on disk, treat as local path
        if std::path::Path::new(s).exists() {
            return Some(arg.clone());
        }

        // Otherwise, do not treat this positional token as a repository; likely a refspec
        break;
    }

    None
}

fn with_disabled_hooks(mut args: Vec<String>) -> Vec<String> {
    args.push("-c".to_string());
    args.push(disabled_hooks_config().to_string());
    args
}

fn build_authorship_fetch_args(
    global_args: Vec<String>,
    remote_name: &str,
    fetch_refspec: &str,
) -> Vec<String> {
    let mut args = with_disabled_hooks(global_args);
    args.push("fetch".to_string());
    args.push("--no-tags".to_string());
    args.push("--recurse-submodules=no".to_string());
    args.push("--no-write-fetch-head".to_string());
    args.push("--no-write-commit-graph".to_string());
    args.push("--no-auto-maintenance".to_string());
    args.push(remote_name.to_string());
    args.push(fetch_refspec.to_string());
    args
}

fn build_authorship_push_args(global_args: Vec<String>, remote_name: &str) -> Vec<String> {
    let mut args = with_disabled_hooks(global_args);
    args.push("push".to_string());
    args.push("--quiet".to_string());
    args.push("--no-recurse-submodules".to_string());
    args.push("--no-verify".to_string());
    args.push("--no-signed".to_string());
    args.push(remote_name.to_string());
    args.push(AI_AUTHORSHIP_PUSH_REFSPEC.to_string());
    args
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn push_rewrite_does_not_repeat_auth_for_same_destination() {
        let rules = b"url.write:.pushinsteadof\nrepo:\0\
                      url.read:.insteadof\nrepo:\0\
                      url.read:one.pushinsteadof\nrepo:one\0";
        assert!(!push_rewrite_differs("repo:one/sub", rules));
        assert!(push_rewrite_differs("repo:two", rules));
        assert!(!push_rewrite_differs("unrelated", rules));
    }

    fn set_http_backend_env(db_path: &str, server_url: &str) {
        // Safety: test-only env var manipulation, serialized on notes_db_env.
        unsafe {
            std::env::set_var("GIT_AI_TEST_NOTES_DB_PATH", db_path);
            std::env::set_var("GIT_AI_NOTES_BACKEND_KIND", "http");
            std::env::set_var("GIT_AI_NOTES_BACKEND_URL", server_url);
            std::env::set_var("GIT_AI_API_KEY", "sync-authorship-test-key");
        }
    }

    fn clear_http_backend_env() {
        unsafe {
            std::env::remove_var("GIT_AI_TEST_NOTES_DB_PATH");
            std::env::remove_var("GIT_AI_NOTES_BACKEND_KIND");
            std::env::remove_var("GIT_AI_NOTES_BACKEND_URL");
            std::env::remove_var("GIT_AI_API_KEY");
        }
    }

    /// Regression: a rewrite's missing source notes must be fetched from the
    /// HTTP notes backend when the git refs fetch cannot succeed (e.g. the
    /// daemon's environment has no SSH auth to the remote). This path was
    /// previously refs-fetch-only, so rebases/restacks stranded authorship
    /// notes with `failed to fetch authorship notes for source commits`
    /// even though the backend held every source note.
    #[test]
    #[serial_test::serial(notes_db_env)]
    fn fetch_missing_notes_pulls_sources_from_http_backend_when_refs_fetch_fails() {
        use crate::git::test_utils::TmpRepo;
        use tempfile::NamedTempFile;

        let tmp_db = NamedTempFile::new().expect("tmp notes-db");

        let repo = TmpRepo::new().expect("TmpRepo::new");
        repo.write_file("src.txt", "content", false).expect("write");
        let sha = repo.commit_all("source commit").expect("commit");

        // A remote whose fetch always fails, standing in for broken SSH auth.
        repo.git_command(&["remote", "add", "origin", "/nonexistent/git-ai-test-remote"])
            .expect("remote add");

        // The backend holds the note the local cache and refs are missing.
        let mut server = mockito::Server::new();
        let notes_json =
            serde_json::json!({ "notes": { sha.clone(): "server-note-content" } }).to_string();
        let _mock = server
            .mock(
                "GET",
                mockito::Matcher::Regex(r"^/worker/notes/".to_string()),
            )
            .with_status(200)
            .with_header("content-type", "application/json")
            .with_body(&notes_json)
            .create();

        set_http_backend_env(tmp_db.path().to_str().unwrap(), &server.url());

        let result = fetch_missing_notes_for_commits(repo.gitai_repo(), std::slice::from_ref(&sha));

        // The note must now be in the local cache as an already-synced row.
        let cached = {
            let db = crate::notes::db::NotesDatabase::global().expect("global db");
            let lock = db.lock().expect("lock");
            lock.get_note(&sha).expect("get_note")
        };
        clear_http_backend_env();

        assert!(
            result.is_ok(),
            "fetch_missing_notes_for_commits should succeed via the HTTP backend: {:?}",
            result
        );
        assert_eq!(cached, Some("server-note-content".to_string()));
    }

    /// The error contract is preserved: when neither the HTTP backend nor
    /// any remote can produce the missing source notes, the fetch still
    /// fails loudly with the missing SHAs.
    #[test]
    #[serial_test::serial(notes_db_env)]
    fn fetch_missing_notes_still_errors_when_backend_lacks_note() {
        use crate::git::test_utils::TmpRepo;
        use tempfile::NamedTempFile;

        let tmp_db = NamedTempFile::new().expect("tmp notes-db");

        let repo = TmpRepo::new().expect("TmpRepo::new");
        repo.write_file("src.txt", "missing content", false)
            .expect("write");
        let sha = repo.commit_all("missing source commit").expect("commit");
        repo.git_command(&["remote", "add", "origin", "/nonexistent/git-ai-test-remote"])
            .expect("remote add");

        let mut server = mockito::Server::new();
        let _mock = server
            .mock(
                "GET",
                mockito::Matcher::Regex(r"^/worker/notes/".to_string()),
            )
            .with_status(200)
            .with_header("content-type", "application/json")
            .with_body(r#"{"notes": {}}"#)
            .create();

        set_http_backend_env(tmp_db.path().to_str().unwrap(), &server.url());
        let result = fetch_missing_notes_for_commits(repo.gitai_repo(), std::slice::from_ref(&sha));
        clear_http_backend_env();

        let err = result.expect_err("missing everywhere should still be an error");
        assert!(
            err.to_string().contains(&sha),
            "error should name the missing sha: {err}"
        );
    }

    #[test]
    fn authorship_fetch_args_always_disable_hooks() {
        let disabled_hooks = disabled_hooks_config();
        let args = build_authorship_fetch_args(
            vec!["-C".to_string(), "/tmp/repo".to_string()],
            "origin",
            "+refs/notes/ai:refs/notes/ai-remote/origin",
        );

        assert!(
            args.windows(2)
                .any(|pair| pair[0] == "-c" && pair[1] == disabled_hooks)
        );
        assert!(args.contains(&"fetch".to_string()));
    }

    #[test]
    fn authorship_push_args_always_disable_hooks() {
        let disabled_hooks = disabled_hooks_config();
        let args =
            build_authorship_push_args(vec!["-C".to_string(), "/tmp/repo".to_string()], "origin");

        assert!(
            args.windows(2)
                .any(|pair| pair[0] == "-c" && pair[1] == disabled_hooks)
        );
        assert!(args.contains(&"push".to_string()));
    }

    #[test]
    fn repository_arg_extractor_recognizes_explicit_paths_and_urls() {
        assert_eq!(
            extract_repository_arg_from_args(&[
                "/tmp/remote.git".to_string(),
                "HEAD:refs/heads/main".to_string()
            ]),
            Some("/tmp/remote.git".to_string())
        );
        assert_eq!(
            extract_repository_arg_from_args(&[
                "https://example.com/repo.git".to_string(),
                "main".to_string()
            ]),
            Some("https://example.com/repo.git".to_string())
        );
        assert_eq!(
            extract_repository_arg_from_args(&["HEAD:refs/heads/main".to_string()]),
            None
        );
    }

    #[test]
    fn missing_remote_notes_ref_error_is_detected() {
        let err = GitAiError::GitCliError {
            code: Some(128),
            stderr: "fatal: couldn't find remote ref refs/notes/ai".to_string(),
            args: vec!["fetch".to_string(), "origin".to_string()],
        };
        assert!(is_missing_remote_notes_ref_error(&err));
    }

    #[test]
    fn missing_remote_notes_ref_error_ignores_unrelated_git_errors() {
        let err = GitAiError::GitCliError {
            code: Some(128),
            stderr: "fatal: Authentication failed for 'https://github.com/org/repo.git/'"
                .to_string(),
            args: vec!["fetch".to_string(), "origin".to_string()],
        };
        assert!(!is_missing_remote_notes_ref_error(&err));
    }
}
