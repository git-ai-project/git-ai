use crate::error::GitAiError;
use crate::mdm::hook_installer::{HookCheckResult, HookInstaller, HookInstallerParams};
use crate::mdm::utils::{binary_exists, generate_diff, home_dir, write_atomic};
use std::fs;
use std::path::{Path, PathBuf};

const PI_EXTENSION_CONTENT: &str = include_str!(concat!(
    env!("CARGO_MANIFEST_DIR"),
    "/agent-support/pi/git-ai.ts"
));

pub struct PiInstaller;

impl PiInstaller {
    #[cfg(test)]
    fn extension_path() -> PathBuf {
        home_dir()
            .join(".pi")
            .join("agent")
            .join("extensions")
            .join("git-ai.ts")
    }

    fn generate_extension_content(binary_path: &Path) -> String {
        let path_str = binary_path.display().to_string().replace('\\', "\\\\");
        PI_EXTENSION_CONTENT.replace("__GIT_AI_BINARY_PATH__", &path_str)
    }
}

struct TargetSpec {
    binary: &'static str,
    config_dir: &'static str,
}

const TARGET_SPECS: [TargetSpec; 2] = [
    TargetSpec {
        binary: "pi",
        config_dir: ".pi",
    },
    TargetSpec {
        binary: "omp",
        config_dir: ".omp",
    },
];

impl PiInstaller {
    fn extension_path_in(home: &Path, config_dir: &str) -> PathBuf {
        home.join(config_dir)
            .join("agent")
            .join("extensions")
            .join("git-ai.ts")
    }

    fn target_extension_paths_in(
        home: &Path,
        cwd: &Path,
        has_binary: impl Fn(&str) -> bool,
    ) -> Vec<PathBuf> {
        TARGET_SPECS
            .iter()
            .filter(|spec| {
                has_binary(spec.binary)
                    || home.join(spec.config_dir).is_dir()
                    || cwd.join(spec.config_dir).is_dir()
            })
            .map(|spec| Self::extension_path_in(home, spec.config_dir))
            .collect()
    }

    fn install_extension_at(
        extension_path: &Path,
        new_content: &str,
        dry_run: bool,
    ) -> Result<Option<String>, GitAiError> {
        let is_dangling_symlink = extension_path.is_symlink() && !extension_path.exists();
        let existing_content = if !is_dangling_symlink && extension_path.exists() {
            fs::read_to_string(extension_path)?
        } else {
            String::new()
        };

        if !is_dangling_symlink && existing_content.trim() == new_content.trim() {
            return Ok(None);
        }

        let diff_output = generate_diff(extension_path, &existing_content, new_content);

        if !dry_run {
            if is_dangling_symlink {
                fs::remove_file(extension_path)?;
            }
            write_atomic(extension_path, new_content.as_bytes())?;
        }

        Ok(Some(diff_output))
    }

    fn check_hooks_in(
        home: &Path,
        cwd: &Path,
        params: &HookInstallerParams,
        has_binary: impl Fn(&str) -> bool,
    ) -> Result<HookCheckResult, GitAiError> {
        let targets = Self::target_extension_paths_in(home, cwd, has_binary);
        if targets.is_empty() {
            return Ok(HookCheckResult {
                tool_installed: false,
                hooks_installed: false,
                hooks_up_to_date: false,
            });
        }

        let expected_content = Self::generate_extension_content(&params.binary_path);
        let expected_trimmed = expected_content.trim();
        let mut any_installed = false;
        let mut all_up_to_date = true;

        for extension_path in targets {
            let meta = match fs::symlink_metadata(&extension_path) {
                Ok(meta) => meta,
                Err(_) => {
                    all_up_to_date = false;
                    continue;
                }
            };
            any_installed = true;
            if meta.file_type().is_symlink() && !extension_path.exists() {
                all_up_to_date = false;
                continue;
            }
            let current_content = fs::read_to_string(&extension_path).unwrap_or_default();
            if current_content.trim() != expected_trimmed {
                all_up_to_date = false;
            }
        }

        Ok(HookCheckResult {
            tool_installed: true,
            hooks_installed: any_installed,
            hooks_up_to_date: any_installed && all_up_to_date,
        })
    }

    fn install_hooks_in(
        home: &Path,
        cwd: &Path,
        params: &HookInstallerParams,
        dry_run: bool,
        has_binary: impl Fn(&str) -> bool,
    ) -> Result<Option<String>, GitAiError> {
        let mut targets = Self::target_extension_paths_in(home, cwd, has_binary);
        if targets.is_empty() {
            targets.push(Self::extension_path_in(home, ".pi"));
        }

        let new_content = Self::generate_extension_content(&params.binary_path);
        let mut all_diffs = Vec::new();

        for extension_path in targets {
            if let Some(diff) = Self::install_extension_at(&extension_path, &new_content, dry_run)?
            {
                all_diffs.push(diff);
            }
        }

        if all_diffs.is_empty() {
            Ok(None)
        } else {
            Ok(Some(all_diffs.join("\n")))
        }
    }

    fn uninstall_hooks_in(home: &Path, dry_run: bool) -> Result<Option<String>, GitAiError> {
        let mut removals = Vec::new();

        for spec in TARGET_SPECS {
            let extension_path = Self::extension_path_in(home, spec.config_dir);
            let meta = match fs::symlink_metadata(&extension_path) {
                Ok(meta) => meta,
                Err(err) if err.kind() == std::io::ErrorKind::NotFound => continue,
                Err(err) => return Err(err.into()),
            };
            let existing_content = if meta.file_type().is_symlink() && !extension_path.exists() {
                String::new()
            } else {
                fs::read_to_string(&extension_path)?
            };
            let diff = generate_diff(&extension_path, &existing_content, "");
            removals.push((extension_path, diff));
        }

        if removals.is_empty() {
            return Ok(None);
        }

        if !dry_run {
            for (extension_path, _) in &removals {
                fs::remove_file(extension_path)?;
            }
        }

        let all_diffs: Vec<String> = removals.into_iter().map(|(_, diff)| diff).collect();
        Ok(Some(all_diffs.join("\n")))
    }
}

impl HookInstaller for PiInstaller {
    fn name(&self) -> &str {
        "Pi"
    }

    fn id(&self) -> &str {
        "pi"
    }

    fn process_names(&self) -> Vec<&str> {
        vec!["pi", "omp"]
    }

    fn check_hooks(&self, params: &HookInstallerParams) -> Result<HookCheckResult, GitAiError> {
        Self::check_hooks_in(&home_dir(), Path::new("."), params, binary_exists)
    }

    fn install_hooks(
        &self,
        params: &HookInstallerParams,
        dry_run: bool,
    ) -> Result<Option<String>, GitAiError> {
        Self::install_hooks_in(&home_dir(), Path::new("."), params, dry_run, binary_exists)
    }

    fn uninstall_hooks(
        &self,
        _params: &HookInstallerParams,
        dry_run: bool,
    ) -> Result<Option<String>, GitAiError> {
        Self::uninstall_hooks_in(&home_dir(), dry_run)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn create_test_binary_path() -> PathBuf {
        PathBuf::from("/usr/local/bin/git-ai")
    }

    #[test]
    #[serial_test::serial]
    fn test_pi_extension_output_path() {
        assert_eq!(
            PiInstaller::extension_path(),
            home_dir()
                .join(".pi")
                .join("agent")
                .join("extensions")
                .join("git-ai.ts")
        );
    }

    #[test]
    fn test_pi_extension_content_contains_checkpoint_command() {
        let content = PiInstaller::generate_extension_content(&create_test_binary_path());

        assert!(content.contains("'checkpoint', 'pi', '--hook-input', 'stdin'"));
        assert!(content.contains("--hook-input', 'stdin'"));
        assert!(content.contains("hook_event_name"));
        assert!(content.contains("session_path"));
        assert!(content.contains("tool_name_raw"));
        assert!(content.contains("tool_name"));
        assert!(content.contains("will_edit_filepaths"));
        assert!(content.contains("edited_filepaths"));
        assert!(content.contains(r#"const GIT_AI_BIN = '/usr/local/bin/git-ai'"#));
    }

    #[test]
    fn test_pi_extension_content_contains_tool_normalization_table() {
        let content = PiInstaller::generate_extension_content(&create_test_binary_path());

        assert!(content.contains("type ToolOverridePolicy = {"));
        assert!(content.contains("type OverrideConfig = {"));
        assert!(content.contains("version: 1;"));
        assert!(content.contains("tools: Record<string, ToolOverridePolicy>;"));
        assert!(
            content.contains("const DEFAULT_TOOL_POLICIES: Record<string, ToolOverridePolicy> = {")
        );
        assert!(content.contains("edit: {"));
        assert!(content.contains("canonical: 'edit'"));
        assert!(content.contains("write: {"));
        assert!(content.contains("canonical: 'write'"));
        assert!(content.contains("filepath_fields: ['path']"));
        assert!(content.contains("git-ai.override.json"));
        assert!(content.contains("normalizeToolPolicy"));
        assert!(content.contains("override?.tools ?? {}"));
    }

    fn test_dirs() -> (tempfile::TempDir, PathBuf, PathBuf) {
        let temp_dir = tempfile::TempDir::new().unwrap();
        let home = temp_dir.path().join("home");
        let workdir = temp_dir.path().join("workdir");
        fs::create_dir_all(&home).unwrap();
        fs::create_dir_all(&workdir).unwrap();
        (temp_dir, home, workdir)
    }

    fn test_params() -> HookInstallerParams {
        HookInstallerParams {
            binary_path: create_test_binary_path(),
        }
    }

    #[test]
    fn test_pi_process_names_include_pi_and_omp() {
        assert_eq!(PiInstaller.process_names(), vec!["pi", "omp"]);
    }

    #[test]
    fn test_omp_extension_output_path() {
        let home = Path::new("/tmp/test-home");
        assert_eq!(
            PiInstaller::extension_path_in(home, ".omp"),
            home.join(".omp")
                .join("agent")
                .join("extensions")
                .join("git-ai.ts")
        );
    }

    #[test]
    fn test_neither_pi_nor_omp_detected() {
        let (_tmp, home, workdir) = test_dirs();
        let result =
            PiInstaller::check_hooks_in(&home, &workdir, &test_params(), |_| false).unwrap();
        assert!(!result.tool_installed);
        assert!(!result.hooks_installed);
        assert!(!result.hooks_up_to_date);
    }

    #[test]
    fn test_omp_only_binary_installs_and_uninstalls_omp_extension() {
        let (_tmp, home, workdir) = test_dirs();
        let params = test_params();
        let has_omp = |name: &str| name == "omp";

        let before = PiInstaller::check_hooks_in(&home, &workdir, &params, has_omp).unwrap();
        assert!(before.tool_installed);
        assert!(!before.hooks_installed);
        assert!(!before.hooks_up_to_date);

        let diff = PiInstaller::install_hooks_in(&home, &workdir, &params, false, has_omp).unwrap();
        assert!(diff.is_some());

        let omp_ext = PiInstaller::extension_path_in(&home, ".omp");
        assert!(omp_ext.exists(), "should install OMP extension");
        assert!(
            !home.join(".pi").exists(),
            "should not create ~/.pi on OMP-only setup"
        );

        let after = PiInstaller::check_hooks_in(&home, &workdir, &params, has_omp).unwrap();
        assert!(after.tool_installed);
        assert!(after.hooks_installed);
        assert!(after.hooks_up_to_date);

        assert!(
            PiInstaller::install_hooks_in(&home, &workdir, &params, false, has_omp)
                .unwrap()
                .is_none()
        );

        // Uninstall dry_run reports diff without removing the file.
        let dry_uninstall = PiInstaller::uninstall_hooks_in(&home, true).unwrap();
        assert!(dry_uninstall.is_some());
        assert!(omp_ext.exists(), "dry_run uninstall must keep extension");

        let uninstall_diff = PiInstaller::uninstall_hooks_in(&home, false).unwrap();
        assert!(uninstall_diff.is_some());
        assert!(!omp_ext.exists());
    }

    #[test]
    fn test_omp_only_global_config_dry_run_and_install() {
        let (_tmp, home, workdir) = test_dirs();
        fs::create_dir_all(home.join(".omp")).unwrap();
        let params = test_params();
        let no_bin = |_: &str| false;

        let check = PiInstaller::check_hooks_in(&home, &workdir, &params, no_bin).unwrap();
        assert!(check.tool_installed);
        assert!(!check.hooks_installed);

        let dry_diff =
            PiInstaller::install_hooks_in(&home, &workdir, &params, true, no_bin).unwrap();
        assert!(dry_diff.is_some());
        let omp_ext = PiInstaller::extension_path_in(&home, ".omp");
        assert!(!omp_ext.exists(), "dry_run must not write extension file");
        assert!(
            !omp_ext.parent().unwrap().exists(),
            "dry_run must not create extension directory"
        );

        let real_diff =
            PiInstaller::install_hooks_in(&home, &workdir, &params, false, no_bin).unwrap();
        assert!(real_diff.is_some());
        assert!(omp_ext.exists());
    }

    #[test]
    fn test_omp_local_config_dir_detected() {
        let (_tmp, home, workdir) = test_dirs();
        fs::create_dir_all(workdir.join(".omp")).unwrap();
        let params = test_params();
        let no_bin = |_: &str| false;

        let check = PiInstaller::check_hooks_in(&home, &workdir, &params, no_bin).unwrap();
        assert!(check.tool_installed);
        assert!(!check.hooks_installed);

        PiInstaller::install_hooks_in(&home, &workdir, &params, false, no_bin).unwrap();
        assert!(PiInstaller::extension_path_in(&home, ".omp").exists());
        assert!(!home.join(".pi").exists());
    }

    #[test]
    fn test_pi_only_does_not_create_omp_extension() {
        let (_tmp, home, workdir) = test_dirs();
        let params = test_params();
        let has_pi = |name: &str| name == "pi";

        let diff = PiInstaller::install_hooks_in(&home, &workdir, &params, false, has_pi).unwrap();
        assert!(diff.is_some());
        assert!(PiInstaller::extension_path_in(&home, ".pi").exists());
        assert!(
            !home.join(".omp").exists(),
            "should not create ~/.omp on Pi-only setup"
        );
    }

    #[test]
    fn test_both_pi_and_omp_synced_and_uninstalled() {
        let (_tmp, home, workdir) = test_dirs();
        fs::create_dir_all(home.join(".pi")).unwrap();
        fs::create_dir_all(home.join(".omp")).unwrap();
        let params = test_params();
        let no_bin = |_: &str| false;
        let expected = PiInstaller::generate_extension_content(&params.binary_path);

        let pi_ext = PiInstaller::extension_path_in(&home, ".pi");
        let omp_ext = PiInstaller::extension_path_in(&home, ".omp");
        fs::create_dir_all(pi_ext.parent().unwrap()).unwrap();
        fs::write(&pi_ext, &expected).unwrap();

        // Pi is up to date, OMP is still missing -> installed=true, up_to_date=false.
        let partial = PiInstaller::check_hooks_in(&home, &workdir, &params, no_bin).unwrap();
        assert!(partial.tool_installed);
        assert!(partial.hooks_installed);
        assert!(!partial.hooks_up_to_date);

        let sync_diff = PiInstaller::install_hooks_in(&home, &workdir, &params, false, no_bin)
            .unwrap()
            .unwrap();
        assert!(sync_diff.contains(&omp_ext.display().to_string()));
        assert!(!sync_diff.contains(&pi_ext.display().to_string()));
        assert!(omp_ext.exists());
        assert_eq!(fs::read_to_string(&omp_ext).unwrap(), expected);

        let synced = PiInstaller::check_hooks_in(&home, &workdir, &params, no_bin).unwrap();
        assert!(synced.tool_installed);
        assert!(synced.hooks_installed);
        assert!(synced.hooks_up_to_date);
        assert!(
            PiInstaller::install_hooks_in(&home, &workdir, &params, false, no_bin)
                .unwrap()
                .is_none()
        );

        // Stale OMP extension triggers update.
        fs::write(&omp_ext, "// stale").unwrap();
        let stale = PiInstaller::check_hooks_in(&home, &workdir, &params, no_bin).unwrap();
        assert!(stale.hooks_installed);
        assert!(!stale.hooks_up_to_date);
        assert!(
            PiInstaller::install_hooks_in(&home, &workdir, &params, false, no_bin)
                .unwrap()
                .is_some()
        );
        assert_eq!(fs::read_to_string(&omp_ext).unwrap(), expected);

        // Uninstall removes both Pi and OMP extensions.
        let uninstall_diff = PiInstaller::uninstall_hooks_in(&home, false)
            .unwrap()
            .unwrap();
        assert!(uninstall_diff.contains(&pi_ext.display().to_string()));
        assert!(uninstall_diff.contains(&omp_ext.display().to_string()));
        assert!(!pi_ext.exists());
        assert!(!omp_ext.exists());
        assert!(
            PiInstaller::uninstall_hooks_in(&home, false)
                .unwrap()
                .is_none()
        );
    }

    #[test]
    fn test_regular_config_files_not_detected_as_directories() {
        let (_tmp, home, workdir) = test_dirs();
        fs::write(home.join(".pi"), "not a dir").unwrap();
        fs::write(workdir.join(".omp"), "not a dir").unwrap();
        let params = test_params();
        let no_bin = |_: &str| false;

        let neither = PiInstaller::check_hooks_in(&home, &workdir, &params, no_bin).unwrap();
        assert!(!neither.tool_installed);

        // Even with a regular ~/.pi file present, installing for OMP succeeds.
        fs::create_dir_all(home.join(".omp")).unwrap();
        let omp_check = PiInstaller::check_hooks_in(&home, &workdir, &params, no_bin).unwrap();
        assert!(omp_check.tool_installed);
        assert!(!omp_check.hooks_installed);
        assert!(
            PiInstaller::install_hooks_in(&home, &workdir, &params, false, no_bin)
                .unwrap()
                .is_some()
        );
        assert!(PiInstaller::extension_path_in(&home, ".omp").exists());
    }

    #[cfg(unix)]
    #[test]
    fn test_symlinked_omp_extension_uninstalls_cleanly_and_repairs_dangling() {
        use std::os::unix::fs::symlink;

        let (_tmp, home, workdir) = test_dirs();
        fs::create_dir_all(home.join(".pi")).unwrap();
        fs::create_dir_all(home.join(".omp")).unwrap();
        let params = test_params();
        let no_bin = |_: &str| false;
        let expected = PiInstaller::generate_extension_content(&params.binary_path);

        let pi_ext = PiInstaller::extension_path_in(&home, ".pi");
        let omp_ext = PiInstaller::extension_path_in(&home, ".omp");
        fs::create_dir_all(pi_ext.parent().unwrap()).unwrap();
        fs::create_dir_all(omp_ext.parent().unwrap()).unwrap();
        fs::write(&pi_ext, &expected).unwrap();
        symlink(&pi_ext, &omp_ext).unwrap();

        let dry_diff = PiInstaller::uninstall_hooks_in(&home, true)
            .unwrap()
            .unwrap();
        let real_diff = PiInstaller::uninstall_hooks_in(&home, false)
            .unwrap()
            .unwrap();
        assert_eq!(
            dry_diff, real_diff,
            "dry-run and real uninstall must produce identical diffs"
        );
        assert!(fs::symlink_metadata(&pi_ext).is_err());
        assert!(
            fs::symlink_metadata(&omp_ext).is_err(),
            "uninstall must not leave a dangling symlink at OMP path"
        );

        // A pre-existing dangling symlink to a missing target is flagged outdated and repaired by install.
        symlink(home.join("missing-target.ts"), &omp_ext).unwrap();
        let dangling_check = PiInstaller::check_hooks_in(&home, &workdir, &params, no_bin).unwrap();
        assert!(dangling_check.hooks_installed);
        assert!(!dangling_check.hooks_up_to_date);

        assert!(
            PiInstaller::install_hooks_in(&home, &workdir, &params, false, no_bin)
                .unwrap()
                .is_some()
        );
        assert!(omp_ext.exists());
        assert!(!omp_ext.is_symlink());
        assert_eq!(fs::read_to_string(&omp_ext).unwrap(), expected);
    }
}
