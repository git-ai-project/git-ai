use crate::error::GitAiError;
use crate::mdm::hook_installer::{HookCheckResult, HookInstaller, HookInstallerParams};
use crate::mdm::utils::{
    antigravity_app_data_dirs_in, binary_exists, clean_path, generate_diff, home_dir, write_atomic,
};
use serde_json::{Value, json};
use std::fs;
use std::path::{Path, PathBuf};

const ANTIGRAVITY_HOOK_KEY: &str = "git-ai";
const ANTIGRAVITY_PRE_TOOL_CMD: &str =
    "checkpoint antigravity --hook-input stdin --hook-event PreToolUse";
const ANTIGRAVITY_POST_TOOL_CMD: &str =
    "checkpoint antigravity --hook-input stdin --hook-event PostToolUse";
const ANTIGRAVITY_CATCH_ALL_MATCHER: &str = "*";
const ANTIGRAVITY_TOOL_EVENTS: [&str; 2] = ["PreToolUse", "PostToolUse"];

pub struct AntigravityInstaller;

impl AntigravityInstaller {
    fn hooks_path_in(home: &Path) -> PathBuf {
        home.join(".gemini").join("config").join("hooks.json")
    }

    fn hooks_path() -> PathBuf {
        Self::hooks_path_in(&home_dir())
    }

    fn is_antigravity_checkpoint_command(cmd: &str) -> bool {
        const SUFFIXES: &[&str] = &[
            " checkpoint antigravity --hook-input stdin --hook-event PreToolUse",
            " checkpoint antigravity --hook-input stdin --hook-event PostToolUse",
            " checkpoint antigravity --hook-input stdin",
        ];
        let trimmed = cmd.trim();
        let Some(exe) = SUFFIXES.iter().find_map(|s| trimmed.strip_suffix(s)) else {
            return false;
        };
        let exe = exe.trim_end();
        let unquoted = if let Some(inner) = exe.strip_prefix('"').and_then(|s| s.strip_suffix('"'))
        {
            if inner.contains('"') {
                return false;
            }
            inner
        } else if let Some(inner) = exe.strip_prefix('\'').and_then(|s| s.strip_suffix('\'')) {
            if inner.replace("'\\''", "").contains('\'') {
                return false;
            }
            inner
        } else {
            if exe
                .chars()
                .any(|c| c.is_whitespace() || matches!(c, ';' | '|' | '&' | '=' | '"' | '\''))
            {
                return false;
            }
            exe
        };
        let exe_name = unquoted.rsplit(['/', '\\']).next().unwrap_or(unquoted);
        exe_name.eq_ignore_ascii_case("git-ai") || exe_name.eq_ignore_ascii_case("git-ai.exe")
    }

    fn quote_executable(raw: &str, windows: bool) -> String {
        if windows {
            if raw
                .chars()
                .any(|c| c.is_whitespace() || matches!(c, ';' | '|' | '&' | '=' | '\''))
            {
                format!("\"{}\"", raw)
            } else {
                raw.to_string()
            }
        } else if raw
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'/' | b'.' | b'_' | b'-'))
        {
            raw.to_string()
        } else {
            format!("'{}'", raw.replace('\'', "'\\''"))
        }
    }

    fn format_command(binary_path: &Path, event: &str) -> String {
        let cleaned = clean_path(binary_path.to_path_buf());
        let exe = Self::quote_executable(&cleaned.to_string_lossy(), cfg!(windows));
        let suffix = if event == "PreToolUse" {
            ANTIGRAVITY_PRE_TOOL_CMD
        } else {
            ANTIGRAVITY_POST_TOOL_CMD
        };
        format!("{} {}", exe, suffix)
    }

    fn parse_hooks_json(content: &str) -> Result<Value, GitAiError> {
        let content = content.strip_prefix('\u{feff}').unwrap_or(content);
        if content.trim().is_empty() {
            return Ok(json!({}));
        }
        Ok(serde_json::from_str(content)?)
    }

    fn is_catch_all_block(block: &Value) -> bool {
        block
            .get("matcher")
            .and_then(|m| m.as_str())
            .is_some_and(|m| m == ANTIGRAVITY_CATCH_ALL_MATCHER)
    }

    fn has_antigravity_app_installed() -> bool {
        #[cfg(target_os = "macos")]
        {
            const APP_BUNDLES: &[&str] = &["Antigravity.app", "Antigravity IDE.app"];
            let user_apps = home_dir().join("Applications");
            for bundle in APP_BUNDLES {
                if Path::new("/Applications").join(bundle).exists()
                    || user_apps.join(bundle).exists()
                {
                    return true;
                }
            }
        }
        false
    }

    fn hook_status(existing: &Value, binary_path: &Path) -> (bool, bool) {
        let Some(git_ai_spec) = existing
            .get(ANTIGRAVITY_HOOK_KEY)
            .and_then(|v| v.as_object())
        else {
            return (false, false);
        };

        let mut any_installed = false;
        let mut all_up_to_date = true;

        for event in ANTIGRAVITY_TOOL_EVENTS {
            let desired_cmd = Self::format_command(binary_path, event);
            let mut total = 0usize;
            let mut matching_catch_all = 0usize;

            if let Some(blocks) = git_ai_spec.get(event).and_then(|v| v.as_array()) {
                for block in blocks {
                    let is_catch_all = Self::is_catch_all_block(block);
                    let Some(hooks) = block.get("hooks").and_then(|h| h.as_array()) else {
                        continue;
                    };
                    for hook in hooks {
                        if let Some(cmd) = hook.get("command").and_then(|c| c.as_str())
                            && Self::is_antigravity_checkpoint_command(cmd)
                        {
                            total += 1;
                            if is_catch_all && cmd == desired_cmd {
                                matching_catch_all += 1;
                            }
                        }
                    }
                }
            }

            if total > 0 {
                any_installed = true;
            }
            if total != 1 || matching_catch_all != 1 {
                all_up_to_date = false;
            }
        }

        (any_installed, all_up_to_date)
    }

    fn install_hooks_at(
        hooks_path: &Path,
        params: &HookInstallerParams,
        dry_run: bool,
    ) -> Result<Option<String>, GitAiError> {
        let existing_content = if hooks_path.exists() {
            fs::read_to_string(hooks_path)?
        } else {
            String::new()
        };

        let existing = Self::parse_hooks_json(&existing_content)?;

        if Self::hook_status(&existing, &params.binary_path).1 {
            return Ok(None);
        }

        let mut merged = existing.clone();
        let Some(root) = merged.as_object_mut() else {
            return Err(GitAiError::Generic(format!(
                "Antigravity hooks file {} must contain a JSON object",
                hooks_path.display()
            )));
        };
        if !root
            .get(ANTIGRAVITY_HOOK_KEY)
            .is_some_and(|v| v.is_object())
        {
            root.insert(ANTIGRAVITY_HOOK_KEY.to_string(), json!({}));
        }
        let git_ai_spec = root
            .get_mut(ANTIGRAVITY_HOOK_KEY)
            .and_then(|v| v.as_object_mut())
            .expect("git-ai hook entry is an object");

        for event in ANTIGRAVITY_TOOL_EVENTS {
            let desired_cmd = Self::format_command(&params.binary_path, event);
            let mut blocks = git_ai_spec
                .get(event)
                .and_then(|v| v.as_array())
                .cloned()
                .unwrap_or_default();

            // Strip managed hooks from non-catch-all and duplicate catch-all blocks,
            // dropping only blocks we emptied.
            let mut seen_catch_all = false;
            let mut emptied = vec![false; blocks.len()];
            for (idx, block) in blocks.iter_mut().enumerate() {
                if Self::is_catch_all_block(block) && !seen_catch_all {
                    seen_catch_all = true;
                    continue;
                }
                if let Some(hooks) = block.get_mut("hooks").and_then(|h| h.as_array_mut()) {
                    let before = hooks.len();
                    hooks.retain(|hook| {
                        hook.get("command")
                            .and_then(|c| c.as_str())
                            .is_none_or(|cmd| !Self::is_antigravity_checkpoint_command(cmd))
                    });
                    if hooks.is_empty() && before > 0 {
                        emptied[idx] = true;
                    }
                }
            }
            let mut idx = 0;
            blocks.retain(|_| {
                let remove = emptied[idx];
                idx += 1;
                !remove
            });

            // Find or create the "*" catch-all block.
            let catch_all_idx = blocks
                .iter()
                .position(Self::is_catch_all_block)
                .unwrap_or_else(|| {
                    blocks.push(json!({
                        "matcher": ANTIGRAVITY_CATCH_ALL_MATCHER,
                        "hooks": []
                    }));
                    blocks.len() - 1
                });

            let mut hooks = blocks[catch_all_idx]
                .get("hooks")
                .and_then(|h| h.as_array())
                .cloned()
                .unwrap_or_default();

            let mut updated = false;
            hooks.retain_mut(|hook| {
                let is_managed = hook
                    .get("command")
                    .and_then(|c| c.as_str())
                    .is_some_and(Self::is_antigravity_checkpoint_command);
                if !is_managed {
                    return true;
                }
                if !updated {
                    if let Some(obj) = hook.as_object_mut() {
                        obj.insert("type".to_string(), json!("command"));
                        obj.insert("command".to_string(), json!(desired_cmd));
                    } else {
                        *hook = json!({"type": "command", "command": desired_cmd});
                    }
                    updated = true;
                    true
                } else {
                    false
                }
            });
            if !updated {
                hooks.push(json!({"type": "command", "command": desired_cmd}));
            }

            if let Some(block_obj) = blocks[catch_all_idx].as_object_mut() {
                block_obj.insert("hooks".to_string(), Value::Array(hooks));
            }
            git_ai_spec.insert(event.to_string(), Value::Array(blocks));
        }

        if merged == existing {
            return Ok(None);
        }

        let new_content = serde_json::to_string_pretty(&merged)?;
        let diff_output = generate_diff(hooks_path, &existing_content, &new_content);
        if !dry_run {
            write_atomic(hooks_path, new_content.as_bytes())?;
        }
        Ok(Some(diff_output))
    }

    fn uninstall_hooks_at(hooks_path: &Path, dry_run: bool) -> Result<Option<String>, GitAiError> {
        if !hooks_path.exists() {
            return Ok(None);
        }

        let existing_content = fs::read_to_string(hooks_path)?;
        let existing = Self::parse_hooks_json(&existing_content)?;
        if existing.as_object().is_none_or(|m| m.is_empty()) {
            return Ok(None);
        }
        let mut merged = existing.clone();
        let Some(root) = merged.as_object_mut() else {
            return Ok(None);
        };
        let Some(spec_obj) = root
            .get_mut(ANTIGRAVITY_HOOK_KEY)
            .and_then(|v| v.as_object_mut())
        else {
            return Ok(None);
        };

        let mut changed = false;
        let mut emptied_events = Vec::new();
        for event in ANTIGRAVITY_TOOL_EVENTS {
            let Some(blocks) = spec_obj.get_mut(event).and_then(|v| v.as_array_mut()) else {
                continue;
            };
            let mut emptied = vec![false; blocks.len()];
            for (idx, block) in blocks.iter_mut().enumerate() {
                if let Some(hooks) = block.get_mut("hooks").and_then(|h| h.as_array_mut()) {
                    let before = hooks.len();
                    hooks.retain(|hook| {
                        hook.get("command")
                            .and_then(|c| c.as_str())
                            .is_none_or(|cmd| !Self::is_antigravity_checkpoint_command(cmd))
                    });
                    if hooks.len() != before {
                        changed = true;
                        if hooks.is_empty() {
                            emptied[idx] = true;
                        }
                    }
                }
            }
            let mut idx = 0;
            blocks.retain(|_| {
                let remove = emptied[idx];
                idx += 1;
                !remove
            });
            if blocks.is_empty() && emptied.iter().any(|&e| e) {
                emptied_events.push(event);
            }
        }
        for event in emptied_events {
            spec_obj.remove(event);
        }

        if !changed {
            return Ok(None);
        }

        if spec_obj.is_empty() {
            root.remove(ANTIGRAVITY_HOOK_KEY);
        }

        let new_content = serde_json::to_string_pretty(&merged)?;
        let diff_output = generate_diff(hooks_path, &existing_content, &new_content);
        if !dry_run {
            write_atomic(hooks_path, new_content.as_bytes())?;
        }
        Ok(Some(diff_output))
    }

    fn check_hooks_in(
        home: &Path,
        has_binary_or_app: bool,
        params: &HookInstallerParams,
    ) -> Result<HookCheckResult, GitAiError> {
        let has_app_data = antigravity_app_data_dirs_in(home)
            .iter()
            .any(|dir| dir.exists());
        let tool_present = has_binary_or_app || has_app_data;
        let hooks_path = Self::hooks_path_in(home);

        if !hooks_path.exists() {
            return Ok(HookCheckResult {
                tool_installed: tool_present,
                hooks_installed: false,
                hooks_up_to_date: false,
            });
        }

        let (hooks_installed, hooks_up_to_date) = if tool_present {
            let content = fs::read_to_string(&hooks_path)?;
            let existing = Self::parse_hooks_json(&content)?;
            Self::hook_status(&existing, &params.binary_path)
        } else if let Ok(content) = fs::read_to_string(&hooks_path)
            && let Ok(existing) = Self::parse_hooks_json(&content)
        {
            Self::hook_status(&existing, &params.binary_path)
        } else {
            (false, false)
        };

        Ok(HookCheckResult {
            tool_installed: tool_present || hooks_installed,
            hooks_installed,
            hooks_up_to_date,
        })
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
        vec!["agy", "agy-ide", "Antigravity", "antigravity"]
    }

    fn check_hooks(&self, params: &HookInstallerParams) -> Result<HookCheckResult, GitAiError> {
        let has_binary_or_app = binary_exists("agy")
            || binary_exists("agy-ide")
            || binary_exists("antigravity")
            || Self::has_antigravity_app_installed();
        Self::check_hooks_in(&home_dir(), has_binary_or_app, params)
    }

    fn install_hooks(
        &self,
        params: &HookInstallerParams,
        dry_run: bool,
    ) -> Result<Option<String>, GitAiError> {
        Self::install_hooks_at(&Self::hooks_path(), params, dry_run)
    }

    fn uninstall_hooks(
        &self,
        _params: &HookInstallerParams,
        dry_run: bool,
    ) -> Result<Option<String>, GitAiError> {
        Self::uninstall_hooks_at(&Self::hooks_path(), dry_run)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::mdm::agents::get_all_installers;
    use serde_json::Value;
    use std::fs;
    use std::path::PathBuf;
    use tempfile::TempDir;

    fn params() -> HookInstallerParams {
        HookInstallerParams {
            binary_path: PathBuf::from("/usr/local/bin/git-ai"),
        }
    }

    #[test]
    fn test_antigravity_installer_detect_install_and_uninstall() {
        assert!(get_all_installers().iter().any(|i| i.id() == "antigravity"));

        let temp_home = TempDir::new().unwrap();
        let hooks_path = AntigravityInstaller::hooks_path_in(temp_home.path());

        let check =
            AntigravityInstaller::check_hooks_in(temp_home.path(), false, &params()).unwrap();
        assert!(!check.tool_installed && !check.hooks_installed);

        // Unrelated shared hooks.json alone must not report Antigravity as installed.
        fs::create_dir_all(hooks_path.parent().unwrap()).unwrap();
        fs::write(&hooks_path, r#"{"other-tool":{}}"#).unwrap();
        let check =
            AntigravityInstaller::check_hooks_in(temp_home.path(), false, &params()).unwrap();
        assert!(!check.tool_installed && !check.hooks_installed);
        fs::remove_file(&hooks_path).unwrap();

        fs::create_dir_all(temp_home.path().join(".gemini").join("antigravity-cli")).unwrap();
        let check =
            AntigravityInstaller::check_hooks_in(temp_home.path(), false, &params()).unwrap();
        assert!(check.tool_installed && !check.hooks_installed);

        // Dry run does not write file
        assert!(
            AntigravityInstaller::install_hooks_at(&hooks_path, &params(), true)
                .unwrap()
                .is_some()
        );
        assert!(!hooks_path.exists());

        // Fresh install writes PreToolUse and PostToolUse under "git-ai"
        assert!(
            AntigravityInstaller::install_hooks_at(&hooks_path, &params(), false)
                .unwrap()
                .is_some()
        );
        let parsed: Value =
            serde_json::from_str(&fs::read_to_string(&hooks_path).unwrap()).unwrap();
        for event in ANTIGRAVITY_TOOL_EVENTS {
            let expected = AntigravityInstaller::format_command(&params().binary_path, event);
            assert_eq!(parsed["git-ai"][event][0]["matcher"], "*");
            assert_eq!(parsed["git-ai"][event][0]["hooks"][0]["command"], expected);
        }

        // Idempotent second install returns None
        assert!(
            AntigravityInstaller::install_hooks_at(&hooks_path, &params(), false)
                .unwrap()
                .is_none()
        );
        let check =
            AntigravityInstaller::check_hooks_in(temp_home.path(), false, &params()).unwrap();
        assert!(check.hooks_installed && check.hooks_up_to_date);

        // Removing Antigravity app data while managed hooks remain still reports installed
        // so `git-ai uninstall` cleans up leftover hooks, and reports false once removed.
        fs::remove_dir_all(temp_home.path().join(".gemini").join("antigravity-cli")).unwrap();
        let leftover =
            AntigravityInstaller::check_hooks_in(temp_home.path(), false, &params()).unwrap();
        assert!(leftover.tool_installed && leftover.hooks_installed && leftover.hooks_up_to_date);

        // Uninstall removes empty "git-ai" group cleanly
        assert!(
            AntigravityInstaller::uninstall_hooks_at(&hooks_path, false)
                .unwrap()
                .is_some()
        );
        let after: Value = serde_json::from_str(&fs::read_to_string(&hooks_path).unwrap()).unwrap();
        assert!(after.get("git-ai").is_none());
        let check =
            AntigravityInstaller::check_hooks_in(temp_home.path(), false, &params()).unwrap();
        assert!(!check.tool_installed && !check.hooks_installed);
    }

    #[test]
    fn test_antigravity_installer_preserves_user_groups_and_spaced_paths() {
        let temp_home = TempDir::new().unwrap();
        let hooks_path = AntigravityInstaller::hooks_path_in(temp_home.path());
        fs::create_dir_all(hooks_path.parent().unwrap()).unwrap();

        let initial = json!({
            "custom-runner": {
                "PostToolUse": [{
                    "matcher": "run_command",
                    "hooks": [{"type": "command", "command": "./scripts/lint.sh"}]
                }]
            },
            "git-ai": {
                "enabled": false,
                "PreToolUse": [
                    {
                        "matcher": "*",
                        "hooks": [
                            {"type": "command", "command": "./scripts/user-audit.sh --label \"git-ai checkpoint antigravity\""},
                            {"type": "command", "command": "/old/git-ai checkpoint antigravity --hook-input stdin", "timeout": 25}
                        ]
                    },
                    {
                        "matcher": "*",
                        "hooks": [
                            {"type": "command", "command": "/older/git-ai checkpoint antigravity --hook-input stdin"}
                        ]
                    }
                ]
            }
        });
        fs::write(
            &hooks_path,
            format!(
                "\u{feff}{}",
                serde_json::to_string_pretty(&initial).unwrap()
            ),
        )
        .unwrap();

        let spaced_params = HookInstallerParams {
            binary_path: PathBuf::from(r"C:\Program Files\git-ai\git-ai.exe"),
        };
        assert!(
            AntigravityInstaller::install_hooks_at(&hooks_path, &spaced_params, false)
                .unwrap()
                .is_some()
        );
        let after_install: Value =
            serde_json::from_str(&fs::read_to_string(&hooks_path).unwrap()).unwrap();
        assert_eq!(after_install["custom-runner"], initial["custom-runner"]);
        assert_eq!(after_install["git-ai"]["enabled"], false);
        assert_eq!(
            after_install["git-ai"]["PreToolUse"][0]["hooks"][0]["command"],
            "./scripts/user-audit.sh --label \"git-ai checkpoint antigravity\""
        );
        assert_eq!(
            after_install["git-ai"]["PreToolUse"]
                .as_array()
                .unwrap()
                .len(),
            1
        );
        assert_eq!(
            after_install["git-ai"]["PreToolUse"][0]["hooks"][1]["timeout"],
            25
        );
        // Second install with special Windows path is idempotent (no duplicates).
        assert!(
            AntigravityInstaller::install_hooks_at(&hooks_path, &spaced_params, false)
                .unwrap()
                .is_none()
        );
        for win_path in [
            r"C:\Program Files\git-ai\git-ai.exe",
            r"C:\Users\O'Brien\git-ai.exe",
            r"C:\Tools=Dev\git-ai.exe",
            r"C:\R&D\git-ai.exe",
        ] {
            let cmd = format!(
                "{} {}",
                AntigravityInstaller::quote_executable(win_path, true),
                ANTIGRAVITY_POST_TOOL_CMD
            );
            assert!(
                AntigravityInstaller::is_antigravity_checkpoint_command(&cmd),
                "Windows command must round-trip: {cmd}"
            );
        }
        assert!(!AntigravityInstaller::is_antigravity_checkpoint_command(
            "./scripts/audit.sh && git-ai checkpoint antigravity --hook-input stdin"
        ));
        let unix_quoted = format!(
            "{} {}",
            AntigravityInstaller::quote_executable("/opt/O'Brien/git-ai", false),
            ANTIGRAVITY_PRE_TOOL_CMD
        );
        assert!(AntigravityInstaller::is_antigravity_checkpoint_command(
            &unix_quoted
        ));
        assert_eq!(
            unix_quoted,
            "'/opt/O'\\''Brien/git-ai' checkpoint antigravity --hook-input stdin --hook-event PreToolUse"
        );
        #[cfg(unix)]
        assert!(
            std::process::Command::new("sh")
                .args(["-n", "-c", &unix_quoted])
                .status()
                .unwrap()
                .success()
        );

        assert!(
            AntigravityInstaller::uninstall_hooks_at(&hooks_path, false)
                .unwrap()
                .is_some()
        );
        let after_uninstall: Value =
            serde_json::from_str(&fs::read_to_string(&hooks_path).unwrap()).unwrap();
        assert_eq!(after_uninstall["custom-runner"], initial["custom-runner"]);
        assert_eq!(after_uninstall["git-ai"]["enabled"], false);
        assert_eq!(
            after_uninstall["git-ai"]["PreToolUse"][0]["hooks"]
                .as_array()
                .unwrap()
                .len(),
            1
        );
        assert!(after_uninstall["git-ai"].get("PostToolUse").is_none());
    }
}
