//! Finding the configuration files and layering them.

use std::path::PathBuf;

use super::Config;
use crate::error::ConfigError;

/// The directory of overlays for a configuration file: the file's stem plus
/// `.d`, beside it — `/etc/kompressor/config.toml` → `/etc/kompressor/config.d/`,
/// `./kompressor.toml` → `./kompressor.d/`.
///
/// The stem rather than a fixed `config.d` so a `kompressor.toml` in a project
/// directory never picks up an unrelated `config.d/` that happens to sit next
/// to it.
pub fn overlay_dir(path: &std::path::Path) -> PathBuf {
    let stem = path
        .file_stem()
        .map(|stem| stem.to_string_lossy().into_owned())
        .unwrap_or_else(|| "config".into());
    path.with_file_name(format!("{stem}.d"))
}

/// The overlays for `path`: every `*.toml` in [`overlay_dir`], by file name.
///
/// Overlays exist so a tool can own one file of settings — `kompressor setup`
/// writes `50-setup.toml` — without editing a file the user, or a package
/// manager, owns. Removing the overlay is then an exact undo. Hidden files and
/// editor leftovers (`.toml~`, `.toml.bak`) are not `*.toml` and are skipped.
/// A missing directory is optional. Other errors must surface so that a
/// partial configuration cannot silently take effect.
pub fn overlay_files(path: &std::path::Path) -> Result<Vec<PathBuf>, ConfigError> {
    let dir = overlay_dir(path);
    let read_error = |e| ConfigError::Read(dir.display().to_string(), e);
    let entries = match std::fs::read_dir(&dir) {
        Ok(entries) => entries,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound && !dir.is_symlink() => {
            return Ok(Vec::new());
        }
        Err(e) => return Err(read_error(e)),
    };
    let mut files = Vec::new();
    for entry in entries {
        let path = entry.map_err(read_error)?.path();
        if path.extension().is_some_and(|ext| ext == "toml")
            && !path
                .file_name()
                .is_some_and(|name| name.to_string_lossy().starts_with('.'))
            && path
                .metadata()
                .map_err(|e| ConfigError::Read(path.display().to_string(), e))?
                .is_file()
        {
            files.push(path);
        }
    }
    files.sort();
    Ok(files)
}

/// Merge `overlay` into `base`, the way a later configuration file overrides an
/// earlier one.
///
/// * Tables merge key by key, recursively.
/// * An array whose every element is a table with a string `name` —
///   `[[proxy.upstreams]]`, `[[mcp.servers]]` — merges by that name: an entry
///   with a name already present is merged into it, a new name is appended.
///   Replacing the whole array would make an overlay that adds one mount
///   silently drop every other.
/// * Anything else, arrays included, is replaced.
pub fn merge_toml(base: &mut toml::Table, overlay: toml::Table) {
    for (key, value) in overlay {
        match (base.get_mut(&key), value) {
            (Some(toml::Value::Table(into)), toml::Value::Table(from)) => merge_toml(into, from),
            (Some(toml::Value::Array(into)), toml::Value::Array(from))
                if named_tables(into) && named_tables(&from) =>
            {
                for entry in from {
                    let name = entry
                        .get("name")
                        .and_then(toml::Value::as_str)
                        .map(str::to_owned);
                    let existing = into.iter_mut().find(|candidate| {
                        candidate.get("name").and_then(toml::Value::as_str) == name.as_deref()
                    });
                    match (existing, entry) {
                        (Some(toml::Value::Table(into)), toml::Value::Table(from)) => {
                            merge_toml(into, from)
                        }
                        (_, entry) => into.push(entry),
                    }
                }
            }
            (_, value) => {
                base.insert(key, value);
            }
        }
    }
}

/// Whether every element of `array` is a table carrying a string `name`.
fn named_tables(array: &[toml::Value]) -> bool {
    array.iter().all(|value| {
        value
            .as_table()
            .is_some_and(|table| table.get("name").is_some_and(toml::Value::is_str))
    })
}

/// Parse one TOML file into a table, naming the file in any error.
fn read_table(path: &std::path::Path) -> Result<toml::Table, ConfigError> {
    let text = std::fs::read_to_string(path)
        .map_err(|e| ConfigError::Read(path.display().to_string(), e))?;
    text.parse::<toml::Table>()
        .map_err(|e| ConfigError::Parse(format!("{}: {e}", path.display())))
}

impl Config {
    /// Read a TOML file, then overlay the environment.
    /// The configuration file to read when none was named.
    ///
    /// Searched in the order a user would expect to be able to override:
    /// `$KOMPRESSOR_CONFIG` names one explicitly, a `kompressor.toml` in the
    /// working directory belongs to the project, and the XDG path is the
    /// per-user default. The first that exists wins; `$KOMPRESSOR_CONFIG` is
    /// returned even when it does not, so a typo in it is reported rather than
    /// silently falling through to a different file.
    pub fn discover() -> Option<std::path::PathBuf> {
        use std::path::PathBuf;
        if let Some(explicit) = std::env::var_os("KOMPRESSOR_CONFIG")
            && !explicit.is_empty()
        {
            return Some(PathBuf::from(explicit));
        }
        let local = PathBuf::from("kompressor.toml");
        if local.is_file() {
            return Some(local);
        }
        if let Some(user) = Self::user_config_in(|name| std::env::var_os(name))
            && user.is_file()
        {
            return Some(user);
        }
        None
    }

    /// The per-user configuration file for a given environment: under
    /// `$XDG_CONFIG_HOME`, else `~/.config`.
    ///
    /// `~` is `HOME` on Unix and the user profile on Windows. PowerShell and cmd
    /// do not set `HOME` at all, and reading only that meant the per-user file
    /// was never found there: every command silently ran on the defaults —
    /// relative `./data` stores in whatever directory it was started from —
    /// while the same command in Git Bash, which does set `HOME`, read the
    /// file. `~/.config` rather than `%APPDATA%` because it is the path every
    /// document here names, and the macOS install already chose it over the
    /// platform's own convention.
    ///
    /// An empty variable counts as unset, as the XDG specification says: an
    /// empty `XDG_CONFIG_HOME` used to resolve to a *relative* `kompressor/`.
    pub(super) fn user_config_in(
        env: impl Fn(&str) -> Option<std::ffi::OsString>,
    ) -> Option<std::path::PathBuf> {
        let set = |name: &str| {
            env(name)
                .filter(|value| !value.is_empty())
                .map(PathBuf::from)
        };
        let home = || {
            if cfg!(windows) {
                set("USERPROFILE").or_else(|| set("HOME"))
            } else {
                set("HOME")
            }
        };
        set("XDG_CONFIG_HOME")
            .or_else(|| home().map(|home| home.join(".config")))
            .map(|base| base.join("kompressor").join("config.toml"))
    }

    /// Where a package installs the system configuration: `/etc/kompressor` on
    /// Linux, `%ProgramData%\kompressor` for the Windows service.
    ///
    /// Deliberately **not** part of [`Self::discover`]. Reading it there would
    /// make `kompressor compress` on a developer machine behave differently
    /// depending on whether a package happened to be installed — measured as
    /// six hermetic CLI tests changing their output the moment this file
    /// existed. Commands that are *about the running service* opt in instead;
    /// `kompressor stats` is the one that does.
    pub fn system_path() -> Option<std::path::PathBuf> {
        let system = Self::system_path_in(|name| std::env::var_os(name))?;
        system.is_file().then_some(system)
    }

    /// [`Self::system_path`] for a given environment, before the existence check.
    pub(super) fn system_path_in(
        env: impl Fn(&str) -> Option<std::ffi::OsString>,
    ) -> Option<std::path::PathBuf> {
        if cfg!(windows) {
            // Not `/etc/...`: without a drive letter that is `C:\etc`, which
            // any local user may create.
            env("ProgramData")
                .filter(|value| !value.is_empty())
                .map(|base| PathBuf::from(base).join("kompressor").join("config.toml"))
        } else {
            Some(PathBuf::from("/etc/kompressor/config.toml"))
        }
    }

    pub fn load(path: Option<&std::path::Path>) -> Result<Config, ConfigError> {
        let discovered;
        let path = match path {
            Some(path) => Some(path),
            None => {
                discovered = Config::discover();
                discovered.as_deref()
            }
        };
        let (mut config, overlays) = match path {
            Some(path) => Config::read_layered(path)?,
            None => (Config::default(), Vec::new()),
        };
        config.source = path.map(|path| std::path::absolute(path).unwrap_or(path.to_path_buf()));
        config.overlays = overlays;
        config.apply_env(&std::env::vars().collect::<Vec<_>>());
        config.validate()?;
        Ok(config)
    }

    /// Read `path` and merge its overlays over it (see [`overlay_files`]),
    /// without the environment and without validating.
    ///
    /// A file with no overlay directory parses exactly as it always did: the
    /// text goes straight to the deserializer, so its error messages keep
    /// their line and column.
    pub fn read_layered(path: &std::path::Path) -> Result<(Config, Vec<PathBuf>), ConfigError> {
        let overlays = overlay_files(path)?;
        if overlays.is_empty() {
            let text = std::fs::read_to_string(path)
                .map_err(|e| ConfigError::Read(path.display().to_string(), e))?;
            let config = toml::from_str(&text).map_err(|e| ConfigError::Parse(e.to_string()))?;
            return Ok((config, overlays));
        }
        let mut table = read_table(path)?;
        for overlay in &overlays {
            merge_toml(&mut table, read_table(overlay)?);
        }
        let config = Config::from_table(table).map_err(|e| {
            let names: Vec<String> = overlays.iter().map(|p| p.display().to_string()).collect();
            ConfigError::Parse(format!(
                "{} with overlays {}: {e}",
                path.display(),
                names.join(", ")
            ))
        })?;
        Ok((config, overlays))
    }

    /// Deserialize an already-merged table.
    pub fn from_table(table: toml::Table) -> Result<Config, String> {
        toml::Value::Table(table)
            .try_into::<Config>()
            .map_err(|e| e.to_string())
    }

    /// Read exactly one file: no discovery and no `KOMPRESSOR_*` overlay.
    ///
    /// For a measurement that has to mean the same on every machine — `bench
    /// replay --config`, whose `--save` writes the baseline `--compare` checks.
    /// [`Config::load`] overlays the process environment whatever path it is
    /// given, so an ambient `KOMPRESSOR_MIN_COMPRESS_CHARS=1000000` turned a
    /// replay that removed 78.91% of a captured payload into one that found
    /// nothing eligible, and still exited 0.
    pub fn load_file(path: &std::path::Path) -> Result<Config, ConfigError> {
        let text = std::fs::read_to_string(path)
            .map_err(|e| ConfigError::Read(path.display().to_string(), e))?;
        let config: Config =
            toml::from_str(&text).map_err(|e| ConfigError::Parse(e.to_string()))?;
        config.validate()?;
        Ok(config)
    }
}
