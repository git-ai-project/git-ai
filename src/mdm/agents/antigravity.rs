use super::GitHubCopilotInstaller;
use crate::error::GitAiError;
use crate::mdm::hook_installer::{HookCheckResult, HookInstaller, HookInstallerParams};
use crate::mdm::utils::{binary_exists, generate_diff, home_dir, write_atomic};
use serde_json::{Map, Value, json};
use std::fs;
use std::path::{Path, PathBuf};

/// Each top-level key of Antigravity's `hooks.json` belongs to one owner.
const HOOK_NAME: &str = "git-ai";
const CHECKPOINT_ARGS: &str = "checkpoint antigravity --hook-input stdin";

/// Antigravity blocks the user's edit when a `PreToolUse` hook exits non-zero, is
/// missing, or answers `{}`. These guards make every outcome silent and
/// successful, so Git AI never decides anything for the user.
/// `scripts/check-antigravity-empty-reply.py` checks a real `agy` against this.
pub(super) const UNIX_GUARD: &str = ">/dev/null 2>&1 || true";
pub(super) const WINDOWS_GUARD: &str = ">NUL 2>&1 || exit 0";

/// Seconds. `checkpoint antigravity` gives up by itself well before this (see
/// `HOOK_TIME_BUDGET` in `git_ai_handlers`), because an overrun also blocks the edit.
const HOOK_TIMEOUT_SECS: u64 = 30;

pub struct AntigravityInstaller;

impl AntigravityInstaller {
    /// Shared by the CLI, the desktop app and the IDE.
    fn hooks_path() -> PathBuf {
        home_dir().join(".gemini").join("config").join("hooks.json")
    }

    fn is_tool_installed() -> bool {
        binary_exists("agy")
            || ["antigravity", "antigravity-cli", "antigravity-ide"]
                .iter()
                .any(|dir| home_dir().join(".gemini").join(dir).exists())
    }

    fn unix_command(binary_path: &Path) -> String {
        let binary = GitHubCopilotInstaller::shell_quote_path(&binary_path.to_string_lossy());
        format!("{binary} {CHECKPOINT_ARGS} {UNIX_GUARD}")
    }

    /// No quotes, because `cmd /c` may strip or mangle them depending on how the caller
    /// quotes the whole command. And no path in front of the arguments: an unquoted
    /// path with a space reaches the binary cut off at the space, and the binary's
    /// name decides whether it acts as `git-ai` or as `git`. So go to its folder first.
    fn windows_command(binary_path: &Path) -> String {
        let binary_path = binary_path.to_string_lossy();
        let (folder, binary) = binary_path
            .rsplit_once('\\')
            .unwrap_or((".", &*binary_path));
        let mut escaped_folder = String::new();
        for character in folder.chars() {
            if " &()^;,=".contains(character) {
                escaped_folder.push('^');
            }
            escaped_folder.push(character);
        }
        format!(r">NUL 2>&1 cd /d {escaped_folder}&& .\{binary} {CHECKPOINT_ARGS} {WINDOWS_GUARD}")
    }

    fn desired_entry(binary_path: &Path) -> Value {
        let command = if cfg!(windows) {
            Self::windows_command(binary_path)
        } else {
            Self::unix_command(binary_path)
        };
        let handler = json!({
            "type": "command",
            "command": command,
            "timeout": HOOK_TIMEOUT_SECS,
        });
        let tool_hooks = json!([{"matcher": "*", "hooks": [handler]}]);
        json!({
            "PreToolUse": tool_hooks,
            "PostToolUse": tool_hooks,
            "Stop": [handler],
        })
    }

    /// The file's text and its entries. An unreadable file is an error, never
    /// replaced: it holds other owners' hooks.
    fn read_hooks(path: &Path) -> Result<(String, Map<String, Value>), GitAiError> {
        if !path.exists() {
            return Ok((String::new(), Map::new()));
        }
        let content = fs::read_to_string(path)?;
        let entries = if content.trim().is_empty() {
            Map::new()
        } else {
            serde_json::from_str(&content)?
        };
        Ok((content, entries))
    }

    /// Set or remove only our own entry.
    fn update_entry(
        path: &Path,
        desired: Option<Value>,
        dry_run: bool,
    ) -> Result<Option<String>, GitAiError> {
        let (old_content, mut entries) = Self::read_hooks(path)?;
        if entries.get(HOOK_NAME) == desired.as_ref() {
            return Ok(None);
        }
        match desired {
            Some(entry) => entries.insert(HOOK_NAME.to_string(), entry),
            None => entries.remove(HOOK_NAME),
        };
        let new_content = serde_json::to_string_pretty(&entries)?;
        if !dry_run {
            write_atomic(path, new_content.as_bytes())?;
        }
        Ok(Some(generate_diff(path, &old_content, &new_content)))
    }
}

impl HookInstaller for AntigravityInstaller {
    fn name(&self) -> &str {
        "Antigravity"
    }

    fn id(&self) -> &str {
        "antigravity"
    }

    fn process_names(&self) -> Vec<&str> {
        vec!["agy"]
    }

    fn check_hooks(&self, params: &HookInstallerParams) -> Result<HookCheckResult, GitAiError> {
        let (_, entries) = Self::read_hooks(&Self::hooks_path())?;
        let entry = entries.get(HOOK_NAME);
        Ok(HookCheckResult {
            tool_installed: entry.is_some() || Self::is_tool_installed(),
            hooks_installed: entry.is_some(),
            hooks_up_to_date: entry == Some(&Self::desired_entry(&params.binary_path)),
        })
    }

    fn install_hooks(
        &self,
        params: &HookInstallerParams,
        dry_run: bool,
    ) -> Result<Option<String>, GitAiError> {
        let desired = Self::desired_entry(&params.binary_path);
        Self::update_entry(&Self::hooks_path(), Some(desired), dry_run)
    }

    fn uninstall_hooks(
        &self,
        _params: &HookInstallerParams,
        dry_run: bool,
    ) -> Result<Option<String>, GitAiError> {
        Self::update_entry(&Self::hooks_path(), None, dry_run)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn commands_are_guarded_on_both_platforms() {
        assert_eq!(
            AntigravityInstaller::unix_command(Path::new("/home/a b/.git-ai/bin/git-ai")),
            "'/home/a b/.git-ai/bin/git-ai' checkpoint antigravity --hook-input stdin \
             >/dev/null 2>&1 || true"
        );
        assert_eq!(
            AntigravityInstaller::windows_command(Path::new(
                r"C:\Users\a b\.git-ai\bin\git-ai.exe"
            )),
            r">NUL 2>&1 cd /d C:\Users\a^ b\.git-ai\bin&& .\git-ai.exe checkpoint antigravity --hook-input stdin >NUL 2>&1 || exit 0"
        );
    }

    /// The real-`agy` check must exercise the same guard that we install.
    #[test]
    fn empty_reply_check_uses_the_installed_guard() {
        let script = include_str!("../../../scripts/check-antigravity-empty-reply.py");
        assert!(script.contains(UNIX_GUARD));
    }

    #[test]
    fn dry_run_writes_nothing() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("hooks.json");
        let desired = AntigravityInstaller::desired_entry(Path::new("/bin/git-ai"));
        let diff = AntigravityInstaller::update_entry(&path, Some(desired), true).unwrap();
        assert!(diff.is_some());
        assert!(!path.exists());
    }
}
