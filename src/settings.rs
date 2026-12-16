//! Rex-exclusive settings and per-user path helpers (`~/.config/namedrop/`).

use serde::{Deserialize, Serialize};
use std::{
    fs,
    path::{Path, PathBuf},
};

/// Environment variables that identify a live `pi` or `agy` agent session.
/// Background daemons scrub these so they never inherit a caller's identity.
pub const AGENT_SESSION_MARKERS: [&str; 4] = [
    "ANTIGRAVITY_CONVERSATION_ID",
    "ANTIGRAVITY_AGENT",
    "PI_SESSION_ID",
    "PI_NAMEDROP_SESSION_ID",
];

#[derive(Clone, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
pub struct Settings {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pi_command: Option<Vec<String>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agy_command: Option<Vec<String>>,
}

impl Settings {
    #[must_use]
    pub fn pi_argv(&self) -> Vec<String> {
        self.pi_command
            .as_ref()
            .filter(|argv| !argv.is_empty())
            .cloned()
            .unwrap_or_else(|| vec!["pi".to_owned()])
    }

    #[must_use]
    pub fn agy_argv(&self) -> Vec<String> {
        self.agy_command
            .as_ref()
            .filter(|argv| !argv.is_empty())
            .cloned()
            .unwrap_or_else(|| vec!["agy".to_owned()])
    }
}

#[must_use]
pub fn config_dir(home: &Path) -> PathBuf {
    home.join(".config/namedrop")
}

#[must_use]
pub fn settings_path(home: &Path) -> PathBuf {
    config_dir(home).join("settings.json")
}

/// The bridge socket `pi` uses for the Rex server `endpoint_key`. Each server
/// gets its own, so two servers sharing a state directory never take over each
/// other's socket. Long paths need a private directory outside the state tree.
pub fn ipc_socket_path(state: &Path, endpoint_key: &str) -> std::io::Result<PathBuf> {
    use sha2::{Digest, Sha256};
    use std::os::unix::{
        fs::{DirBuilderExt, MetadataExt},
        net::SocketAddr,
    };

    let hash = crate::lower_hex(&Sha256::digest(endpoint_key.as_bytes()));
    let path = state.join(format!("ipc-{}.sock", &hash[..16]));
    if SocketAddr::from_pathname(&path).is_ok() {
        return Ok(path);
    }

    // SAFETY: geteuid has no preconditions.
    let uid = unsafe { libc::geteuid() };
    let dir = PathBuf::from(format!("/tmp/namedrop-ipc-{uid}"));
    if let Err(err) = fs::DirBuilder::new().mode(0o700).create(&dir)
        && err.kind() != std::io::ErrorKind::AlreadyExists
    {
        return Err(err);
    }
    let meta = dir.symlink_metadata()?;
    if !meta.is_dir() || meta.uid() != uid || meta.mode() & 0o077 != 0 {
        return Err(std::io::Error::other("unsafe Namedrop IPC directory"));
    }
    let state_hash = crate::lower_hex(&Sha256::digest(state.as_os_str().as_encoded_bytes()));
    Ok(dir.join(format!("{}-{}.sock", &state_hash[..16], &hash[..16])))
}

pub fn load_settings(home: &Path) -> Result<Settings, String> {
    let path = settings_path(home);
    match fs::read_to_string(&path) {
        Ok(text) => serde_json::from_str::<Settings>(&text)
            .map_err(|error| format!("invalid {}: {error}", path.display())),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(Settings::default()),
        Err(error) => Err(format!("could not read {}: {error}", path.display())),
    }
}

/// Whether the process is running inside an agent session (`pi` or `agy`).
#[must_use]
pub fn runs_in_agent_session() -> bool {
    AGENT_SESSION_MARKERS
        .iter()
        .any(|name| std::env::var_os(name).is_some_and(|value| !value.is_empty()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn defaults_and_overrides_work() {
        let defaults = Settings::default();
        assert_eq!(defaults.pi_argv(), vec!["pi"]);
        assert_eq!(defaults.agy_argv(), vec!["agy"]);

        let custom: Settings = serde_json::from_str(
            r#"{"pi_command":["pi","--profile","work"],"agy_command":["agy","--mode","auto"]}"#,
        )
        .expect("valid settings json");
        assert_eq!(custom.pi_argv(), vec!["pi", "--profile", "work"]);
        assert_eq!(custom.agy_argv(), vec!["agy", "--mode", "auto"]);
    }
}
