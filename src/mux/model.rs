use crate::{AgentRuntime, AgentSessionId, SpaceId, WorktreeId, domain::string_id};
use serde::{Deserialize, Serialize};
use std::{
    path::Path,
    sync::atomic::{AtomicBool, Ordering},
    time::Duration,
};

string_id!(PaneId);
string_id!(TabId);
string_id!(TerminalId);

/// The multiplexer server a port talks to. For Rex, `key` is `rex:<path>`
/// where `<path>` is the server's primary Unix socket.
#[derive(Clone, Debug, Eq, Hash, PartialEq)]
pub struct Endpoint {
    pub kind: MuxKind,
    pub key: String,
}

/// Namedrop targets Rex exclusively.
#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub enum MuxKind {
    Rex,
}

/// What starts a Rex endpoint's key: `rex:` and the absolute path of the
/// server's primary Unix socket, as the server reports it.
pub const REX_SCHEME: &str = "rex:";

impl MuxKind {
    pub(crate) fn same_kind(self, other: Self) -> bool {
        self == other
    }

    pub fn text<'a>(self, _legacy_herdr: &'a str, rex: &'a str, _legacy_hc: &'a str) -> &'a str {
        let Self::Rex = self;
        rex
    }

    /// Translate legacy space wording to Rex session wording.
    pub fn authored_error(self, error: String) -> String {
        match error.as_str() {
            "Namedrop is not activated for this space" => {
                "Namedrop is not activated for this Rex session".to_owned()
            }
            "the current pane is not live in this space" => {
                "the current pane is not live in this Rex session".to_owned()
            }
            "delivery attempt does not exist in this workspace" => {
                "delivery attempt does not exist in this Rex session".to_owned()
            }
            "coordination does not exist in this workspace" => {
                "coordination does not exist in this Rex session".to_owned()
            }
            "coordination requires its original workspace, address, and exact owner session" => {
                "coordination requires its original Rex session, address, and exact owner session"
                    .to_owned()
            }
            "allow-remote cannot run from a named terminal; run it from another pane in this workspace" => {
                "allow-remote cannot run from a named terminal; run it from another pane in this Rex session"
                    .to_owned()
            }
            _ => error,
        }
    }

    pub fn title(self) -> &'static str {
        "Rex"
    }

    pub fn word(self) -> &'static str {
        "rex"
    }
}

impl Endpoint {
    pub fn parse(value: &str) -> Self {
        Self {
            kind: MuxKind::Rex,
            key: value.to_owned(),
        }
    }

    pub fn unix_socket(&self) -> Option<&Path> {
        if let Some(path) = self.key.strip_prefix(REX_SCHEME) {
            let path = Path::new(path);
            path.is_absolute().then_some(path)
        } else {
            let path = Path::new(&self.key);
            path.is_absolute().then_some(path)
        }
    }
}

/// Limits fixed when a connection is made, so no port method takes one.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Budget {
    pub timeout: Duration,
    pub max_output_bytes: usize,
}

impl Budget {
    /// No limit but the adapter's own: a Herdr command still stops after
    /// `NAMEDROP_HERDR_TIMEOUT_MS`.
    pub const ADAPTER_DEFAULT: Self = Self {
        timeout: Duration::MAX,
        max_output_bytes: usize::MAX,
    };

    pub fn tighter(self, other: Self) -> Self {
        Self {
            timeout: self.timeout.min(other.timeout),
            max_output_bytes: self.max_output_bytes.min(other.max_output_bytes),
        }
    }
}

#[derive(Debug, Eq, PartialEq)]
pub struct AlreadyCancelled;

/// The flag a command watches while it runs: the narrower connection's, or
/// the wider one's when the narrower names none. A command watches one flag,
/// so a wider flag that is already set refuses it here, before it starts.
pub fn narrowest<'f>(
    narrower: Option<&'f AtomicBool>,
    wider: Option<&'f AtomicBool>,
) -> Result<Option<&'f AtomicBool>, AlreadyCancelled> {
    match (narrower, wider) {
        (Some(_), Some(wider)) if wider.load(Ordering::Relaxed) => Err(AlreadyCancelled),
        (Some(narrower), _) => Ok(Some(narrower)),
        (None, wider) => Ok(wider),
    }
}

/// What a narrowed connection holds each of its commands to, on top of the
/// connection's own budget. See `MuxRead::within`.
pub struct Allowance<'a> {
    budget: Box<dyn Fn() -> Result<Budget, String> + Send + Sync + 'a>,
    cancelled: Option<&'a AtomicBool>,
}

impl<'a> Allowance<'a> {
    /// Every command held to `budget`. The connection's own flag still
    /// cancels it.
    pub fn fixed(budget: Budget) -> Self {
        Self {
            budget: Box::new(move || Ok(budget)),
            cancelled: None,
        }
    }

    /// Each command held to the budget `budget` returns just before the
    /// command starts, so reads that share one deadline each get what is
    /// left. An error from `budget` is the read's error, word for word, and no
    /// command runs. Setting `cancelled` stops a command before it starts and
    /// while it runs.
    pub fn each(
        budget: impl Fn() -> Result<Budget, String> + Send + Sync + 'a,
        cancelled: &'a AtomicBool,
    ) -> Self {
        Self {
            budget: Box::new(budget),
            cancelled: Some(cancelled),
        }
    }

    /// The budget for the command about to start.
    pub fn budget(&self) -> Result<Budget, String> {
        (self.budget)()
    }

    /// The flag that cancels this connection's commands, or `None` for the
    /// connection's own.
    pub fn cancelled(&self) -> Option<&'a AtomicBool> {
        self.cancelled
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum AgentState {
    Idle,
    Working,
    Done,
    Blocked,
    /// Keeps the multiplexer's word, so status output prints what it printed before.
    Unknown(String),
}

impl AgentState {
    pub fn parse(status: &str) -> Self {
        match status {
            "idle" => Self::Idle,
            "working" => Self::Working,
            "done" => Self::Done,
            "blocked" => Self::Blocked,
            other => Self::Unknown(other.to_owned()),
        }
    }

    pub fn as_str(&self) -> &str {
        match self {
            Self::Idle => "idle",
            Self::Working => "working",
            Self::Done => "done",
            Self::Blocked => "blocked",
            Self::Unknown(status) => status,
        }
    }

    pub fn accepts_prompt(&self) -> bool {
        matches!(self, Self::Idle | Self::Done)
    }
}

/// Serializes as the multiplexer's word, so JSON output is unchanged.
impl Serialize for AgentState {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(self.as_str())
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum AgentKind {
    Known(AgentRuntime),
    Other(String),
    /// The multiplexer reports a session but no agent kind.
    Unreported,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct AgentIdentity {
    pub kind: AgentKind,
    pub label: Option<String>,
    pub session: SessionClaim,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum SessionClaim {
    Reported(AgentSessionId),
    /// The multiplexer names no session. `incarnation` changes whenever a new
    /// program starts in the pane, so a binding to an older program is lost.
    Unreported {
        incarnation: Incarnation,
    },
    None,
}

/// The session a claim binds to. Only a reported session resolves until a
/// multiplexer that reports none records its own binding.
pub fn resolve_session(claim: &SessionClaim) -> Option<&AgentSessionId> {
    match claim {
        SessionClaim::Reported(session) => Some(session),
        SessionClaim::Unreported { .. } | SessionClaim::None => None,
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Incarnation(pub String);

/// Provenance for a same-process conversation rollover (for example `agy`
/// `/new` or `/clear`), populated only when the live foreground and bound agent
/// incarnation match the previous session's binding for the same runtime.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct SameProcessRollover {
    pub runtime: AgentRuntime,
    pub previous_session: AgentSessionId,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct PaneFacts {
    pub id: PaneId,
    pub terminal: TerminalId,
    pub tab: TabId,
    pub space: SpaceId,
    pub cwd: Option<String>,
    pub title: Option<String>,
    /// `None` exactly when the multiplexer reports neither an agent kind nor a
    /// session: a free terminal pane.
    pub agent: Option<AgentIdentity>,
    pub state: Option<AgentState>,
    /// The text the multiplexer shows for this pane while its agent is idle.
    pub idle_label: Option<String>,
    /// The rows of the pane's visible screen, when the multiplexer reports them.
    pub viewport_rows: Option<u64>,
    /// Whether the multiplexer said anything about this pane's agent session.
    /// When it did, a missing session means none runs. When it did not, a
    /// missing session means nothing is known.
    pub reports_session: bool,
    /// The immediately preceding session bound by the exact same live
    /// foreground and agent process incarnation in this pane, when that process
    /// started a fresh conversation (for example `agy` `/new` or `/clear`).
    pub same_process_rollover: Option<SameProcessRollover>,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Checkout {
    pub path: std::path::PathBuf,
    pub label: Option<String>,
    pub branch: Option<String>,
    pub repo_key: Option<String>,
    pub repo_name: Option<String>,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct SpaceView {
    pub id: SpaceId,
    pub label: Option<String>,
    pub number: Option<u32>,
    /// `None` when the space is not a Git checkout, or when the survey did
    /// not read the checkout (see `Scope`).
    pub checkout: Option<Checkout>,
    /// The key Namedrop stores the space's checkout state under: the checkout
    /// path, or a multiplexer-chosen key for a space that is not a checkout.
    /// `None` when the survey did not resolve it.
    pub worktree: Option<WorktreeId>,
    /// Empty for a `Depth::Spaces` survey.
    pub panes: Vec<PaneFacts>,
}

#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct Survey {
    pub spaces: Vec<SpaceView>,
}

/// Which spaces a survey reads. Each scope reads only what the multiplexer
/// reports in as few requests as today's code makes, so some facts stay unread.
#[derive(Clone, Copy, Debug)]
pub enum Scope<'a> {
    /// One space, with its checkout and `worktree` key resolved. A
    /// `Depth::Spaces` survey reads only the space's label and stamped checkout.
    Space(&'a SpaceId),
    /// One space's panes alone, as `All` with `Depth::Panes` reads them: no
    /// label, checkout, or `worktree` key. Either depth reads the panes.
    PanesOf(&'a SpaceId),
    /// The one space that holds this checkout. More than one, or none, is an
    /// error.
    CheckoutOf(&'a Path),
    /// Every space. `Depth::Spaces` reads labels, numbers, and stamped
    /// checkouts. `Depth::Panes` reads only panes, grouped by space.
    All,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Depth {
    Spaces,
    Panes,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Wrap {
    AsDrawn,
    Joined,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Style {
    Plain,
    Ansi,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct ScreenRequest {
    pub lines: usize,
    pub wrap: Wrap,
    pub style: Style,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Screen {
    pub text: String,
}

#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct PaneProcess {
    pub shell_pid: Option<u32>,
    pub foreground_group: Option<u32>,
    pub foreground_pids: Vec<u32>,
    pub tty: Option<std::path::PathBuf>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Key {
    Enter,
    Escape,
    CtrlC,
    CtrlU,
    Up,
    Down,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn endpoint_prefixes_resolve_rex_sockets() {
        for (value, socket) in [
            ("rex:/tmp/r.sock", Some("/tmp/r.sock")),
            ("/tmp/r.sock", Some("/tmp/r.sock")),
            ("rex:tmp/r.sock", None),
            ("rex:", None),
            ("", None),
            ("default", None),
        ] {
            let endpoint = Endpoint::parse(value);
            assert_eq!(
                endpoint,
                Endpoint {
                    kind: MuxKind::Rex,
                    key: value.to_owned(),
                }
            );
            assert_eq!(endpoint.unix_socket(), socket.map(Path::new), "{value:?}");
        }
    }
}
