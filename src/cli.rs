use clap::{Args, CommandFactory, Parser, Subcommand};
use serde_json::Value;
use std::path::{Path, PathBuf};

#[derive(Debug, Parser)]
#[command(name = "namedrop", version, about)]
pub struct Cli {
    /// Print the complete JSON response, including when running in a terminal
    /// and for send, reply and complete, which otherwise print a compact result.
    #[arg(long, global = true, conflicts_with = "human")]
    pub json: bool,

    /// Print readable output, including when piping or saving it to a file.
    #[arg(long, global = true, conflicts_with = "json")]
    pub human: bool,

    /// Structured input for agent-facing operations. Run `describe
    /// <operation-token>` for the schema and examples.
    #[arg(long, global = true, value_name = "JSON", default_value = "{}")]
    input_json: String,

    /// Read structured input from a file without shell substitution.
    #[arg(
        long,
        global = true,
        conflicts_with = "input_json",
        value_name = "PATH"
    )]
    input_json_file: Option<PathBuf>,

    #[command(flatten)]
    pub runtime: RuntimeOptions,

    #[command(subcommand)]
    command: Command,
}

/// How a command result reaches stdout: readable text, the compact agent view
/// of `agent_result_view`, or the complete JSON `--json` asks for.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ResultFormat {
    Human,
    Agent,
    Full,
}

/// Explicit transport context for direct invocations. An omitted value comes
/// from the environment (`crate::locator`).
#[derive(Clone, Debug, Default, Args)]
pub struct RuntimeOptions {
    #[arg(long, value_name = "PATH")]
    pub plugin_state: Option<PathBuf>,
    #[arg(long, global = true, value_name = "ENDPOINT")]
    pub endpoint: Option<String>,
    #[arg(long, global = true, value_name = "SPACE")]
    pub space: Option<String>,
    #[arg(long, global = true, value_name = "PANE")]
    pub pane: Option<String>,
}

impl RuntimeOptions {
    /// The location flags, for choosing the home.
    #[must_use]
    pub fn flags(&self) -> crate::mux::home::Flags<'_> {
        crate::mux::home::Flags {
            endpoint: self.endpoint.as_deref(),
            space: self.space.as_deref(),
            pane: self.pane.as_deref(),
            plugin_state: self.plugin_state.as_deref(),
        }
    }
}

/// Parsed flags for `namedrop install`.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct InstallOptions {
    pub print_config: bool,
    pub remove: bool,
    pub yes: bool,
}

impl Cli {
    #[must_use]
    pub fn command_for(_kind: crate::mux::MuxKind) -> clap::Command {
        Self::command()
    }

    pub fn try_parse_at(_inherited: &dyn crate::mux::home::Inherited) -> Result<Self, clap::Error> {
        Self::try_parse()
    }

    /// Return the parsed `install` options when the subcommand is `install`.
    #[must_use]
    pub fn install_options(&self) -> Option<InstallOptions> {
        match self.command {
            Command::Install {
                print_config,
                remove,
                yes,
            } => Some(InstallOptions {
                print_config,
                remove,
                yes,
            }),
            _ => None,
        }
    }

    #[must_use]
    pub fn explicit_state(&self) -> Option<&Path> {
        self.stop_hook_state_directory()
            .or_else(|| self.stop_worker_state_directory())
            .or_else(|| self.user_prompt_submit_hook_state_directory())
            .or_else(|| self.mailbox_wake_hook_state_directory())
            .or_else(|| self.session_start_hook_state_directory())
            .or_else(|| self.agy_hook().and_then(|(_, state)| state))
            .or(self.runtime.plugin_state.as_deref())
    }

    /// Whether `doctor` should ignore unnamed-pane notices (`ND-SETUP-002`).
    #[must_use]
    pub fn doctor_ignore_unnamed(&self) -> bool {
        matches!(
            self.command,
            Command::Doctor(DoctorArgs {
                ignore_unnamed: true
            })
        )
    }

    #[must_use]
    pub fn is_mcp(&self) -> bool {
        matches!(self.command, Command::Mcp)
    }

    #[must_use]
    pub fn agy_hook(&self) -> Option<(AgyHookEvent, Option<&Path>)> {
        match &self.command {
            Command::Hook {
                command: HookCommand::Agy { command },
            } => Some(match command {
                AgyHookCommand::SessionStart(args) => {
                    (AgyHookEvent::SessionStart, args.state_directory.as_deref())
                }
                AgyHookCommand::PreInvocation(args) => {
                    (AgyHookEvent::PreInvocation, args.state_directory.as_deref())
                }
                AgyHookCommand::Stop(args) => (AgyHookEvent::Stop, args.state_directory.as_deref()),
            }),
            _ => None,
        }
    }

    #[must_use]
    pub fn result_format(&self, terminal: bool) -> ResultFormat {
        if self.json {
            ResultFormat::Full
        } else if self.human || (terminal && !self.machine_operation()) {
            ResultFormat::Human
        } else {
            ResultFormat::Agent
        }
    }

    fn machine_operation(&self) -> bool {
        matches!(
            self.operation(),
            "describe"
                | "register"
                | "ack"
                | "complete"
                | "send"
                | "reply"
                | "delivery.inbox"
                | "reminder.set"
                | "reminder.list"
                | "reminder.cancel"
                | "handoff.begin"
                | "handoff.resolve"
                | "handoff.adopt"
                | "handoff.acknowledge-granted"
                | "handoff.status"
                | "handoff.results"
                | "handoff.preview"
        ) || matches!(
            self.command,
            Command::Hook { .. }
                | Command::Event { .. }
                | Command::Snapshot { .. }
                | Command::Context { .. }
        )
    }

    #[must_use]
    pub fn operation(&self) -> &'static str {
        self.command.operation()
    }

    #[must_use]
    pub fn input_is_file(&self) -> bool {
        self.input_json_file.is_some()
    }

    pub fn input(&self) -> Result<Value, String> {
        let text = match &self.input_json_file {
            Some(path) => {
                std::fs::read_to_string(path).map_err(|error| format!("input file: {error}"))?
            }
            None => self.input_json.clone(),
        };
        let mut value: Value = serde_json::from_str(&text).map_err(crate::input_schema_error)?;
        if matches!(self.command, Command::Send(SendArgs { urgent: true }))
            && let Some(object) = value.as_object_mut()
        {
            object.insert("urgent".to_owned(), Value::Bool(true));
        }
        Ok(value)
    }

    #[must_use]
    pub fn described_operation(&self) -> Option<&str> {
        match &self.command {
            Command::Describe(args) => args.operation.as_deref(),
            _ => None,
        }
    }

    #[must_use]
    pub fn user_prompt_submit_hook_state_directory(&self) -> Option<&Path> {
        match &self.command {
            Command::Hook {
                command: HookCommand::UserPromptSubmit(args),
            } => Some(&args.state_directory),
            _ => None,
        }
    }

    #[must_use]
    pub fn stop_hook_state_directory(&self) -> Option<&Path> {
        match &self.command {
            Command::Hook {
                command: HookCommand::Stop(args),
            } => Some(&args.state_directory),
            _ => None,
        }
    }

    #[must_use]
    pub fn stop_worker_state_directory(&self) -> Option<&Path> {
        match &self.command {
            Command::Hook {
                command: HookCommand::StopWorker(args),
            } => Some(&args.state_directory),
            _ => None,
        }
    }

    #[must_use]
    pub fn mailbox_wake_hook_state_directory(&self) -> Option<&Path> {
        match &self.command {
            Command::Hook {
                command: HookCommand::MailboxWake(args),
            } => Some(&args.state_directory),
            _ => None,
        }
    }

    #[must_use]
    pub fn session_start_hook_state_directory(&self) -> Option<&Path> {
        match &self.command {
            Command::Hook {
                command: HookCommand::SessionStart(args),
            } => Some(&args.state_directory),
            _ => None,
        }
    }

    #[must_use]
    pub fn is_rex_bridge(&self) -> bool {
        matches!(
            self.command,
            Command::Rex {
                command: RexCommand::Bridge
            }
        )
    }

    #[must_use]
    pub fn is_rex_sessions(&self) -> bool {
        matches!(
            self.command,
            Command::Rex {
                command: RexCommand::Sessions
            }
        )
    }

    #[must_use]
    pub fn rex_action(&self) -> Option<&str> {
        match &self.command {
            Command::Rex {
                command: RexCommand::Action { name },
            } => Some(name),
            _ => None,
        }
    }

    /// Return `true` when the subcommand is `namedrop rex ensure --from-server`.
    #[must_use]
    pub fn rex_ensure_from_server(&self) -> bool {
        matches!(
            self.command,
            Command::Rex {
                command: RexCommand::Ensure { from_server: true }
            }
        )
    }

    /// Return `true` when the subcommand is `namedrop rex ipc-socket`.
    #[must_use]
    pub fn is_rex_ipc_socket(&self) -> bool {
        matches!(
            self.command,
            Command::Rex {
                command: RexCommand::IpcSocket
            }
        )
    }

    /// Return `true` when the subcommand is `namedrop rex ensure` without `--from-server`.
    #[must_use]
    pub fn is_rex_ensure(&self) -> bool {
        matches!(
            self.command,
            Command::Rex {
                command: RexCommand::Ensure { from_server: false }
            }
        )
    }

    #[must_use]
    pub fn is_agent_status_worker_hook(&self) -> bool {
        matches!(
            self.command,
            Command::Hook {
                command: HookCommand::AgentStatusWorker
            }
        )
    }

    /// The name supplied by the one-step setup command. Both `reviewer` and
    /// `@reviewer` are accepted; the stored name never includes the at-sign.
    #[must_use]
    pub fn agent_name(&self) -> Option<&str> {
        match &self.command {
            Command::Name(args) => Some(&args.alias),
            _ => None,
        }
    }

    #[must_use]
    pub fn name_pane_type(&self) -> Option<crate::PaneType> {
        match &self.command {
            Command::Name(args) => args.pane_type,
            _ => None,
        }
    }

    /// The persona to save while naming. `None` keeps the saved one; `--generic`
    /// is the empty description that clears it.
    #[must_use]
    pub fn name_persona(&self) -> Option<&str> {
        match &self.command {
            Command::Name(args) if args.generic => Some(""),
            Command::Name(args) => args.persona.as_deref(),
            _ => None,
        }
    }

    #[must_use]
    pub fn terminal_attempt(&self) -> Option<&str> {
        match &self.command {
            Command::TerminalExecute { attempt_id } => Some(attempt_id),
            _ => None,
        }
    }

    #[must_use]
    pub fn naming_ui(&self) -> Option<(bool, UiMode)> {
        match self.command {
            Command::Ui {
                command: UiCommand::Launch { mode },
            } => Some((true, mode)),
            Command::Ui {
                command: UiCommand::Run { mode },
            } => Some((false, mode)),
            _ => None,
        }
    }
}

#[derive(Debug, Subcommand)]
enum Command {
    /// Open a naming, name-management, Doctor, or agent status screen.
    Ui {
        #[command(subcommand)]
        command: UiCommand,
    },
    #[command(hide = true)]
    TerminalExecute { attempt_id: String },
    /// Inspect handoff progress, partial results, or a proposed send.
    Handoff {
        #[command(subcommand)]
        command: HandoffCommand,
    },
    /// Schedule a wake for this exact Agent Session.
    Reminder {
        #[command(subcommand)]
        command: ReminderCommand,
    },
    /// Manage saved groups of agent mentions.
    Group {
        #[command(subcommand)]
        command: GroupCommand,
    },
    /// Name this pane; detect a terminal or agent, or choose --type explicitly.
    Name(NameArgs),
    /// Activate Namedrop for this Rex session after confirmation.
    Activate,
    /// Install or remove Namedrop's Rex module and shared agent packages.
    Install {
        #[arg(long, conflicts_with = "remove")]
        print_config: bool,
        #[arg(long)]
        remove: bool,
        /// Confirm installation or removal without an interactive prompt.
        #[arg(short = 'y', long)]
        yes: bool,
    },
    /// Deactivate Namedrop for this Rex session while preserving its data.
    Deactivate,
    /// Inspect collaboration health without changing state.
    Doctor(DoctorArgs),
    /// Permanently purge this Rex session's Namedrop data after confirmation.
    Purge,
    /// Describe agent-facing operations, input schemas, and examples.
    Describe(DescribeArgs),
    /// List this Rex session's names and live agents (alias for `address list`).
    Roster,
    /// Create and manage agent names in this Rex session.
    Address {
        #[command(subcommand)]
        command: AddressCommand,
    },
    /// Send a collaboration message; leading mentions are its recipients.
    Send(SendArgs),
    /// Reply to a collaboration message.
    Reply,
    /// Answer a registration challenge for the agent in this pane.
    Register,
    /// Acknowledge a delivered attempt before substantive work.
    Ack,
    /// Finish a delivery attempt with an explicit no-reply disposition.
    Complete(CompleteArgs),
    /// Recover delivery envelopes this agent session still owes.
    Delivery {
        #[command(subcommand)]
        command: DeliveryCommand,
    },
    /// Publish a bounded working-context snapshot for named collaborators.
    Snapshot {
        #[command(subcommand)]
        command: SnapshotCommand,
    },
    /// Grant, revoke, inspect, and read bounded collaboration context.
    Context {
        #[command(subcommand)]
        command: ContextCommand,
    },
    /// Pause, resume, stop, or continue one collaboration thread.
    Thread {
        #[command(subcommand)]
        command: ThreadCommand,
    },
    /// Pause or resume all collaboration in this Rex session.
    Space {
        #[command(subcommand)]
        command: SpaceCommand,
    },
    /// Recover after a restart; ambiguous in-flight delivery attempts are held.
    Reconcile,
    /// Handle one lifecycle event.
    #[command(hide = true)]
    Event {
        #[command(subcommand)]
        command: EventCommand,
    },
    /// Run the built-in stdio MCP server exposing the unified Namedrop tools.
    Mcp,
    /// Runtime hooks installed for supported agents.
    #[command(hide = true)]
    Hook {
        #[command(subcommand)]
        command: HookCommand,
    },
    /// Rex's long-lived bridge and palette actions, which Namedrop starts itself.
    #[command(hide = true)]
    Rex {
        #[command(subcommand)]
        command: RexCommand,
    },
}

#[derive(Debug, Subcommand)]
enum RexCommand {
    /// Survey every block's agent and session without activating or changing state.
    Sessions,
    /// Turn one Rex server's events, named by `--endpoint`, into lifecycle work.
    Bridge,
    /// Run a Namedrop palette action in this process.
    Action { name: String },
    /// Print the path of the bridge socket `pi` uses for the current Rex server.
    IpcSocket,
    /// Start the bridge for the current Rex server.
    Ensure {
        /// Require the parent process to be the Rex server itself (load-time start).
        #[arg(long)]
        from_server: bool,
    },
}

impl Command {
    fn operation(&self) -> &'static str {
        match self {
            Self::Ui {
                command: UiCommand::Launch { .. },
            } => "ui.launch",
            Self::Ui {
                command: UiCommand::Run { .. },
            } => "ui.run",
            Self::TerminalExecute { .. } => "terminal.execute",
            Self::Handoff { command } => command.operation(),
            Self::Group { command } => command.operation(),
            Self::Reminder { command } => command.operation(),
            Self::Name(_) => "name",
            Self::Activate => "activate",
            Self::Install { remove: true, .. } => "install.remove",
            Self::Install { .. } => "install",
            Self::Deactivate => "deactivate",
            Self::Doctor(_) => "doctor",
            Self::Purge => "purge",
            Self::Describe(_) => "describe",
            Self::Roster => "address.list",
            Self::Address { command } => command.operation(),
            Self::Send(_) => "send",
            Self::Reply => "reply",
            Self::Register => "register",
            Self::Ack => "ack",
            Self::Complete(args) => {
                let _ = args.no_reply;
                "complete"
            }
            Self::Delivery { command } => command.operation(),
            Self::Snapshot { command } => command.operation(),
            Self::Context { command } => command.operation(),
            Self::Thread { command } => command.operation(),
            Self::Space { command } => command.operation(),
            Self::Reconcile => "reconcile",
            Self::Event { command } => command.operation(),
            Self::Mcp => "mcp",
            Self::Hook { command } => command.operation(),
            Self::Rex {
                command: RexCommand::Bridge,
            } => "rex.bridge",
            Self::Rex {
                command: RexCommand::Sessions,
            } => "rex.sessions",
            Self::Rex {
                command: RexCommand::Action { .. },
            } => "rex.action",
            Self::Rex {
                command: RexCommand::Ensure { .. },
            } => "rex.ensure",
            Self::Rex {
                command: RexCommand::IpcSocket,
            } => "rex.ipc-socket",
        }
    }
}

#[derive(Debug, Subcommand)]
enum UiCommand {
    Launch {
        #[arg(value_enum)]
        mode: UiMode,
    },
    Run {
        #[arg(value_enum, default_value = "name")]
        mode: UiMode,
    },
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, clap::ValueEnum)]
pub enum UiMode {
    Name,
    Manage,
    Doctor,
    Status,
}

#[derive(Debug, Subcommand)]
enum HandoffCommand {
    Begin,
    Resolve,
    Adopt,
    /// Acknowledge a resolved warning after human review; preserves the outcome and report.
    Acknowledge,
    /// Acknowledge a warning the person asked this agent to review; needs their review grant.
    AcknowledgeGranted,
    Status,
    Results,
    Preview,
}
impl HandoffCommand {
    fn operation(&self) -> &'static str {
        match self {
            Self::Begin => "handoff.begin",
            Self::Resolve => "handoff.resolve",
            Self::Adopt => "handoff.adopt",
            Self::Acknowledge => "handoff.acknowledge",
            Self::AcknowledgeGranted => "handoff.acknowledge-granted",
            Self::Status => "handoff.status",
            Self::Results => "handoff.results",
            Self::Preview => "handoff.preview",
        }
    }
}

#[derive(Debug, Subcommand)]
enum GroupCommand {
    List,
    Set,
    Remove,
}
impl GroupCommand {
    fn operation(&self) -> &'static str {
        match self {
            Self::List => "group.list",
            Self::Set => "group.set",
            Self::Remove => "group.remove",
        }
    }
}

#[derive(Debug, Args)]
struct NameArgs {
    /// The name to use in prompts, with or without a leading @.
    #[arg(value_name = "@NAME")]
    alias: String,
    /// Recipient type, independent of its name. Omit to detect or retain it.
    #[arg(long = "type", value_enum)]
    pane_type: Option<crate::PaneType>,
    /// What this agent specializes in. Omit to keep the saved persona.
    #[arg(long, value_name = "TEXT")]
    persona: Option<String>,
    /// Clear any saved persona; a Generic agent still takes ordinary work.
    #[arg(long, conflicts_with = "persona")]
    generic: bool,
}

#[derive(Debug, Args)]
struct DescribeArgs {
    /// One operation token, such as `send`; omit it to describe all operations.
    #[arg(value_name = "OPERATION-TOKEN")]
    operation: Option<String>,
}

#[derive(Debug, Args)]
struct DoctorArgs {
    /// Ignore unnamed-pane notices (`ND-SETUP-002`) so post-install checks exit 0 when healthy.
    #[arg(long)]
    ignore_unnamed: bool,
}

#[derive(Debug, Args)]
struct SendArgs {
    /// Queue an immediate mid-turn urgent interrupt for active recipients.
    #[arg(long)]
    urgent: bool,
}

#[derive(Debug, Args)]
struct CompleteArgs {
    /// Record the explicit no-reply disposition.
    #[arg(long, required = true)]
    no_reply: bool,
}

#[derive(Debug, Subcommand)]
enum AddressCommand {
    /// Create an agent name.
    Create,
    /// List this Rex session's names and live agents.
    List,
    /// Bind a name to a live Rex pane.
    Bind,
    /// Unbind a name from its pane.
    Unbind,
    /// Rename an agent.
    Rename,
    /// Remove an agent name and release its aliases.
    Remove,
    /// Retire a name while retaining message history.
    Retire,
    /// Set or clear an agent's persona; blank or null text means Generic.
    Persona,
    /// Release a reserved alias for reuse.
    ReleaseAlias,
    /// Enable delivery to a named agent.
    Enable,
    /// Disable delivery to a named agent.
    Disable,
    /// Let agents in other Rex sessions run commands in a named terminal.
    AllowRemote,
    /// Take back commands from other Rex sessions for a named terminal.
    DenyRemote,
}

impl AddressCommand {
    fn operation(&self) -> &'static str {
        match self {
            Self::Create => "address.create",
            Self::List => "address.list",
            Self::Bind => "address.bind",
            Self::Unbind => "address.unbind",
            Self::Rename => "address.rename",
            Self::Remove => "address.remove",
            Self::Retire => "address.retire",
            Self::Persona => "address.persona",
            Self::ReleaseAlias => "address.release-alias",
            Self::Enable => "address.enable",
            Self::Disable => "address.disable",
            Self::AllowRemote => "address.allow-remote",
            Self::DenyRemote => "address.deny-remote",
        }
    }
}

#[derive(Debug, Subcommand)]
enum DeliveryCommand {
    /// List outstanding envelopes this agent session still owes.
    Inbox,
    /// Cancel one held delivery after human confirmation; never retry or stop its agent.
    CancelHeld,
    /// Acknowledge a settled attempt's missing disposition after human confirmation, once its recipient is retired or its session was replaced.
    Acknowledge,
}

impl DeliveryCommand {
    fn operation(&self) -> &'static str {
        match self {
            Self::Inbox => "delivery.inbox",
            Self::CancelHeld => "delivery.cancel-held",
            Self::Acknowledge => "delivery.acknowledge",
        }
    }
}

#[derive(Debug, Subcommand)]
enum SnapshotCommand {
    /// Publish a working-context snapshot to named grantees.
    Publish,
}

impl SnapshotCommand {
    fn operation(&self) -> &'static str {
        match self {
            Self::Publish => "snapshot.publish",
        }
    }
}

#[derive(Debug, Subcommand)]
enum ContextCommand {
    Grant,
    Revoke,
    Inspect,
    Read,
}

impl ContextCommand {
    fn operation(&self) -> &'static str {
        match self {
            Self::Grant => "context.grant",
            Self::Revoke => "context.revoke",
            Self::Inspect => "context.inspect",
            Self::Read => "context.read",
        }
    }
}

#[derive(Debug, Subcommand)]
enum ThreadCommand {
    Pause,
    Resume,
    Stop,
    Continue,
}

impl ThreadCommand {
    fn operation(&self) -> &'static str {
        match self {
            Self::Pause => "thread.pause",
            Self::Resume => "thread.resume",
            Self::Stop => "thread.stop",
            Self::Continue => "thread.continue",
        }
    }
}

#[derive(Debug, Subcommand)]
enum SpaceCommand {
    Pause,
    Resume,
}

impl SpaceCommand {
    fn operation(&self) -> &'static str {
        match self {
            Self::Pause => "worktree.pause",
            Self::Resume => "worktree.resume",
        }
    }
}

#[derive(Debug, Subcommand)]
enum EventCommand {
    PaneLifecycle,
    AgentStatusChanged,
}

impl EventCommand {
    fn operation(&self) -> &'static str {
        match self {
            Self::PaneLifecycle => "event.pane-lifecycle",
            Self::AgentStatusChanged => "event.agent-status-changed",
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum AgyHookEvent {
    SessionStart,
    PreInvocation,
    Stop,
}

#[derive(Debug, Subcommand)]
enum HookCommand {
    AgentStatusChanged,
    AgentStatusWorker,
    MailboxWake(HookArgs),
    Stop(HookArgs),
    #[command(hide = true)]
    StopWorker(HookArgs),
    SessionStart(HookArgs),
    UserPromptSubmit(HookArgs),
    Agy {
        #[command(subcommand)]
        command: AgyHookCommand,
    },
}

#[derive(Debug, Subcommand)]
enum AgyHookCommand {
    SessionStart(AgyHookArgs),
    PreInvocation(AgyHookArgs),
    Stop(AgyHookArgs),
}

impl HookCommand {
    fn operation(&self) -> &'static str {
        match self {
            Self::AgentStatusChanged => "hook.agent-status-changed",
            Self::AgentStatusWorker => "hook.agent-status-worker",
            Self::MailboxWake(_) => "hook.mailbox-wake",
            Self::Stop(_) => "hook.stop",
            Self::StopWorker(_) => "hook.stop-worker",
            Self::SessionStart(_) => "hook.session-start",
            Self::UserPromptSubmit(_) => "hook.user-prompt-submit",
            Self::Agy {
                command: AgyHookCommand::SessionStart(_),
            } => "hook.agy.session-start",
            Self::Agy {
                command: AgyHookCommand::PreInvocation(_),
            } => "hook.agy.pre-invocation",
            Self::Agy {
                command: AgyHookCommand::Stop(_),
            } => "hook.agy.stop",
        }
    }
}

#[derive(Debug, Args)]
struct HookArgs {
    /// Namedrop's state directory for this installed hook.
    #[arg(long, value_name = "PATH")]
    state_directory: PathBuf,
}

#[derive(Debug, Args)]
struct AgyHookArgs {
    /// Optional explicit state directory; falls back to `NAMEDROP_STATE_DIR` or default Rex state dir.
    #[arg(long, value_name = "PATH")]
    state_directory: Option<PathBuf>,
}

#[derive(Debug, Subcommand)]
enum ReminderCommand {
    Set,
    List,
    Cancel,
}
impl ReminderCommand {
    fn operation(&self) -> &'static str {
        match self {
            Self::Set => "reminder.set",
            Self::List => "reminder.list",
            Self::Cancel => "reminder.cancel",
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{Cli, InstallOptions, UiMode};
    use clap::Parser;

    #[test]
    fn removed_legacy_commands_and_flags_are_rejected() {
        for argv in [
            vec!["namedrop", "channels"],
            vec!["namedrop", "dashboard"],
            vec!["namedrop", "relay", "worker", "--host", "x"],
            vec!["namedrop", "hc", "bridge"],
            vec!["namedrop", "timeline"],
            vec!["namedrop", "conversation"],
            vec!["namedrop", "ui", "launch", "tour"],
            vec!["namedrop", "ui", "run", "tour"],
            vec!["namedrop", "ui", "reset-tour"],
            vec!["namedrop", "ui", "install-shortcuts"],
            vec!["namedrop", "hook", "subagent", "--state-directory", "/tmp"],
            vec!["namedrop", "--herdr-socket", "/tmp/h.sock", "doctor"],
        ] {
            assert!(
                Cli::try_parse_from(&argv).is_err(),
                "removed CLI invocation was accepted: {argv:?}"
            );
        }
    }

    #[test]
    fn core_rex_and_ui_commands_parse() {
        for (mode_arg, expected) in [
            ("name", UiMode::Name),
            ("manage", UiMode::Manage),
            ("doctor", UiMode::Doctor),
            ("status", UiMode::Status),
        ] {
            let cli = Cli::try_parse_from(["namedrop", "ui", "launch", mode_arg]).unwrap();
            assert_eq!(cli.naming_ui(), Some((true, expected)));
        }
        let install = Cli::try_parse_from(["namedrop", "install", "--remove"]).unwrap();
        assert_eq!(
            install.install_options(),
            Some(InstallOptions {
                print_config: false,
                remove: true,
                yes: false,
            })
        );
        assert_eq!(install.operation(), "install.remove");

        let install_y = Cli::try_parse_from(["namedrop", "install", "-y"]).unwrap();
        assert_eq!(
            install_y.install_options(),
            Some(InstallOptions {
                print_config: false,
                remove: false,
                yes: true,
            })
        );

        let install_yes = Cli::try_parse_from(["namedrop", "install", "--yes"]).unwrap();
        assert_eq!(
            install_yes.install_options(),
            Some(InstallOptions {
                print_config: false,
                remove: false,
                yes: true,
            })
        );

        let remove_y = Cli::try_parse_from(["namedrop", "install", "--remove", "-y"]).unwrap();
        assert_eq!(
            remove_y.install_options(),
            Some(InstallOptions {
                print_config: false,
                remove: true,
                yes: true,
            })
        );

        let bridge =
            Cli::try_parse_from(["namedrop", "--endpoint", "rex:/tmp/r.sock", "rex", "bridge"])
                .unwrap();
        assert!(bridge.is_rex_bridge());
        assert_eq!(bridge.operation(), "rex.bridge");

        let ensure = Cli::try_parse_from(["namedrop", "rex", "ensure"]).unwrap();
        assert!(ensure.is_rex_ensure());
        assert!(!ensure.rex_ensure_from_server());
        assert_eq!(ensure.operation(), "rex.ensure");

        let ensure_from_server =
            Cli::try_parse_from(["namedrop", "rex", "ensure", "--from-server"]).unwrap();
        assert!(ensure_from_server.rex_ensure_from_server());
        assert!(!ensure_from_server.is_rex_ensure());

        let mcp = Cli::try_parse_from(["namedrop", "mcp"]).unwrap();
        assert!(mcp.is_mcp());
        assert_eq!(mcp.operation(), "mcp");

        let roster = Cli::try_parse_from(["namedrop", "roster"]).unwrap();
        assert_eq!(roster.operation(), "address.list");

        let doctor = Cli::try_parse_from(["namedrop", "doctor", "--ignore-unnamed"]).unwrap();
        assert_eq!(doctor.operation(), "doctor");
        assert!(doctor.doctor_ignore_unnamed());

        let urgent_send = Cli::try_parse_from([
            "namedrop",
            "send",
            "--urgent",
            "--input-json",
            r#"{"request_id":"s-1","source":"@peer stop"}"#,
        ])
        .unwrap();
        assert_eq!(urgent_send.operation(), "send");
        assert_eq!(urgent_send.input().unwrap()["urgent"], true);

        let agy_stop = Cli::try_parse_from(["namedrop", "hook", "agy", "stop"]).unwrap();
        assert_eq!(agy_stop.agy_hook(), Some((super::AgyHookEvent::Stop, None)));

        let agy_pre = Cli::try_parse_from([
            "namedrop",
            "hook",
            "agy",
            "pre-invocation",
            "--state-directory",
            "/tmp/nd",
        ])
        .unwrap();
        assert_eq!(
            agy_pre.agy_hook(),
            Some((
                super::AgyHookEvent::PreInvocation,
                Some(std::path::Path::new("/tmp/nd"))
            ))
        );
    }
}
