//! The configuration setup writes, and what it is layered over.

use std::path::{Path, PathBuf};

use kompressor_core::Config;
use kompressor_core::config::{merge_toml, overlay_files};

use super::agents::Endpoints;
use super::manifest::Manifest;
use super::service::{Kind, Service, UserInstall};
use super::{profile, service};
use crate::error::CliError;

/// Where the base configuration is, and how the service runs it.
pub(super) struct Base {
    pub(super) service: Service,
    pub(super) path: PathBuf,
    /// A user service this run will install first.
    pub(super) install: Option<UserInstall>,
}

pub(super) fn resolve_base(config: Option<&Path>, manifest: &Manifest) -> Result<Base, CliError> {
    let service = runs(Service::detect(), config);
    let from_manifest = manifest.kompressor.as_ref().map(|k| k.config.clone());
    let path = config
        .map(Path::to_path_buf)
        .or_else(|| service.config.clone())
        .or_else(|| match service.kind {
            Kind::System => Config::system_path(),
            Kind::User => Some(UserInstall::plan().config),
            Kind::None => None,
        })
        .or(from_manifest);
    if let Some(path) = path {
        return Ok(Base {
            service,
            path: std::path::absolute(&path)
                .map_err(|e| CliError::runtime("could not resolve the configuration path", e))?,
            install: None,
        });
    }
    if service::has_systemd() {
        let install = UserInstall::plan();
        return Ok(Base {
            service: Service {
                kind: Kind::User,
                active: false,
                config: Some(install.config.clone()),
                binary: std::env::current_exe().ok(),
            },
            path: install.config.clone(),
            install: Some(install),
        });
    }
    match Config::discover() {
        Some(path) => Ok(Base {
            service,
            path: std::path::absolute(&path)
                .map_err(|e| CliError::runtime("could not resolve the configuration path", e))?,
            install: None,
        }),
        None => Err(CliError::Usage(
            "no kompressor service was found and this system has no systemd to install one \
             under. Install the package for this platform (docs/MACOS.md, docs/WINDOWS.md), or \
             run `kompressor serve` under your service manager, then run setup again with \
             --config naming its configuration."
                .into(),
        )),
    }
}

/// `service`, unless `config` names a file other than the one it runs: then the
/// configuration being set up is not the service's, and restarting the
/// service would neither load it nor be asked for.
pub(super) fn runs(service: Service, config: Option<&Path>) -> Service {
    let same = |a: &Path, b: &Path| {
        a == b
            || matches!(
                (std::fs::canonicalize(a), std::fs::canonicalize(b)),
                (Ok(a), Ok(b)) if a == b
            )
    };
    let named = |path: &Path| match (&service.config, service.kind) {
        (Some(runs), _) => same(path, runs),
        (None, Kind::System) => Config::system_path().is_some_and(|system| same(path, &system)),
        (None, _) => false,
    };
    match config {
        Some(path) if service.kind != Kind::None && !named(path) => Service {
            kind: Kind::None,
            active: false,
            config: None,
            binary: None,
        },
        _ => service,
    }
}

/// The base configuration as merged so far: the file (or the template a user
/// install will write) and every overlay but ours.
pub(super) fn base_table(base: &Base, ours: &Path) -> Result<toml::Table, CliError> {
    layered_table(base, ours, None)
}

/// Read the proposed profile in exactly the position the service will read it.
pub(super) fn layered_table(
    base: &Base,
    ours: &Path,
    proposed: Option<&str>,
) -> Result<toml::Table, CliError> {
    let text = match (&base.install, std::fs::read_to_string(&base.path)) {
        (_, Ok(text)) => text,
        (Some(install), Err(_)) => service::template_config(&install.state),
        (None, Err(e)) => {
            return Err(CliError::runtime(
                &format!("could not read {}", base.path.display()),
                e,
            ));
        }
    };
    let mut table: toml::Table = text
        .parse()
        .map_err(|e| CliError::Usage(format!("{} does not parse: {e}", base.path.display())))?;
    let mut overlays = overlay_files(&base.path).map_err(|e| CliError::Usage(e.to_string()))?;
    overlays.retain(|path| path != ours);
    if proposed.is_some() {
        overlays.push(ours.to_path_buf());
        overlays.sort();
    }
    for overlay in overlays {
        let text = if overlay == ours {
            proposed
                .expect("proposed overlay was inserted above")
                .to_string()
        } else {
            std::fs::read_to_string(&overlay).map_err(|e| {
                CliError::runtime(&format!("could not read {}", overlay.display()), e)
            })?
        };
        let parsed: toml::Table = text
            .parse()
            .map_err(|e| CliError::Usage(format!("{} does not parse: {e}", overlay.display())))?;
        merge_toml(&mut table, parsed);
    }
    Ok(table)
}

/// Where the intercept's CA goes if the profile adds the intercept.
pub(super) fn state_dir(base: &Base, table: &toml::Table) -> PathBuf {
    if let Some(install) = &base.install {
        return install.state.clone();
    }
    profile::lookup(table, &["refs", "path"])
        .and_then(toml::Value::as_str)
        .map(PathBuf::from)
        .filter(|path| path.is_absolute())
        .and_then(|path| path.parent().map(Path::to_path_buf))
        .unwrap_or_else(|| service::state_home().join("kompressor"))
}

/// The proxy port and intercept endpoint of an effective configuration.
pub(super) fn endpoints(config: &Config) -> Result<Endpoints, CliError> {
    // Every agent URL is built as `127.0.0.1:<port>`. A listener bound to any
    // other address would pass the health check (which asks that address)
    // while every agent was pointed at a port nothing listens on, so refuse it
    // here instead.
    for (key, listen) in [
        ("server.listen", Some(config.server.listen.as_str())),
        (
            "proxy.intercept.listen",
            config
                .proxy
                .intercept
                .listen
                .as_deref()
                .filter(|listen| !listen.is_empty()),
        ),
    ] {
        if let Some(listen) = listen
            && !reachable_on_ipv4_loopback(listen)
        {
            return Err(CliError::Usage(format!(
                "{key} = {listen:?}: setup points agents at 127.0.0.1, which a listener on that \
                 address does not answer. Bind it to 127.0.0.1 (or 0.0.0.0) in your \
                 configuration, or wire the agents by hand."
            )));
        }
    }
    let port = config
        .server
        .listen
        .rsplit(':')
        .next()
        .and_then(|port| port.parse::<u16>().ok())
        .ok_or_else(|| {
            CliError::Usage(format!(
                "server.listen = {:?} has no port this command can read",
                config.server.listen
            ))
        })?;
    let intercept = config
        .proxy
        .intercept
        .listen
        .as_ref()
        .filter(|listen| !listen.is_empty())
        .map(|listen| {
            (
                listen.clone(),
                config.proxy.intercept.ca_path.join("ca.pem"),
            )
        });
    Ok(Endpoints { port, intercept })
}

/// Whether a listener bound to `listen` answers on `127.0.0.1`: an IPv4
/// loopback address of `127.0.0.1` itself, `localhost`, or a wildcard. `[::]`
/// counts because Linux binds it dual-stack by default; `[::1]` does not.
pub(super) fn reachable_on_ipv4_loopback(listen: &str) -> bool {
    let host = listen.rsplit_once(':').map_or("", |(host, _)| host);
    matches!(host, "" | "127.0.0.1" | "localhost" | "0.0.0.0" | "[::]")
}

/// The address `/healthz` is asked on: the listener, with a wildcard host
/// replaced by loopback.
pub(super) fn health_address(listen: &str) -> String {
    match listen.rsplit_once(':') {
        Some(("0.0.0.0" | "[::]" | "", port)) => format!("127.0.0.1:{port}"),
        _ => listen.to_string(),
    }
}

/// Write the overlay, through `sudo` when the directory is not ours to write.
pub(super) fn write_overlay(path: &Path, text: &str) -> Result<(), CliError> {
    let dir = path.parent().unwrap_or(Path::new("."));
    if service::writable(dir) {
        std::fs::create_dir_all(dir)
            .map_err(|e| CliError::runtime(&format!("could not create {}", dir.display()), e))?;
        return std::fs::write(path, text)
            .map_err(|e| CliError::runtime(&format!("could not write {}", path.display()), e));
    }
    // Staged in a private directory: `sudo install` copies whatever is at this
    // path into the service's configuration as root, so another local user
    // must not be able to pre-create, swap or rewrite it.
    let staging = service::private_temp_dir("kompressor-setup")
        .map_err(|e| CliError::runtime("could not create a staging directory", e))?;
    let staged = staging.join(profile::OVERLAY_NAME);
    if let Err(e) = crate::wrap::paths::write_private(&staged, text) {
        let _ = std::fs::remove_dir_all(&staging);
        return Err(CliError::runtime(
            &format!("could not write {}", staged.display()),
            e,
        ));
    }
    // `mkdir -p` then `install -m`, not `install -D`: `-D` is GNU coreutils
    // only (BSD and macOS `install` reject it, and FreeBSD's means a destdir),
    // while this pair is the same on every platform setup may run on.
    let result = service::run_visible(&service::elevated(
        true,
        &["mkdir", "-p", &dir.display().to_string()],
    ))
    .and_then(|()| {
        service::run_visible(&service::elevated(
            true,
            &[
                "install",
                "-m",
                "0644",
                &staged.display().to_string(),
                &path.display().to_string(),
            ],
        ))
    });
    let _ = std::fs::remove_dir_all(&staging);
    result
}

pub(super) fn delete_overlay(path: &Path) -> Result<(), CliError> {
    if !path.exists() {
        return Ok(());
    }
    let dir = path.parent().unwrap_or(Path::new("."));
    if service::writable(dir) {
        return std::fs::remove_file(path)
            .map_err(|e| CliError::runtime(&format!("could not remove {}", path.display()), e));
    }
    service::run_visible(&service::elevated(
        true,
        &["rm", "-f", &path.display().to_string()],
    ))
}

/// Why the service would not read the profile, if it would not: its binary
/// predates configuration overlays. Writing the overlay anyway would change
/// nothing the service does while `status`, run by this newer binary, reported
/// the profile in force.
pub(super) fn ignores_overlays(service: &Service) -> Option<String> {
    let binary = service.binary.as_ref()?;
    if service.kind == Kind::None || service::reads_overlays(binary) {
        return None;
    }
    let version = std::process::Command::new(binary)
        .arg("version")
        .output()
        .ok()
        .and_then(|output| {
            String::from_utf8_lossy(&output.stdout)
                .lines()
                .next()
                .map(str::to_owned)
        })
        .unwrap_or_else(|| "an unknown version".into());
    Some(format!(
        "the service runs {} ({version}), a build that does not read configuration overlays, \
         so the profile would be written and silently ignored. Install a build that does — this \
         one is {}; `kompressor check-config` naming an overlay on stderr is the sign — then run \
         setup again",
        binary.display(),
        std::env::current_exe()
            .map(|exe| exe.display().to_string())
            .unwrap_or_else(|_| "this kompressor".into())
    ))
}
