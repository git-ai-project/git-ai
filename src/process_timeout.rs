use std::io::Read;
use std::path::Path;
use std::process::{Command, Stdio};
use std::sync::mpsc::{self, Receiver, Sender};
use std::time::{Duration, Instant};

const OUTPUT_DRAIN_GRACE: Duration = Duration::from_millis(200);
const OUTPUT_DRAIN_POLL: Duration = Duration::from_millis(10);

#[derive(Debug, Clone)]
pub(crate) struct TimedCommandOutput {
    pub status: Option<i32>,
    pub stdout: String,
    pub stderr: String,
    pub timed_out: bool,
    pub output_complete: bool,
    pub diagnostics: Vec<String>,
    pub wait_error: Option<String>,
}

enum OutputEvent {
    Stdout(Vec<u8>),
    Stderr(Vec<u8>),
    StdoutDone,
    StderrDone,
    StdoutError(String),
    StderrError(String),
}

#[derive(Default)]
struct OutputState {
    stdout: Vec<u8>,
    stderr: Vec<u8>,
    stdout_done: bool,
    stderr_done: bool,
    read_error: bool,
    diagnostics: Vec<String>,
}

impl OutputState {
    fn complete(&self) -> bool {
        self.stdout_done && self.stderr_done
    }

    fn finish(
        self,
        status: Option<i32>,
        timed_out: bool,
        wait_error: Option<String>,
    ) -> TimedCommandOutput {
        TimedCommandOutput {
            status,
            stdout: String::from_utf8_lossy(&self.stdout).trim().to_string(),
            stderr: String::from_utf8_lossy(&self.stderr).trim().to_string(),
            timed_out,
            output_complete: self.complete() && !self.read_error,
            diagnostics: self.diagnostics,
            wait_error,
        }
    }
}

pub(crate) fn run_command_with_timeout(
    program: &str,
    args: &[&str],
    cwd: Option<&Path>,
    timeout: Duration,
    poll_interval: Duration,
    env_remove: &[&str],
) -> Result<TimedCommandOutput, String> {
    run_command_with_timeout_and_env(program, args, cwd, timeout, poll_interval, env_remove, &[])
}

pub(crate) fn run_command_with_timeout_and_env(
    program: &str,
    args: &[&str],
    cwd: Option<&Path>,
    timeout: Duration,
    poll_interval: Duration,
    env_remove: &[&str],
    env_set: &[(&str, &str)],
) -> Result<TimedCommandOutput, String> {
    let mut command = Command::new(program);
    command.args(args);
    for key in env_remove {
        command.env_remove(key);
    }
    for (key, value) in env_set {
        command.env(key, value);
    }
    if let Some(cwd) = cwd {
        command.current_dir(cwd);
    }

    run_prepared_command_with_timeout(command, timeout, poll_interval)
}

/// Run an already configured command, preserving its arguments, environment,
/// and platform-specific executable wrapper while bounding the child wait.
pub(crate) fn run_prepared_command_with_timeout(
    mut command: Command,
    timeout: Duration,
    poll_interval: Duration,
) -> Result<TimedCommandOutput, String> {
    command.stdout(Stdio::piped()).stderr(Stdio::piped());
    let mut child = command
        .spawn()
        .map_err(|e| format!("failed to execute: {}", e))?;

    let (tx, rx) = mpsc::channel();
    let mut output = OutputState::default();
    match child.stdout.take() {
        Some(stdout) => spawn_output_reader(stdout, tx.clone(), true),
        None => output.stdout_done = true,
    }
    match child.stderr.take() {
        Some(stderr) => spawn_output_reader(stderr, tx.clone(), false),
        None => output.stderr_done = true,
    }
    drop(tx);

    let start = Instant::now();
    loop {
        drain_output_events(&rx, &mut output);
        match child.try_wait() {
            Ok(Some(status)) => {
                collect_output_until(
                    &rx,
                    &mut output,
                    Instant::now() + OUTPUT_DRAIN_GRACE,
                    OUTPUT_DRAIN_POLL,
                );
                if !output.complete() {
                    output.diagnostics.push(
                        "output collection did not finish after the child exited; descendant processes may still be holding stdout/stderr open".to_string(),
                    );
                }
                return Ok(output.finish(status.code(), false, None));
            }
            Ok(None) if start.elapsed() >= timeout => {
                let kill_result = child.kill();
                match &kill_result {
                    Ok(()) => output
                        .diagnostics
                        .push("sent kill to child process".to_string()),
                    Err(e) => output
                        .diagnostics
                        .push(format!("failed to kill child process: {}", e)),
                }

                let wait_result = child.wait();
                let status = match wait_result {
                    Ok(status) => {
                        output.diagnostics.push(format!(
                            "child process exited after timeout with status {}",
                            status
                                .code()
                                .map(|code| code.to_string())
                                .unwrap_or_else(|| "signal".to_string())
                        ));
                        status.code()
                    }
                    Err(e) => {
                        output
                            .diagnostics
                            .push(format!("failed to wait for child after timeout: {}", e));
                        None
                    }
                };

                collect_output_until(
                    &rx,
                    &mut output,
                    Instant::now() + OUTPUT_DRAIN_GRACE,
                    OUTPUT_DRAIN_POLL,
                );
                if !output.complete() {
                    output.diagnostics.push(
                        "output collection incomplete after timeout; descendant processes may still be holding stdout/stderr open".to_string(),
                    );
                }
                return Ok(output.finish(status, true, None));
            }
            Ok(None) => {
                std::thread::sleep(poll_interval);
            }
            Err(e) => {
                let _ = child.kill();
                let _ = child.wait();
                collect_output_until(
                    &rx,
                    &mut output,
                    Instant::now() + OUTPUT_DRAIN_GRACE,
                    OUTPUT_DRAIN_POLL,
                );
                return Ok(output.finish(None, false, Some(e.to_string())));
            }
        }
    }
}

fn spawn_output_reader<R>(mut reader: R, tx: Sender<OutputEvent>, stdout: bool)
where
    R: Read + Send + 'static,
{
    std::thread::spawn(move || {
        let mut buf = [0_u8; 8192];
        loop {
            match reader.read(&mut buf) {
                Ok(0) => break,
                Ok(n) => {
                    let event = if stdout {
                        OutputEvent::Stdout(buf[..n].to_vec())
                    } else {
                        OutputEvent::Stderr(buf[..n].to_vec())
                    };
                    if tx.send(event).is_err() {
                        return;
                    }
                }
                Err(e) => {
                    let event = if stdout {
                        OutputEvent::StdoutError(e.to_string())
                    } else {
                        OutputEvent::StderrError(e.to_string())
                    };
                    let _ = tx.send(event);
                    return;
                }
            }
        }

        let event = if stdout {
            OutputEvent::StdoutDone
        } else {
            OutputEvent::StderrDone
        };
        let _ = tx.send(event);
    });
}

fn collect_output_until(
    rx: &Receiver<OutputEvent>,
    output: &mut OutputState,
    deadline: Instant,
    poll_interval: Duration,
) {
    while !output.complete() && Instant::now() < deadline {
        drain_output_events(rx, output);
        if output.complete() {
            break;
        }
        std::thread::sleep(poll_interval);
    }
    drain_output_events(rx, output);
}

fn drain_output_events(rx: &Receiver<OutputEvent>, output: &mut OutputState) {
    while let Ok(event) = rx.try_recv() {
        match event {
            OutputEvent::Stdout(bytes) => output.stdout.extend(bytes),
            OutputEvent::Stderr(bytes) => output.stderr.extend(bytes),
            OutputEvent::StdoutDone => output.stdout_done = true,
            OutputEvent::StderrDone => output.stderr_done = true,
            OutputEvent::StdoutError(err) => {
                output
                    .diagnostics
                    .push(format!("failed to read stdout: {}", err));
                output.stdout_done = true;
                output.read_error = true;
            }
            OutputEvent::StderrError(err) => {
                output
                    .diagnostics
                    .push(format!("failed to read stderr: {}", err));
                output.stderr_done = true;
                output.read_error = true;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn read_error_is_never_complete_output_even_when_both_readers_end() {
        let (tx, rx) = mpsc::channel();
        tx.send(OutputEvent::Stdout(b"partial".to_vec())).unwrap();
        tx.send(OutputEvent::StdoutError("synthetic error".to_string()))
            .unwrap();
        tx.send(OutputEvent::StderrDone).unwrap();
        let mut state = OutputState::default();
        drain_output_events(&rx, &mut state);

        assert!(state.complete());
        let output = state.finish(Some(0), false, None);
        assert_eq!(output.stdout, "partial");
        assert!(!output.output_complete);
    }
}
