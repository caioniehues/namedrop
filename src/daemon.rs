//! How background Namedrop processes start without inheriting caller identity.

use crate::AGENT_SESSION_MARKERS;
use crate::SpaceId;
use crate::locator::{Locator, Name};
use crate::mux::{Endpoint, home::Location};
use std::{
    os::unix::process::CommandExt,
    path::{Path, PathBuf},
    process::{Command, Stdio},
};

#[derive(Clone, Copy, Debug)]
pub enum Scope<'a> {
    Endpoint(&'a Endpoint),
    Space(&'a Endpoint, &'a SpaceId),
    SpaceAlone(Name, &'a SpaceId),
    None,
}

/// Controls whether a spawned background process inherits caller-set
/// multiplexer timeouts (`NAMEDROP_REX_TIMEOUT_MS`).
#[non_exhaustive]
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Starter {
    /// A normal caller (CLI, non-Stop hook, or tool) whose explicit
    /// `NAMEDROP_REX_TIMEOUT_MS` is inherited.
    Caller,
    /// A `Stop` hook whose wrapper forces `NAMEDROP_REX_TIMEOUT_MS=250` for its
    /// own short deadline; children scrub it.
    StopHook,
    /// A detached background worker or long-lived bridge (`agent-status-worker`,
    /// `mailbox-wake`, `rex bridge`) that outlives its starter; always scrubs
    /// `NAMEDROP_REX_TIMEOUT_MS`.
    DetachedWorker,
}

const SCRUBBED: [&str; 6] = [
    "REX_BLOCK",
    "REX_SESSION",
    "REX_CLIENT",
    "REX_SERVER",
    crate::mux::home::HOOK_RUNTIME,
    crate::rex_bridge::INHERITED_WORKERS,
];

const TIMEOUTS: [&str; 1] = ["NAMEDROP_REX_TIMEOUT_MS"];

#[must_use]
pub fn command(executable: &Path, scope: Scope<'_>, starter: Starter) -> Command {
    let mut command = Command::new(executable);
    command
        .process_group(0)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    scrub(&mut command, starter);
    let (endpoint, space) = match scope {
        Scope::Endpoint(endpoint) => (Some(endpoint), None),
        Scope::Space(endpoint, space) => (Some(endpoint), Some((Name::Neutral, space))),
        Scope::SpaceAlone(set, space) => (None, Some((set, space))),
        Scope::None => (None, None),
    };
    match endpoint {
        Some(endpoint) => Locator::Endpoint.pass(&mut command, Name::Neutral, &endpoint.key),
        None => Locator::Endpoint.clear(&mut command),
    }
    match space {
        Some((set, space)) => Locator::Space.pass(&mut command, set, space.as_str()),
        None => Locator::Space.clear(&mut command),
    }
    Locator::Pane.clear(&mut command);
    command
}

pub fn scrub(command: &mut Command, starter: Starter) {
    let timeouts = match starter {
        Starter::Caller => &[][..],
        Starter::StopHook | Starter::DetachedWorker => &TIMEOUTS[..],
    };
    for name in SCRUBBED
        .into_iter()
        .chain(AGENT_SESSION_MARKERS)
        .chain(timeouts.iter().copied())
    {
        command.env_remove(name);
    }
}

/// Builds the detached `mailbox-wake` command. It outlives the hook — which may
/// be a `Stop` hook running with `NAMEDROP_REX_TIMEOUT_MS=250` — so it scrubs
/// caller timeouts via [`Starter::DetachedWorker`] and gets only its endpoint
/// and space.
///
/// # Errors
/// Returns an error if the collaboration executable path cannot be resolved.
#[doc(hidden)]
pub fn mailbox_wake_command(state: &Path, location: Option<&Location>) -> Result<Command, String> {
    let executable = PathBuf::from(crate::collaboration_executable()?);
    let endpoint = location.and_then(|location| location.endpoint.as_ref());
    let space = location.and_then(|location| location.space.as_ref());
    let scope = match (endpoint, space, location) {
        (Some(endpoint), Some(space), _) => Scope::Space(endpoint, space),
        (Some(endpoint), None, _) => Scope::Endpoint(endpoint),
        (None, Some(space), Some(location)) => Scope::SpaceAlone(location.names, space),
        (None, _, _) => Scope::None,
    };
    let mut command = command(&executable, scope, Starter::DetachedWorker);
    command
        .args(["hook", "mailbox-wake", "--state-directory"])
        .arg(state);
    Ok(command)
}

/// Returns the explicit environment mutations configured on `command` (`None`
/// marks a removed variable). Shared by unit and integration tests.
#[cfg(any(test, feature = "test-support"))]
#[doc(hidden)]
#[must_use]
pub fn command_env(command: &Command) -> std::collections::BTreeMap<String, Option<String>> {
    command
        .get_envs()
        .map(|(key, value)| {
            (
                key.to_string_lossy().into_owned(),
                value.map(|value| value.to_string_lossy().into_owned()),
            )
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn daemon_scrubs_rex_claim_and_agent_markers() {
        let endpoint = Endpoint::parse("rex:/tmp/rex.sock");
        let space = SpaceId::new("session:1");
        let cmd = command(
            Path::new("/usr/local/bin/namedrop"),
            Scope::Space(&endpoint, &space),
            Starter::StopHook,
        );
        let env = command_env(&cmd);
        assert_eq!(env.get("REX_BLOCK"), Some(&None));
        assert_eq!(env.get("ANTIGRAVITY_CONVERSATION_ID"), Some(&None));
        assert_eq!(env.get("PI_SESSION_ID"), Some(&None));
        assert_eq!(env.get("NAMEDROP_REX_TIMEOUT_MS"), Some(&None));
        assert_eq!(
            env.get("NAMEDROP_ENDPOINT"),
            Some(&Some("rex:/tmp/rex.sock".to_owned()))
        );
        assert_eq!(
            env.get("NAMEDROP_SPACE_ID"),
            Some(&Some("session:1".to_owned()))
        );
        assert_eq!(env.get("NAMEDROP_PANE_ID"), Some(&None));
    }

    #[test]
    fn starter_policy_controls_rex_timeout_scrubbing() {
        let endpoint = Endpoint::parse("rex:/tmp/rex.sock");
        let caller = command(
            Path::new("/usr/local/bin/namedrop"),
            Scope::Endpoint(&endpoint),
            Starter::Caller,
        );
        assert_eq!(
            command_env(&caller).get("NAMEDROP_REX_TIMEOUT_MS"),
            None,
            "Starter::Caller must preserve inherited NAMEDROP_REX_TIMEOUT_MS"
        );

        for starter in [Starter::StopHook, Starter::DetachedWorker] {
            let mut cmd = Command::new("/usr/bin/env");
            cmd.env("NAMEDROP_REX_TIMEOUT_MS", "250");
            scrub(&mut cmd, starter);
            assert_eq!(
                command_env(&cmd).get("NAMEDROP_REX_TIMEOUT_MS"),
                Some(&None),
                "{starter:?} must scrub inherited NAMEDROP_REX_TIMEOUT_MS"
            );
        }
    }
}
