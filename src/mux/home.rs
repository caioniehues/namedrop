//! Rex home resolution: locates the Rex server, session (space), and pane
//! (block) for the current process.

use super::{
    Endpoint, MuxKind, PaneId,
    processes::{LocalProcesses, ThisMachine},
    rex::Caller,
};
use crate::{
    AgentRuntime, AgentSessionId, SpaceId,
    locator::{Locator, Name},
};
use serde::{Deserialize, Serialize};
use std::{
    ffi::OsString,
    io,
    path::{Path, PathBuf},
};

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum Home {
    Rex(Place),
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Place {
    pub endpoint: Endpoint,
    pub space: Option<SpaceId>,
    pub pane: Option<PaneId>,
    pub(crate) caller: Option<Box<Caller>>,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum BindRefused {
    NotInGroup,
    Launcher,
    Runtime,
    NotAlive,
    AlreadyBound,
    NoCaller,
    Io(String),
}

impl Home {
    #[must_use]
    pub fn kind(&self) -> MuxKind {
        MuxKind::Rex
    }

    pub fn location(&self, _inherited: &dyn Inherited) -> Option<Location> {
        let Self::Rex(place) = self;
        Some(Location {
            endpoint: Some(place.endpoint.clone()),
            space: place.space.clone(),
            pane: place.pane.clone(),
            names: Name::Neutral,
        })
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct HookHome {
    pub kind: MuxKind,
    pub location: Option<Location>,
}

pub const HOOK_RUNTIME: &str = "NAMEDROP_HOOK_RUNTIME";

pub fn context_hook(state: &Path, input: &str, inherited: &dyn Inherited) -> HookHome {
    context_hook_on(state, input, inherited, &ThisMachine, now_ms())
}

pub(crate) fn context_hook_on(
    state: &Path,
    input: &str,
    inherited: &dyn Inherited,
    local: &dyn LocalProcesses,
    now_ms: u64,
) -> HookHome {
    let home = resolve(&Flags::default(), inherited);
    let runtime = set(inherited, HOOK_RUNTIME)
        .and_then(|runtime| AgentRuntime::parse(&runtime).ok())
        .or_else(|| set(inherited, "ANTIGRAVITY_CONVERSATION_ID").map(|_| AgentRuntime::Agy))
        .or_else(|| set(inherited, "PI_SESSION_ID").map(|_| AgentRuntime::Pi));

    let parsed = serde_json::from_str::<serde_json::Value>(input).ok();
    let session = parsed
        .as_ref()
        .and_then(|val| {
            val["conversationId"]
                .as_str()
                .or_else(|| val["session_id"].as_str())
                .map(AgentSessionId::new)
        })
        .or_else(|| set(inherited, "ANTIGRAVITY_CONVERSATION_ID").map(AgentSessionId::new))
        .or_else(|| set(inherited, "PI_SESSION_ID").map(AgentSessionId::new))
        .filter(|session| !session.as_str().is_empty());

    if let (Ok(Home::Rex(place)), Some(session), Some(runtime)) = (&home, &session, runtime) {
        let skip_subagent = runtime == AgentRuntime::Agy
            && crate::agy_hook::is_subagent_hook_context(
                state,
                place.pane.as_ref().map(PaneId::as_str),
                session.as_str(),
                parsed.as_ref(),
                inherited,
            );
        if !skip_subagent {
            let _ = place.bind(state, session, runtime, local, now_ms);
        }
    }

    HookHome {
        kind: MuxKind::Rex,
        location: home.ok().and_then(|home| home.location(inherited)),
    }
}

fn now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |since| {
            u64::try_from(since.as_millis()).unwrap_or(u64::MAX)
        })
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Location {
    pub endpoint: Option<Endpoint>,
    pub space: Option<SpaceId>,
    pub pane: Option<PaneId>,
    pub names: Name,
}

#[derive(Clone, Copy, Debug, Default)]
pub struct Flags<'a> {
    pub endpoint: Option<&'a str>,
    pub space: Option<&'a str>,
    pub pane: Option<&'a str>,
    pub plugin_state: Option<&'a Path>,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Claimed {
    pub endpoint: Endpoint,
    pub session: String,
    pub server: u32,
    pub child: u32,
    pub(crate) caller: Caller,
}

pub trait Inherited {
    fn var(&self, name: &str) -> Option<OsString>;
    fn id(&self) -> u32;
    fn ancestors(&self) -> Vec<u32>;
    fn peer(&self, socket: &Path) -> io::Result<u32>;
    fn claimed(&self, socket: &Path, block: &str) -> Result<Claimed, String>;
    fn incarnation(&self, pid: u32) -> Option<String>;
}

pub struct ThisProcess;

impl Inherited for ThisProcess {
    fn var(&self, name: &str) -> Option<OsString> {
        std::env::var_os(name)
    }

    fn id(&self) -> u32 {
        std::process::id()
    }

    fn ancestors(&self) -> Vec<u32> {
        super::processes::ancestors(&ThisMachine, std::process::id())
    }

    fn peer(&self, socket: &Path) -> io::Result<u32> {
        super::rex::peer_within(socket, std::time::Duration::from_millis(20))
    }

    fn claimed(&self, socket: &Path, block: &str) -> Result<Claimed, String> {
        super::rex::claimed(socket, block)
    }

    fn incarnation(&self, pid: u32) -> Option<String> {
        match ThisMachine.read(pid) {
            super::processes::LocalRead::Alive(process) => Some(process.incarnation.0),
            _ => None,
        }
    }
}

struct Claim {
    socket: PathBuf,
}

fn set(inherited: &dyn Inherited, name: &str) -> Option<String> {
    inherited
        .var(name)
        .and_then(|value| value.into_string().ok())
        .filter(|value| !value.is_empty())
}

fn rex_claim(inherited: &dyn Inherited) -> Option<Claim> {
    if let Some(server) = set(inherited, "REX_SERVER") {
        let socket = match server.strip_prefix("unix://") {
            Some(path) => percent_decoded(path),
            None if server.starts_with('/') => server,
            None => return None,
        };
        return Some(Claim {
            socket: PathBuf::from(socket),
        });
    }
    #[cfg(target_os = "macos")]
    let default =
        set(inherited, "HOME").map(|home| Path::new(&home).join("Library/Application Support/rex"));
    #[cfg(not(target_os = "macos"))]
    let default = set(inherited, "XDG_RUNTIME_DIR")
        .map(|runtime| Path::new(&runtime).join("rex"))
        .or_else(|| {
            set(inherited, "HOME").map(|home| Path::new(&home).join(".local/state/rex/run"))
        });
    default.map(|directory| Claim {
        socket: directory.join("server.sock"),
    })
}

pub(crate) fn rex_socket(inherited: &dyn Inherited) -> Option<PathBuf> {
    rex_claim(inherited).map(|claim| claim.socket)
}

fn percent_decoded(text: &str) -> String {
    let bytes = text.as_bytes();
    let mut decoded = Vec::with_capacity(bytes.len());
    let mut at = 0;
    while at < bytes.len() {
        let hex = |offset: usize| {
            bytes
                .get(at + offset)
                .and_then(|byte| (*byte as char).to_digit(16))
        };
        match (bytes[at], hex(1), hex(2)) {
            (b'%', Some(high), Some(low)) => {
                decoded.push(u8::try_from(high * 16 + low).expect("two hex digits fit a byte"));
                at += 3;
            }
            (byte, _, _) => {
                decoded.push(byte);
                at += 1;
            }
        }
    }
    String::from_utf8_lossy(&decoded).into_owned()
}

pub fn resolve(flags: &Flags<'_>, inherited: &dyn Inherited) -> Result<Home, String> {
    let place = |endpoint: Endpoint, space: Option<String>, pane: Option<String>| Place {
        endpoint,
        space: flags.space.map(SpaceId::new).or(space.map(SpaceId::new)),
        pane: flags.pane.map(PaneId::new).or(pane.map(PaneId::new)),
        caller: None,
    };

    if let Some(endpoint) = flags.endpoint {
        return Ok(Home::Rex(place(Endpoint::parse(endpoint), None, None)));
    }

    if let Some(block) = set(inherited, "REX_BLOCK") {
        let claim = rex_claim(inherited).ok_or_else(|| {
            format!(
                "REX_BLOCK={block} is set, but no Rex server socket could be determined (set REX_SERVER or XDG_RUNTIME_DIR)"
            )
        })?;
        let ancestors = inherited.ancestors();
        let peer = inherited.peer(&claim.socket).map_err(|error| {
            format!(
                "could not reach Rex server at {}: {error}",
                claim.socket.display()
            )
        })?;
        if !ancestors.contains(&peer) {
            return Err(format!(
                "REX_BLOCK={block} is on Rex server pid {peer} ({}), which is not an ancestor of this process",
                claim.socket.display()
            ));
        }
        let claimed = inherited.claimed(&claim.socket, &block)?;
        let expected_server = claimed.server == peer
            || (ancestors.contains(&claimed.server)
                && crate::mux::rex::is_socket_activated_child(claimed.server, peer));
        if !expected_server {
            return Err(format!(
                "the Rex server at {} is process {}, not expected ancestor {peer}",
                claim.socket.display(),
                claimed.server
            ));
        }
        if claimed.child != inherited.id() && !ancestors.contains(&claimed.child) {
            return Err(format!(
                "REX_BLOCK={block} does not run this process: its child {} is neither this process nor an ancestor",
                claimed.child
            ));
        }
        return Ok(Home::Rex(Place {
            caller: Some(Box::new(claimed.caller.of(ancestors))),
            ..place(claimed.endpoint, Some(claimed.session), Some(block))
        }));
    }

    let lookup = |name: &str| inherited.var(name);
    if let Some((_, endpoint)) = Locator::Endpoint.resolve(lookup) {
        let read = |locator: Locator| {
            locator
                .resolve(lookup)
                .and_then(|(_, value)| value.into_string().ok())
        };
        return Ok(Home::Rex(place(
            Endpoint::parse(&endpoint.to_string_lossy()),
            read(Locator::Space),
            read(Locator::Pane),
        )));
    }

    let claim = rex_claim(inherited).ok_or_else(|| {
        "could not locate a Rex server (set REX_SERVER, XDG_RUNTIME_DIR, or pass --endpoint)"
            .to_owned()
    })?;
    let endpoint = Endpoint::parse(&format!("rex:{}", claim.socket.display()));
    let read = |locator: Locator| {
        locator
            .resolve(lookup)
            .and_then(|(_, value)| value.into_string().ok())
    };
    Ok(Home::Rex(place(
        endpoint,
        read(Locator::Space),
        read(Locator::Pane),
    )))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeMap;

    struct FakeInherited {
        vars: BTreeMap<String, OsString>,
        pid: u32,
        ancestors: Vec<u32>,
        peer_pid: Option<u32>,
        claimed: Option<Claimed>,
    }

    impl Inherited for FakeInherited {
        fn var(&self, name: &str) -> Option<OsString> {
            self.vars.get(name).cloned()
        }
        fn id(&self) -> u32 {
            self.pid
        }
        fn ancestors(&self) -> Vec<u32> {
            self.ancestors.clone()
        }
        fn peer(&self, _socket: &Path) -> io::Result<u32> {
            self.peer_pid
                .ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, "no socket"))
        }
        fn claimed(&self, _socket: &Path, _block: &str) -> Result<Claimed, String> {
            self.claimed.clone().ok_or_else(|| "not claimed".to_owned())
        }
        fn incarnation(&self, _pid: u32) -> Option<String> {
            None
        }
    }

    #[test]
    fn explicit_endpoint_flag_wins() {
        let env = FakeInherited {
            vars: BTreeMap::new(),
            pid: 10,
            ancestors: vec![],
            peer_pid: None,
            claimed: None,
        };
        let home = resolve(
            &Flags {
                endpoint: Some("rex:/tmp/rex.sock"),
                space: Some("session:1"),
                pane: Some("block:1"),
                plugin_state: None,
            },
            &env,
        )
        .unwrap();
        assert_eq!(
            home,
            Home::Rex(Place {
                endpoint: Endpoint::parse("rex:/tmp/rex.sock"),
                space: Some(SpaceId::new("session:1")),
                pane: Some(PaneId::new("block:1")),
                caller: None,
            })
        );
    }

    #[test]
    fn verifies_rex_block_against_ancestor_server() {
        let mut vars = BTreeMap::new();
        vars.insert("REX_BLOCK".into(), "block:abc".into());
        vars.insert(
            "REX_SERVER".into(),
            "unix:///run/user/1000/rex/server.sock".into(),
        );
        let env = FakeInherited {
            vars,
            pid: 300,
            ancestors: vec![200, 100],
            peer_pid: Some(100),
            claimed: Some(Claimed {
                endpoint: Endpoint::parse("rex:/run/user/1000/rex/server.sock"),
                session: "session:1".into(),
                server: 100,
                child: 200,
                caller: Caller::default(),
            }),
        };
        let Home::Rex(place) = resolve(&Flags::default(), &env).unwrap();
        assert_eq!(place.endpoint.key, "rex:/run/user/1000/rex/server.sock");
        assert_eq!(place.space, Some(SpaceId::new("session:1")));
        assert_eq!(place.pane, Some(PaneId::new("block:abc")));
        assert!(place.caller.is_some());
    }
}
