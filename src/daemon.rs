//! How background Namedrop processes start without inheriting caller identity.

use crate::AGENT_SESSION_MARKERS;
use crate::SpaceId;
use crate::locator::{Locator, Name};
use crate::mux::Endpoint;
use std::{
    os::unix::process::CommandExt,
    path::Path,
    process::{Command, Stdio},
};

#[derive(Clone, Copy, Debug)]
pub enum Scope<'a> {
    Endpoint(&'a Endpoint),
    Space(&'a Endpoint, &'a SpaceId),
    SpaceAlone(Name, &'a SpaceId),
    None,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Starter {
    Caller,
    StopHook,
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
        Starter::StopHook => &TIMEOUTS[..],
    };
    for name in SCRUBBED
        .into_iter()
        .chain(AGENT_SESSION_MARKERS)
        .chain(timeouts.iter().copied())
    {
        command.env_remove(name);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeMap;

    fn child_environment(command: &Command) -> BTreeMap<String, Option<String>> {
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

    #[test]
    fn daemon_scrubs_rex_claim_and_agent_markers() {
        let endpoint = Endpoint::parse("rex:/tmp/rex.sock");
        let space = SpaceId::new("session:1");
        let cmd = command(
            Path::new("/usr/local/bin/namedrop"),
            Scope::Space(&endpoint, &space),
            Starter::StopHook,
        );
        let env = child_environment(&cmd);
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
}
