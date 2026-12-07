//! Git invokes this short-lived bridge only when normal credential helpers
//! have no answer. No config read or extra process on an ordinary transfer.
use std::env;
use std::ffi::OsString;
use std::io::{Read, Write};
use std::process::{Command, ExitStatus, Stdio};
use std::sync::mpsc;
use std::time::{Duration, Instant};

const GIT: &str = "GIT_AI_BACKGROUND_ASKPASS_GIT";
const ORIGINAL: &str = "GIT_AI_BACKGROUND_ASKPASS_ORIGINAL";
pub(crate) const TIMEOUT_MARKER: &str = "git-ai: background credential timeout";
pub(crate) const UNAVAILABLE: &str = "git-ai: background credentials unavailable";
#[cfg(windows)]
const WORKER: &str = "--git-ai-askpass-worker";
const TIMEOUT: Duration = Duration::from_millis(300);

pub(super) fn configure(cmd: &mut Command) {
    static EXE: std::sync::OnceLock<Option<std::path::PathBuf>> = std::sync::OnceLock::new();
    // Only daemon notes transfers use this policy. Other Git commands may
    // need to authenticate too (e.g. lazy object fetch in a partial clone).
    cmd.env("GIT_TERMINAL_PROMPT", "0")
        .env("GCM_INTERACTIVE", "never");
    let Some(exe) = EXE.get_or_init(|| env::current_exe().ok()) else {
        // Empty, not unset: mask both core.askPass and SSH_ASKPASS.
        cmd.env("GIT_ASKPASS", "");
        return;
    };
    let git = cmd.get_program().to_owned();
    cmd.env(GIT, git).env("GIT_ASKPASS", exe);
    if let Some(original) = env::var_os("GIT_ASKPASS") {
        cmd.env(ORIGINAL, original);
    } else {
        cmd.env_remove(ORIGINAL);
    }
}

/// Called before CLI parsing, configuration or logging; never log the
/// prompt, answer, helper path or helper errors. Only Git sees the answer.
pub fn dispatch() {
    let Some(git) = env::var_os(GIT) else { return };
    // The marker is inherited by other Git children, including helpers
    // that might invoke the ordinary CLI. Git passes exactly one prompt.
    let mut args = env::args_os().skip(1);
    let Some(prompt) = args.next() else { return };
    if args.next().is_some() {
        return;
    }
    if !prompt.as_encoded_bytes().ends_with(b": ") {
        // Allow ordinary CLI command names, not an unrecognized prompt
        // containing a URL or username that CLI diagnostics might expose.
        if prompt
            .as_encoded_bytes()
            .iter()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_'))
        {
            return;
        }
        eprintln!("{UNAVAILABLE}");
        std::process::exit(1);
    }
    let result = answer(git, prompt)
        .and_then(|bytes| std::io::stdout().write_all(&bytes).map_err(|_| UNAVAILABLE));
    if let Err(marker) = result {
        eprintln!("{marker}");
        std::process::exit(1);
    }
    std::process::exit(0);
}

fn answer(git: OsString, prompt: OsString) -> Result<Vec<u8>, &'static str> {
    let deadline = Instant::now() + TIMEOUT;
    #[cfg(windows)]
    {
        contain_children()?;
        if git == WORKER {
            // This inner job terminates descendants when the worker exits.
            // Only the outer process owns (and removes) its scratch directory.
            let program = env::var_os(ORIGINAL).ok_or(UNAVAILABLE)?;
            let mut cmd = Command::new(&program);
            if std::path::Path::new(&program)
                .extension()
                .is_some_and(|ext| ext.eq_ignore_ascii_case("sh"))
            {
                cmd = Command::new("sh.exe");
                cmd.arg("--").arg(&program);
            }
            cmd.arg(prompt).env_remove(GIT).env_remove(ORIGINAL);
            return checked_answer(run(&mut cmd, deadline)?, deadline);
        }
    }

    // Match Git's precedence, including an explicitly empty setting.
    let original = env::var_os(ORIGINAL);
    let program = match original.clone() {
        Some(path) => path,
        None => {
            let mut config = Command::new(git);
            config
                .env_remove(GIT)
                .env_remove(ORIGINAL)
                .args(["config", "--get", "core.askPass"]);
            let (status, bytes) = run(&mut config, deadline)?;
            if status.success() {
                let path = String::from_utf8(bytes).map_err(|_| UNAVAILABLE)?;
                OsString::from(path.trim_end_matches(['\r', '\n']))
            } else if status.code() == Some(1) {
                env::var_os("SSH_ASKPASS").ok_or(UNAVAILABLE)?
            } else {
                return Err(UNAVAILABLE);
            }
        }
    };
    if program.is_empty() {
        return Err(UNAVAILABLE);
    }
    #[cfg(not(windows))]
    let mut helper = {
        let mut cmd = Command::new(&program);
        cmd.env_remove(GIT).env_remove(ORIGINAL);
        cmd
    };
    #[cfg(windows)]
    let mut helper = {
        // Kill and reap the job owner before removing files, since open
        // descendant handles can prevent deletion on Windows. Include the
        // worker launch in the original deadline.
        let mut cmd = Command::new(env::current_exe().map_err(|_| UNAVAILABLE)?);
        cmd.env(GIT, WORKER).env(ORIGINAL, &program);
        cmd
    };
    if let Some(path) = original {
        helper.env("GIT_ASKPASS", path);
    } else {
        helper.env_remove("GIT_ASKPASS");
    }
    // Editors may pass credentials through mktemp files. A timeout can kill
    // their scripts before rm, so never let those files share the temp root.
    let scratch = std::path::absolute(env::temp_dir())
        .map_err(|_| UNAVAILABLE)?
        .join(format!("git-ai-{}", crate::uuid::generate_v4()));
    let mut dir = std::fs::DirBuilder::new();
    #[cfg(unix)]
    std::os::unix::fs::DirBuilderExt::mode(&mut dir, 0o700);
    dir.recursive(false)
        .create(&scratch)
        .map_err(|_| UNAVAILABLE)?;
    helper.env("TMPDIR", &scratch);
    #[cfg(windows)]
    helper.env("TMP", &scratch).env("TEMP", &scratch);
    let result = run(helper.arg(prompt), deadline);
    // Only remove the directory we created exclusively. remove_dir_all
    // does not follow symlinks. Never release an answer on cleanup failure.
    std::fs::remove_dir_all(&scratch).map_err(|_| UNAVAILABLE)?;
    checked_answer(result?, deadline)
}

fn checked_answer(
    (status, bytes): (ExitStatus, Vec<u8>),
    deadline: Instant,
) -> Result<Vec<u8>, &'static str> {
    // Cleanup must finish even on timeout, but it can consume the remaining
    // prompt budget. Never forward a late answer to Git.
    if Instant::now() >= deadline {
        return Err(TIMEOUT_MARKER);
    }
    status.success().then_some(bytes).ok_or(UNAVAILABLE)
}

fn run(cmd: &mut Command, deadline: Instant) -> Result<(ExitStatus, Vec<u8>), &'static str> {
    cmd.stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    #[cfg(unix)]
    std::os::unix::process::CommandExt::process_group(cmd, 0);
    #[cfg(windows)]
    std::os::windows::process::CommandExt::creation_flags(cmd, crate::utils::CREATE_NO_WINDOW);

    if Instant::now() >= deadline {
        return Err(TIMEOUT_MARKER);
    }
    let mut child = match cmd.spawn() {
        Ok(child) => child,
        // Like Git, retry executable scripts without a shebang. Use a fixed
        // command so neither the helper path nor the prompt is shell syntax.
        // exec repeats PATH lookup and still enforces execute permission.
        #[cfg(unix)]
        Err(e)
            if e.raw_os_error() == Some(libc::ENOEXEC)
                && cmd.get_program() != "/bin/sh"
                && !cmd.get_program().as_encoded_bytes().starts_with(b"-") =>
        {
            let mut shell = Command::new("/bin/sh");
            shell
                .args(["-c", r#"exec "$@""#, "sh"])
                .arg(cmd.get_program())
                .args(cmd.get_args());
            for (key, value) in cmd.get_envs() {
                if let Some(value) = value {
                    shell.env(key, value);
                } else {
                    shell.env_remove(key);
                }
            }
            return run(&mut shell, deadline);
        }
        Err(_) => return Err(UNAVAILABLE),
    };
    let pipe = child.stdout.take().expect("piped stdout");
    // A descendant may keep stdout open after the helper exits. Bound both
    // the read and the wait; don't reap until EOF so the group ID stays ours.
    let (tx, rx) = mpsc::channel();
    let read = std::thread::Builder::new().spawn(move || {
        const LIMIT: u64 = 65536;
        let mut data = Vec::new();
        if pipe.take(LIMIT + 1).read_to_end(&mut data).is_ok() && data.len() <= LIMIT as usize {
            let _ = tx.send(data);
        }
    });
    let result = (|| {
        read.map_err(|_| UNAVAILABLE)?;
        let data = rx
            .recv_timeout(deadline.saturating_duration_since(Instant::now()))
            .map_err(|err| match err {
                mpsc::RecvTimeoutError::Timeout => TIMEOUT_MARKER,
                mpsc::RecvTimeoutError::Disconnected => UNAVAILABLE,
            })?;
        while Instant::now() < deadline {
            if let Some(status) = child.try_wait().map_err(|_| UNAVAILABLE)? {
                return Ok((status, data));
            }
            std::thread::sleep(Duration::from_millis(2));
        }
        Err(TIMEOUT_MARKER)
    })();
    if result.is_err() {
        #[cfg(unix)]
        // SAFETY: the unreaped child leads a private process group.
        unsafe {
            libc::kill(-(child.id() as libc::pid_t), libc::SIGKILL);
        }
        let _ = child.kill();
        let _ = child.wait();
    }
    result
}

#[test]
fn slow_cleanup_cannot_release_an_answer() {
    let answer = (ExitStatus::default(), b"fixture".to_vec());
    assert_eq!(checked_answer(answer, Instant::now()), Err(TIMEOUT_MARKER));
}

#[cfg(windows)]
fn contain_children() -> Result<(), &'static str> {
    use windows_sys::Win32::System::{JobObjects::*, Threading::GetCurrentProcess};

    // Put the short-lived bridge itself in a kill-on-close job *before*
    // spawning, so even a grandchild created immediately cannot escape.
    // Keep the non-inheritable job handle until the bridge process exits.
    let mut info = JOBOBJECT_EXTENDED_LIMIT_INFORMATION::default();
    info.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
    // SAFETY: the unnamed job and current process handle live until exit;
    // the structure and size match the requested information class.
    unsafe {
        let job = CreateJobObjectW(std::ptr::null(), std::ptr::null());
        if job.is_null()
            || SetInformationJobObject(
                job,
                JobObjectExtendedLimitInformation,
                (&info as *const JOBOBJECT_EXTENDED_LIMIT_INFORMATION).cast(),
                std::mem::size_of_val(&info) as u32,
            ) == 0
            || AssignProcessToJobObject(job, GetCurrentProcess()) == 0
        {
            return Err(UNAVAILABLE);
        }
    }
    Ok(())
}
