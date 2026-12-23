use crate::error::GitAiError;
use crate::mdm::hook_installer::{
    HookCheckResult, HookInstaller, HookInstallerParams, InstallResult, UninstallResult,
};
use crate::mdm::utils::{
    HermesHomeEnv, binary_exists, find_binary, generate_diff, has_marker_line,
    hermes_home_from_env, hermes_root_dir, read_file_if_exists, write_atomic,
};
use crate::process_timeout::run_command_with_timeout_and_env;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::Duration;

const MANAGED_MARKER: &str = "# git-ai-managed: hermes";
const PLUGIN_NAME: &str = "git-ai";
const PLUGIN_INIT_CONTENT: &str = include_str!(concat!(
    env!("CARGO_MANIFEST_DIR"),
    "/agent-support/hermes/__init__.py"
));
const PLUGIN_MANIFEST_CONTENT: &str = include_str!(concat!(
    env!("CARGO_MANIFEST_DIR"),
    "/agent-support/hermes/plugin.yaml"
));
/// The file that carries the marker. It is written first, so a folder that an
/// interrupted install leaves behind is marked, and the next run repairs it.
const INIT_FILE: &str = "__init__.py";
const MANIFEST_FILE: &str = "plugin.yaml";
/// Files that make a directory under `profiles/` a Hermes profile.
const PROFILE_IDENTITY_FILES: &[&str] = &[
    "config.yaml",
    ".env",
    "SOUL.md",
    "profile.yaml",
    "auth.json",
    "state.db",
];
const DEFAULT_PROFILE: &str = "default";
/// The names that `hermes -p` rejects. Hermes still lists a folder of such a
/// name under `profiles/` as a profile.
const RESERVED_PROFILE_NAMES: &[&str] = &["hermes", "test", "tmp", "root", "sudo"];
/// `hermes plugins enable` saves the entry, then asks the running gateway to
/// reload its plugins. It waits up to 30 seconds for each of two gateways, so a
/// shorter limit reports a failure for a plugin that is enabled.
const HERMES_COMMAND_TIMEOUT: Duration = Duration::from_secs(120);
const HERMES_COMMAND_POLL: Duration = Duration::from_millis(50);

#[derive(Default)]
pub struct HermesInstaller {
    /// Homes whose `plugins.enabled` entry survived the last uninstall, for the
    /// note that `uninstall_extras` prints.
    entry_left_behind: Mutex<Vec<PathBuf>>,
}

/// One Hermes home that the plugin goes into.
struct HermesHome {
    path: PathBuf,
    /// The value of `-p` that `profile_of_home` gives for this home.
    profile: Option<String>,
    /// Whether the home is the default root or a profile of it. Where `profile`
    /// is set, only such homes are reachable with `HERMES_HOME` unset.
    in_default_root: bool,
}

#[derive(Debug, PartialEq)]
enum PluginState {
    /// No `plugins/git-ai` in the home.
    Free,
    /// git-ai wrote `plugins/git-ai`.
    Marked,
    /// Another tool wrote `plugins/git-ai`.
    Foreign,
}

fn is_profile_id(name: &str) -> bool {
    let mut chars = name.chars();
    name.len() <= 64
        && chars
            .next()
            .is_some_and(|c| c.is_ascii_lowercase() || c.is_ascii_digit())
        && chars.all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_' || c == '-')
}

/// Whether `path` is a child of a folder named `profiles`.
fn is_profiles_child(path: &Path) -> bool {
    path.parent()
        .and_then(Path::file_name)
        .is_some_and(|parent| parent == "profiles")
}

/// The name of the profile that `path` is the folder of, where `path` is a
/// child of a `profiles` folder. Hermes reads a dot name as no profile.
fn profile_name(path: &Path) -> Option<&str> {
    let name = path.file_name()?.to_str()?;
    (is_profiles_child(path) && !name.starts_with('.')).then_some(name)
}

/// Whether `path` is the folder of a deleted profile, which has a tombstone
/// `<root>/profiles/.deleted/<name>`. `hermes` refuses to run in such a home,
/// with `-p` and without it.
fn is_tombstoned(path: &Path) -> bool {
    profile_name(path).is_some_and(|name| path.with_file_name(".deleted").join(name).exists())
}

/// Whether `path` is a profile folder that does not exist. `hermes` refuses to
/// run in such a home and asks for the profile to be created first.
fn is_missing_profile(path: &Path) -> bool {
    profile_name(path).is_some() && !path.exists()
}

/// Whether `path`, a directory under `profiles/`, is a named profile by the rule
/// Hermes lists them with: a valid id other than `default`, an identity file,
/// and no tombstone. A reserved name passes here, and `profile_of_home` rules
/// it out for `-p`.
fn is_named_profile(path: &Path) -> bool {
    let Some(name) = path.file_name().and_then(|name| name.to_str()) else {
        return false;
    };
    path.is_dir()
        && name != DEFAULT_PROFILE
        && is_profile_id(name)
        && PROFILE_IDENTITY_FILES.iter().any(|file| {
            let identity = path.join(file);
            identity.is_file() || identity.is_symlink()
        })
        && !is_tombstoned(path)
}

/// The named profiles under `<root>/profiles`.
fn named_profiles(root: &Path) -> Vec<PathBuf> {
    let Ok(entries) = fs::read_dir(root.join("profiles")) else {
        return vec![];
    };
    let mut found: Vec<PathBuf> = entries
        .flatten()
        .map(|entry| entry.path())
        .filter(|path| is_named_profile(path))
        .collect();
    found.sort();
    found
}

fn same_dir(a: &Path, b: &Path) -> bool {
    match (a.canonicalize(), b.canonicalize()) {
        (Ok(a), Ok(b)) => a == b,
        _ => a == b,
    }
}

/// The `-p` value that makes `hermes` act on the home `path`. `hermes -p <name>`
/// goes to `<root>/profiles/<name>` and `hermes -p default` to `<root>`, where
/// `<root>` is the grandparent of a `HERMES_HOME` of the form
/// `<root>/profiles/<name>`, else `HERMES_HOME` itself. So the value is `default`
/// for a home that is no `profiles/` child, and the profile name for a live
/// profile whose name `-p` accepts: a valid id that is not reserved. For any
/// other `profiles/` child, such as `profiles/Work`, `profiles/default` or
/// `profiles/test`, no `-p` reaches the home, and `None` leaves it to
/// `HERMES_HOME`, which Hermes trusts there without `-p`, ahead of its sticky
/// profile.
fn profile_of_home(path: &Path) -> Option<String> {
    if !is_profiles_child(path) {
        return Some(DEFAULT_PROFILE.to_string());
    }
    let name = path.file_name().and_then(|name| name.to_str())?;
    (is_named_profile(path) && !RESERVED_PROFILE_NAMES.contains(&name)).then(|| name.to_string())
}

/// The default home, each named profile, and `$HERMES_HOME` where it is elsewhere.
fn hermes_homes() -> Vec<HermesHome> {
    let root = hermes_root_dir();
    let mut homes = Vec::new();
    if root.is_dir() {
        homes.extend(HermesHome::at(root.clone(), true));
    }
    homes.extend(
        named_profiles(&root)
            .into_iter()
            .filter_map(|path| HermesHome::at(path, true)),
    );
    if let HermesHomeEnv::Usable(path) = hermes_home_from_env()
        && path.is_dir()
        && !homes.iter().any(|home| same_dir(&home.path, &path))
    {
        homes.extend(HermesHome::at(path, false));
    }
    homes
}

/// The homes an install writes: those found, else the one home that `hermes`
/// creates on its first run, where `hermes` is on `PATH`.
fn install_homes() -> Vec<HermesHome> {
    let homes = hermes_homes();
    if !homes.is_empty() || !binary_exists("hermes") {
        return homes;
    }
    match hermes_home_from_env() {
        HermesHomeEnv::Usable(path) => HermesHome::at(path, false),
        HermesHomeEnv::Unset => HermesHome::at(hermes_root_dir(), true),
        HermesHomeEnv::Unusable => None,
    }
    .into_iter()
    .collect()
}

impl HermesHome {
    /// The home at `path`, or `None` where `is_tombstoned` or
    /// `is_missing_profile` holds.
    fn at(path: PathBuf, in_default_root: bool) -> Option<Self> {
        (!is_tombstoned(&path) && !is_missing_profile(&path)).then(|| Self {
            profile: profile_of_home(&path),
            path,
            in_default_root,
        })
    }

    fn plugin_dir(&self) -> PathBuf {
        self.path.join("plugins").join(PLUGIN_NAME)
    }

    fn plugin_state(&self) -> Result<PluginState, GitAiError> {
        let dir = self.plugin_dir();
        if dir.symlink_metadata().is_err() {
            return Ok(PluginState::Free);
        }
        if !dir.is_dir() {
            return Ok(PluginState::Foreign);
        }
        match read_file_if_exists(&dir.join(INIT_FILE), "Hermes plugin")? {
            Some(content) if has_marker_line(&content, MANAGED_MARKER) => Ok(PluginState::Marked),
            _ => Ok(PluginState::Foreign),
        }
    }

    /// The arguments of `hermes` that run `plugins <verb> git-ai`, with `-p` where
    /// it names this home.
    fn hermes_args<'a>(&'a self, verb: &'a str) -> Vec<&'a str> {
        let mut args = Vec::new();
        if let Some(profile) = &self.profile {
            args.extend(["-p", profile.as_str()]);
        }
        args.extend(["plugins", verb, PLUGIN_NAME]);
        args
    }

    /// The command that the user runs by hand where git-ai cannot run it.
    fn manual_command(&self, verb: &str) -> String {
        let args = self.hermes_args(verb).join(" ");
        if self.in_default_root && self.profile.is_some() {
            format!("hermes {args} (run with HERMES_HOME unset)")
        } else {
            format!("HERMES_HOME={} hermes {args}", self.path.display())
        }
    }

    /// Runs `hermes` with `hermes_args` and returns its stdout. `HERMES_HOME`
    /// is set to the home, so the call reaches this home whatever the inherited
    /// `HERMES_HOME` and the sticky profile of Hermes hold. Unix starts `hermes`
    /// by its name, so the PATH search skips a file that is not executable, as
    /// a shell does. Windows starts the path that `find_binary` returns, since
    /// it must find `hermes.cmd` by its extension. A spawn error, a non-zero
    /// exit and a timeout all give `None`.
    fn run_hermes(&self, verb: &str) -> Option<String> {
        let program = if cfg!(windows) {
            find_binary("hermes")?
        } else {
            PathBuf::from("hermes")
        };
        let home = self.path.to_string_lossy();
        let output = run_command_with_timeout_and_env(
            &program.to_string_lossy(),
            &self.hermes_args(verb),
            None,
            HERMES_COMMAND_TIMEOUT,
            HERMES_COMMAND_POLL,
            &[],
            &[("HERMES_HOME", &home)],
        )
        .ok()?;
        (!output.timed_out && output.status == Some(0)).then_some(output.stdout)
    }
}

impl HermesInstaller {
    /// The files of the plugin folder, marker file first.
    fn plugin_files(binary_path: &Path) -> [(&'static str, String); 2] {
        let path_str = binary_path.display().to_string().replace('\\', "\\\\");
        [
            (
                INIT_FILE,
                PLUGIN_INIT_CONTENT.replace("__GIT_AI_BINARY_PATH__", &path_str),
            ),
            (MANIFEST_FILE, PLUGIN_MANIFEST_CONTENT.to_string()),
        ]
    }

    fn plugin_is_current(home: &HermesHome, binary_path: &Path) -> Result<bool, GitAiError> {
        for (file, expected) in Self::plugin_files(binary_path) {
            let current = read_file_if_exists(&home.plugin_dir().join(file), "Hermes plugin")?;
            if current.is_none_or(|current| current.trim() != expected.trim()) {
                return Ok(false);
            }
        }
        Ok(true)
    }

    fn install_plugin_file(
        path: &Path,
        content: &str,
        dry_run: bool,
    ) -> Result<Option<String>, GitAiError> {
        let existing = read_file_if_exists(path, "Hermes plugin")?.unwrap_or_default();
        if existing.trim() == content.trim() {
            return Ok(None);
        }
        let diff = generate_diff(path, &existing, content);
        if !dry_run {
            if let Some(dir) = path.parent() {
                fs::create_dir_all(dir)?;
            }
            write_atomic(path, content.as_bytes())?;
        }
        Ok(Some(diff))
    }

    fn enable(home: &HermesHome) -> InstallResult {
        let path = home.path.display();
        match home.run_hermes("enable") {
            Some(stdout) if stdout.contains("already enabled") => InstallResult {
                changed: false,
                diff: None,
                message: format!("Hermes: git-ai plugin already enabled for {path}"),
            },
            Some(_) => InstallResult {
                changed: true,
                diff: None,
                message: format!("Hermes: enabled the git-ai plugin for {path}"),
            },
            None => InstallResult {
                changed: false,
                diff: None,
                message: format!(
                    "Unable to enable the git-ai plugin for {path}; run manually: {}",
                    home.manual_command("enable")
                ),
            },
        }
    }

    /// The diff that removing the plugin files of `home` makes.
    fn removal_diff(home: &HermesHome) -> Result<String, GitAiError> {
        let mut diffs = Vec::new();
        for file in [INIT_FILE, MANIFEST_FILE] {
            let path = home.plugin_dir().join(file);
            if let Some(content) = read_file_if_exists(&path, "Hermes plugin")? {
                diffs.push(generate_diff(&path, &content, ""));
            }
        }
        Ok(diffs.join("\n"))
    }
}

impl HookInstaller for HermesInstaller {
    fn name(&self) -> &str {
        "Hermes"
    }

    fn id(&self) -> &str {
        "hermes"
    }

    fn process_names(&self) -> Vec<&str> {
        vec!["hermes"]
    }

    fn check_hooks(&self, params: &HookInstallerParams) -> Result<HookCheckResult, GitAiError> {
        let homes = install_homes();
        if !binary_exists("hermes") && homes.is_empty() {
            return Ok(HookCheckResult {
                tool_installed: false,
                hooks_installed: false,
                hooks_up_to_date: false,
            });
        }

        let mut hooks_installed = false;
        let mut hooks_up_to_date = true;
        for home in &homes {
            match home.plugin_state()? {
                PluginState::Foreign => {}
                PluginState::Marked => {
                    hooks_installed = true;
                    hooks_up_to_date &= Self::plugin_is_current(home, &params.binary_path)?;
                }
                PluginState::Free => hooks_up_to_date = false,
            }
        }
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
        let mut diffs = Vec::new();
        let mut foreign = Vec::new();
        for home in install_homes() {
            if home.plugin_state()? == PluginState::Foreign {
                foreign.push(home.plugin_dir().display().to_string());
                continue;
            }
            for (file, content) in Self::plugin_files(&params.binary_path) {
                let path = home.plugin_dir().join(file);
                diffs.extend(Self::install_plugin_file(&path, &content, dry_run)?);
            }
        }

        // The other homes are written first, so one foreign folder blocks
        // only its own home.
        if !foreign.is_empty() {
            return Err(GitAiError::Generic(format!(
                "Refusing to overwrite unmanaged Hermes plugin: {}",
                foreign.join("; ")
            )));
        }
        Ok((!diffs.is_empty()).then(|| diffs.join("\n")))
    }

    fn uninstall_hooks(
        &self,
        _params: &HookInstallerParams,
        dry_run: bool,
    ) -> Result<Option<String>, GitAiError> {
        let mut diffs = Vec::new();
        for home in hermes_homes() {
            if home.plugin_state()? != PluginState::Marked {
                continue;
            }
            diffs.push(Self::removal_diff(&home)?);
            if dry_run {
                continue;
            }
            // `plugins remove` also drops the `plugins.enabled` entry. It deletes
            // the folder itself, so the delete below is for a missing or failed `hermes`.
            let entry_removed = home.run_hermes("remove").is_some();
            let dir = home.plugin_dir();
            if dir.symlink_metadata().is_ok() {
                fs::remove_dir_all(&dir)?;
            }
            if !entry_removed {
                self.entry_left_behind
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .push(home.path);
            }
        }
        Ok((!diffs.is_empty()).then(|| diffs.join("\n")))
    }

    fn install_extras(
        &self,
        _params: &HookInstallerParams,
        dry_run: bool,
    ) -> Result<Vec<InstallResult>, GitAiError> {
        let mut results = Vec::new();
        for home in install_homes() {
            let state = home.plugin_state()?;
            if dry_run {
                if state != PluginState::Foreign {
                    results.push(InstallResult {
                        changed: true,
                        diff: None,
                        message: format!(
                            "Hermes: would enable the git-ai plugin for {}",
                            home.path.display()
                        ),
                    });
                }
            } else if state == PluginState::Marked {
                results.push(Self::enable(&home));
            }
        }
        if results.iter().any(|result| result.changed && !dry_run) {
            results.push(InstallResult {
                changed: true,
                diff: None,
                message: "Hermes: restart the Hermes gateway and open sessions to load the plugin"
                    .to_string(),
            });
        }
        Ok(results)
    }

    fn uninstall_extras(
        &self,
        _params: &HookInstallerParams,
        _dry_run: bool,
    ) -> Result<Vec<UninstallResult>, GitAiError> {
        let homes = std::mem::take(
            &mut *self
                .entry_left_behind
                .lock()
                .unwrap_or_else(|e| e.into_inner()),
        );
        Ok(homes
            .iter()
            .map(|home| UninstallResult {
                changed: true,
                diff: None,
                message: format!(
                    "Hermes: removed {}/plugins/{PLUGIN_NAME}; plugins.enabled in {}/config.yaml still names {PLUGIN_NAME}, which loads nothing now that the folder is gone",
                    home.display(),
                    home.display()
                ),
            })
            .collect())
    }
}
