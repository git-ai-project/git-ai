#[macro_use]
#[path = "integration/repos/mod.rs"]
mod repos;

use git_ai::daemon::control_api::CasSyncPayload;
use git_ai::daemon::{
    ControlRequest, ControlResponse, DaemonConfig, TelemetryEnvelope, daemon_log_file_path,
    local_socket_connects_with_timeout, open_local_socket_stream_with_timeout,
    send_control_request,
};
use git_ai::utils::LockFile;
#[cfg(not(windows))]
use interprocess::local_socket::traits::Stream;
use repos::test_repo::{
    DaemonReadyError, DaemonTestScope, TestRepo, get_binary_path, real_git_executable,
    retry_daemon_loader_init,
};
use serde_json::Value;
use std::fs;
use std::io::{BufRead, BufReader, Read, Write};
use std::path::Path;
use std::path::PathBuf;
use std::process::{Child, Command, Output, Stdio};
use std::thread;
use std::time::{Duration, Instant};

const DAEMON_TEST_PROBE_TIMEOUT: Duration = Duration::from_millis(100);

fn read_global_git_config(repo: &TestRepo, key: &str) -> Option<String> {
    let mut command = Command::new(real_git_executable());
    command.args(["config", "--global", "--get", key]);
    command.current_dir(repo.path());
    configure_test_home_env(&mut command, repo);
    let output = command.output().expect("failed to read global git config");

    if output.status.success() {
        let value = String::from_utf8_lossy(&output.stdout).trim().to_string();
        if value.is_empty() { None } else { Some(value) }
    } else {
        None
    }
}

fn daemon_trace_socket_path(repo: &TestRepo) -> PathBuf {
    repo.daemon_trace_socket_path()
}

fn daemon_control_socket_path(repo: &TestRepo) -> PathBuf {
    repo.daemon_control_socket_path()
}

fn configure_test_home_env(command: &mut Command, repo: &TestRepo) {
    repos::test_repo::strip_inherited_test_credentials(command);
    command.env("HOME", repo.test_home_path());
    command.env(
        "GIT_CONFIG_GLOBAL",
        repo.test_home_path().join(".gitconfig"),
    );
    // Redirect XDG_CONFIG_HOME so git does not read the real user's
    // $XDG_CONFIG_HOME/git/config (which may contain filter drivers,
    // aliases, or other settings that break test isolation).
    command.env("XDG_CONFIG_HOME", repo.test_home_path().join(".config"));
    #[cfg(windows)]
    {
        command.env("USERPROFILE", repo.test_home_path());
        command.env(
            "APPDATA",
            repo.test_home_path().join("AppData").join("Roaming"),
        );
        command.env(
            "LOCALAPPDATA",
            repo.test_home_path().join("AppData").join("Local"),
        );
    }
}

fn configure_test_daemon_env(command: &mut Command, repo: &TestRepo) {
    command.env("GIT_AI_DAEMON_HOME", repo.daemon_home_path());
    command.env(
        "GIT_AI_DAEMON_CONTROL_SOCKET",
        daemon_control_socket_path(repo),
    );
    command.env("GIT_AI_DAEMON_TRACE_SOCKET", daemon_trace_socket_path(repo));
}

fn write_daemon_config(repo: &TestRepo) {
    let config_dir = repo.test_home_path().join(".git-ai");
    fs::create_dir_all(&config_dir).expect("failed to create daemon config dir");
    let config_path = config_dir.join("config.json");
    let config = serde_json::json!({
        "git_path": real_git_executable(),
        "disable_auto_updates": true,
        "feature_flags": {},
        "quiet": false
    });
    fs::write(
        &config_path,
        serde_json::to_vec_pretty(&config).expect("failed to serialize daemon config"),
    )
    .expect("failed to write daemon config");
}

fn git_ai_with_daemon_env(repo: &TestRepo, args: &[&str]) -> Result<String, String> {
    let daemon_home = repo.daemon_home_path().to_string_lossy().to_string();
    let control_socket = daemon_control_socket_path(repo)
        .to_string_lossy()
        .to_string();
    let trace_socket = daemon_trace_socket_path(repo).to_string_lossy().to_string();
    let envs = [
        ("GIT_AI_DAEMON_HOME", daemon_home.as_str()),
        ("GIT_AI_DAEMON_CONTROL_SOCKET", control_socket.as_str()),
        ("GIT_AI_DAEMON_TRACE_SOCKET", trace_socket.as_str()),
    ];
    repo.git_ai_with_env(args, &envs)
}

fn daemon_log(repo: &TestRepo, pid: Option<u32>) -> String {
    let config = DaemonConfig::from_home(&repo.daemon_home_path());
    let log_dir = config.internal_dir.join("daemon").join("logs");
    let path = pid
        .map(|pid| log_dir.join(format!("{pid}.log")))
        .or_else(|| daemon_log_file_path(&config).ok())
        .or_else(|| {
            fs::read_dir(log_dir)
                .ok()?
                .filter_map(Result::ok)
                .max_by_key(|entry| entry.metadata().and_then(|meta| meta.modified()).ok())
                .map(|entry| entry.path())
        });
    match path {
        Some(path) => startup_log(&path),
        None => "no daemon log found".to_string(),
    }
}

fn startup_log(path: &Path) -> String {
    match fs::read(path) {
        Ok(contents) => format!(
            "{}:\n{}",
            path.display(),
            String::from_utf8_lossy(&contents)
        ),
        Err(error) => format!("{}: {error}", path.display()),
    }
}

fn wait_for_daemon_sockets(
    repo: &TestRepo,
    mut direct_child: Option<(&mut Child, &Path)>,
) -> Result<(), DaemonReadyError> {
    let control = daemon_control_socket_path(repo);
    let trace = daemon_trace_socket_path(repo);
    let request = ControlRequest::StatusFamily {
        repo_working_dir: repo.canonical_path().to_string_lossy().to_string(),
    };
    let mut last_control_error = None;
    let mut last_trace_error = None;
    let mut failure = "daemon sockets did not become ready".to_string();
    let mut exit_status = None;
    for _ in 0..200 {
        if let Some((child, _)) = direct_child.as_mut() {
            match child.try_wait() {
                Ok(Some(status)) => {
                    failure = format!("daemon exited before becoming ready: {status}");
                    exit_status = Some(status);
                    break;
                }
                Ok(None) => {}
                Err(error) => {
                    failure = format!("failed to poll daemon child: {error}");
                    break;
                }
            }
        }
        match send_control_request(&control, &request) {
            Ok(_) => match local_socket_connects_with_timeout(&trace, DAEMON_TEST_PROBE_TIMEOUT) {
                Ok(()) => return Ok(()),
                Err(error) => last_trace_error = Some(error.to_string()),
            },
            Err(error) => last_control_error = Some(error.to_string()),
        }
        thread::sleep(Duration::from_millis(25));
    }
    let (pid, stderr) = match direct_child {
        Some((child, path)) => {
            let _ = child.kill();
            let _ = child.wait();
            (Some(child.id()), startup_log(path))
        }
        None => (None, "not captured".to_string()),
    };
    let message = format!(
        "{failure}: control={}, trace={}, last control error={:?}, last trace error={:?}\nchild stderr: {stderr}\ndaemon log: {}",
        control.display(),
        trace.display(),
        last_control_error,
        last_trace_error,
        daemon_log(repo, pid),
    );
    Err(match exit_status {
        Some(status) => DaemonReadyError::from_exit_status(&status, message),
        None => DaemonReadyError::Fatal(message),
    })
}

fn wait_for_daemon_latest_seq(repo: &TestRepo, min_seq: u64) {
    let control = daemon_control_socket_path(repo);
    let repo_working_dir = repo.canonical_path().to_string_lossy().to_string();
    for _ in 0..200 {
        let response = send_control_request(
            &control,
            &ControlRequest::StatusFamily {
                repo_working_dir: repo_working_dir.clone(),
            },
        )
        .expect("status request should succeed while waiting for traced command");
        let latest_seq = response
            .data
            .as_ref()
            .and_then(|data| data.get("latest_seq"))
            .and_then(Value::as_u64)
            .unwrap_or(0);
        if latest_seq >= min_seq {
            return;
        }
        thread::sleep(Duration::from_millis(25));
    }
    panic!(
        "daemon did not observe traced command for {}",
        repo.canonical_path().display()
    );
}

fn daemon_command_output(repo: &TestRepo, args: &[&str], cwd: &Path) -> Output {
    let mut command = Command::new(get_binary_path());
    command.args(args).current_dir(cwd);
    configure_test_home_env(&mut command, repo);
    configure_test_daemon_env(&mut command, repo);
    command
        .output()
        .expect("failed to invoke git-ai daemon command")
}

fn daemon_status_response(home_repo: &TestRepo, target_repo: &TestRepo) -> Value {
    let output = daemon_command_output(
        home_repo,
        &[
            "bg",
            "status",
            "--repo",
            target_repo.canonical_path().to_string_lossy().as_ref(),
        ],
        target_repo.path(),
    );
    assert!(
        output.status.success(),
        "daemon status command should succeed: stdout={} stderr={}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    serde_json::from_slice(&output.stdout).expect("daemon status output should be valid JSON")
}

fn assert_daemon_status_ok_after_launch_repo_removed(home_repo: &TestRepo, target_repo: &TestRepo) {
    let response = daemon_status_response(home_repo, target_repo);
    assert!(
        response.get("ok").and_then(Value::as_bool) == Some(true),
        "daemon status should remain ok after deleting launch repo cwd: {}",
        response
    );
}

fn start_daemon(repo: &TestRepo) -> Result<Child, String> {
    let stderr_path = repo.test_home_path().join("async-mode-daemon.stderr");
    fs::create_dir_all(repo.test_home_path()).expect("failed to create test HOME directory");
    let mut daemon_cmd = Command::new(get_binary_path());
    daemon_cmd
        .arg("bg")
        .arg("run")
        .current_dir(repo.path())
        .stdout(Stdio::null());
    configure_test_home_env(&mut daemon_cmd, repo);
    configure_test_daemon_env(&mut daemon_cmd, repo);
    retry_daemon_loader_init(|| {
        let stderr = fs::File::create(&stderr_path).expect("failed to create daemon stderr log");
        let mut child = daemon_cmd
            .stderr(stderr)
            .spawn()
            .expect("failed to start daemon");
        wait_for_daemon_sockets(repo, Some((&mut child, &stderr_path)))?;
        Ok(child)
    })
    .map_err(|error| error.message().to_owned())
}

fn start_detached_daemon(repo: &TestRepo, args: &[&str], cwd: &Path) {
    let output = daemon_command_output(repo, args, cwd);
    assert!(
        output.status.success(),
        "daemon start should succeed: status={} stdout={} stderr={}\ndaemon log: {}",
        output.status,
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr),
        daemon_log(repo, None),
    );
}

#[test]
fn daemon_readiness_reports_early_exit_and_stderr() {
    let repo = TestRepo::new_with_daemon_scope(DaemonTestScope::NoDaemon);
    let stderr = tempfile::NamedTempFile::new().expect("failed to create daemon stderr log");
    let mut command = Command::new(get_binary_path());
    command
        .args(["bg", "run", "--mode"])
        .current_dir(repo.path())
        .stdout(Stdio::null())
        .stderr(stderr.reopen().expect("failed to reopen daemon stderr log"));
    configure_test_home_env(&mut command, &repo);
    configure_test_daemon_env(&mut command, &repo);
    let mut child = command.spawn().expect("failed to spawn daemon");
    let error = wait_for_daemon_sockets(&repo, Some((&mut child, stderr.path())))
        .expect_err("invalid daemon invocation must fail before readiness");
    let DaemonReadyError::Fatal(error) = error else {
        panic!(
            "invalid daemon invocation must not be retried: {}",
            error.message()
        );
    };

    assert!(
        error.contains("daemon exited before becoming ready"),
        "{error}"
    );
    assert!(error.contains("--mode is no longer supported"), "{error}");
}

#[cfg(windows)]
#[test]
fn direct_daemon_start_retries_loader_failure_only_within_attempt_limit() {
    use repos::test_repo::DAEMON_SPAWN_LOADER_RETRY_ATTEMPTS;
    use std::os::windows::process::ExitStatusExt;
    use std::process::ExitStatus;

    for (status, expected_attempts) in [(0xC000_0142, DAEMON_SPAWN_LOADER_RETRY_ATTEMPTS), (1, 1)] {
        let mut attempts = 0;
        let result = retry_daemon_loader_init(|| {
            attempts += 1;
            Err::<(), _>(DaemonReadyError::from_exit_status(
                &ExitStatus::from_raw(status),
                "startup diagnostic".to_owned(),
            ))
        });
        assert_eq!(attempts, expected_attempts);
        assert_eq!(result.unwrap_err().message(), "startup diagnostic");
    }
}

fn shutdown_daemon(home_repo: &TestRepo) {
    let output = daemon_command_output(home_repo, &["bg", "shutdown"], home_repo.test_home_path());
    assert!(
        output.status.success(),
        "daemon shutdown command should succeed: stdout={} stderr={}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
}

fn wait_for_child_exit(child: &mut Child) {
    for _ in 0..100 {
        match child.try_wait() {
            Ok(Some(_)) => return,
            Ok(None) => thread::sleep(Duration::from_millis(20)),
            Err(_) => break,
        }
    }
    let _ = child.kill();
    let _ = child.wait();
}

#[test]
fn install_hooks_async_mode_sets_daemon_trace2_global_config() {
    let repo = TestRepo::new_with_daemon_scope(DaemonTestScope::NoDaemon);

    let output = git_ai_with_daemon_env(&repo, &["install-hooks", "--dry-run=false"])
        .expect("install-hooks should succeed");

    assert!(
        !output.contains("trace2.eventTarget") && !output.contains("trace2.eventNesting"),
        "install preflight should run silently without trace2 config output"
    );

    let expected_trace_socket = daemon_trace_socket_path(&repo);
    let expected_target = DaemonConfig::trace2_event_target_for_path(&expected_trace_socket);

    let target = read_global_git_config(&repo, "trace2.eventTarget");
    let nesting = read_global_git_config(&repo, "trace2.eventNesting");

    assert_eq!(target.as_deref(), Some(expected_target.as_str()));
    assert_eq!(nesting.as_deref(), Some("0"));
}

#[test]
fn install_hooks_async_mode_dry_run_does_not_write_trace2_global_config() {
    let repo = TestRepo::new_with_daemon_scope(DaemonTestScope::NoDaemon);

    git_ai_with_daemon_env(&repo, &["install-hooks", "--dry-run=true"])
        .expect("install-hooks dry-run should succeed");

    let target = read_global_git_config(&repo, "trace2.eventTarget");
    let nesting = read_global_git_config(&repo, "trace2.eventNesting");

    assert!(
        target.is_none(),
        "install-hooks dry-run should not set trace2.eventTarget"
    );
    assert!(
        nesting.is_none(),
        "install-hooks dry-run should not set trace2.eventNesting"
    );
}

#[test]
fn install_hooks_async_mode_trace2_target_routes_real_git_trace_to_daemon() {
    let repo = TestRepo::new_with_daemon_scope(DaemonTestScope::NoDaemon);

    git_ai_with_daemon_env(&repo, &["install-hooks", "--dry-run=false"])
        .expect("install-hooks should succeed");

    start_detached_daemon(&repo, &["bg", "start"], repo.path());
    wait_for_daemon_sockets(&repo, None).unwrap();

    // Use a mutating git command so the trace2 events flow through the full
    // ingest pipeline and increment applied_seq. Readonly commands (like
    // `git status`) are discarded by the daemon's readonly fast-path before
    // reaching the ingest queue, so they never advance latest_seq.
    let mut git_command = Command::new(real_git_executable());
    git_command.args(["config", "--local", "git-ai.tracing-test", "1"]);
    git_command.current_dir(repo.path());
    configure_test_home_env(&mut git_command, &repo);
    let git_output = git_command
        .output()
        .expect("failed to run traced git config");
    assert!(
        git_output.status.success(),
        "traced git config should succeed: stdout={} stderr={}",
        String::from_utf8_lossy(&git_output.stdout),
        String::from_utf8_lossy(&git_output.stderr)
    );

    wait_for_daemon_latest_seq(&repo, 1);
    shutdown_daemon(&repo);
}

#[test]
fn async_mode_checkpoint_starts_daemon_when_down() {
    // Test builds disable auto-spawning daemons from ensure_daemon_running
    // to prevent process storms under parallel test load. This test verifies
    // production-only auto-start behavior, so we manually start the daemon
    // and then verify the checkpoint delegates to it.
    let repo = TestRepo::new_with_daemon_scope(DaemonTestScope::NoDaemon);
    write_daemon_config(&repo);

    let control = daemon_control_socket_path(&repo);
    let trace = daemon_trace_socket_path(&repo);
    let _ = fs::remove_file(&control);
    let _ = fs::remove_file(&trace);

    // Manually start the daemon (production auto-start is disabled in test builds)
    let mut daemon = start_daemon(&repo).unwrap();

    fs::write(
        repo.path().join("async-checkpoint.txt"),
        "async checkpoint\n",
    )
    .expect("failed to write async checkpoint file");

    let output = repo
        .git_ai(&["checkpoint", "mock_ai", "async-checkpoint.txt"])
        .expect("async mode checkpoint should succeed");

    assert!(
        !output.contains("[BENCHMARK] Starting checkpoint run"),
        "async mode checkpoint should delegate to daemon instead of running synchronously: {}",
        output
    );

    assert_daemon_status_ok_after_launch_repo_removed(&repo, &repo);
    shutdown_daemon(&repo);
    wait_for_child_exit(&mut daemon);
}

#[test]
fn daemon_status_does_not_self_emit_trace2_events() {
    let repo = TestRepo::new_with_daemon_scope(DaemonTestScope::NoDaemon);
    fs::create_dir_all(repo.test_home_path()).expect("failed to create test HOME directory");
    let trace_target = DaemonConfig::trace2_event_target_for_path(&daemon_trace_socket_path(&repo));

    let mut set_target_command = Command::new(real_git_executable());
    set_target_command.args(["config", "--global", "trace2.eventTarget", &trace_target]);
    set_target_command.current_dir(repo.path());
    configure_test_home_env(&mut set_target_command, &repo);
    let set_target = set_target_command
        .output()
        .expect("failed to set global trace2.eventTarget");
    assert!(
        set_target.status.success(),
        "setting trace2.eventTarget failed: stdout={} stderr={}",
        String::from_utf8_lossy(&set_target.stdout),
        String::from_utf8_lossy(&set_target.stderr)
    );

    let mut set_nesting_command = Command::new(real_git_executable());
    set_nesting_command.args(["config", "--global", "trace2.eventNesting", "0"]);
    set_nesting_command.current_dir(repo.path());
    configure_test_home_env(&mut set_nesting_command, &repo);
    let set_nesting = set_nesting_command
        .output()
        .expect("failed to set global trace2.eventNesting");
    assert!(
        set_nesting.status.success(),
        "setting trace2.eventNesting failed: stdout={} stderr={}",
        String::from_utf8_lossy(&set_nesting.stdout),
        String::from_utf8_lossy(&set_nesting.stderr)
    );

    let mut daemon = start_daemon(&repo).unwrap();

    let repo_working_dir = repo.canonical_path().to_string_lossy().to_string();
    let status_response = send_control_request(
        &daemon_control_socket_path(&repo),
        &ControlRequest::StatusFamily { repo_working_dir },
    )
    .expect("status request failed");
    assert!(status_response.ok, "daemon status should succeed");
    let status_data = status_response.data.expect("status response missing data");
    let latest_seq = status_data
        .get("latest_seq")
        .and_then(serde_json::Value::as_u64)
        .unwrap_or(u64::MAX);

    assert_eq!(
        latest_seq, 0,
        "daemon status should not create self-trace events when global trace2 target points to daemon"
    );

    let _ = send_control_request(
        &daemon_control_socket_path(&repo),
        &ControlRequest::Shutdown,
    );
    for _ in 0..100 {
        match daemon.try_wait() {
            Ok(Some(_)) => return,
            Ok(None) => thread::sleep(Duration::from_millis(20)),
            Err(_) => break,
        }
    }
    let _ = daemon.kill();
    let _ = daemon.wait();
}

#[test]
fn daemon_run_survives_deleted_launch_repo_cwd() {
    let launch_repo = TestRepo::new_with_daemon_scope(DaemonTestScope::NoDaemon);
    let target_repo = TestRepo::new_with_daemon_scope(DaemonTestScope::NoDaemon);

    let mut daemon = start_daemon(&launch_repo).unwrap();
    fs::remove_dir_all(launch_repo.path()).expect("failed to remove launch repo");

    assert_daemon_status_ok_after_launch_repo_removed(&launch_repo, &target_repo);

    shutdown_daemon(&launch_repo);
    wait_for_child_exit(&mut daemon);
}

#[test]
fn daemon_start_survives_deleted_launch_repo_cwd() {
    let launch_repo = TestRepo::new_with_daemon_scope(DaemonTestScope::NoDaemon);
    let target_repo = TestRepo::new_with_daemon_scope(DaemonTestScope::NoDaemon);

    start_detached_daemon(&launch_repo, &["bg", "start"], launch_repo.path());
    wait_for_daemon_sockets(&launch_repo, None).unwrap();
    fs::remove_dir_all(launch_repo.path()).expect("failed to remove launch repo");

    assert_daemon_status_ok_after_launch_repo_removed(&launch_repo, &target_repo);

    shutdown_daemon(&launch_repo);
}

/// Helper: send a ControlRequest over an existing buffered stream and read one response line.
fn send_on_persistent_conn<R: Read + Write>(
    reader: &mut BufReader<R>,
    request: &ControlRequest,
) -> ControlResponse {
    let mut body = serde_json::to_vec(request).expect("serialize request");
    body.push(b'\n');
    reader
        .get_mut()
        .write_all(&body)
        .expect("write request to daemon");
    reader.get_mut().flush().expect("flush request");
    let mut line = String::new();
    reader
        .read_line(&mut line)
        .expect("read response from daemon");
    assert!(
        !line.trim().is_empty(),
        "daemon response should not be empty"
    );
    serde_json::from_str::<ControlResponse>(line.trim()).expect("parse daemon response")
}

#[cfg(not(windows))]
fn wait_for_control_connection_close<R: Read>(reader: &mut BufReader<R>, timeout: Duration) {
    let deadline = std::time::Instant::now() + timeout;
    loop {
        let mut response = String::new();
        match reader.read_line(&mut response) {
            Ok(0) => return,
            Ok(_) => panic!("idle control connection unexpectedly received: {response:?}"),
            Err(error)
                if matches!(
                    error.kind(),
                    std::io::ErrorKind::TimedOut | std::io::ErrorKind::WouldBlock
                ) && std::time::Instant::now() < deadline => {}
            Err(error) => {
                panic!("daemon should close the control connection within {timeout:?}: {error}")
            }
        }
    }
}

/// Integration test: verifies that a persistent control socket connection can
/// deliver telemetry envelopes and CAS payloads to the daemon, and that the
/// daemon acknowledges each request with `ok: true` without closing the
/// connection between requests.
#[test]
fn daemon_telemetry_and_cas_over_persistent_connection() {
    let repo = TestRepo::new_with_daemon_scope(DaemonTestScope::NoDaemon);

    // Start the daemon
    start_detached_daemon(&repo, &["bg", "start"], repo.path());
    wait_for_daemon_sockets(&repo, None).unwrap();

    // Open a single persistent connection (mirrors the shared handle in telemetry_handle.rs)
    let control_path = daemon_control_socket_path(&repo);
    let stream = open_local_socket_stream_with_timeout(&control_path, Duration::from_secs(2))
        .expect("should connect to daemon control socket");
    let mut reader = BufReader::new(stream);

    // 1. Send telemetry envelopes (Message + Error variants)
    let telemetry_req = ControlRequest::SubmitTelemetry {
        envelopes: vec![
            TelemetryEnvelope::Message {
                timestamp: "2026-01-01T00:00:00Z".to_string(),
                message: "integration test message".to_string(),
                level: "info".to_string(),
                context: None,
            },
            TelemetryEnvelope::Error {
                timestamp: "2026-01-01T00:00:01Z".to_string(),
                message: "integration test error event".to_string(),
                context: None,
            },
        ],
    };
    let resp = send_on_persistent_conn(&mut reader, &telemetry_req);
    assert!(resp.ok, "telemetry submit should succeed: {:?}", resp.error);

    // The daemon telemetry handle intentionally keeps this connection open
    // between sparse events. It must survive beyond the checkpoint body
    // receive timeout, which does not apply to ordinary control traffic.
    thread::sleep(Duration::from_millis(2_500));

    // 2. Send CAS payloads over the *same* connection
    let cas_req = ControlRequest::SubmitCas {
        records: vec![
            CasSyncPayload {
                hash: "abc123".to_string(),
                data: "test cas data".to_string(),
                metadata: None,
            },
            CasSyncPayload {
                hash: "def456".to_string(),
                data: "more cas data".to_string(),
                metadata: Some("test-meta".to_string()),
            },
        ],
    };
    let resp = send_on_persistent_conn(&mut reader, &cas_req);
    assert!(resp.ok, "CAS submit should succeed: {:?}", resp.error);

    // 3. Send another batch of telemetry to confirm the connection stays alive
    let telemetry_req2 = ControlRequest::SubmitTelemetry {
        envelopes: vec![TelemetryEnvelope::Error {
            timestamp: "2026-01-01T00:00:02Z".to_string(),
            message: "integration test error".to_string(),
            context: None,
        }],
    };
    let resp = send_on_persistent_conn(&mut reader, &telemetry_req2);
    assert!(
        resp.ok,
        "second telemetry submit should succeed on persistent connection: {:?}",
        resp.error
    );

    // 4. Verify the daemon is still healthy via a status request on the same conn
    let status_req = ControlRequest::StatusFamily {
        repo_working_dir: repo.canonical_path().to_string_lossy().to_string(),
    };
    let resp = send_on_persistent_conn(&mut reader, &status_req);
    assert!(
        resp.ok,
        "status request should succeed on persistent connection: {:?}",
        resp.error
    );

    // Clean up
    drop(reader);
    shutdown_daemon(&repo);
}

#[test]
#[cfg(not(windows))]
fn daemon_reaps_silent_initial_control_connection() {
    let repo = TestRepo::new_with_daemon_scope(DaemonTestScope::NoDaemon);

    start_detached_daemon(&repo, &["bg", "start"], repo.path());
    wait_for_daemon_sockets(&repo, None).unwrap();

    let control_path = daemon_control_socket_path(&repo);
    let stream = open_local_socket_stream_with_timeout(&control_path, Duration::from_secs(2))
        .expect("should connect to daemon control socket");
    stream
        .set_recv_timeout(Some(Duration::from_secs(1)))
        .expect("should set client receive timeout");
    let mut reader = BufReader::new(stream);

    wait_for_control_connection_close(&mut reader, Duration::from_secs(5));

    shutdown_daemon(&repo);
}

#[test]
#[cfg(not(windows))]
fn daemon_reaps_idle_control_connection_after_valid_request() {
    let repo = TestRepo::new_with_daemon_scope(DaemonTestScope::NoDaemon);
    let mut daemon = start_daemon(&repo).unwrap();

    let control_path = daemon_control_socket_path(&repo);
    let stream = open_local_socket_stream_with_timeout(&control_path, Duration::from_secs(2))
        .expect("should connect to daemon control socket");
    stream
        .set_recv_timeout(Some(Duration::from_secs(1)))
        .expect("should set client receive timeout");
    let mut reader = BufReader::new(stream);

    let response = send_on_persistent_conn(
        &mut reader,
        &ControlRequest::SubmitTelemetry {
            envelopes: Vec::new(),
        },
    );
    assert!(response.ok, "telemetry submit should succeed");

    wait_for_control_connection_close(&mut reader, Duration::from_secs(15));

    shutdown_daemon(&repo);
    wait_for_child_exit(&mut daemon);
}

/// `bg shutdown` returns before the old daemon releases its lock, so a login
/// start racing that window sees "lock held". `--retry-secs` keeps trying
/// within a bounded window instead of giving up on the first attempt.
#[test]
fn daemon_start_retries_while_lock_is_held() {
    let repo = TestRepo::new_with_daemon_scope(DaemonTestScope::NoDaemon);
    write_daemon_config(&repo);
    let lock_path = DaemonConfig::from_home(&repo.daemon_home_path()).lock_path;
    fs::create_dir_all(lock_path.parent().unwrap()).unwrap();
    let held_lock = LockFile::try_acquire(&lock_path).expect("test should hold the daemon lock");

    let output = daemon_command_output(&repo, &["bg", "start"], repo.test_home_path());
    assert!(
        !output.status.success(),
        "bg start without --retry-secs should fail while the lock is held"
    );
    assert!(
        String::from_utf8_lossy(&output.stderr).contains("lock held"),
        "stderr should explain the held lock: {}",
        String::from_utf8_lossy(&output.stderr)
    );

    let releaser = thread::spawn(move || {
        thread::sleep(Duration::from_secs(1));
        drop(held_lock);
    });
    let started = Instant::now();
    start_detached_daemon(
        &repo,
        &["bg", "start", "--retry-secs", "20"],
        repo.test_home_path(),
    );
    releaser.join().unwrap();
    assert!(
        started.elapsed() < Duration::from_secs(20),
        "bg start should return as soon as the daemon is up, not after the whole retry window"
    );

    wait_for_daemon_sockets(&repo, None).unwrap();
    shutdown_daemon(&repo);
}

#[test]
fn daemon_start_rejects_invalid_retry_window() {
    let repo = TestRepo::new_with_daemon_scope(DaemonTestScope::NoDaemon);
    write_daemon_config(&repo);

    let output = daemon_command_output(
        &repo,
        &["bg", "start", "--retry-secs", "soon"],
        repo.test_home_path(),
    );
    assert!(
        !output.status.success(),
        "a non-numeric --retry-secs must be rejected"
    );
    assert!(
        String::from_utf8_lossy(&output.stderr).contains("--retry-secs"),
        "stderr should name the bad flag: {}",
        String::from_utf8_lossy(&output.stderr)
    );

    let output = daemon_command_output(
        &repo,
        &["bg", "start", "--retry-secs", &u64::MAX.to_string()],
        repo.test_home_path(),
    );
    assert!(
        !output.status.success(),
        "an overflowing --retry-secs must be rejected, not panic"
    );
    assert!(
        String::from_utf8_lossy(&output.stderr).contains("--retry-secs is too large"),
        "stderr should explain the rejected window: {}",
        String::from_utf8_lossy(&output.stderr)
    );
}
