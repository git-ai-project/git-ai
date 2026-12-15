use crate::error::GitAiError;
use crate::mdm::hook_installer::{HookCheckResult, HookInstaller, HookInstallerParams};
use crate::mdm::utils::{
    MIN_CODE_VERSION, generate_diff, get_editor_version, home_dir,
    normalize_windows_path_for_shell, parse_version, resolve_editor_cli,
    settings_paths_for_products, should_process_settings_target, version_meets_requirement,
    write_atomic,
};
use jsonc_parser::{ast, parse_to_ast};
use serde_json::{Value, json};
use std::collections::HashSet;
use std::fs;
use std::path::{Path, PathBuf};

const GITHUB_COPILOT_CHECKPOINT_CMD: &str = "checkpoint github-copilot --hook-input stdin";
const TOOL_EVENTS: [(&str, &str); 2] =
    [("preToolUse", "PreToolUse"), ("postToolUse", "PostToolUse")];

pub struct GitHubCopilotInstaller;

impl GitHubCopilotInstaller {
    fn hooks_path() -> PathBuf {
        home_dir()
            .join(".copilot")
            .join("hooks")
            .join("git-ai.json")
    }

    fn legacy_hooks_path() -> PathBuf {
        home_dir().join(".github").join("hooks").join("git-ai.json")
    }

    fn write_hook_update(
        path: &Path,
        original: &str,
        merged: Option<&Value>,
        dry_run: bool,
    ) -> Result<Option<String>, GitAiError> {
        let diff = if let Some(merged) = merged {
            let content = serde_json::to_string_pretty(merged)?;
            if !dry_run {
                write_atomic(path, content.as_bytes())?;
            }
            Some(generate_diff(path, original, &content))
        } else {
            None
        };

        if !dry_run {
            let legacy_path = Self::legacy_hooks_path();
            if legacy_path.exists() {
                let _ = fs::remove_file(&legacy_path);
            }
        }
        Ok(diff)
    }

    fn settings_targets() -> Vec<PathBuf> {
        settings_paths_for_products(&["Code", "Code - Insiders"])
    }

    fn is_github_copilot_checkpoint_command(cmd: &str) -> bool {
        let suffix = format!(" {GITHUB_COPILOT_CHECKPOINT_CMD}");
        let Some(executable) = cmd.trim().strip_suffix(&suffix) else {
            return false;
        };
        let executable = executable.strip_prefix("& ").unwrap_or(executable);
        let is_git_ai = |path: &str| {
            matches!(
                path.rsplit(['/', '\\']).next(),
                Some("git-ai" | "git-ai.exe")
            )
        };
        if let Some(quoted) = executable
            .strip_prefix('\'')
            .and_then(|s| s.strip_suffix('\''))
        {
            let shell_path = quoted.replace("'\\''", "'");
            let powershell_path = quoted.replace("''", "'");
            return (is_git_ai(&shell_path) && executable == Self::shell_quote_path(&shell_path))
                || (is_git_ai(&powershell_path)
                    && executable == format!("'{}'", powershell_path.replace('\'', "''")));
        }
        is_git_ai(executable)
            && (executable == Self::shell_quote_path(executable)
                || (executable.as_bytes().get(1) == Some(&b':')
                    && executable
                        .chars()
                        .all(|c| c.is_ascii_alphanumeric() || "-_./:\\ ".contains(c))))
    }

    fn is_github_copilot_checkpoint_hook(hook: &Value) -> bool {
        let mut commands = ["command", "powershell"]
            .iter()
            .filter_map(|field| hook.get(*field));
        hook.get("type").is_none_or(|value| value == "command")
            && ["bash", "exec", "linux", "osx", "windows", "hooks"]
                .iter()
                .all(|field| hook.get(*field).is_none())
            && commands.next().is_some_and(|first| {
                first
                    .as_str()
                    .is_some_and(Self::is_github_copilot_checkpoint_command)
            })
            && commands.all(|cmd| {
                cmd.as_str()
                    .is_some_and(Self::is_github_copilot_checkpoint_command)
            })
    }

    fn hook_event_keys(hooks: &Value) -> impl Iterator<Item = (&'static str, &'static str)> {
        TOOL_EVENTS.into_iter().map(move |(event, legacy)| {
            let hook_counts = |key: &str| {
                hooks[key].as_array().map_or((0, 0), |entries| {
                    let managed = entries
                        .iter()
                        .filter(|hook| Self::is_github_copilot_checkpoint_hook(hook))
                        .count();
                    (managed, entries.len() - managed)
                })
            };
            let (managed, user) = hook_counts(event);
            let (legacy_managed, legacy_user) = hook_counts(legacy);
            let use_legacy = legacy_user > 0 && (user == 0 || (managed == 0 && legacy_managed > 0));
            if use_legacy {
                (legacy, event)
            } else {
                (event, legacy)
            }
        })
    }

    fn require_unique_keys(node: &ast::Value<'_>) -> Result<(), GitAiError> {
        match node {
            ast::Value::Object(object) => {
                let mut keys = HashSet::new();
                for property in &object.properties {
                    if !keys.insert(property.name.as_str()) {
                        return Err(GitAiError::Generic(format!(
                            "Duplicate Copilot hook configuration key {:?}",
                            property.name.as_str()
                        )));
                    }
                    Self::require_unique_keys(&property.value)?;
                }
            }
            ast::Value::Array(array) => {
                for element in &array.elements {
                    Self::require_unique_keys(element)?;
                }
            }
            _ => {}
        }
        Ok(())
    }

    fn parse_hook_file(content: &str) -> Result<Value, GitAiError> {
        if content.trim().is_empty() {
            return Ok(json!({}));
        }
        let config: Value = serde_json::from_str(content)?;
        let root = config.as_object().ok_or_else(|| {
            GitAiError::Generic("Copilot hook configuration must be an object".into())
        })?;
        if let Some(hooks) = root.get("hooks") {
            let hooks = hooks.as_object().ok_or_else(|| {
                GitAiError::Generic("Copilot hooks field must be an object".into())
            })?;
            for event in TOOL_EVENTS
                .into_iter()
                .flat_map(|(event, legacy)| [event, legacy])
            {
                if hooks.get(event).is_some_and(|value| !value.is_array()) {
                    return Err(GitAiError::Generic(format!(
                        "Copilot hooks for {event} must be an array"
                    )));
                }
            }
        }
        let ast = parse_to_ast(content, &Default::default(), &Default::default())
            .map_err(|error| GitAiError::Generic(error.to_string()))?;
        if let Some(node) = ast.value {
            Self::require_unique_keys(&node)?;
        }
        Ok(config)
    }

    fn shell_quote_path(path: &str) -> String {
        if path
            .chars()
            .all(|character| character.is_ascii_alphanumeric() || "-_./:=@".contains(character))
        {
            path.to_string()
        } else {
            format!("'{}'", path.replace('\'', "'\\''"))
        }
    }

    fn checkpoint_hook(binary_path: &Path, checkpoint_command: &str) -> Value {
        let binary_path = normalize_windows_path_for_shell(binary_path);
        let shell_path = Self::shell_quote_path(&binary_path);
        let powershell_path = format!("'{}'", binary_path.replace('\'', "''"));

        json!({
            "type": "command",
            "command": format!("{} {}", shell_path, checkpoint_command),
            "powershell": format!("& {} {}", powershell_path, checkpoint_command),
        })
    }

    fn hook_has_desired_command(hook: &Value, desired_hook: &Value) -> bool {
        ["type", "command", "powershell"]
            .iter()
            .all(|field| hook.get(*field) == desired_hook.get(*field))
    }

    fn merge_checkpoint_hook(existing_hook: &Value, desired_hook: &Value) -> Value {
        let mut updated_hook = existing_hook.clone();
        let Some(updated_hook) = updated_hook.as_object_mut() else {
            return desired_hook.clone();
        };

        for field in ["type", "command", "powershell"] {
            if let Some(value) = desired_hook.get(field) {
                updated_hook.insert(field.to_string(), value.clone());
            }
        }

        Value::Object(updated_hook.clone())
    }
}

impl HookInstaller for GitHubCopilotInstaller {
    fn name(&self) -> &str {
        "GitHub Copilot"
    }

    fn id(&self) -> &str {
        "github-copilot"
    }

    fn process_names(&self) -> Vec<&str> {
        vec!["Code", "code"]
    }

    fn check_hooks(&self, params: &HookInstallerParams) -> Result<HookCheckResult, GitAiError> {
        let resolved_cli = resolve_editor_cli("code");
        let has_cli = resolved_cli.is_some();
        let has_vscode_dotfiles = home_dir().join(".vscode").exists();
        let has_copilot_dotfiles = home_dir().join(".copilot").exists();
        let has_github_dotfiles = home_dir().join(".github").exists();
        let has_settings_targets = Self::settings_targets()
            .iter()
            .any(|path| should_process_settings_target(path));

        if !has_cli
            && !has_vscode_dotfiles
            && !has_copilot_dotfiles
            && !has_github_dotfiles
            && !has_settings_targets
        {
            return Ok(HookCheckResult {
                tool_installed: false,
                hooks_installed: false,
                hooks_up_to_date: false,
            });
        }

        // If we have a CLI, check version.
        if let Some(cli) = &resolved_cli
            && let Ok(version_str) = get_editor_version(cli)
            && let Some(version) = parse_version(&version_str)
            && !version_meets_requirement(version, MIN_CODE_VERSION)
        {
            return Err(GitAiError::Generic(format!(
                "VS Code version {}.{} detected, but minimum version {}.{} is required",
                version.0, version.1, MIN_CODE_VERSION.0, MIN_CODE_VERSION.1
            )));
        }

        let hooks_path = Self::hooks_path();
        let legacy_path = Self::legacy_hooks_path();
        if !hooks_path.exists() && !legacy_path.exists() {
            return Ok(HookCheckResult {
                tool_installed: true,
                hooks_installed: false,
                hooks_up_to_date: false,
            });
        }

        if !hooks_path.exists() && legacy_path.exists() {
            return Ok(HookCheckResult {
                tool_installed: true,
                hooks_installed: true,
                hooks_up_to_date: false,
            });
        }

        let content = fs::read_to_string(&hooks_path)?;
        let existing = Self::parse_hook_file(&content)?;

        let desired_hook =
            Self::checkpoint_hook(&params.binary_path, GITHUB_COPILOT_CHECKPOINT_CMD);
        let managed_hooks = |name: &str| {
            existing["hooks"][name]
                .as_array()
                .into_iter()
                .flatten()
                .filter(|hook| Self::is_github_copilot_checkpoint_hook(hook))
        };

        let hooks_installed = TOOL_EVENTS.iter().any(|(event, legacy)| {
            managed_hooks(event).next().is_some() || managed_hooks(legacy).next().is_some()
        });
        let hooks_up_to_date = existing.get("version").is_some()
            && Self::hook_event_keys(&existing["hooks"]).all(|(target, other)| {
                let mut current = managed_hooks(target);
                current
                    .next()
                    .is_some_and(|hook| Self::hook_has_desired_command(hook, &desired_hook))
                    && current.next().is_none()
                    && managed_hooks(other).next().is_none()
            });

        Ok(HookCheckResult {
            tool_installed: true,
            hooks_installed,
            hooks_up_to_date,
        })
    }

    fn install_hooks(
        &self,
        params: &HookInstallerParams,
        dry_run: bool,
    ) -> Result<Option<String>, GitAiError> {
        let hooks_path = Self::hooks_path();

        if !dry_run && let Some(dir) = hooks_path.parent() {
            fs::create_dir_all(dir)?;
        }

        let existing_content = if hooks_path.exists() {
            fs::read_to_string(&hooks_path)?
        } else {
            String::new()
        };

        let existing = Self::parse_hook_file(&existing_content)?;

        let desired_hook =
            Self::checkpoint_hook(&params.binary_path, GITHUB_COPILOT_CHECKPOINT_CMD);

        let mut merged = existing.clone();
        let mut hooks = merged["hooks"].as_object().cloned().unwrap_or_default();
        for (target, other) in Self::hook_event_keys(&existing["hooks"]) {
            let mut migrated_hook = None;
            if let Some(other_hooks) = hooks.get_mut(other).and_then(Value::as_array_mut) {
                other_hooks.retain(|hook| {
                    if Self::is_github_copilot_checkpoint_hook(hook) {
                        migrated_hook.get_or_insert_with(|| hook.clone());
                        false
                    } else {
                        true
                    }
                });
                if migrated_hook.is_some() && other_hooks.is_empty() {
                    hooks.remove(other);
                }
            }

            let mut current = hooks
                .get(target)
                .and_then(Value::as_array)
                .cloned()
                .unwrap_or_default();
            let mut found = false;
            current.retain_mut(|hook| {
                if !Self::is_github_copilot_checkpoint_hook(hook) {
                    return true;
                }
                if found {
                    return false;
                }
                found = true;
                *hook = Self::merge_checkpoint_hook(hook, &desired_hook);
                true
            });
            if !found {
                current.push(match migrated_hook {
                    Some(mut hook) => {
                        // Native and PascalCase events match different tool names.
                        if let Some(hook) = hook.as_object_mut() {
                            hook.remove("matcher");
                        }
                        Self::merge_checkpoint_hook(&hook, &desired_hook)
                    }
                    None => desired_hook.clone(),
                });
            }
            hooks.insert(target.to_string(), Value::Array(current));
        }
        merged["hooks"] = Value::Object(hooks);
        if merged.get("version").is_none() {
            merged["version"] = json!(1);
        }

        Self::write_hook_update(
            &hooks_path,
            &existing_content,
            (existing != merged).then_some(&merged),
            dry_run,
        )
    }

    fn uninstall_hooks(
        &self,
        _params: &HookInstallerParams,
        dry_run: bool,
    ) -> Result<Option<String>, GitAiError> {
        let hooks_path = Self::hooks_path();

        if !hooks_path.exists() {
            return Self::write_hook_update(&hooks_path, "", None, dry_run);
        }

        let existing_content = fs::read_to_string(&hooks_path)?;
        let mut merged = Self::parse_hook_file(&existing_content)?;

        let mut changed = false;

        for hook_name in TOOL_EVENTS
            .into_iter()
            .flat_map(|(event, legacy)| [event, legacy])
        {
            if let Some(hooks_array) = merged
                .get_mut("hooks")
                .and_then(|hooks| hooks.get_mut(hook_name))
                .and_then(Value::as_array_mut)
            {
                let original_len = hooks_array.len();
                hooks_array.retain(|hook| !Self::is_github_copilot_checkpoint_hook(hook));
                if hooks_array.len() != original_len {
                    changed = true;
                }
            }
        }

        Self::write_hook_update(
            &hooks_path,
            &existing_content,
            changed.then_some(&merged),
            dry_run,
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::mdm::hook_installer::HookInstaller;
    use serial_test::serial;
    use std::path::Path;
    use tempfile::tempdir;

    fn test_binary_path() -> PathBuf {
        PathBuf::from("/tmp/git-ai/bin/git-ai")
    }

    fn with_temp_home<F: FnOnce(&Path)>(f: F) {
        let temp = tempdir().unwrap();
        let home = temp.path().to_path_buf();

        let prev_home = std::env::var_os("HOME");
        let prev_userprofile = std::env::var_os("USERPROFILE");

        // SAFETY: tests are serialized via #[serial], so mutating process env is safe.
        unsafe {
            std::env::set_var("HOME", &home);
            std::env::set_var("USERPROFILE", &home);
        }

        f(&home);

        // SAFETY: tests are serialized via #[serial], so restoring process env is safe.
        unsafe {
            match prev_home {
                Some(v) => std::env::set_var("HOME", v),
                None => std::env::remove_var("HOME"),
            }
            match prev_userprofile {
                Some(v) => std::env::set_var("USERPROFILE", v),
                None => std::env::remove_var("USERPROFILE"),
            }
        }
    }

    #[test]
    fn test_github_copilot_installer_name() {
        let installer = GitHubCopilotInstaller;
        assert_eq!(installer.name(), "GitHub Copilot");
    }

    #[test]
    fn test_github_copilot_installer_id() {
        let installer = GitHubCopilotInstaller;
        assert_eq!(installer.id(), "github-copilot");
    }

    #[test]
    #[serial]
    fn test_install_hooks_creates_expected_file() {
        with_temp_home(|home| {
            let installer = GitHubCopilotInstaller;
            let params = HookInstallerParams {
                binary_path: test_binary_path(),
            };

            let diff = installer.install_hooks(&params, false).unwrap();
            assert!(diff.is_some());

            let hooks_path = home.join(".copilot").join("hooks").join("git-ai.json");
            assert!(hooks_path.exists());

            let content: Value = serde_json::from_str(&fs::read_to_string(&hooks_path).unwrap())
                .expect("valid json");

            let pre = content
                .get("hooks")
                .and_then(|h| h.get("preToolUse"))
                .and_then(|v| v.as_array())
                .unwrap();
            let post = content
                .get("hooks")
                .and_then(|h| h.get("postToolUse"))
                .and_then(|v| v.as_array())
                .unwrap();

            assert_eq!(pre.len(), 1);
            assert_eq!(post.len(), 1);
            assert_eq!(
                pre[0].get("command").and_then(|v| v.as_str()),
                Some("/tmp/git-ai/bin/git-ai checkpoint github-copilot --hook-input stdin")
            );
            assert_eq!(
                pre[0].get("powershell").and_then(|v| v.as_str()),
                Some("& '/tmp/git-ai/bin/git-ai' checkpoint github-copilot --hook-input stdin")
            );
        });
    }

    #[test]
    #[serial]
    fn test_install_hooks_quotes_windows_home_path_with_spaces() {
        with_temp_home(|home| {
            let installer = GitHubCopilotInstaller;
            let params = HookInstallerParams {
                binary_path: PathBuf::from(r"C:\Users\test user\.git-ai\bin\git-ai.exe"),
            };

            installer.install_hooks(&params, false).unwrap();

            let hooks_path = home.join(".copilot").join("hooks").join("git-ai.json");
            let content: Value = serde_json::from_str(&fs::read_to_string(&hooks_path).unwrap())
                .expect("valid json");
            let pre_hook = &content["hooks"]["preToolUse"][0];

            assert_eq!(
                pre_hook.get("command").and_then(|v| v.as_str()),
                Some(
                    "'C:/Users/test user/.git-ai/bin/git-ai.exe' checkpoint github-copilot --hook-input stdin"
                )
            );
            assert_eq!(
                pre_hook.get("powershell").and_then(|v| v.as_str()),
                Some(
                    "& 'C:/Users/test user/.git-ai/bin/git-ai.exe' checkpoint github-copilot --hook-input stdin"
                )
            );
        });
    }

    #[test]
    #[serial]
    fn test_install_hooks_upgrades_existing_windows_command_without_duplicates() {
        with_temp_home(|home| {
            let hooks_path = home.join(".copilot").join("hooks").join("git-ai.json");
            fs::create_dir_all(hooks_path.parent().unwrap()).unwrap();
            let existing = json!({
                "hooks": {
                    "PreToolUse": [
                        {"type": "command", "command": "echo keep-me"},
                        {
                            "type": "command",
                            "matcher": "Edit|Write",
                            "timeoutSec": 15,
                            "command": "C:/Users/test user/.git-ai/bin/git-ai.exe checkpoint github-copilot --hook-input stdin"
                        }
                    ],
                    "PostToolUse": [{
                        "type": "command",
                        "matcher": "Edit|Write",
                        "timeoutSec": 15,
                        "command": "C:/Users/test user/.git-ai/bin/git-ai.exe checkpoint github-copilot --hook-input stdin"
                    }]
                }
            });
            fs::write(
                &hooks_path,
                serde_json::to_string_pretty(&existing).unwrap(),
            )
            .unwrap();

            let installer = GitHubCopilotInstaller;
            let params = HookInstallerParams {
                binary_path: PathBuf::from(r"C:\Users\test user\.git-ai\bin\git-ai.exe"),
            };

            installer.install_hooks(&params, false).unwrap();

            let content: Value = serde_json::from_str(&fs::read_to_string(&hooks_path).unwrap())
                .expect("valid json");
            let legacy_pre = content["hooks"]["PreToolUse"].as_array().unwrap();
            let post = content["hooks"]["postToolUse"].as_array().unwrap();

            assert_eq!(legacy_pre.len(), 2);
            assert_eq!(legacy_pre[0]["command"], "echo keep-me");
            assert_eq!(legacy_pre[1]["matcher"], "Edit|Write");
            assert!(content["hooks"].get("preToolUse").is_none());
            assert_eq!(post.len(), 1);
            assert!(post[0].get("matcher").is_none());
            assert!(content["hooks"].get("PostToolUse").is_none());
            for hook in [&legacy_pre[1], &post[0]] {
                assert_eq!(hook["timeoutSec"], 15);
                assert_eq!(
                    hook["powershell"],
                    "& 'C:/Users/test user/.git-ai/bin/git-ai.exe' checkpoint github-copilot --hook-input stdin"
                );
            }

            let status = installer.check_hooks(&params).unwrap();
            assert!(status.hooks_installed);
            assert!(status.hooks_up_to_date);
        });
    }

    #[test]
    #[serial]
    fn test_check_hooks_recognizes_quoted_windows_hook_as_up_to_date() {
        with_temp_home(|_| {
            let installer = GitHubCopilotInstaller;
            let params = HookInstallerParams {
                binary_path: PathBuf::from(r"C:\Users\test user\.git-ai\bin\git-ai.exe"),
            };

            installer.install_hooks(&params, false).unwrap();

            let status = installer.check_hooks(&params).unwrap();
            assert!(status.hooks_installed);
            assert!(status.hooks_up_to_date);
        });
    }

    #[test]
    #[serial]
    fn test_install_hooks_idempotent() {
        with_temp_home(|_| {
            let installer = GitHubCopilotInstaller;
            let params = HookInstallerParams {
                binary_path: test_binary_path(),
            };

            let first = installer.install_hooks(&params, false).unwrap();
            assert!(first.is_some());

            let second = installer.install_hooks(&params, false).unwrap();
            assert!(second.is_none());
        });
    }

    #[test]
    #[serial]
    fn test_install_hooks_deletes_legacy_hooks_file() {
        with_temp_home(|home| {
            let legacy_path = home.join(".github").join("hooks").join("git-ai.json");
            fs::create_dir_all(legacy_path.parent().unwrap()).unwrap();
            fs::write(&legacy_path, r#"{"hooks":{}}"#).unwrap();
            assert!(legacy_path.exists());

            let installer = GitHubCopilotInstaller;
            let params = HookInstallerParams {
                binary_path: test_binary_path(),
            };

            installer.install_hooks(&params, false).unwrap();

            assert!(!legacy_path.exists());
            let new_path = home.join(".copilot").join("hooks").join("git-ai.json");
            assert!(new_path.exists());
        });
    }

    #[test]
    #[serial]
    fn test_install_hooks_dry_run_does_not_create_files() {
        with_temp_home(|home| {
            let installer = GitHubCopilotInstaller;
            let params = HookInstallerParams {
                binary_path: test_binary_path(),
            };

            let hooks_dir = home.join(".copilot").join("hooks");
            let hooks_path = hooks_dir.join("git-ai.json");
            assert!(!hooks_dir.exists());
            assert!(!hooks_path.exists());

            let diff = installer.install_hooks(&params, true).unwrap();
            assert!(diff.is_some());
            assert!(!hooks_dir.exists());
            assert!(!hooks_path.exists());
        });
    }

    #[test]
    #[serial]
    fn test_install_hooks_preserves_non_object_hooks_field() {
        with_temp_home(|home| {
            let hooks_path = home.join(".copilot").join("hooks").join("git-ai.json");
            fs::create_dir_all(hooks_path.parent().unwrap()).unwrap();
            fs::write(&hooks_path, r#"{"hooks":"invalid","extra":"keep"}"#).unwrap();

            let installer = GitHubCopilotInstaller;
            let params = HookInstallerParams {
                binary_path: test_binary_path(),
            };

            assert!(installer.install_hooks(&params, false).is_err());
            assert_eq!(
                fs::read_to_string(&hooks_path).unwrap(),
                r#"{"hooks":"invalid","extra":"keep"}"#
            );
        });
    }

    #[test]
    #[serial]
    fn test_install_hooks_preserves_non_object_root() {
        with_temp_home(|home| {
            let hooks_path = home.join(".copilot").join("hooks").join("git-ai.json");
            fs::create_dir_all(hooks_path.parent().unwrap()).unwrap();
            fs::write(&hooks_path, "[]").unwrap();

            let installer = GitHubCopilotInstaller;
            let params = HookInstallerParams {
                binary_path: test_binary_path(),
            };

            assert!(installer.install_hooks(&params, false).is_err());
            assert_eq!(fs::read_to_string(&hooks_path).unwrap(), "[]");
        });
    }

    #[test]
    #[serial]
    fn test_check_hooks_partial_pre_tool_use_counts_as_installed() {
        with_temp_home(|home| {
            let hooks_path = home.join(".copilot").join("hooks").join("git-ai.json");
            fs::create_dir_all(hooks_path.parent().unwrap()).unwrap();
            let existing = json!({
                "hooks": {
                    "PreToolUse": [
                        {
                            "type": "command",
                            "command": "/tmp/git-ai/bin/git-ai checkpoint github-copilot --hook-input stdin"
                        }
                    ]
                }
            });
            fs::write(
                &hooks_path,
                serde_json::to_string_pretty(&existing).unwrap(),
            )
            .unwrap();

            let installer = GitHubCopilotInstaller;
            let params = HookInstallerParams {
                binary_path: test_binary_path(),
            };

            let result = installer.check_hooks(&params).unwrap();
            assert!(result.tool_installed);
            assert!(result.hooks_installed);
            assert!(!result.hooks_up_to_date);
        });
    }

    #[test]
    #[serial]
    fn test_check_hooks_partial_post_tool_use_counts_as_installed() {
        with_temp_home(|home| {
            let hooks_path = home.join(".copilot").join("hooks").join("git-ai.json");
            fs::create_dir_all(hooks_path.parent().unwrap()).unwrap();
            let existing = json!({
                "hooks": {
                    "PostToolUse": [
                        {
                            "type": "command",
                            "command": "/tmp/git-ai/bin/git-ai checkpoint github-copilot --hook-input stdin"
                        }
                    ]
                }
            });
            fs::write(
                &hooks_path,
                serde_json::to_string_pretty(&existing).unwrap(),
            )
            .unwrap();

            let installer = GitHubCopilotInstaller;
            let params = HookInstallerParams {
                binary_path: test_binary_path(),
            };

            let result = installer.check_hooks(&params).unwrap();
            assert!(result.tool_installed);
            assert!(result.hooks_installed);
            assert!(!result.hooks_up_to_date);
        });
    }

    #[test]
    #[serial]
    fn test_uninstall_hooks_removes_only_git_ai_entries() {
        with_temp_home(|home| {
            let hooks_path = home.join(".copilot").join("hooks").join("git-ai.json");
            fs::create_dir_all(hooks_path.parent().unwrap()).unwrap();
            let existing = json!({
                "hooks": {
                    "PreToolUse": [
                        {
                            "type": "command",
                            "command": "echo before"
                        },
                        {
                            "type": "command",
                            "command": "/tmp/git-ai/bin/git-ai checkpoint github-copilot --hook-input stdin"
                        }
                    ],
                    "PostToolUse": [
                        {
                            "type": "command",
                            "command": "/tmp/git-ai/bin/git-ai checkpoint github-copilot --hook-input stdin"
                        }
                    ]
                }
            });
            fs::write(
                &hooks_path,
                serde_json::to_string_pretty(&existing).unwrap(),
            )
            .unwrap();

            let installer = GitHubCopilotInstaller;
            let params = HookInstallerParams {
                binary_path: test_binary_path(),
            };
            let diff = installer.uninstall_hooks(&params, false).unwrap();
            assert!(diff.is_some());

            let content: Value = serde_json::from_str(&fs::read_to_string(&hooks_path).unwrap())
                .expect("valid json");
            let pre = content
                .get("hooks")
                .and_then(|h| h.get("PreToolUse"))
                .and_then(|v| v.as_array())
                .unwrap();
            let post = content
                .get("hooks")
                .and_then(|h| h.get("PostToolUse"))
                .and_then(|v| v.as_array())
                .unwrap();

            assert_eq!(pre.len(), 1);
            assert_eq!(
                pre[0].get("command").and_then(|v| v.as_str()),
                Some("echo before")
            );
            assert!(post.is_empty());
        });
    }

    #[test]
    #[serial]
    fn test_uninstall_hooks_deletes_legacy_hooks_file() {
        with_temp_home(|home| {
            let legacy_path = home.join(".github").join("hooks").join("git-ai.json");
            fs::create_dir_all(legacy_path.parent().unwrap()).unwrap();
            fs::write(&legacy_path, r#"{"hooks":{}}"#).unwrap();

            let installer = GitHubCopilotInstaller;
            let params = HookInstallerParams {
                binary_path: test_binary_path(),
            };

            installer.uninstall_hooks(&params, false).unwrap();
            assert!(!legacy_path.exists());
        });
    }

    #[test]
    #[serial]
    fn test_check_hooks_detects_legacy_path_as_installed() {
        with_temp_home(|home| {
            let legacy_path = home.join(".github").join("hooks").join("git-ai.json");
            fs::create_dir_all(legacy_path.parent().unwrap()).unwrap();
            let existing = json!({
                "hooks": {
                    "PreToolUse": [
                        {
                            "type": "command",
                            "command": "/tmp/git-ai/bin/git-ai checkpoint github-copilot --hook-input stdin"
                        }
                    ]
                }
            });
            fs::write(
                &legacy_path,
                serde_json::to_string_pretty(&existing).unwrap(),
            )
            .unwrap();

            let installer = GitHubCopilotInstaller;
            let params = HookInstallerParams {
                binary_path: test_binary_path(),
            };

            let result = installer.check_hooks(&params).unwrap();
            assert!(result.tool_installed);
            assert!(result.hooks_installed);
            assert!(!result.hooks_up_to_date);
        });
    }
}
