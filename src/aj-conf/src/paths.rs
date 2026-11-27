//! Filesystem path helpers: `$HOME` resolution, the `~/.aj/` directory
//! resolvers, git-root discovery, and display abbreviation.

use std::env;
use std::fs;
use std::path::{Path, PathBuf};

use crate::schema::{Config, ConfigError};

/// The user's home directory from `$HOME`, or `None` when it is unset.
///
/// The single place `$HOME` is read. Each caller adapts the
/// `None` case to its own policy: [`Config::get_config_dir`] turns it
/// into [`ConfigError::HomeNotFound`], path display falls back to the
/// unabbreviated path, and instruction/skill discovery skips the
/// user-level lookup.
pub fn home_dir() -> Option<PathBuf> {
    env::var("HOME").ok().map(PathBuf::from)
}

/// The directory that holds AJ's own user state: config, credentials, the
/// session database, the model catalog, themes and user skills. It is
/// `$AJ_HOME` when that is set and not empty, and `~/.aj` otherwise. `None`
/// when neither is known.
///
/// Every user-level `.aj` path derives from here, so one variable moves the
/// whole state: a second AJ beside the first, or a test's own directory. The
/// shared `~/.agents` and `~/.claude` directories are not AJ's and stay under
/// the home directory.
pub fn aj_home() -> Option<PathBuf> {
    aj_home_under(home_dir().as_deref())
}

/// [`aj_home`] for an explicit home directory.
pub fn aj_home_under(home: Option<&Path>) -> Option<PathBuf> {
    aj_home_from(env::var_os("AJ_HOME"), home)
}

fn aj_home_from(aj_home: Option<std::ffi::OsString>, home: Option<&Path>) -> Option<PathBuf> {
    match aj_home.filter(|value| !value.is_empty()) {
        Some(value) => Some(PathBuf::from(value)),
        None => home.map(|home| home.join(".aj")),
    }
}

pub(crate) fn find_git_root(start_path: &Path) -> Option<PathBuf> {
    let mut current = start_path;

    loop {
        let git_dir = current.join(".git");
        if git_dir.exists() {
            return Some(current.to_path_buf());
        }

        match current.parent() {
            Some(parent) => current = parent,
            None => return None,
        }
    }
}

/// Directories from `working_directory` up to `git_root` (inclusive), most
/// specific first. Just the working directory when there is no git root.
/// `git_root` normally comes from [`find_git_root`] and is therefore an
/// ancestor of the working directory; one that isn't degrades to the
/// working directory only.
pub(crate) fn project_dirs_upward(
    working_directory: &Path,
    git_root: Option<&Path>,
) -> Vec<PathBuf> {
    let mut dirs = vec![working_directory.to_path_buf()];
    let Some(git_root) = git_root else {
        return dirs;
    };
    if !working_directory.starts_with(git_root) {
        return dirs;
    }
    let mut current = working_directory;
    while current != git_root {
        match current.parent() {
            Some(parent) => {
                dirs.push(parent.to_path_buf());
                current = parent;
            }
            None => break,
        }
    }
    dirs
}

/// Render `path` for display. If it lives under `$HOME`, abbreviate the home
/// prefix to `~`.
pub fn display_path(path: &Path) -> String {
    display_path_with_home(path, home_dir().as_deref())
}

/// [`display_path`] against a given home, for a caller that knows one and for
/// tests that must not read the environment.
///
/// A relative home abbreviates nothing: an empty `$HOME` is a prefix of every
/// path, and `~//etc/hosts` names a directory nobody has.
pub fn display_path_with_home(path: &Path, home: Option<&Path>) -> String {
    if let Some(home) = home
        && home.is_absolute()
        && let Ok(rel) = path.strip_prefix(home)
    {
        if rel.as_os_str().is_empty() {
            // The home directory itself, where `~/` would trail a separator
            // over nothing.
            return "~".to_string();
        }
        return format!("~/{}", rel.display());
    }
    path.display().to_string()
}

/// Convert a path to a directory name by taking components after the home
/// directory and joining them with dashes. For example, /Users/user/Dev/project
/// becomes "Dev-project".
///
/// NOTE: the mapping is lossy and not collision-free. Dash-joining drops the
/// distinction between a separator and a literal dash, so `~/Dev/project` and
/// `~/Dev-project` both yield `Dev-project`, and a path outside `$HOME` falls
/// back to its last component, so `/opt/foo` and `/srv/foo` both yield `foo`.
/// Two projects that collide here share one [`Config::get_sessions_dir_path`]
/// directory and interleave their sessions. Rare in practice and tolerated
/// rather than guarded.
fn path_to_dir_name(path: &Path) -> String {
    if let Some(home_path) = home_dir() {
        // Try to get the relative path from home.
        if let Ok(relative_path) = path.strip_prefix(&home_path) {
            return relative_path
                .components()
                .filter_map(|comp| {
                    if let std::path::Component::Normal(os_str) = comp {
                        os_str.to_str()
                    } else {
                        None
                    }
                })
                .collect::<Vec<_>>()
                .join("-");
        }
    }

    // Fallback: use the last component of the path.
    path.file_name()
        .and_then(|name| name.to_str())
        .unwrap_or("unknown")
        .to_string()
}

impl Config {
    /// Returns the path to the [`aj_home`] directory, creating it if
    /// necessary.
    pub fn get_config_dir() -> Result<PathBuf, ConfigError> {
        let aj_dir = aj_home().ok_or(ConfigError::HomeNotFound)?;

        if !aj_dir.exists() {
            fs::create_dir_all(&aj_dir)?;
        }

        Ok(aj_dir)
    }

    /// Path to `~/.aj/config.toml`. Creates the `~/.aj` directory if
    /// it doesn't exist (via [`Self::get_config_dir`]) but does not
    /// create the file itself.
    pub fn config_file_path() -> Result<PathBuf, ConfigError> {
        Ok(Self::get_config_dir()?.join("config.toml"))
    }

    /// Path to the per-project config file `<git-root>/.aj/config.toml`
    /// for the current working directory, or `None` when not inside a
    /// git repository.
    ///
    /// The project layer is anchored at the git root (like the
    /// per-project sessions bucket and skill discovery), so every
    /// working directory within a repo sees the same project config.
    /// Unlike [`Self::config_file_path`] this neither creates the `.aj`
    /// directory nor the file. The writer creates the directory on the
    /// first persist (the config lock's parent-dir bootstrap).
    pub fn project_config_file_path() -> Option<PathBuf> {
        let working_directory = env::current_dir().ok()?;
        let git_root = find_git_root(&working_directory)?;
        Some(git_root.join(".aj").join("config.toml"))
    }

    /// Path to `~/.aj/.env` without creating the config directory. Startup
    /// probes this before command validation, so a refused invocation must not
    /// leave configuration state behind merely by looking for secrets.
    pub fn get_dotenv_file_path() -> Result<PathBuf, ConfigError> {
        Ok(aj_home().ok_or(ConfigError::HomeNotFound)?.join(".env"))
    }

    /// The credentials file, `auth.json` in [`aj_home`]. Resolving it creates
    /// no directories or files.
    pub fn auth_file_path() -> Result<PathBuf, ConfigError> {
        Ok(aj_home()
            .ok_or(ConfigError::HomeNotFound)?
            .join("auth.json"))
    }

    /// Global session database path. Resolving it creates no directories or files.
    pub fn session_database_path() -> Result<PathBuf, ConfigError> {
        Ok(aj_home()
            .ok_or(ConfigError::HomeNotFound)?
            .join("sessions.sqlite3"))
    }

    /// Where background tasks write their output and exit files,
    /// `~/.aj/tasks`. Resolving it creates no directories or files.
    ///
    /// A background task can outlive the process that started it, and a
    /// later process finds it by these files, so they are kept out of the
    /// temp directory, which the system cleans.
    pub fn tasks_dir_path() -> Result<PathBuf, ConfigError> {
        Ok(home_dir()
            .ok_or(ConfigError::HomeNotFound)?
            .join(".aj/tasks"))
    }

    /// Get the legacy session and writer-lock directory for the current project.
    /// New SQLite sessions share [`Self::session_database_path`]. Legacy sessions
    /// are stored in subdirectories based on the git root directory. For
    /// example, if the git root is /Users/user/Dev/project, the subdirectory
    /// name will be "Dev-project".
    ///
    /// The subdirectory is named by [`Self::project_id`].
    pub fn get_sessions_dir_path() -> Result<PathBuf, ConfigError> {
        let directory = Self::sessions_dir_path()?;
        fs::create_dir_all(&directory)?;
        Ok(directory)
    }

    /// Legacy session root, without creating directories or files.
    pub fn sessions_root_path() -> Result<PathBuf, ConfigError> {
        Ok(aj_home().ok_or(ConfigError::HomeNotFound)?.join("sessions"))
    }

    /// The identity sessions of the current project are stored under: a
    /// name derived from its git root, or `default` outside a repository.
    ///
    /// NOTE: the name comes from `path_to_dir_name`, which is lossy. Two
    /// distinct projects whose names collide there share their sessions.
    pub fn project_id() -> Result<String, ConfigError> {
        let cwd = env::current_dir().map_err(ConfigError::Io)?;
        Ok(find_git_root(&cwd)
            .map(|git_root| path_to_dir_name(&git_root))
            .unwrap_or_else(|| "default".into()))
    }

    /// Current project's legacy bucket, without creating directories or files.
    pub fn sessions_dir_path() -> Result<PathBuf, ConfigError> {
        Ok(Self::sessions_root_path()?.join(Self::project_id()?))
    }

    /// Path to the default log file `~/.aj/logs/aj.log`, creating
    /// `~/.aj/logs` if needed. Does not create the file itself.
    ///
    /// Concurrent `aj` processes append to this same file. Log lines stay
    /// intact because each event is written in one append, but lines from
    /// different processes interleave.
    pub fn log_file_path() -> Result<PathBuf, ConfigError> {
        let logs_dir = Self::get_config_dir()?.join("logs");
        if !logs_dir.exists() {
            fs::create_dir_all(&logs_dir)?;
        }
        Ok(logs_dir.join("aj.log"))
    }

    /// Path to `~/.aj/gateway.toml`, the gateway's static configuration.
    ///
    /// Creates the `~/.aj` directory but not the file: a gateway with no
    /// configuration file is a gateway with no statically configured hosts,
    /// which is a legitimate way to run one.
    pub fn gateway_config_file_path() -> Result<PathBuf, ConfigError> {
        Ok(Self::get_config_dir()?.join("gateway.toml"))
    }

    /// Path to `~/.aj/gateway/`, where a gateway keeps its own runtime state:
    /// its id and its dynamic enrollments.
    ///
    /// Separate from the configuration file by design. That file is the
    /// operator's, this directory is the gateway's, and a host the operator
    /// removed from the file must not come back out of here.
    pub fn gateway_state_dir_path() -> Result<PathBuf, ConfigError> {
        let dir = Self::get_config_dir()?.join("gateway");
        if !dir.exists() {
            fs::create_dir_all(&dir)?;
        }
        Ok(dir)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn aj_home_is_the_variable_when_set_and_dot_aj_under_home_otherwise() {
        let home = Path::new("/home/test-user");
        let set = Some(std::ffi::OsString::from("/elsewhere/aj"));
        assert_eq!(
            aj_home_from(set.clone(), Some(home)),
            Some(PathBuf::from("/elsewhere/aj")),
        );
        assert_eq!(
            aj_home_from(set, None),
            Some(PathBuf::from("/elsewhere/aj")),
            "the variable needs no home directory",
        );
        assert_eq!(
            aj_home_from(None, Some(home)),
            Some(PathBuf::from("/home/test-user/.aj")),
        );
        assert_eq!(
            aj_home_from(Some(std::ffi::OsString::new()), Some(home)),
            Some(PathBuf::from("/home/test-user/.aj")),
            "an empty variable is unset",
        );
        assert_eq!(aj_home_from(None, None), None);
    }

    #[test]
    fn test_display_path_tildifies_home() {
        let home = Path::new("/home/test-user");
        let inside = PathBuf::from("/home/test-user/.agents/AGENTS.md");
        assert_eq!(
            display_path_with_home(&inside, Some(home)),
            "~/.agents/AGENTS.md"
        );

        let outside = PathBuf::from("/etc/hosts");
        assert_eq!(display_path_with_home(&outside, Some(home)), "/etc/hosts");
        assert_eq!(
            display_path_with_home(&inside, None),
            inside.display().to_string()
        );
        assert_eq!(
            display_path_with_home(home, Some(home)),
            "~",
            "the home directory itself is the whole abbreviation, with nothing after it",
        );
        assert_eq!(
            display_path_with_home(&outside, Some(Path::new(""))),
            "/etc/hosts",
            "an exported but empty $HOME abbreviates nothing, it is not a prefix of everything",
        );
    }

    #[test]
    fn test_project_dirs_upward() {
        let root = Path::new("/repo");
        let cwd = Path::new("/repo/a/b");
        assert_eq!(
            project_dirs_upward(cwd, Some(root)),
            vec![
                PathBuf::from("/repo/a/b"),
                PathBuf::from("/repo/a"),
                PathBuf::from("/repo"),
            ]
        );
        // cwd == git root.
        assert_eq!(
            project_dirs_upward(root, Some(root)),
            vec![root.to_path_buf()]
        );
        // No git root, or one that isn't an ancestor.
        assert_eq!(project_dirs_upward(cwd, None), vec![cwd.to_path_buf()]);
        assert_eq!(
            project_dirs_upward(cwd, Some(Path::new("/elsewhere"))),
            vec![cwd.to_path_buf()]
        );
    }
}
