//! What setup changed, so that it can be undone.

use std::path::PathBuf;

use serde::{Deserialize, Serialize};

use super::agents::Records;
use super::service;
use super::service::Kind;
use crate::error::CliError;

/// What `setup` did, kept so `setup remove` can undo it.
#[derive(Debug, Default, Serialize, Deserialize)]
pub(super) struct Manifest {
    pub version: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub kompressor: Option<KompressorRecord>,
    #[serde(default)]
    pub agents: Records,
}

/// The Kompressor side of the manifest.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub(super) struct KompressorRecord {
    /// The base configuration the overlay sits beside.
    pub config: PathBuf,
    /// The overlay `setup` owns.
    pub overlay: PathBuf,
    pub service: Kind,
    /// A user unit `setup` installed, which `remove` leaves in place.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub installed_unit: Option<PathBuf>,
}

impl Manifest {
    pub(super) fn path() -> PathBuf {
        service::config_home().join("kompressor").join("setup.json")
    }

    pub(super) fn load() -> Result<Manifest, CliError> {
        let path = Manifest::path();
        match std::fs::read_to_string(&path) {
            Ok(text) => serde_json::from_str(&text).map_err(|e| {
                CliError::Runtime(format!(
                    "{} is not a setup manifest ({e}); move it aside and run again",
                    path.display()
                ))
            }),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Manifest {
                version: 1,
                ..Manifest::default()
            }),
            Err(e) => Err(CliError::runtime(
                &format!("could not read {}", path.display()),
                e,
            )),
        }
    }

    pub(super) fn save(&self) -> Result<(), CliError> {
        let path = Manifest::path();
        if self.kompressor.is_none() && self.agents.is_empty() {
            let _ = std::fs::remove_file(&path);
            return Ok(());
        }
        if let Some(dir) = path.parent() {
            std::fs::create_dir_all(dir).map_err(|e| {
                CliError::runtime(&format!("could not create {}", dir.display()), e)
            })?;
        }
        let text = serde_json::to_string_pretty(self)
            .map_err(|e| CliError::runtime("could not render the manifest", e))?;
        // Owner-only: it records the values it replaced, which may be URLs
        // carrying a token.
        crate::wrap::paths::write_private(&path, &(text + "\n"))
            .map_err(|e| CliError::runtime(&format!("could not write {}", path.display()), e))
    }
}
