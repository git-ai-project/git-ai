use crate::authorship::authorship_log_serialization::generate_trace_id;
use crate::authorship::working_log::{AgentId, CheckpointKind};
use crate::checkpoint_content_budget::CheckpointContentBudget;
use crate::commands::checkpoint_agent::presets::{
    KnownHumanEdit, ParsedHookEvent, PostBashCall, PostFileEdit, PreBashCall, PreFileEdit,
    StreamSource, UntrackedEdit,
};
use crate::config;
use crate::daemon::checkpoint::PreparedPathRole;
use crate::error::GitAiError;
use crate::git::repo_state::{read_head_state_for_worktree, worktree_root_for_path};
use crate::git::repository::discover_repository_in_path_no_git_exec;
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};

#[derive(Debug, Clone, Serialize, Deserialize)]
pub enum BaseCommit {
    Sha(String),
    Initial,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CheckpointFile {
    pub path: PathBuf,
    pub content: Option<String>,
    pub repo_work_dir: PathBuf,
    pub base_commit: BaseCommit,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CheckpointRequest {
    pub trace_id: String,
    pub checkpoint_kind: CheckpointKind,
    pub agent_id: Option<AgentId>,
    pub files: Vec<CheckpointFile>,
    pub path_role: PreparedPathRole,
    pub stream_source: Option<StreamSource>,
    pub metadata: HashMap<String, String>,
}

#[derive(Debug, Clone)]
pub(crate) struct PreparedCliCheckpoint {
    pub request: CheckpointRequest,
    pub requested_paths: Vec<PathBuf>,
}

struct CapturedCheckpointFile {
    file: CheckpointFile,
    requested_path: PathBuf,
}

#[derive(Serialize)]
struct CheckpointDebugLogEntry<'a> {
    timestamp: String,
    preset_name: &'a str,
    hook_input: &'a str,
    trace_id: &'a str,
    event_count: usize,
    requests: &'a [CheckpointRequest],
}

struct RepoContext {
    repo_work_dir: PathBuf,
    base_commit: BaseCommit,
}

const MAX_CHECKPOINT_FILES: usize = 1000;
const MAX_CHECKPOINT_READ_ATTEMPTS: usize = MAX_CHECKPOINT_FILES * 2;
const MAX_CHECKPOINT_CANDIDATES: usize = MAX_CHECKPOINT_FILES * 4;

pub(crate) fn is_allowed_repository_for_checkpoint(
    cfg: &config::Config,
    repo_work_dir: &Path,
) -> bool {
    discover_repository_in_path_no_git_exec(repo_work_dir)
        .and_then(|repo| repo.remotes_with_urls())
        .is_ok_and(|remotes| cfg.is_allowed_repository_with_remotes(Some(&remotes)))
}

fn is_under_dot_git(path: &Path, work_dir: &Path) -> bool {
    path.strip_prefix(work_dir)
        .ok()
        .and_then(|rel| rel.components().next())
        .is_some_and(|first| first == std::path::Component::Normal(std::ffi::OsStr::new(".git")))
}

fn opened_path_stays_in_worktree(opened: &Path, canonical_work_dir: &Path) -> bool {
    if !opened.starts_with(canonical_work_dir) || is_under_dot_git(opened, canonical_work_dir) {
        return false;
    }
    worktree_root_for_path(opened)
        .and_then(|root| fs::canonicalize(root).ok())
        .is_some_and(|root| root == canonical_work_dir)
}

fn physical_path_preserving_missing_tail(path: &Path) -> Option<PathBuf> {
    for ancestor in path.ancestors() {
        match fs::canonicalize(ancestor) {
            Ok(mut resolved) => {
                for component in path.strip_prefix(ancestor).ok()?.components() {
                    match component {
                        std::path::Component::Normal(part) => {
                            resolved.push(part);
                            // Reject dangling symlinks (or race-created entries) in the missing tail.
                            match fs::symlink_metadata(&resolved) {
                                Ok(_) => return None,
                                Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
                                Err(_) => return None,
                            }
                        }
                        std::path::Component::CurDir => {}
                        _ => return None,
                    }
                }
                return Some(resolved);
            }
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
            Err(_) => return None,
        }
    }
    None
}

fn read_repo_control_file_bounded(
    canonical_work_dir: &Path,
    filename: &str,
    max_size: usize,
) -> Option<String> {
    let path = canonical_work_dir.join(filename);
    let physical = physical_path_preserving_missing_tail(&path)?;
    if !opened_path_stays_in_worktree(&physical, canonical_work_dir) {
        return None;
    }
    read_regular_file_bounded(&physical, canonical_work_dir, max_size)
}

fn load_mutable_ignore_matcher_bounded(
    canonical_work_dir: &Path,
    max_size: usize,
) -> Option<crate::authorship::ignore::IgnoreMatcher> {
    let gitattributes =
        read_repo_control_file_bounded(canonical_work_dir, ".gitattributes", max_size)?;
    let git_ai_ignore =
        read_repo_control_file_bounded(canonical_work_dir, ".git-ai-ignore", max_size)?;
    let mut patterns = crate::authorship::ignore::parse_linguist_generated_patterns(&gitattributes);
    patterns.extend(crate::authorship::ignore::parse_git_ai_ignore_patterns(
        &git_ai_ignore,
    ));
    Some(crate::authorship::ignore::build_ignore_matcher(&patterns))
}

#[cfg(target_os = "linux")]
fn verify_opened_file_contained(file: &fs::File, canonical_work_dir: &Path) -> bool {
    use std::os::fd::AsRawFd;
    fs::read_link(format!("/proc/self/fd/{}", file.as_raw_fd()))
        .ok()
        .is_some_and(|opened| opened_path_stays_in_worktree(&opened, canonical_work_dir))
}

#[cfg(target_os = "macos")]
fn verify_opened_file_contained(file: &fs::File, canonical_work_dir: &Path) -> bool {
    use std::ffi::CStr;
    use std::os::fd::AsRawFd;
    use std::os::unix::ffi::OsStrExt;
    let mut buf = [0u8; libc::PATH_MAX as usize];
    // SAFETY: fcntl(F_GETPATH) writes a NUL-terminated path into a PATH_MAX buffer.
    let rc = unsafe { libc::fcntl(file.as_raw_fd(), libc::F_GETPATH, buf.as_mut_ptr()) };
    if rc == -1 {
        return false;
    }
    let Ok(cstr) = CStr::from_bytes_until_nul(&buf) else {
        return false;
    };
    opened_path_stays_in_worktree(
        Path::new(std::ffi::OsStr::from_bytes(cstr.to_bytes())),
        canonical_work_dir,
    )
}

#[cfg(windows)]
fn verify_opened_file_contained(file: &fs::File, canonical_work_dir: &Path) -> bool {
    use std::ffi::OsString;
    use std::os::windows::ffi::OsStringExt;
    use std::os::windows::io::AsRawHandle;
    use windows_sys::Win32::Foundation::HANDLE;
    use windows_sys::Win32::Storage::FileSystem::{
        FILE_NAME_NORMALIZED, GetFinalPathNameByHandleW, VOLUME_NAME_DOS,
    };

    let handle = file.as_raw_handle() as HANDLE;
    let flags = FILE_NAME_NORMALIZED | VOLUME_NAME_DOS;
    let mut buf = vec![0u16; 260];
    loop {
        // SAFETY: `handle` is an open file handle owned by `file` and `buf` is
        // writable for `buf.len()` UTF-16 code units.
        let len =
            unsafe { GetFinalPathNameByHandleW(handle, buf.as_mut_ptr(), buf.len() as u32, flags) }
                as usize;
        if len == 0 || len > 65_536 {
            return false;
        }
        if len < buf.len() {
            buf.truncate(len);
            let opened = PathBuf::from(OsString::from_wide(&buf));
            return opened_path_stays_in_worktree(&opened, canonical_work_dir);
        }
        buf.resize(len + 1, 0);
    }
}

#[cfg(not(any(target_os = "linux", target_os = "macos", windows)))]
fn verify_opened_file_contained(_file: &fs::File, _canonical_work_dir: &Path) -> bool {
    true
}

fn read_regular_file_bounded(
    physical_path: &Path,
    canonical_work_dir: &Path,
    max_size: usize,
) -> Option<String> {
    use std::io::Read;

    let mut options = fs::OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.custom_flags(libc::O_NONBLOCK | libc::O_NOFOLLOW);
    }

    let file = match options.open(physical_path) {
        Ok(file) => file,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Some(String::new()),
        Err(_) => return None,
    };
    if !verify_opened_file_contained(&file, canonical_work_dir) {
        return None;
    }
    let meta = file.metadata().ok()?;
    if !meta.is_file() {
        return None;
    }
    if meta.len() as usize > max_size {
        tracing::warn!(
            "skipping file larger than max_checkpoint_file_size_bytes: {} ({} bytes)",
            physical_path.display(),
            meta.len(),
        );
        return None;
    }

    let limit = (max_size as u64).saturating_add(1);
    let mut bytes = Vec::with_capacity((meta.len() as usize).min(max_size));
    if file.take(limit).read_to_end(&mut bytes).is_err() {
        return None;
    }
    if bytes.len() > max_size {
        tracing::warn!(
            "skipping file that grew past max_checkpoint_file_size_bytes: {} ({} bytes)",
            physical_path.display(),
            bytes.len(),
        );
        return None;
    }
    if bytes.contains(&0) {
        return None;
    }
    String::from_utf8(bytes).ok()
}

fn build_checkpoint_files(
    file_paths: &[PathBuf],
    dirty_files: Option<&HashMap<PathBuf, String>>,
    skip_ignored: bool,
) -> Result<Vec<CapturedCheckpointFile>, GitAiError> {
    let perf = std::env::var("GIT_AI_DEBUG_PERFORMANCE").is_ok_and(|v| !v.is_empty() && v != "0");

    let cfg = config::Config::get();
    let has_repo_filters = cfg.has_repository_filters();
    let mut allowed_repos: HashMap<PathBuf, bool> = HashMap::new();
    let mut repo_cache: HashMap<PathBuf, RepoContext> = HashMap::new();
    let mut canonical_workdirs: HashMap<PathBuf, PathBuf> = HashMap::new();
    let mut ignore_matchers: HashMap<PathBuf, Option<crate::authorship::ignore::IgnoreMatcher>> =
        HashMap::new();
    let mut files = Vec::new();
    let mut content_budget = CheckpointContentBudget::from_config(cfg);
    let max_size = content_budget.max_file_size_bytes();
    let mut read_attempts = 0usize;

    for (candidate_idx, path) in file_paths.iter().enumerate() {
        if candidate_idx >= MAX_CHECKPOINT_CANDIDATES {
            tracing::warn!(
                "build_checkpoint_files reached max {} candidate paths; truncating remaining paths",
                MAX_CHECKPOINT_CANDIDATES,
            );
            break;
        }
        if files.len() >= MAX_CHECKPOINT_FILES {
            tracing::warn!(
                "build_checkpoint_files reached max {} eligible files; truncating remaining paths",
                MAX_CHECKPOINT_FILES,
            );
            break;
        }

        if !path.is_absolute() {
            return Err(GitAiError::PresetError(format!(
                "file path must be absolute: {}",
                path.display()
            )));
        }

        let Some(logical_work_dir) = worktree_root_for_path(path) else {
            tracing::debug!(
                "skipping checkpoint path outside git worktree: {}",
                path.display()
            );
            continue;
        };
        let Some(physical_path) = physical_path_preserving_missing_tail(path) else {
            continue;
        };
        let Some(repo_work_dir) = worktree_root_for_path(&physical_path) else {
            tracing::debug!(
                "skipping checkpoint path escaping git worktree: {}",
                path.display()
            );
            continue;
        };

        let canonical_logical_dir = match canonical_workdirs.get(&logical_work_dir) {
            Some(dir) => dir.clone(),
            None => {
                let Ok(dir) = fs::canonicalize(&logical_work_dir) else {
                    continue;
                };
                canonical_workdirs.insert(logical_work_dir.clone(), dir.clone());
                dir
            }
        };
        let canonical_work_dir = match canonical_workdirs.get(&repo_work_dir) {
            Some(dir) => dir.clone(),
            None => {
                let Ok(dir) = fs::canonicalize(&repo_work_dir) else {
                    continue;
                };
                canonical_workdirs.insert(repo_work_dir.clone(), dir.clone());
                dir
            }
        };
        if canonical_work_dir != canonical_logical_dir
            || !physical_path.starts_with(&canonical_work_dir)
            || is_under_dot_git(&physical_path, &canonical_work_dir)
        {
            tracing::debug!(
                "skipping checkpoint path crossing worktree boundary or targeting .git: {}",
                path.display()
            );
            continue;
        }

        if has_repo_filters {
            let allowed = *allowed_repos
                .entry(canonical_work_dir.clone())
                .or_insert_with(|| is_allowed_repository_for_checkpoint(cfg, &repo_work_dir));
            if !allowed {
                tracing::debug!(
                    "skipping checkpoint path in excluded repository: {}",
                    path.display()
                );
                continue;
            }
        }

        if skip_ignored && let Ok(rel) = physical_path.strip_prefix(&canonical_work_dir) {
            let relative_path = crate::utils::normalize_to_posix(&rel.to_string_lossy());
            let matcher = ignore_matchers
                .entry(canonical_work_dir.clone())
                .or_insert_with(|| {
                    load_mutable_ignore_matcher_bounded(&canonical_work_dir, max_size)
                });
            match matcher {
                Some(matcher) => {
                    if crate::authorship::ignore::should_ignore_file_with_matcher(
                        &relative_path,
                        matcher,
                    ) {
                        tracing::debug!(
                            "skipping ignored checkpoint path during pre-edit: {}",
                            path.display()
                        );
                        continue;
                    }
                }
                None => {
                    tracing::debug!(
                        "skipping pre-edit checkpoint path because repo ignore file is unreadable or non-regular: {}",
                        path.display()
                    );
                    continue;
                }
            }
        }

        let t_read = std::time::Instant::now();
        let content = if let Some(override_content) = dirty_files.and_then(|df| df.get(path)) {
            if override_content.len() > max_size || override_content.as_bytes().contains(&0) {
                continue;
            }
            override_content.clone()
        } else {
            if read_attempts >= MAX_CHECKPOINT_READ_ATTEMPTS {
                tracing::warn!(
                    "build_checkpoint_files reached max {} file read attempts; truncating remaining paths",
                    MAX_CHECKPOINT_READ_ATTEMPTS,
                );
                break;
            }
            read_attempts += 1;
            let Some(read_content) =
                read_regular_file_bounded(&physical_path, &canonical_work_dir, max_size)
            else {
                continue;
            };
            read_content
        };
        if perf {
            eprintln!(
                "[perf] build_checkpoint_files: read_file={:.1}ms (path={}, size={})",
                t_read.elapsed().as_secs_f64() * 1000.0,
                path.display(),
                content.len(),
            );
        }

        if !content_budget.reserve(path.display(), &content) {
            continue;
        }

        let ctx = {
            let t_discover = std::time::Instant::now();
            if !repo_cache.contains_key(&canonical_work_dir) {
                let t_head = std::time::Instant::now();
                let base_commit = match read_head_state_for_worktree(&canonical_work_dir) {
                    Some(state) => match state.head {
                        Some(sha) => BaseCommit::Sha(sha),
                        None => BaseCommit::Initial,
                    },
                    None => BaseCommit::Initial,
                };
                let head_ms = t_head.elapsed().as_secs_f64() * 1000.0;

                if perf {
                    eprintln!(
                        "[perf] build_checkpoint_files: discover={:.1}ms head={:.1}ms (repo={})",
                        t_discover.elapsed().as_secs_f64() * 1000.0,
                        head_ms,
                        canonical_work_dir.display(),
                    );
                }

                let key = canonical_work_dir.clone();
                repo_cache.insert(
                    key,
                    RepoContext {
                        repo_work_dir: canonical_work_dir.clone(),
                        base_commit,
                    },
                );
            }
            repo_cache.get(&canonical_work_dir).unwrap()
        };

        files.push(CapturedCheckpointFile {
            file: CheckpointFile {
                path: physical_path,
                content: Some(content),
                repo_work_dir: ctx.repo_work_dir.clone(),
                base_commit: ctx.base_commit.clone(),
            },
            requested_path: path.clone(),
        });
    }

    Ok(files)
}

pub fn execute_preset_checkpoint(
    preset_name: &str,
    hook_input: &str,
) -> Result<Vec<CheckpointRequest>, GitAiError> {
    Ok(
        execute_preset_checkpoint_for_cli(preset_name, hook_input, false)?
            .into_iter()
            .map(|prepared| prepared.request)
            .collect(),
    )
}

pub(crate) fn execute_preset_checkpoint_for_cli(
    preset_name: &str,
    hook_input: &str,
    receipt_mode: bool,
) -> Result<Vec<PreparedCliCheckpoint>, GitAiError> {
    let perf = std::env::var("GIT_AI_DEBUG_PERFORMANCE").is_ok_and(|v| !v.is_empty() && v != "0");
    let t0 = std::time::Instant::now();

    let trace_id = generate_trace_id();
    let preset = super::presets::resolve_preset(preset_name)?;
    let events = preset.parse(hook_input, &trace_id)?;
    let events_len = events.len();

    if perf {
        eprintln!(
            "[perf] orchestrator: parse={:.1}ms (events={})",
            t0.elapsed().as_secs_f64() * 1000.0,
            events_len,
        );
    }

    let mut prepared = Vec::new();
    for event in events {
        let t_event = std::time::Instant::now();
        let event_name = format!("{:?}", std::mem::discriminant(&event));
        let new_prepared = execute_event(event, preset_name, receipt_mode)?;
        if perf {
            eprintln!(
                "[perf] orchestrator: execute_event({})={:.1}ms (requests={})",
                event_name,
                t_event.elapsed().as_secs_f64() * 1000.0,
                new_prepared.len(),
            );
        }
        prepared.extend(new_prepared);
    }

    let cfg = config::Config::get();
    if cfg.get_feature_flags().checkpoint_debug_log {
        let has_repo_filters = cfg.has_repository_filters();
        if !has_repo_filters || !prepared.is_empty() {
            let logged_input = if has_repo_filters {
                "[redacted: repository filters active]"
            } else {
                hook_input
            };
            let requests: Vec<CheckpointRequest> =
                prepared.iter().map(|entry| entry.request.clone()).collect();
            write_checkpoint_debug_log(preset_name, logged_input, &trace_id, events_len, &requests);
        }
    }

    Ok(prepared)
}

fn write_checkpoint_debug_log(
    preset_name: &str,
    hook_input: &str,
    trace_id: &str,
    event_count: usize,
    requests: &[CheckpointRequest],
) {
    let Some(internal_dir) = config::internal_dir_path() else {
        return;
    };

    let log_dir = internal_dir.join("checkpoint-debug-logs");
    let date = chrono::Utc::now().format("%Y-%m-%d").to_string();
    let log_path = log_dir.join(format!("{}.log", date));

    if let Err(e) = fs::create_dir_all(&log_dir) {
        eprintln!("[checkpoint_debug_log] failed to create dir: {}", e);
        return;
    }

    cleanup_old_debug_logs(&log_dir);

    let entry = CheckpointDebugLogEntry {
        timestamp: chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Millis, true),
        preset_name,
        hook_input,
        trace_id,
        event_count,
        requests,
    };

    let Ok(line) = serde_json::to_string(&entry) else {
        return;
    };

    let Ok(mut file) = fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(&log_path)
    else {
        return;
    };

    let _ = file
        .write_all(line.as_bytes())
        .and_then(|_| file.write_all(b"\n"))
        .and_then(|_| file.flush());
}

fn cleanup_old_debug_logs(log_dir: &Path) {
    let Ok(entries) = fs::read_dir(log_dir) else {
        return;
    };

    let cutoff = chrono::Utc::now() - chrono::Duration::days(14);

    for entry in entries.flatten() {
        let path = entry.path();
        let Some(stem) = path.file_stem().and_then(|s| s.to_str()) else {
            continue;
        };
        if let Ok(file_date) = chrono::NaiveDate::parse_from_str(stem, "%Y-%m-%d")
            && file_date < cutoff.date_naive()
        {
            let _ = fs::remove_file(&path);
        }
    }
}

fn execute_event(
    event: ParsedHookEvent,
    preset_name: &str,
    receipt_mode: bool,
) -> Result<Vec<PreparedCliCheckpoint>, GitAiError> {
    match event {
        ParsedHookEvent::PreFileEdit(e) => execute_pre_file_edit(e, receipt_mode),
        ParsedHookEvent::PostFileEdit(e) => execute_post_file_edit(e, preset_name),
        ParsedHookEvent::PreBashCall(e) => execute_pre_bash_call(e),
        ParsedHookEvent::PostBashCall(e) => execute_post_bash_call(e),
        ParsedHookEvent::KnownHumanEdit(e) => execute_known_human_edit(e),
        ParsedHookEvent::UntrackedEdit(e) => execute_untracked_edit(e),
    }
}

fn split_files_into_requests(
    all_files: Vec<CapturedCheckpointFile>,
    trace_id: String,
    checkpoint_kind: CheckpointKind,
    agent_id: Option<AgentId>,
    path_role: PreparedPathRole,
    stream_source: Option<StreamSource>,
    metadata: HashMap<String, String>,
) -> Vec<PreparedCliCheckpoint> {
    let mut by_repo: HashMap<PathBuf, (Vec<CheckpointFile>, Vec<PathBuf>)> = HashMap::new();
    for captured in all_files {
        if captured.file.content.is_none() {
            continue;
        }
        let entry = by_repo
            .entry(captured.file.repo_work_dir.clone())
            .or_default();
        entry.0.push(captured.file);
        entry.1.push(captured.requested_path);
    }

    by_repo
        .into_values()
        .map(|(files, requested_paths)| PreparedCliCheckpoint {
            request: CheckpointRequest {
                trace_id: trace_id.clone(),
                checkpoint_kind,
                agent_id: agent_id.clone(),
                files,
                path_role,
                stream_source: stream_source.clone(),
                metadata: metadata.clone(),
            },
            requested_paths,
        })
        .collect()
}

fn execute_pre_file_edit(
    e: PreFileEdit,
    receipt_mode: bool,
) -> Result<Vec<PreparedCliCheckpoint>, GitAiError> {
    let files = build_checkpoint_files(&e.file_paths, e.dirty_files.as_ref(), receipt_mode)?;
    let mut metadata = e.context.metadata;
    if let Some(tuid) = e.tool_use_id {
        metadata.entry("tool_use_id".to_string()).or_insert(tuid);
    }
    Ok(split_files_into_requests(
        files,
        e.context.trace_id,
        CheckpointKind::Human,
        Some(e.context.agent_id),
        PreparedPathRole::WillEdit,
        None,
        metadata,
    ))
}

fn execute_post_file_edit(
    e: PostFileEdit,
    preset_name: &str,
) -> Result<Vec<PreparedCliCheckpoint>, GitAiError> {
    let files = build_checkpoint_files(&e.file_paths, e.dirty_files.as_ref(), false)?;
    let checkpoint_kind = match preset_name {
        "ai_tab" => CheckpointKind::AiTab,
        _ => CheckpointKind::AiAgent,
    };
    let mut metadata = e.context.metadata;
    if let Some(tuid) = e.tool_use_id {
        metadata.entry("tool_use_id".to_string()).or_insert(tuid);
    }
    metadata
        .entry("edit_kind".to_string())
        .or_insert_with(|| "file_edit".to_string());
    Ok(split_files_into_requests(
        files,
        e.context.trace_id,
        checkpoint_kind,
        Some(e.context.agent_id),
        PreparedPathRole::Edited,
        e.stream_source,
        metadata,
    ))
}

fn execute_known_human_edit(e: KnownHumanEdit) -> Result<Vec<PreparedCliCheckpoint>, GitAiError> {
    let files = build_checkpoint_files(&e.file_paths, e.dirty_files.as_ref(), false)?;
    Ok(split_files_into_requests(
        files,
        e.trace_id,
        CheckpointKind::KnownHuman,
        None,
        PreparedPathRole::Edited,
        None,
        e.editor_metadata,
    ))
}

fn execute_untracked_edit(e: UntrackedEdit) -> Result<Vec<PreparedCliCheckpoint>, GitAiError> {
    let files = build_checkpoint_files(&e.file_paths, None, false)?;
    Ok(split_files_into_requests(
        files,
        e.trace_id,
        CheckpointKind::Human,
        None,
        PreparedPathRole::WillEdit,
        None,
        HashMap::new(),
    ))
}

fn execute_pre_bash_call(e: PreBashCall) -> Result<Vec<PreparedCliCheckpoint>, GitAiError> {
    use crate::commands::checkpoint_agent::bash_tool::{
        self, BashHookAttemptPhase, BashHookAttemptSignal,
    };

    let started_at_ns = crate::daemon::bash_history_db::unix_time_ns();
    let repo_work_dir = match discover_repository_in_path_no_git_exec(e.context.cwd.as_path())
        .and_then(|repo| repo.workdir())
    {
        Ok(repo_work_dir) => repo_work_dir,
        Err(error) => {
            let error_message = error.to_string();
            bash_tool::signal_daemon_bash_hook_attempt(
                BashHookAttemptPhase::Start,
                BashHookAttemptSignal {
                    original_cwd: e.context.cwd.as_path(),
                    discovered_repo_work_dir: None,
                    repo_discovery_error: Some(&error_message),
                    session_id: &e.context.external_session_id,
                    tool_use_id: &e.tool_use_id,
                    agent_id: &e.context.agent_id,
                    metadata: &e.context.metadata,
                    trace_id: &e.context.trace_id,
                    timestamp_ns: started_at_ns,
                    command: e.command.as_deref(),
                },
            );
            return Ok(vec![]);
        }
    };

    if config::Config::get()
        .get_feature_flags()
        .bash_checkpoints_v2
    {
        bash_tool::signal_daemon_bash_hook_attempt(
            BashHookAttemptPhase::Start,
            BashHookAttemptSignal {
                original_cwd: e.context.cwd.as_path(),
                discovered_repo_work_dir: Some(&repo_work_dir),
                repo_discovery_error: None,
                session_id: &e.context.external_session_id,
                tool_use_id: &e.tool_use_id,
                agent_id: &e.context.agent_id,
                metadata: &e.context.metadata,
                trace_id: &e.context.trace_id,
                timestamp_ns: started_at_ns,
                command: e.command.as_deref(),
            },
        );
        return Ok(vec![]);
    }

    let dirty_paths = match bash_tool::handle_bash_pre_tool_use_with_context_and_cwd(
        &repo_work_dir,
        e.context.cwd.as_path(),
        bash_tool::BashToolHookContext {
            session_id: &e.context.external_session_id,
            tool_use_id: &e.tool_use_id,
            agent_id: &e.context.agent_id,
            agent_metadata: Some(&e.context.metadata),
            trace_id: &e.context.trace_id,
            command: e.command.as_deref(),
        },
    ) {
        Ok(result) => result.dirty_paths,
        Err(error) => {
            tracing::debug!(
                "Bash pre-hook snapshot failed for {} session {}: {}",
                e.context.agent_id.tool,
                e.context.external_session_id,
                error
            );
            return Ok(vec![]);
        }
    };

    if dirty_paths.is_empty() {
        return Ok(vec![]);
    }

    let files = build_checkpoint_files(&dirty_paths, None, false)?;
    let mut metadata = e.context.metadata;
    metadata
        .entry("tool_use_id".to_string())
        .or_insert(e.tool_use_id);
    Ok(split_files_into_requests(
        files,
        e.context.trace_id,
        CheckpointKind::Human,
        None,
        PreparedPathRole::WillEdit,
        None,
        metadata,
    ))
}

fn execute_post_bash_call(e: PostBashCall) -> Result<Vec<PreparedCliCheckpoint>, GitAiError> {
    use crate::commands::checkpoint_agent::bash_tool::{
        self, BashHookAttemptPhase, BashHookAttemptSignal,
    };

    let ended_at_ns = crate::daemon::bash_history_db::unix_time_ns();
    let repo_work_dir = match discover_repository_in_path_no_git_exec(e.context.cwd.as_path())
        .and_then(|repo| repo.workdir())
    {
        Ok(repo_work_dir) => repo_work_dir,
        Err(error) => {
            let error_message = error.to_string();
            bash_tool::signal_daemon_bash_hook_attempt(
                BashHookAttemptPhase::End,
                BashHookAttemptSignal {
                    original_cwd: e.context.cwd.as_path(),
                    discovered_repo_work_dir: None,
                    repo_discovery_error: Some(&error_message),
                    session_id: &e.context.external_session_id,
                    tool_use_id: &e.tool_use_id,
                    agent_id: &e.context.agent_id,
                    metadata: &e.context.metadata,
                    trace_id: &e.context.trace_id,
                    timestamp_ns: ended_at_ns,
                    command: e.command.as_deref(),
                },
            );
            return Ok(vec![]);
        }
    };

    if config::Config::get()
        .get_feature_flags()
        .bash_checkpoints_v2
    {
        bash_tool::signal_daemon_bash_hook_attempt(
            BashHookAttemptPhase::End,
            BashHookAttemptSignal {
                original_cwd: e.context.cwd.as_path(),
                discovered_repo_work_dir: Some(&repo_work_dir),
                repo_discovery_error: None,
                session_id: &e.context.external_session_id,
                tool_use_id: &e.tool_use_id,
                agent_id: &e.context.agent_id,
                metadata: &e.context.metadata,
                trace_id: &e.context.trace_id,
                timestamp_ns: ended_at_ns,
                command: e.command.as_deref(),
            },
        );
        return Ok(vec![]);
    }

    let bash_result = bash_tool::handle_bash_post_tool_use_with_cwd(
        &repo_work_dir,
        e.context.cwd.as_path(),
        bash_tool::BashToolHookContext {
            session_id: &e.context.external_session_id,
            tool_use_id: &e.tool_use_id,
            agent_id: &e.context.agent_id,
            agent_metadata: Some(&e.context.metadata),
            trace_id: &e.context.trace_id,
            command: e.command.as_deref(),
        },
    );

    let file_paths: Vec<PathBuf> = match &bash_result {
        Ok(result) => match &result.action {
            bash_tool::BashCheckpointAction::Checkpoint(paths) => paths
                .iter()
                .map(|p| {
                    let joined = repo_work_dir.join(p);
                    fs::canonicalize(&joined).unwrap_or(joined)
                })
                .collect(),
            _ => vec![],
        },
        Err(err) => {
            tracing::debug!("Bash tool post-hook error: {}", err);
            vec![]
        }
    };

    let files = build_checkpoint_files(&file_paths, None, false)?;
    let mut metadata = e.context.metadata;
    metadata
        .entry("tool_use_id".to_string())
        .or_insert(e.tool_use_id);
    metadata
        .entry("edit_kind".to_string())
        .or_insert_with(|| "bash".to_string());
    Ok(split_files_into_requests(
        files,
        e.context.trace_id,
        CheckpointKind::AiAgent,
        Some(e.context.agent_id),
        PreparedPathRole::Edited,
        e.stream_source,
        metadata,
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::git::test_utils::tempdir_outside_git;

    #[test]
    fn test_build_checkpoint_files_skips_non_git_non_regular_invalid_utf8_and_external_symlinks() {
        let temp = tempdir_outside_git();
        let outside_dir = temp.path().join("outside");
        fs::create_dir_all(&outside_dir).unwrap();
        assert!(worktree_root_for_path(&outside_dir).is_none());

        let repo_dir = temp.path().join("repo");
        fs::create_dir_all(repo_dir.join(".git")).unwrap();
        fs::write(repo_dir.join(".git").join("HEAD"), "ref: refs/heads/main\n").unwrap();
        fs::write(repo_dir.join(".git-ai-ignore"), "ignored.txt\n").unwrap();
        let tracked = repo_dir.join("tracked.txt");
        fs::write(&tracked, "hello\n").unwrap();
        let ignored = repo_dir.join("ignored.txt");
        fs::write(&ignored, "ignored secret\n").unwrap();
        let dot_git_file = repo_dir.join(".git").join("HEAD");
        let invalid_utf8 = repo_dir.join("binary.bin");
        fs::write(&invalid_utf8, [0xff, 0xfe, 0x00, 0x01]).unwrap();
        let nul_utf8 = repo_dir.join("nul.txt");
        fs::write(&nul_utf8, "hello\0world\n").unwrap();
        let missing = repo_dir.join("new.txt");
        let subdir = repo_dir.join("subdir");
        fs::create_dir_all(&subdir).unwrap();
        let child_under_file = tracked.join("impossible-child.txt");

        let nested_repo = repo_dir.join("nested");
        fs::create_dir_all(nested_repo.join(".git")).unwrap();
        fs::write(
            nested_repo.join(".git").join("HEAD"),
            "ref: refs/heads/main\n",
        )
        .unwrap();
        let nested_secret = nested_repo.join("secret.txt");
        fs::write(&nested_secret, "nested-secret\n").unwrap();

        let external_secret = outside_dir.join("secret.txt");
        fs::write(&external_secret, "top-secret\n").unwrap();
        #[cfg(unix)]
        let (escaping_link, nested_link) = {
            let link = repo_dir.join("escape.txt");
            std::os::unix::fs::symlink(&external_secret, &link).unwrap();
            let nested = repo_dir.join("nested-link.txt");
            std::os::unix::fs::symlink(&nested_secret, &nested).unwrap();
            (link, nested)
        };

        let mut inputs: Vec<PathBuf> = (0..=MAX_CHECKPOINT_FILES)
            .map(|i| outside_dir.join(format!("outside-{i}.txt")))
            .collect();
        inputs.push(subdir);
        inputs.push(child_under_file);
        inputs.push(dot_git_file);
        inputs.push(ignored);
        inputs.push(invalid_utf8);
        inputs.push(nul_utf8);
        #[cfg(unix)]
        {
            inputs.push(escaping_link);
            inputs.push(nested_link);
        }
        inputs.push(tracked.clone());
        inputs.push(missing.clone());

        let canonical_repo = fs::canonicalize(&repo_dir).unwrap();
        let files = build_checkpoint_files(&inputs, None, true).unwrap();
        assert_eq!(files.len(), 2);
        assert_eq!(files[0].file.path, canonical_repo.join("tracked.txt"));
        assert_eq!(files[0].requested_path, tracked);
        assert_eq!(files[0].file.content.as_deref(), Some("hello\n"));
        assert_eq!(files[1].file.path, canonical_repo.join("new.txt"));
        assert_eq!(files[1].requested_path, missing);
        assert_eq!(files[1].file.content.as_deref(), Some(""));

        // Missing file under a symlinked checkout carries the canonical physical path for
        // daemon key stripping while preserving the caller's spelling for receipts.
        #[cfg(unix)]
        {
            let alias_repo = temp.path().join("alias-repo");
            std::os::unix::fs::symlink(&repo_dir, &alias_repo).unwrap();
            let aliased_new = alias_repo.join("brand-new.ts");
            let mut overrides = HashMap::new();
            overrides.insert(aliased_new.clone(), "export const x = 1;\n".to_string());
            let aliased =
                build_checkpoint_files(std::slice::from_ref(&aliased_new), Some(&overrides), true)
                    .unwrap();
            assert_eq!(aliased.len(), 1);
            assert_eq!(aliased[0].file.path, canonical_repo.join("brand-new.ts"));
            assert_eq!(aliased[0].file.repo_work_dir, canonical_repo);
            assert_eq!(aliased[0].requested_path, aliased_new);
        }

        // Candidate cap truncates unbounded rejected prefixes before probing past the limit.
        let mut bounded_inputs: Vec<PathBuf> = (0..MAX_CHECKPOINT_CANDIDATES)
            .map(|i| outside_dir.join(format!("overflow-{i}.txt")))
            .collect();
        bounded_inputs.push(tracked.clone());
        let bounded = build_checkpoint_files(&bounded_inputs, None, true).unwrap();
        assert!(bounded.is_empty());

        // Dangling symlink pointing to an uncreated file outside the worktree must be
        // rejected even when an editor supplies a dirty_files override.
        #[cfg(unix)]
        {
            let dangling_escape = repo_dir.join("dangling-escape.txt");
            std::os::unix::fs::symlink(outside_dir.join("future-secret.txt"), &dangling_escape)
                .unwrap();
            let mut overrides = HashMap::new();
            overrides.insert(dangling_escape.clone(), "editor buffer\n".to_string());
            let files = build_checkpoint_files(&[dangling_escape], Some(&overrides), true).unwrap();
            assert!(files.is_empty());
        }

        // A FIFO at .git-ai-ignore must not block pre-edit checkpointing and must fail closed
        // in receipt mode, while non-receipt callers (skip_ignored=false) are unaffected.
        #[cfg(unix)]
        {
            let fifo_repo = temp.path().join("fifo-repo");
            fs::create_dir_all(fifo_repo.join(".git")).unwrap();
            fs::write(
                fifo_repo.join(".git").join("HEAD"),
                "ref: refs/heads/main\n",
            )
            .unwrap();
            let fifo_tracked = fifo_repo.join("tracked.txt");
            fs::write(&fifo_tracked, "hello\n").unwrap();
            let fifo_ignore = fifo_repo.join(".git-ai-ignore");
            let c_path = std::ffi::CString::new(fifo_ignore.as_os_str().as_encoded_bytes())
                .expect("valid C path");
            // SAFETY: c_path is a valid NUL-terminated path string.
            let rc = unsafe { libc::mkfifo(c_path.as_ptr(), 0o600) };
            assert_eq!(rc, 0, "mkfifo should succeed");
            let files_receipt =
                build_checkpoint_files(std::slice::from_ref(&fifo_tracked), None, true).unwrap();
            assert!(files_receipt.is_empty());
            let files_non_receipt = build_checkpoint_files(&[fifo_tracked], None, false).unwrap();
            assert_eq!(files_non_receipt.len(), 1);
        }

        // A symlink loop at .git/config must propagate an error and fail closed on repo policy.
        #[cfg(unix)]
        {
            let loop_repo = temp.path().join("loop-repo");
            fs::create_dir_all(loop_repo.join(".git")).unwrap();
            fs::write(
                loop_repo.join(".git").join("HEAD"),
                "ref: refs/heads/main\n",
            )
            .unwrap();
            let loop_cfg = loop_repo.join(".git").join("config");
            std::os::unix::fs::symlink(&loop_cfg, &loop_cfg).unwrap();
            let cfg = config::Config::get();
            assert!(!is_allowed_repository_for_checkpoint(cfg, &loop_repo));
        }
    }
}
