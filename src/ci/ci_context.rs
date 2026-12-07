use crate::authorship::authorship_log_serialization::AuthorshipLog;
use crate::authorship::rewrite::{RewriteEvent, handle_rewrite_event, shift_missing_ci_notes};
use crate::error::GitAiError;
use crate::git::notes_api::{read_authorship_v3, read_note};
use crate::git::refs::{
    AI_AUTHORSHIP_FORK_TRACKING_REF, copy_missing_notes_for_commits_from_ref, ref_exists,
};
use crate::git::repository::{
    CommitRange, Repository, exec_git, exec_git_allow_nonzero, exec_git_stdin,
};
use crate::git::sync_authorship::fetch_authorship_notes;
use std::fs;
use std::path::PathBuf;

#[cfg(windows)]
const NULL_HOOKS: &str = "NUL";
#[cfg(not(windows))]
const NULL_HOOKS: &str = "/dev/null";

#[derive(Debug)]
pub enum CiEvent {
    Merge {
        merge_commit_sha: String,
        head_ref: String,
        head_sha: String,
        base_ref: String,
        base_sha: String,
        /// Clone URL of the fork repository, if this PR came from a fork.
        /// When set, notes will be fetched from the fork before processing.
        fork_clone_url: Option<String>,
    },
    Sync {
        previous_head_sha: String,
        head_sha: String,
        base_ref: String,
        base_sha: String,
        previous_base_sha: Option<String>,
        previous_head_fetch_remote: Option<String>,
    },
}

/// Result of running CiContext
#[derive(Debug)]
pub enum CiRunResult {
    /// Authorship was successfully rewritten for a squash/rebase merge
    AuthorshipRewritten {
        #[allow(dead_code)]
        authorship_log: AuthorshipLog,
    },
    /// Authorship was successfully rewritten for one or more rebased commits
    SyncAuthorshipRewritten {
        #[allow(dead_code)]
        commit_count: usize,
    },
    /// Skipped: merge commit has multiple parents (simple merge - authorship already present)
    SkippedSimpleMerge,
    /// Skipped: merge commit equals head (fast-forward - no rewrite needed)
    SkippedFastForward,
    /// Skipped: the PR synchronize event was not a rebase-like rewrite
    SkippedNonRebaseSync,
    /// Skipped: one or more current PR commits already have authorship notes
    SkippedExistingSyncNotes,
    /// Authorship already exists for this commit
    AlreadyExists {
        #[allow(dead_code)]
        authorship_log: AuthorshipLog,
    },
    /// Fork notes were fetched and preserved for a merge commit from a fork
    ForkNotesPreserved,
    /// No AI authorship to track (pre-git-ai commits or human-only code)
    NoAuthorshipAvailable,
}

#[derive(Debug, Clone, Copy, Default)]
pub struct CiRunOptions {
    pub skip_fetch_notes: bool,
    pub skip_fetch_base: bool,
    pub skip_fetch_fork_notes: bool,
    pub skip_fetch_sync_refs: bool,
    pub skip_push: bool,
}

#[derive(Debug)]
pub struct CiContext {
    pub repo: Repository,
    pub event: CiEvent,
    pub temp_dir: PathBuf,
}

impl CiContext {
    /// Create a CiContext with an existing repository (no automatic cleanup)
    #[allow(dead_code)]
    pub fn with_repository(repo: Repository, event: CiEvent) -> Self {
        CiContext {
            repo,
            event,
            temp_dir: PathBuf::new(), // Empty path indicates no cleanup needed
        }
    }

    pub fn run(&self) -> Result<CiRunResult, GitAiError> {
        self.run_with_options(CiRunOptions::default())
    }

    pub fn run_with_options(&self, options: CiRunOptions) -> Result<CiRunResult, GitAiError> {
        self.run_with_landing(options, None)
    }

    pub(crate) fn run_with_landing(
        &self,
        options: CiRunOptions,
        merged_at: Option<i64>,
    ) -> Result<CiRunResult, GitAiError> {
        match &self.event {
            CiEvent::Merge {
                merge_commit_sha,
                head_ref: _,
                head_sha,
                base_ref,
                base_sha,
                fork_clone_url,
            } => {
                println!("Working repository is in {}", self.repo.path().display());

                if options.skip_fetch_notes {
                    println!("Skipping authorship history fetch");
                } else {
                    println!("Fetching authorship history");
                    // Ensure we have the full authorship history before checking for existing notes
                    fetch_authorship_notes(&self.repo, "origin")?;
                    println!("Fetched authorship history");
                }

                // Check if authorship already exists for this commit
                match read_authorship_v3(&self.repo, merge_commit_sha) {
                    Ok(existing_log) => {
                        println!("{} already has authorship", merge_commit_sha);
                        return Ok(CiRunResult::AlreadyExists {
                            authorship_log: existing_log,
                        });
                    }
                    Err(e) => {
                        if read_note(&self.repo, merge_commit_sha).is_some() {
                            return Err(e);
                        }
                    }
                }

                // Only handle squash or rebase-like merges.
                // Skip simple merge commits (2+ parents) and fast-forward merges (merge commit == head).
                let merge_commit = self.repo.find_commit(merge_commit_sha.clone())?;
                if merge_commit_sha == head_sha {
                    // No parent identifies the old upstream tip after a
                    // fast-forward. A stale base could let the fork claim
                    // earlier upstream commits. Import only the known head.
                    if fork_clone_url.is_some() {
                        if !crate::git::repo_state::is_valid_git_oid(head_sha) {
                            return Err(GitAiError::Generic(
                                "A fork fast-forward requires the full PR head commit ID".into(),
                            ));
                        }
                        println!("Fast-forward from fork: only importing notes for the PR head");
                        let head = std::slice::from_ref(head_sha);
                        self.import_fork_notes_for_commits(fork_clone_url, head, options)?;
                        if self.has_notes_for_any_commit(head)? {
                            if !options.skip_push {
                                self.repo.push_authorship("origin")?;
                            }
                            return Ok(CiRunResult::ForkNotesPreserved);
                        }
                    }
                    return Ok(CiRunResult::SkippedFastForward);
                }
                let shallow = self.repo.common_dir().join("shallow");
                let is_shallow = shallow.try_exists()?;
                let shallow_tip = is_shallow
                    && fs::metadata(&shallow)?.len() <= merge_commit_sha.len() as u64 + 2
                    && fs::read_to_string(&shallow)?.trim() == merge_commit_sha;
                let (first_parent, parent_count) = if shallow_tip {
                    shallow_landing_parents(&self.repo, merge_commit_sha)?
                } else {
                    let mut parents = merge_commit.parents().peekable();
                    (parents.peek().map(|p| p.id()), parents.count())
                };
                // Another boundary could truncate either PR range or hide
                // upstream history from the fork allowlist. A premature
                // squash note would also prevent retrying with full history.
                if is_shallow && (parent_count <= 1 || fork_clone_url.is_some()) {
                    if !shallow_tip {
                        return Err(GitAiError::Generic(
                            "Cannot verify PR or fork ancestry in a shallow checkout; fetch full history".into(),
                        ));
                    }
                    if !config_keys_absent(
                        &self.repo,
                        r"^(remote\..*\.(promisor|partialclonefilter)|extensions\.partialclone)$",
                    ) {
                        return Err(GitAiError::Generic(
                            "Cannot safely inspect a shallow partial clone; fetch full history"
                                .into(),
                        ));
                    }
                }
                if parent_count > 1 {
                    // For fork PRs with merge commits, the merged commits keep
                    // their fork SHAs. Import only notes for those PR commits,
                    // then push the scoped local authorship ref.
                    if fork_clone_url.is_some()
                        && let Some(parent) = &first_parent
                    {
                        // The reported base may already contain the merge.
                        let (_, original_commits) = self.pr_only_commits(parent, head_sha, "")?;
                        let fork_notes_imported = self.import_fork_notes_for_commits(
                            fork_clone_url,
                            &original_commits,
                            options,
                        )?;
                        if !self.has_notes_for_any_commit(&original_commits)? {
                            println!(
                                "No local authorship notes available for fork PR commits; skipping fork note push"
                            );
                            return Ok(CiRunResult::SkippedSimpleMerge);
                        }

                        println!(
                            "{} has {} parents (merge commit from fork) - preserving fork notes",
                            merge_commit_sha, parent_count
                        );
                        if fork_notes_imported > 0 {
                            println!(
                                "Imported {} fork authorship notes for PR commits",
                                fork_notes_imported
                            );
                        } else {
                            println!(
                                "Using existing local authorship notes (no additional fork notes fetched)"
                            );
                        }
                        if options.skip_push {
                            println!("Skipping authorship push (--skip-push). Done.");
                        } else {
                            println!("Pushing authorship...");
                            self.repo.push_authorship("origin")?;
                            println!("Pushed authorship. Done.");
                        }
                        return Ok(CiRunResult::ForkNotesPreserved);
                    }
                    println!(
                        "{} has {} parents (simple merge)",
                        merge_commit_sha, parent_count
                    );
                    return Ok(CiRunResult::SkippedSimpleMerge);
                }

                println!(
                    "Rewriting authorship for {} -> {} (squash or rebase-like merge)",
                    head_sha, merge_commit_sha
                );
                if options.skip_fetch_base {
                    println!("Skipping base branch fetch for {}", base_ref);
                    self.repo.revparse_single(base_ref).map_err(|e| {
                        GitAiError::Generic(format!(
                            "Failed to resolve base ref '{}' locally while --skip-fetch-base is set: {}",
                            base_ref, e
                        ))
                    })?;
                } else {
                    println!("Fetching base branch {}", base_ref);
                    // Ensure we have all the required commits from the base branch
                    self.repo.fetch_branch(base_ref, "origin").map_err(|e| {
                        GitAiError::Generic(format!(
                            "Failed to fetch base branch '{}': {}",
                            base_ref, e
                        ))
                    })?;
                    println!("Fetched base branch.");
                }

                let onto = match first_parent {
                    Some(sha) => sha,
                    None => merge_commit.parent(0)?.id(),
                };
                let (original_commits_base, original_commits) =
                    if fork_clone_url.is_some() || shallow_tip {
                        self.pr_only_commits(&onto, head_sha, base_sha)?
                    } else {
                        self.original_pr_commits(head_sha, base_ref, base_sha)
                    };

                println!(
                    "Original commits in PR: {} (from {:?})",
                    original_commits.len(),
                    original_commits_base
                );

                // For multi-commit PRs, decide whether the merge is a rebase
                // (N original → N new commits) or a squash (N → 1) by walking
                // back from merge_commit_sha.
                let original_count = original_commits.len();
                // The bounded walk AND each edit comparison need the real
                // parent, not a root diff. Only the landing can be shallow
                // here, and its parents have been verified locally.
                let visible =
                    (shallow_tip && original_count > 1).then(|| self.repo.with_visible_parents());
                let proof = visible.as_ref().unwrap_or(&self.repo);
                let rebase_commits = if original_count > 1 {
                    let base = original_commits_base.as_deref();
                    let (new_commits, parent) =
                        Self::rebase_candidates(proof, &merge_commit.id(), original_count, base)?;

                    // Even base..tip can include unrelated commits when base is stale.
                    let verified = |old: &[String], start: usize| {
                        let Some(boundary) = new_commits[..start].last().or(parent.as_ref()) else {
                            return Ok(None);
                        };
                        verified_rebase(
                            proof,
                            old,
                            &new_commits[start..],
                            RebaseCheck::Merge {
                                exact_base: base == Some(boundary.as_str()),
                                merged_at,
                            },
                        )
                    };
                    if new_commits.len() == original_count
                        && let Some(plan) = verified(&original_commits, 0)?
                    {
                        Some(plan)
                    } else if new_commits.len() >= 2
                        && original_count >= 3
                        && let Some(old) = nonempty_commits(proof, &original_commits)
                        && old.len() >= 2
                        && old.len() < original_count
                        && let Some(start) = new_commits.len().checked_sub(old.len())
                        && let Some(plan) = verified(&old, start)?
                    {
                        // GitHub drops originally empty commits during rebase.
                        Some(plan)
                    } else if merged_at.is_some()
                        && (2..original_count).contains(&new_commits.len())
                        && let Some(prior) = parent.as_ref()
                        && base == Some(prior.as_str())
                    {
                        // An up-to-date base excluded the already-applied
                        // edits. Inspect at most the missing leading pairs
                        // and never let a mapping cross this known boundary.
                        let count = original_count - new_commits.len();
                        let (mut candidates, _) =
                            Self::rebase_candidates(proof, prior, count, None)?;
                        candidates.extend(new_commits);
                        verified_rebase(
                            proof,
                            &original_commits,
                            &candidates,
                            RebaseCheck::Merge {
                                exact_base: false,
                                merged_at,
                            },
                        )?
                        .filter(|plan| plan.dropped == count)
                    } else {
                        None
                    }
                } else {
                    None
                };

                self.import_fork_notes_for_commits(fork_clone_url, &original_commits, options)?;
                let mut shifted = Vec::new();
                if let Some(plan) = rebase_commits {
                    println!(
                        "Detected rebase merge: {} original commits → {} new commits",
                        original_count,
                        plan.mappings.len()
                    );
                    shifted = plan.apply(proof)?;
                } else {
                    println!(
                        "Detected squash merge: {} original commit(s) → 1 merge commit",
                        original_count
                    );
                    // Squash merge — reconstruct the single merge commit's
                    // authorship by unioning every source commit's note, using the
                    // exact same handler the local daemon uses for `merge --squash`.
                    handle_rewrite_event(
                        &self.repo,
                        RewriteEvent::SquashMerge {
                            source_head: head_sha.to_string(),
                            squash_commit: merge_commit_sha.to_string(),
                            onto,
                        },
                    )?;
                }
                println!("Rewrote authorship.");

                let has_ai = |log: &AuthorshipLog| {
                    !log.metadata.sessions.is_empty() || !log.metadata.prompts.is_empty()
                };
                let rewritten = match read_authorship_v3(&self.repo, merge_commit_sha) {
                    Ok(authorship_log) if has_ai(&authorship_log) => {
                        Some(CiRunResult::AuthorshipRewritten { authorship_log })
                    }
                    Err(e) if read_note(&self.repo, merge_commit_sha).is_some() => return Err(e),
                    // An empty or human-only tip must not hide earlier AI notes
                    // actually written for the verified rebase.
                    _ if shifted.iter().any(|(_, note)| {
                        AuthorshipLog::deserialize_from_string(note).is_ok_and(|log| has_ai(&log))
                    }) =>
                    {
                        Some(CiRunResult::SyncAuthorshipRewritten {
                            commit_count: shifted.len(),
                        })
                    }
                    _ => None,
                };
                drop(shifted);
                match rewritten {
                    Some(result) => {
                        if options.skip_push {
                            println!("Skipping authorship push (--skip-push). Done.");
                        } else {
                            println!("Pushing authorship...");
                            self.repo.push_authorship("origin")?;
                            println!("Pushed authorship. Done.");
                        }
                        Ok(result)
                    }
                    None => {
                        println!(
                            "No AI authorship to track for this commit (no AI-touched files in PR)"
                        );
                        Ok(CiRunResult::NoAuthorshipAvailable)
                    }
                }
            }
            CiEvent::Sync {
                previous_head_sha,
                head_sha,
                base_ref,
                base_sha,
                previous_base_sha,
                previous_head_fetch_remote,
            } => {
                println!("Working repository is in {}", self.repo.path().display());

                if options.skip_fetch_notes {
                    println!("Skipping authorship history fetch");
                } else {
                    println!("Fetching authorship history");
                    fetch_authorship_notes(&self.repo, "origin")?;
                    println!("Fetched authorship history");
                }

                if previous_head_sha == head_sha {
                    println!(
                        "{} equals previous head {} (no head rewrite)",
                        head_sha, previous_head_sha
                    );
                    return Ok(CiRunResult::SkippedFastForward);
                }
                ensure_commit_available_for_sync(
                    &self.repo,
                    previous_head_sha,
                    previous_head_fetch_remote.as_deref().unwrap_or("origin"),
                    "refs/git-ai/ci-sync/previous-head",
                    options.skip_fetch_sync_refs,
                )?;
                ensure_commit_available_for_sync(
                    &self.repo,
                    head_sha,
                    "origin",
                    "refs/git-ai/ci-sync/head",
                    options.skip_fetch_sync_refs,
                )?;

                if commit_is_ancestor(&self.repo, previous_head_sha, head_sha)? {
                    println!(
                        "{} is an ancestor of {} (fast-forward PR update)",
                        previous_head_sha, head_sha
                    );
                    return Ok(CiRunResult::SkippedFastForward);
                }

                // The event can name an outdated base. Exclude the actual base
                // branch from both ranges before pairing any PR commits.
                let (base_tip, resolved_base_sha) = sync_bases(&self.repo, base_ref, base_sha)?;
                // A shallow cut can hide upstream commits from ^base_tip.
                // Only a linear range starting at the tip itself is safe.
                if base_tip != resolved_base_sha
                    && self.repo.common_dir().join("shallow").try_exists()?
                {
                    return Err(GitAiError::Generic(
                        "Cannot verify upstream history for a stale PR base; fetch full history"
                            .into(),
                    ));
                }
                let resolved_previous_base_sha = match previous_base_sha {
                    Some(previous_base_sha) if !previous_base_sha.is_empty() => {
                        let previous = self.repo.revparse_single(previous_base_sha)?.id();
                        if !commit_is_ancestor(&self.repo, &previous, &resolved_base_sha)? {
                            return Ok(CiRunResult::SkippedNonRebaseSync);
                        }
                        previous
                    }
                    _ => self
                        .repo
                        .merge_base(previous_head_sha.clone(), resolved_base_sha.clone())?,
                };

                if resolved_previous_base_sha == resolved_base_sha {
                    println!(
                        "Skipping PR sync authorship rewrite: PR base did not advance during sync"
                    );
                    return Ok(CiRunResult::SkippedNonRebaseSync);
                }

                let (Some(original_commits), Some(new_commits)) = (
                    sync_commits(
                        &self.repo,
                        &resolved_previous_base_sha,
                        previous_head_sha,
                        &base_tip,
                    )?,
                    sync_commits(&self.repo, &resolved_base_sha, head_sha, &base_tip)?,
                ) else {
                    println!(
                        "Skipping PR sync: ranges are not linear or include base branch commits"
                    );
                    return Ok(CiRunResult::SkippedNonRebaseSync);
                };

                println!(
                    "Detected non-fast-forward PR sync: {} original commits -> {} new commits",
                    original_commits.len(),
                    new_commits.len()
                );

                if original_commits.is_empty() || new_commits.is_empty() {
                    println!("No AI authorship to track for this PR rebase (empty commit range)");
                    return Ok(CiRunResult::NoAuthorshipAvailable);
                }

                let notes_before =
                    crate::git::notes_api::commits_with_notes(&self.repo, &new_commits)?.len();
                if notes_before > 0 {
                    println!(
                        "Skipping PR sync authorship rewrite: {} of {} current PR commits already have authorship notes",
                        notes_before,
                        new_commits.len()
                    );
                    return Ok(CiRunResult::SkippedExistingSyncNotes);
                }

                let Some(plan) = verified_rebase(
                    &self.repo,
                    &original_commits,
                    &new_commits,
                    RebaseCheck::Sync,
                )?
                else {
                    println!(
                        "Skipping PR sync authorship rewrite: previous and current commit ranges are not rebase-equivalent"
                    );
                    return Ok(CiRunResult::SkippedNonRebaseSync);
                };

                let notes_after = plan.apply(&self.repo)?.len();
                if notes_after == 0 {
                    println!(
                        "No AI authorship to track for this PR rebase (no AI-touched files in PR)"
                    );
                    return Ok(CiRunResult::NoAuthorshipAvailable);
                }

                if options.skip_push {
                    println!("Skipping authorship push (--skip-push). Done.");
                } else {
                    println!("Pushing authorship...");
                    self.repo.push_authorship("origin")?;
                    println!("Pushed authorship. Done.");
                }

                Ok(CiRunResult::SyncAuthorshipRewritten {
                    commit_count: notes_after,
                })
            }
        }
    }

    pub fn teardown(&self) -> Result<(), GitAiError> {
        // Skip cleanup if temp_dir is empty (repository was provided externally)
        if self.temp_dir.as_os_str().is_empty() {
            return Ok(());
        }
        fs::remove_dir_all(self.temp_dir.clone())?;
        Ok(())
    }

    /// Fetch authorship notes from a fork repository URL into the fork tracking ref.
    /// Returns Ok(true) if notes were found and fetched,
    /// Ok(false) if no notes exist on the fork.
    fn fetch_fork_notes(repo: &Repository, fork_url: &str) -> Result<bool, GitAiError> {
        let tracking_ref = AI_AUTHORSHIP_FORK_TRACKING_REF;

        // Check if the fork has notes
        let mut ls_remote_args = repo.global_args_for_exec();
        ls_remote_args.push("ls-remote".to_string());
        ls_remote_args.push(fork_url.to_string());
        ls_remote_args.push("refs/notes/ai".to_string());

        match exec_git(&ls_remote_args) {
            Ok(output) => {
                let result = String::from_utf8_lossy(&output.stdout).to_string();
                if result.trim().is_empty() {
                    return Ok(false);
                }
            }
            Err(e) => {
                return Err(GitAiError::Generic(format!(
                    "Failed to check fork for authorship notes: {}",
                    e
                )));
            }
        }

        // Fetch notes from the fork URL into a tracking ref
        let fetch_refspec = format!("+refs/notes/ai:{}", tracking_ref);
        let mut fetch_args = repo.global_args_for_exec();
        fetch_args.push("-c".to_string());
        fetch_args.push(format!("core.hooksPath={}", NULL_HOOKS));
        fetch_args.push("fetch".to_string());
        fetch_args.push("--no-tags".to_string());
        fetch_args.push("--recurse-submodules=no".to_string());
        fetch_args.push("--no-write-fetch-head".to_string());
        fetch_args.push("--no-write-commit-graph".to_string());
        fetch_args.push("--no-auto-maintenance".to_string());
        fetch_args.push(fork_url.to_string());
        fetch_args.push(fetch_refspec);

        exec_git(&fetch_args)?;

        Ok(true)
    }

    fn import_fork_notes_for_commits(
        &self,
        fork_clone_url: &Option<String>,
        commit_shas: &[String],
        options: CiRunOptions,
    ) -> Result<usize, GitAiError> {
        let Some(fork_url) = fork_clone_url else {
            return Ok(0);
        };
        if commit_shas.is_empty() {
            println!("No PR commits found; skipping fork authorship note import");
            return Ok(0);
        }

        let source_ref_available = if options.skip_fetch_fork_notes {
            println!(
                "Skipping fork authorship notes fetch; using {} if it exists",
                AI_AUTHORSHIP_FORK_TRACKING_REF
            );
            ref_exists(&self.repo, AI_AUTHORSHIP_FORK_TRACKING_REF)
        } else {
            println!(
                "Fetching authorship notes from fork into {}...",
                AI_AUTHORSHIP_FORK_TRACKING_REF
            );
            match Self::fetch_fork_notes(&self.repo, fork_url) {
                Ok(true) => {
                    println!("Fetched authorship notes from fork");
                    true
                }
                Ok(false) => {
                    println!("No authorship notes found on fork");
                    false
                }
                Err(e) => {
                    println!(
                        "Warning: Failed to fetch fork notes ({}), continuing without them",
                        e
                    );
                    false
                }
            }
        };

        if !source_ref_available {
            return Ok(0);
        }

        let copied = copy_missing_notes_for_commits_from_ref(
            &self.repo,
            AI_AUTHORSHIP_FORK_TRACKING_REF,
            commit_shas,
        )?;
        println!(
            "Imported {} fork authorship notes for {} PR commits from {}",
            copied,
            commit_shas.len(),
            AI_AUTHORSHIP_FORK_TRACKING_REF
        );
        Ok(copied)
    }

    fn has_notes_for_any_commit(&self, commit_shas: &[String]) -> Result<bool, GitAiError> {
        // Backend-aware: on the HTTP backend notes live in the notes-db cache,
        // so a refs/notes/ai-only check would always report "no notes".
        Ok(!crate::git::notes_api::commits_with_notes(&self.repo, commit_shas)?.is_empty())
    }

    fn original_pr_commits(
        &self,
        head_sha: &str,
        base_ref: &str,
        base_sha: &str,
    ) -> (Option<String>, Vec<String>) {
        let mut reported_base = None;
        if !base_sha.is_empty()
            && let Ok(range) = CommitRange::new_infer_refname(
                &self.repo,
                base_sha.to_string(),
                head_sha.to_string(),
                Some(base_ref.to_owned()),
            )
        {
            let mut commits = range.all_commits();
            reported_base = Some(range.start_oid);
            if !commits.is_empty() {
                commits.reverse();
                return (reported_base, commits);
            }
        }

        let merge_base = self
            .repo
            .merge_base(head_sha.to_string(), base_ref.to_string())
            .ok();

        if let Some(ref base) = merge_base
            && let Ok(mut commits) =
                CommitRange::new_infer_refname(&self.repo, base.clone(), head_sha.to_string(), None)
                    .map(|r| r.all_commits())
            && !commits.is_empty()
        {
            commits.reverse();
            return (reported_base, commits);
        }

        let resolved_head = self
            .repo
            .revparse_single(head_sha)
            .map(|obj| obj.id())
            .unwrap_or_else(|_| head_sha.to_string());
        (reported_base, vec![resolved_head])
    }

    // Exclude the landing parent's *entire* history, even if a stale
    // PR base predates upstream commits merged into the source branch.
    // Never broaden a failed or empty allowlist for untrusted fork notes.
    fn pr_only_commits(
        &self,
        parent: &str,
        head_sha: &str,
        base_sha: &str,
    ) -> Result<(Option<String>, Vec<String>), GitAiError> {
        let head = self.repo.revparse_single(head_sha)?.id();
        let base = if base_sha.is_empty() {
            None
        } else {
            self.repo.revparse_single(base_sha).ok().map(|obj| obj.id())
        };
        let mut args = self.repo.global_args_for_exec();
        args.extend(["rev-list".into(), format!("{parent}..{head}")]);
        if let Some(base) = &base
            && base != parent
        {
            args.push(format!("^{base}"));
        }
        args.push("--".into());
        let output = exec_git(&args)?;
        let commits = std::str::from_utf8(&output.stdout)?
            .lines()
            .rev()
            .map(str::to_owned)
            .collect();
        Ok((base, commits))
    }

    /// Get the rebased commits by walking back from merge_commit_sha.
    /// For a rebase merge with N original commits, there should be N new commits
    /// ending at merge_commit_sha.
    #[doc(hidden)]
    pub fn get_rebased_commits(
        &self,
        merge_commit_sha: &str,
        expected_count: usize,
    ) -> Vec<String> {
        Self::rebase_candidates(&self.repo, merge_commit_sha, expected_count, None)
            .map(|(commits, _)| commits)
            .unwrap_or_default()
    }

    fn rebase_candidates(
        repo: &Repository,
        tip: &str,
        count: usize,
        base: Option<&str>,
    ) -> Result<(Vec<String>, Option<String>), GitAiError> {
        let mut args = repo.global_args_for_exec();
        args.extend([
            "rev-list".into(),
            "--first-parent".into(),
            "--parents".into(),
            format!("--max-count={count}"),
            tip.into(),
        ]);
        if let Some(base) = base {
            args.push(format!("^{base}"));
        }
        args.push("--".into());
        let mut commits = Vec::new();
        let mut parent = None;
        let output = exec_git(&args)?;
        // A newer base may already contain the whole tip. Preserve the
        // bounded walk but still require full stale-base proof.
        if output.stdout.is_empty() && base.is_some() {
            return Self::rebase_candidates(repo, tip, count, None);
        }
        for line in String::from_utf8_lossy(&output.stdout).lines() {
            let mut fields = line.split_whitespace();
            let Some(sha) = fields.next() else { break };
            commits.push(sha.to_owned());
            parent = fields.next().map(str::to_owned);
            if parent.is_none() || fields.next().is_some() {
                parent = None;
                break;
            }
        }
        commits.reverse();
        Ok((commits, parent))
    }
}

// Inspect only objects already present, including on older Git without
// GIT_NO_LAZY_FETCH. A missing CI boundary is not permission to fetch.
fn local_git(repo: &Repository, command: &[&str]) -> Result<std::process::Output, GitAiError> {
    let mut args = repo.global_args_for_exec();
    args.extend(command.iter().map(|s| s.to_string()));
    crate::git::repository::exec_git_allow_nonzero_with_env(
        &args,
        &[
            ("GIT_NO_LAZY_FETCH", "1".as_ref()),
            ("GIT_ALLOW_PROTOCOL", ":".as_ref()),
        ],
    )
}

// A shallow landing can hide locally fetched parents. Verify them
// without editing the shallow file or trusting a possibly stale base.
fn shallow_landing_parents(
    repo: &Repository,
    tip: &str,
) -> Result<(Option<String>, usize), GitAiError> {
    use crate::git::repo_state::is_valid_git_oid;
    let unavailable = || {
        GitAiError::Generic("Could not verify landing parents locally; fetch more history".into())
    };
    if !is_valid_git_oid(tip) {
        return Err(unavailable());
    }
    let output = local_git(
        repo,
        &[
            "--no-replace-objects",
            "--shallow-file",
            "",
            "rev-list",
            "--parents",
            "-1",
            tip,
            "--",
        ],
    )?;
    let mut ids = std::str::from_utf8(&output.stdout)?.split_whitespace();
    if !output.status.success() || ids.next() != Some(tip) || !ids.clone().all(is_valid_git_oid) {
        return Err(unavailable());
    }
    let count = ids.clone().count();
    Ok((ids.next().map(str::to_owned), count))
}

// In a checkout of the PR, only the remote-tracking branch may exist.
// Resolve the actual branch rather than a stale event SHA or a
// same-named tag. Keep explicitly qualified refs and SHA-only runs.
fn sync_bases(repo: &Repository, name: &str, sha: &str) -> Result<(String, String), GitAiError> {
    use crate::git::repo_state::is_valid_git_oid;
    let hex = (4..=64).contains(&sha.len()) && sha.bytes().all(|b| b.is_ascii_hexdigit());
    if !(sha.is_empty() || hex) {
        return Err(GitAiError::Generic("Invalid PR base commit ID".into()));
    }
    let oid = |args: &[&str]| -> Option<String> {
        let result = local_git(repo, args).ok()?;
        let id = std::str::from_utf8(&result.stdout).ok()?.trim();
        (result.status.success() && is_valid_git_oid(id)).then(|| id.to_owned())
    };
    let branch = |r: &str| oid(&["show-ref", "--hash", "--verify", r]);
    let commit = |id: &str| {
        oid(&["rev-parse", "--verify", &format!("{id}^{{commit}}")])
            .filter(|full| id == "HEAD" || full.starts_with(&id.to_ascii_lowercase()))
    };
    let tip = if name == "HEAD" || is_valid_git_oid(name) || (!sha.is_empty() && name == sha) {
        commit(name)
    } else if name.starts_with("refs/heads/") || name.starts_with("refs/remotes/") {
        branch(name)
    } else if name.starts_with("origin/") {
        branch(&format!("refs/remotes/{name}"))
    } else {
        // Shorthand must not let a stale local branch hide a newer
        // origin tip (or vice versa). Resolve both in one bounded call.
        let local = format!("refs/heads/{name}");
        let origin = format!("refs/remotes/origin/{name}");
        if name.contains(['*', '?', '[']) {
            return Err(GitAiError::Generic("Invalid PR base branch name".into()));
        }
        let output = local_git(
            repo,
            &[
                "for-each-ref",
                "--format=%(objectname) %(refname)",
                "--count=2",
                &local,
                &origin,
            ],
        )?;
        if !output.status.success() || !output.stderr.is_empty() {
            return Err(GitAiError::Generic(
                "Cannot verify PR base branches locally".into(),
            ));
        }
        let mut found = None;
        let refs = std::str::from_utf8(&output.stdout)?;
        for line in refs.lines() {
            let Some((id, r)) = line.split_once(' ') else {
                continue;
            };
            if is_valid_git_oid(id) && (r == local || r == origin) {
                if found.is_some_and(|tip| tip != id) {
                    return Err(GitAiError::Generic(format!(
                        "Local and remote PR bases disagree. Select --base-ref {local} or {origin} explicitly."
                    )));
                }
                found = Some(id);
            }
        }
        // Two local descendants can exhaust --count before origin is
        // listed. They cannot coexist with the exact local branch.
        found
            .map(str::to_owned)
            .or_else(|| refs.lines().nth(1).and_then(|_| branch(&origin)))
            .or_else(|| {
                name.contains('/')
                    .then(|| branch(&format!("refs/remotes/{name}")))
                    .flatten()
            })
    }
    .ok_or_else(|| GitAiError::Generic(format!(
        "Cannot resolve PR base {name} locally. Fetch the branch or, for SHA-only local sync, omit --base-ref and supply a verified --base-sha."
    )))?;
    // An unavailable event object is safe to replace only with the very
    // tip we exclude. sync_commits verifies the linear range starts there.
    let base = if sha.is_empty() || sha == tip {
        tip.clone()
    } else {
        commit(sha).unwrap_or_else(|| tip.clone())
    };
    Ok((tip, base))
}

// Each PR head must lead straight back to its declared base without
// crossing another commit reachable from the base branch.
fn sync_commits(
    repo: &Repository,
    base: &str,
    head: &str,
    base_tip: &str,
) -> Result<Option<Vec<String>>, GitAiError> {
    let mut args = repo.global_args_for_exec();
    args.extend([
        "rev-list".into(),
        "--parents".into(),
        "--first-parent".into(),
        format!("{base}..{head}"),
        format!("^{base_tip}"),
        "--".into(),
    ]);
    let output = exec_git(&args)?;
    let mut previous = base;
    let mut commits = Vec::new();
    for line in std::str::from_utf8(&output.stdout)?.lines().rev() {
        let Some((id, parents)) = line.split_once(' ') else {
            return Ok(None);
        };
        if parents != previous {
            return Ok(None);
        }
        commits.push(id.to_owned());
        previous = id;
    }
    Ok(Some(commits))
}

fn ensure_commit_available_for_sync(
    repo: &Repository,
    commit_sha: &str,
    fetch_remote: &str,
    fetch_ref: &str,
    skip_fetch: bool,
) -> Result<(), GitAiError> {
    let commit_spec = format!("{}^{{commit}}", commit_sha);
    if repo.revparse_single(&commit_spec).is_ok() {
        return Ok(());
    }
    if skip_fetch {
        return Err(GitAiError::Generic(format!(
            "Commit {} is not available locally and sync ref fetch is disabled",
            commit_sha
        )));
    }

    println!("Fetching PR sync commit {} into {}", commit_sha, fetch_ref);
    let mut args = repo.global_args_for_exec();
    args.push("fetch".to_string());
    if sync_fetch_remote_supports_lazy_blobs(repo, fetch_remote)? {
        args.push("--filter=blob:none".to_string());
    }
    args.push("--no-tags".to_string());
    args.push(fetch_remote.to_string());
    args.push(format!("{}:{}", commit_sha, fetch_ref));
    exec_git(&args)?;
    repo.revparse_single(&commit_spec)?;
    Ok(())
}

fn sync_fetch_remote_supports_lazy_blobs(
    repo: &Repository,
    fetch_remote: &str,
) -> Result<bool, GitAiError> {
    if fetch_remote.contains("://") || fetch_remote.contains('@') {
        return Ok(false);
    }

    let mut args = repo.global_args_for_exec();
    args.push("config".to_string());
    args.push("--bool".to_string());
    args.push("--get".to_string());
    args.push(format!("remote.{}.promisor", fetch_remote));

    let output = exec_git_allow_nonzero(&args)?;
    match output.status.code() {
        Some(0) => Ok(String::from_utf8_lossy(&output.stdout).trim() == "true"),
        Some(1) => Ok(false),
        code => Err(GitAiError::GitCliError {
            code,
            stderr: String::from_utf8_lossy(&output.stderr).to_string(),
            args,
        }),
    }
}

// Only shorten a linear PR range when parent trees prove which commits were empty.
fn nonempty_commits(repo: &Repository, commits: &[String]) -> Option<Vec<String>> {
    use crate::git::repo_state::is_valid_git_oid;
    let mut args = repo.global_args_for_exec();
    args.extend([
        "log".into(),
        "--first-parent".into(),
        "--no-show-signature".into(),
        "--format=%H %T %P".into(),
        format!("--max-count={}", commits.len() + 1),
        commits.last()?.clone(),
        "--".into(),
    ]);
    let output = exec_git(&args).ok()?;
    let mut lines = std::str::from_utf8(&output.stdout).ok()?.lines().rev();
    let mut previous = lines.next()?.split_whitespace();
    let mut parent = previous.next()?;
    let mut tree = previous.next()?;
    if !is_valid_git_oid(parent) || !is_valid_git_oid(tree) {
        return None;
    }
    let mut kept = Vec::new();
    for sha in commits {
        let mut fields = lines.next()?.split_whitespace();
        let id = fields.next()?;
        let next_tree = fields.next()?;
        if id != sha
            || !is_valid_git_oid(next_tree)
            || fields.next()? != parent
            || fields.next().is_some()
        {
            return None;
        }
        if next_tree != tree {
            kept.push(sha.clone());
        }
        parent = id;
        tree = next_tree;
    }
    lines.next().is_none().then_some(kept)
}

#[derive(Clone, Copy)]
enum RebaseCheck {
    Merge {
        exact_base: bool,
        merged_at: Option<i64>,
    },
    Sync,
    PartialSync,
}

#[derive(PartialEq)]
enum Provenance {
    Mismatch,
    Match,
    CorroboratedLanding,
    DroppedPrefix(usize),
}

#[derive(PartialEq)]
enum Change {
    Same,
    Empty,
    Different,
}

// A teammate can land the same edits independently. A rebase preserves
// author and message (but not necessarily committer) for every commit.
fn commit_provenance(
    repo: &Repository,
    commits: &[String],
    check: RebaseCheck,
) -> Result<Provenance, GitAiError> {
    use std::io::{self, BufRead};

    let mut args = repo.global_args_for_exec();
    args.extend(
        [
            "log",
            "--stdin",
            "--no-walk=unsorted",
            // A merge can have the same tree as its first parent. Omitting
            // it makes the record count fail rather than calling it empty.
            "--no-merges",
            "--no-show-signature",
            "-z",
            // Synchronize supplies both PR heads. When every edit matches,
            // a reword is fine, but the author and date must still match.
            match check {
                RebaseCheck::Sync => "--format=%H%x00%an%x00%ae%x00%at%x00%x00%x00",
                _ => "--format=%H%x00%an%x00%ae%x00%at%x00%B%x00Signed-off-by: %cn <%ce>%n%x00%ct",
            },
        ]
        .map(String::from),
    );
    // Interleave source and target. Retain only a pair of messages, not
    // the complete history; don't lossy-decode bytes or normalize CRLF.
    let (old, new) = commits.split_at(commits.len() / 2);
    let pairs = old.iter().zip(new).rev();
    let mut input = String::new();
    for (a, b) in pairs.clone() {
        for sha in [a, b] {
            input.push_str(sha);
            input.push('\n');
        }
    }
    crate::git::repository::exec_git_stdin_with_reader(&args, input.as_bytes(), |reader| {
        let mut a: [Vec<u8>; 7] = Default::default();
        let mut b: [Vec<u8>; 7] = Default::default();
        let mut committer = None;
        let timestamp = |raw: &[u8]| std::str::from_utf8(raw).ok()?.parse::<i64>().ok();
        let mut source_tip = None;
        let mut landing = match check {
            RebaseCheck::Merge { merged_at, .. } => merged_at,
            _ => None,
        };
        let mut next = landing;
        let mut dropped = 0;
        let mut valid = true;
        for (index, (source, target)) in pairs.enumerate() {
            for (row, sha) in [(&mut a, source), (&mut b, target)] {
                for field in row.iter_mut() {
                    field.clear();
                    reader.read_until(0, field)?;
                    valid &= field.pop() == Some(0);
                }
                valid &= row[0] == sha.as_bytes() && row[1..4].iter().all(|f| !f.is_empty());
            }
            if !valid {
                break;
            }
            let same_actor =
                a[1..3] == b[1..3] && *committer.get_or_insert_with(|| b[5].clone()) == b[5];
            if matches!(check, RebaseCheck::Merge { .. }) {
                let Some(time) = timestamp(&b[6]) else {
                    valid = false;
                    break;
                };
                if index == 0 {
                    source_tip = timestamp(&a[6]);
                }
                // Even N-1 upstream commits can align with the reported
                // base. A commit preceding the completed PR contradicts a
                // rebase, but simply crossing clock ticks does not.
                let premature = source_tip.is_none_or(|tip| time < tip);
                // GitHub closed events have no pre-landing SHA. Walk back
                // from merged_at, rejecting gaps over one minute in either
                // direction. This is a veto, not proof: long pauses or
                // clock skew can reject real rebases, and nearby identical
                // picks still cannot be distinguished. Never constrain sync.
                const MAX_LANDING_GAP_SECONDS: u64 = 60;
                let separated = next.is_some_and(|t| time.abs_diff(t) > MAX_LANDING_GAP_SECONDS);
                if premature || separated || !same_actor {
                    // Only after proving at least two surviving identities
                    // at the provider's landing instant can we consider
                    // dropped edits. Still require unique exact transitions
                    // for every pair below, including all skipped edits.
                    if index >= 2 && landing.is_some_and(|at| time <= at) {
                        dropped += 1;
                        continue;
                    }
                    valid = false;
                    break;
                }
                next = next.map(|_| time);
                landing = landing.filter(|at| *at == time && a[4] == b[4]);
            }
            valid &= dropped == 0 && same_actor && a[3] == b[3];
            // --signoff can append a trailer, with an optional blank line.
            // Require strict messages if the declared base is stale.
            valid &= a[4] == b[4]
                || (matches!(
                    check,
                    RebaseCheck::Merge {
                        exact_base: true,
                        ..
                    }
                ) && b[4].strip_suffix(b[5].as_slice()).is_some_and(|msg| {
                    msg == a[4] || msg.strip_suffix(b"\n") == Some(a[4].as_slice())
                }));
            if !valid {
                break;
            }
        }
        if io::copy(reader, &mut io::sink())? != 0 || !valid {
            return Ok(Provenance::Mismatch);
        }
        if dropped > 0 {
            return Ok(Provenance::DroppedPrefix(dropped));
        }
        if landing.is_some() {
            return Ok(Provenance::CorroboratedLanding);
        }
        Ok(Provenance::Match)
    })
}

// quotePath makes even non-UTF-8 paths unambiguous ASCII.
fn stream_changes(
    repo: &Repository,
    commits: &[String],
    mut on_edit: impl FnMut(usize, &str),
) -> Result<bool, GitAiError> {
    let mut args = repo.global_args_for_exec();
    args.extend(
        [
            "-c",
            "core.quotePath=true",
            "-c",
            "diff.relative=false",
            "log",
            "--stdin",
            "--no-walk=unsorted",
            "--no-show-signature",
            "--raw",
            "--no-color",
            "--no-abbrev",
            "--no-renames",
            "--ignore-submodules=none",
            "--format=%H",
        ]
        .map(String::from),
    );
    let mut count = 0usize;
    let mut valid = true;
    crate::git::repository::exec_git_stdin_streaming(
        &args,
        commits.join("\n").as_bytes(),
        |line| {
            if line.is_empty() {
                return;
            }
            if line.starts_with(':') && line.is_ascii() && count > 0 {
                on_edit(count - 1, line);
            } else if commits.get(count).is_some_and(|sha| sha == line) {
                count += 1;
            } else {
                valid = false;
            }
        },
    )?;
    Ok(valid && count == commits.len())
}

// Hash full blob IDs, modes and paths without opening blobs or buffering
// the changed paths.
fn compare_changes(
    repo: &Repository,
    commits: &[String],
    unique: bool,
) -> Result<Option<Vec<Change>>, GitAiError> {
    use sha2::{Digest, Sha256};
    let mut hashes = vec![None; commits.len()];
    if !stream_changes(repo, commits, |i, line| {
        let hash = hashes[i].get_or_insert_with(Sha256::new);
        hash.update(line);
        hash.update(b"\n");
    })? {
        return Ok(None);
    }
    let new = hashes.split_off(hashes.len() / 2);
    let mut seen = unique.then(std::collections::HashSet::new);
    Ok(hashes
        .into_iter()
        .zip(new)
        .map(
            |(a, b)| match (a.map(Digest::finalize), b.map(Digest::finalize)) {
                (None, None) => Some(Change::Empty),
                (Some(a), Some(b)) if a == b => {
                    if seen.as_mut().is_some_and(|set| !set.insert(a)) {
                        None
                    } else {
                        Some(Change::Same)
                    }
                }
                (Some(_), Some(_)) => Some(Change::Different),
                _ => None,
            },
        )
        .collect())
}

// Preserve the proven order. Re-running range-diff can swap repeated
// patches or place a note on an unchanged prefix.
struct RebasePlan {
    mappings: Vec<(String, String)>,
    exact_edits: bool,
    dropped: usize,
}

impl RebasePlan {
    fn apply(self, repo: &Repository) -> Result<Vec<(String, String)>, GitAiError> {
        if self.exact_edits {
            copy_exact_notes(repo, &self.mappings)
        } else {
            shift_missing_ci_notes(repo, &self.mappings)
        }
    }
}

fn verified_rebase(
    repo: &Repository,
    old: &[String],
    new: &[String],
    check: RebaseCheck,
) -> Result<Option<RebasePlan>, GitAiError> {
    if old.len() != new.len() {
        return Ok(None);
    }
    // A partial rebase may keep a prefix. Git log deduplicates its SHAs.
    let shared = old.iter().zip(new).take_while(|(a, b)| a == b).count();
    let (old, new) = (&old[shared..], &new[shared..]);
    if old.is_empty() {
        return Ok(None);
    }
    let commits = [old, new].concat();
    let provenance = commit_provenance(repo, &commits, check)?;
    if provenance == Provenance::Mismatch {
        return Ok(None);
    }
    let dropped = match provenance {
        Provenance::DroppedPrefix(n) if shared == 0 => n,
        Provenance::DroppedPrefix(_) => return Ok(None),
        _ => 0,
    };
    let Some(changes) = compare_changes(repo, &commits, dropped > 0)? else {
        return Ok(None);
    };
    if dropped > 0 && !changes.iter().all(|c| *c == Change::Same) {
        return Ok(None);
    }
    let all_match = edits_are_equivalent(repo, old, new, &changes, check, provenance)?;
    if !all_match {
        // Only synchronize identifies both PR ranges independently of the
        // landing. After conflict resolution, require the complete message
        // sequence too and keep only identical paths, modes and blob IDs.
        if !matches!(check, RebaseCheck::Sync)
            || !changes.contains(&Change::Same)
            || !sync_provenance_fits(repo, &commits)?
            || commit_provenance(repo, &commits, RebaseCheck::PartialSync)? == Provenance::Mismatch
        {
            return Ok(None);
        }
        println!("Rewriting only byte-identical edits from the PR update");
    }
    let exact_edits = !all_match || !changes.contains(&Change::Different);
    let mut old = commits;
    let new = old.split_off(old.len() / 2);
    let mappings = old
        .into_iter()
        .zip(new)
        .zip(changes)
        .skip(dropped)
        .filter_map(|(pair, change)| (all_match || change == Change::Same).then_some(pair))
        .collect();
    Ok(Some(RebasePlan {
        mappings,
        exact_edits,
        dropped,
    }))
}

// Partial recovery is optional. Bound the additional message scan.
fn sync_provenance_fits(repo: &Repository, commits: &[String]) -> Result<bool, GitAiError> {
    let mut args = repo.global_args_for_exec();
    args.extend(["cat-file".into(), "--batch-check=%(objectsize)".into()]);
    let sizes = exec_git_stdin(&args, commits.join("\n").as_bytes())?;
    let mut sizes = std::str::from_utf8(&sizes.stdout)?.lines();
    let fits = sizes.clone().count() == commits.len()
        && sizes
            .try_fold(4 * 1024 * 1024usize, |left, size| {
                left.checked_sub(size.parse().ok()?)
            })
            .is_some();
    if !fits {
        println!("Skipping partial PR recovery: could not verify commit sizes within 4 MiB");
    }
    Ok(fits)
}

// Exact edits need no line shifts. Only retain files whose blob actually
// changed: earlier rewrites can leave attestations for unrelated paths.
// Re-read tree deltas in a batch rather than buffering every changed path
// or asking cat-file to fetch promised blobs one by one in a partial clone.
fn copy_exact_notes(
    repo: &Repository,
    mappings: &[(String, String)],
) -> Result<Vec<(String, String)>, GitAiError> {
    use crate::git::notes_api::{read_notes_batch, write_notes_batch};
    use std::collections::HashSet;

    // CI has already fetched the notes or explicitly disabled fetching.
    let ids: Vec<_> = mappings
        .iter()
        .flat_map(|(a, b)| [a.clone(), b.clone()])
        .collect();
    let mut notes = read_notes_batch(repo, &ids)?;
    let mut sources = Vec::new();
    let mut pending = Vec::new();
    for (old, new) in mappings {
        if !notes.contains_key(new)
            && let Some(raw) = notes.remove(old)
            && let Ok(log) = AuthorshipLog::deserialize_from_string(&raw)
        {
            let unseen: HashSet<_> = log
                .attestations
                .iter()
                .map(|f| f.file_path.clone())
                .collect();
            pending.push((new, log, unseen));
            sources.push(old.clone());
        }
    }
    if pending.is_empty() {
        return Ok(Vec::new());
    }
    if !stream_changes(repo, &sources, |i, line| {
        let unseen = &mut pending[i].2;
        if unseen.is_empty() {
            return;
        }
        let Some((meta, path)) = line.split_once('\t') else {
            return;
        };
        // Raw diff: old mode, new mode, old blob, new blob, status.
        let mut fields = meta.split_whitespace();
        if !matches!(fields.nth(1), Some("100644" | "100755")) || fields.next() == fields.next() {
            return;
        }
        if path.starts_with('"') {
            let decoded = crate::utils::unescape_git_path(path);
            if !decoded.contains(char::REPLACEMENT_CHARACTER) {
                unseen.remove(&decoded);
            }
        } else {
            unseen.remove(path);
        }
    })? {
        return Err(GitAiError::Generic(
            "Incomplete rebase file verification".into(),
        ));
    }
    let mut updates = Vec::new();
    for (new, mut log, unseen) in pending {
        if !unseen.is_empty() {
            log.attestations.retain(|f| !unseen.contains(&f.file_path));
            crate::authorship::conflict_resolution::retain_referenced_metadata(&mut log);
        }
        if !log.attestations.is_empty() {
            log.metadata.base_commit_sha.clone_from(new);
            let note = log
                .serialize_to_string()
                .map_err(|e| GitAiError::Generic(e.to_string()))?;
            updates.push((new.clone(), note));
        }
    }
    write_notes_batch(repo, &updates)?;
    Ok(updates)
}

// GIT_CONFIG can redirect git config without affecting other commands.
fn config_keys_absent(repo: &Repository, pattern: &str) -> bool {
    std::env::var_os("GIT_CONFIG").is_none()
        && local_git(repo, &["config", "--name-only", "--get-regexp", pattern])
            .is_ok_and(|o| o.status.code() == Some(1) && o.stdout.is_empty() && o.stderr.is_empty())
}

fn edits_are_equivalent(
    repo: &Repository,
    original_commits: &[String],
    new_commits: &[String],
    changes: &[Change],
    check: RebaseCheck,
    provenance: Provenance,
) -> Result<bool, GitAiError> {
    let merge = matches!(check, RebaseCheck::Merge { .. });
    // A patch comparison or replay can lazily fetch promised blobs;
    // merge-tree can also run external drivers. Inspect key names only
    // and decline differing edits rather than triggering either. Exact
    // blob transitions (including partial sync recovery) need neither.
    if changes.contains(&Change::Different)
        && !config_keys_absent(
            repo,
            r"^(merge\..*\.driver|remote\..*\.(promisor|partialclonefilter)|extensions\.partialclone)$",
        )
    {
        println!(
            "Skipping differing edits: cannot safely replay without external drivers or fetching blobs"
        );
        return Ok(false);
    }
    let mut trees = String::new();
    let mut empty_trees = String::new();
    let mut replays = String::new();
    for ((old, new), change) in original_commits.iter().zip(new_commits).zip(changes) {
        match change {
            Change::Different => {
                replays.push_str(&format!("{old}^ -- {new}^ {old}\n"));
                trees.push_str(&format!("{new}^{{tree}}\n"));
            }
            Change::Empty => {
                for sha in [old, new] {
                    empty_trees.push_str(&format!("{sha}^{{tree}}\n{sha}^^{{tree}}\n"));
                }
            }
            _ => {}
        }
    }
    // On an uncorroborated boundary, do not follow edits across renames.
    // A patch ID can rule out an edit but cannot prove one: hunk
    // positions are ignored even with --verbatim and context on sync.
    // Require clean target trees below before carrying any such credit.
    if !replays.is_empty()
        && !matches!(
            check,
            RebaseCheck::Merge {
                exact_base: true,
                ..
            }
        )
        && provenance != Provenance::CorroboratedLanding
    {
        let pairs: Vec<_> = original_commits
            .iter()
            .zip(new_commits)
            .zip(changes)
            .filter(|(_, c)| **c == Change::Different)
            .flat_map(|((a, b), _)| [a.clone(), b.clone()])
            .collect();
        let context = merge.then_some(0);
        let patches = crate::authorship::rewrite_cherry_pick::stable_patch_ids_with_context(
            repo, &pairs, context, true,
        )?;
        if !pairs.chunks_exact(2).all(|pair| {
            patches
                .get(&pair[0])
                .is_some_and(|id| Some(id) == patches.get(&pair[1]))
        }) {
            return Ok(false);
        }
    }
    // An empty main commit followed by a squash can mimic an empty PR
    // prefix. Require evidence of an actual edit before the merge tip.
    if !empty_trees.is_empty()
        && matches!(check, RebaseCheck::Merge { .. })
        && changes.iter().rev().skip(1).all(|c| *c == Change::Empty)
    {
        return Ok(false);
    }
    if trees.is_empty() {
        trees = empty_trees;
    } else {
        trees.push_str(&empty_trees);
    }
    if trees.is_empty() {
        return Ok(true);
    }

    let mut args = repo.global_args_for_exec();
    args.extend(["cat-file".into(), "--batch-check=%(objectname)".into()]);
    let output = exec_git_stdin(&args, trees.as_bytes())?;
    let ids = String::from_utf8_lossy(&output.stdout);
    let ids: Vec<_> = ids.lines().collect();
    if ids.len() != trees.lines().count()
        || !ids
            .iter()
            .all(|id| crate::git::repo_state::is_valid_git_oid(id))
    {
        return Ok(false);
    }
    let (ids, empty_ids) = ids.split_at(replays.lines().count());
    if !empty_ids.chunks_exact(2).all(|pair| pair[0] == pair[1]) {
        return Ok(false);
    }
    if replays.is_empty() {
        return Ok(true);
    }

    let mut args = repo.global_args_for_exec();
    args.extend([
        "-c".into(),
        "merge.renormalize=false".into(), // Never run clean/smudge filters.
        "merge-tree".into(),
        "--stdin".into(),
        "--no-messages".into(),
    ]);
    // Older Git may not support batched replays. Only accept the complete
    // clean-result stream: 1 NUL tree-id NUL NUL for each input, in order.
    let Ok(output) = exec_git_stdin(&args, replays.as_bytes()) else {
        return Ok(false);
    };
    let mut expected = String::new();
    for tree in ids {
        expected.push_str(&format!("1\0{tree}\0\0"));
    }
    if output.stdout == expected.as_bytes() {
        return Ok(true);
    }
    // A tracked -merge attribute can conflict even when rebase --apply
    // cleanly applied a text patch. Retry without tracked attributes, still
    // requiring the complete, clean target trees (never just patch IDs).
    if !output.stdout.split(|b| *b == 0).any(|field| field == b"0") {
        return Ok(false);
    }
    drop(output);
    let empty_tree = crate::authorship::diff_base::EMPTY_TREE_SHA;
    args.insert(0, format!("--attr-source={empty_tree}"));
    Ok(exec_git_stdin(&args, replays.as_bytes()).is_ok_and(|o| o.stdout == expected.as_bytes()))
}

fn commit_is_ancestor(
    repo: &Repository,
    ancestor_sha: &str,
    descendant_sha: &str,
) -> Result<bool, GitAiError> {
    let mut args = repo.global_args_for_exec();
    args.push("merge-base".to_string());
    args.push("--is-ancestor".to_string());
    args.push("--".to_string());
    args.push(ancestor_sha.to_string());
    args.push(descendant_sha.to_string());

    let output = exec_git_allow_nonzero(&args)?;
    match output.status.code() {
        Some(0) => Ok(true),
        Some(1) => Ok(false),
        code => Err(GitAiError::GitCliError {
            code,
            stderr: String::from_utf8_lossy(&output.stderr).to_string(),
            args,
        }),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::git::test_utils::TmpRepo;

    #[test]
    fn test_ci_event_debug() {
        let event = CiEvent::Merge {
            merge_commit_sha: "abc123".to_string(),
            head_ref: "feature".to_string(),
            head_sha: "def456".to_string(),
            base_ref: "main".to_string(),
            base_sha: "ghi789".to_string(),
            fork_clone_url: None,
        };

        let debug_str = format!("{:?}", event);
        assert!(debug_str.contains("Merge"));
        assert!(debug_str.contains("abc123"));
        assert!(debug_str.contains("feature"));
    }

    #[test]
    fn test_ci_run_result_debug() {
        let result = CiRunResult::SkippedSimpleMerge;
        let debug_str = format!("{:?}", result);
        assert!(debug_str.contains("SkippedSimpleMerge"));

        let result2 = CiRunResult::SkippedFastForward;
        let debug_str2 = format!("{:?}", result2);
        assert!(debug_str2.contains("SkippedFastForward"));

        let result3 = CiRunResult::NoAuthorshipAvailable;
        let debug_str3 = format!("{:?}", result3);
        assert!(debug_str3.contains("NoAuthorshipAvailable"));
    }

    #[test]
    fn commit_is_ancestor_returns_false_for_unrelated_histories() {
        let repo = TmpRepo::new().expect("test repo");
        repo.write_file("main.txt", "main", false)
            .expect("write main");
        let main_sha = repo.commit_all("main commit").expect("main commit");

        repo.git_command(&["switch", "--orphan", "unrelated"])
            .expect("orphan branch");
        repo.git_command(&["rm", "-rf", "--ignore-unmatch", "."])
            .expect("clear tree");
        repo.write_file("unrelated.txt", "unrelated", false)
            .expect("write unrelated");
        let unrelated_sha = repo
            .commit_all("unrelated commit")
            .expect("unrelated commit");

        assert!(
            !commit_is_ancestor(repo.gitai_repo(), &main_sha, &unrelated_sha)
                .expect("unrelated histories should not error")
        );
    }

    #[test]
    fn commit_is_ancestor_errors_for_invalid_descendant() {
        let repo = TmpRepo::new().expect("test repo");
        repo.write_file("main.txt", "main", false)
            .expect("write main");
        let main_sha = repo.commit_all("main commit").expect("main commit");

        assert!(commit_is_ancestor(repo.gitai_repo(), &main_sha, "not-a-sha").is_err());
    }

    #[test]
    fn sync_fetch_uses_blobless_only_for_named_promisor_remote() {
        let repo = TmpRepo::new().expect("test repo");

        assert!(
            !sync_fetch_remote_supports_lazy_blobs(repo.gitai_repo(), "origin")
                .expect("missing promisor config should be false")
        );

        repo.git_command(&["config", "remote.origin.promisor", "true"])
            .expect("set promisor config");
        assert!(
            sync_fetch_remote_supports_lazy_blobs(repo.gitai_repo(), "origin")
                .expect("named promisor remote should allow blobless fetch")
        );

        assert!(
            !sync_fetch_remote_supports_lazy_blobs(
                repo.gitai_repo(),
                "https://github.com/acme/repo.git"
            )
            .expect("direct URL should not use blobless fetch")
        );
        assert!(
            !sync_fetch_remote_supports_lazy_blobs(
                repo.gitai_repo(),
                "git@github.com:acme/repo.git"
            )
            .expect("direct SSH URL should not use blobless fetch")
        );
    }
}
