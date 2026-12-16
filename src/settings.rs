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
/// other's socket. 16 hex digits keep the path under the 108-byte Unix limit.
#[must_use]
pub fn ipc_socket_path(state: &Path, endpoint_key: &str) -> PathBuf {
    use sha2::{Digest, Sha256};
    let hash = crate::lower_hex(&Sha256::digest(endpoint_key.as_bytes()));
    state.join(format!("ipc-{}.sock", &hash[..16]))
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
