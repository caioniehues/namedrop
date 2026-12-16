use crate::mux::MuxKind;
use crate::{
    AgentRuntime, AttentionItemDraft, AttentionItemId, AttentionSourceKind, DiscoveredWorktree,
    LifecycleRuntime, MutationAttribution, StateStore, integration_package,
};
use serde_json::{Value, json};
use std::{
    fs,
    io::{ErrorKind, Write},
    os::unix::fs::{OpenOptionsExt, PermissionsExt},
    path::{Path, PathBuf},
    sync::atomic::{AtomicU64, Ordering},
};

mod command;
pub(crate) mod transaction;
pub(crate) use command::install_shell_command;

/// The marker that records Namedrop's ownership of one package directory.
/// A pre-existing target without it belongs to somebody else.
const OWNERSHIP_MARKER_FILE: &str = ".namedrop-package.json";
const PACKAGE_OWNER: &str = "namedrop";
const INSTRUCTIONS_FILE: &str = "SKILL.md";
const DESCRIPTOR_FILE: &str = "tool.json";
const AGY_MANIFEST_FILE: &str = "plugin.json";
const AGY_MCP_CONFIG_FILE: &str = "mcp_config.json";
const AGY_HOOKS_FILE: &str = "hooks.json";
const AGY_RULES_FILE: &str = "rules/AGENTS.md";
const AGY_SKILL_FILE: &str = "skills/namedrop/SKILL.md";
const PI_MANIFEST_FILE: &str = "package.json";
const PI_ENTRY_FILE: &str = "index.ts";
const PI_IPC_CLIENT_FILE: &str = "ipc-client.ts";
const PI_TOOLS_FILE: &str = "tools.ts";
const HOOK_SCRIPT_FILE: &str = "scripts/user-prompt-submit";
const STOP_SCRIPT_FILE: &str = "scripts/stop";
const SESSION_START_SCRIPT_FILE: &str = "scripts/session-start";
const INSTALLED_COMMAND_MARKER: &str = "<!-- namedrop-installed-command -->";
const SHELL_COMMAND_OWNER_PREFIX: &[u8] = b"#!/bin/sh\n# Managed by Namedrop: shell command.\n";

const SKILL_REFERENCES: [(&str, &str); 4] = [
    (
        "tools.md",
        include_str!("../integrations/references/tools.md"),
    ),
    (
        "handoffs-and-context.md",
        include_str!("../integrations/references/handoffs-and-context.md"),
    ),
    (
        "envelopes-and-cli.md",
        include_str!("../integrations/references/envelopes-and-cli.md"),
    ),
    (
        "troubleshooting.md",
        include_str!("../integrations/references/troubleshooting.md"),
    ),
];

const WORKFLOW_SKILLS: [(&str, &str); 2] = [
    (
        "skills/namedrop-orchestrate/SKILL.md",
        include_str!("../integrations/skills/namedrop-orchestrate/SKILL.md"),
    ),
    (
        "skills/namedrop-doctor/SKILL.md",
        include_str!("../integrations/skills/namedrop-doctor/SKILL.md"),
    ),
];

const SUPPORTED_RUNTIMES: [AgentRuntime; 2] = [AgentRuntime::Pi, AgentRuntime::Agy];

/// Runtime configuration resolved at the CLI boundary. Library callers default
/// to directories under their explicit home, independent of process settings.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct AgentConfigDirectories<'a> {
    pub agy: Option<&'a Path>,
    pub pi: Option<&'a Path>,
}

impl AgentConfigDirectories<'_> {
    pub fn agy(self, home: &Path) -> PathBuf {
        self.agy
            .map_or_else(|| home.join(".gemini/config"), Path::to_owned)
    }

    pub fn pi(self, home: &Path) -> PathBuf {
        self.pi
            .map_or_else(|| home.join(".pi/agent"), Path::to_owned)
    }
}

/// The home and agent config directories a process inherited.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct InheritedDirectories {
    home: Option<PathBuf>,
    agy: Option<PathBuf>,
    pi: Option<PathBuf>,
}

impl InheritedDirectories {
    #[must_use]
    pub fn from_environment() -> Self {
        let non_empty = |name: &str| {
            std::env::var_os(name)
                .filter(|value| !value.is_empty())
                .map(PathBuf::from)
        };
        Self {
            home: non_empty("HOME").filter(|path| path.is_absolute()),
            agy: non_empty("AGY_CONFIG_DIR").or_else(|| non_empty("GEMINI_CONFIG_DIR")),
            pi: non_empty("PI_CODING_AGENT_DIR").or_else(|| non_empty("PI_AGENT_DIR")),
        }
    }

    #[must_use]
    pub fn home(&self) -> Option<&Path> {
        self.home.as_deref()
    }

    #[must_use]
    pub fn agent_config(&self) -> AgentConfigDirectories<'_> {
        AgentConfigDirectories {
            agy: self.agy.as_deref(),
            pi: self.pi.as_deref(),
        }
    }

    #[cfg(test)]
    pub(crate) fn for_home(home: PathBuf) -> Self {
        Self {
            home: Some(home),
            agy: None,
            pi: None,
        }
    }
}

/// The dedicated package directory for one runtime under `home` and `config`.
#[must_use]
pub fn package_directory(
    home: &Path,
    runtime: AgentRuntime,
    config: AgentConfigDirectories<'_>,
) -> PathBuf {
    match runtime {
        AgentRuntime::Agy => config.agy(home).join("plugins/namedrop"),
        AgentRuntime::Pi => config.pi(home).join("extensions/namedrop"),
    }
}

fn user_package_directories(
    home: &Path,
    config: AgentConfigDirectories<'_>,
) -> [(AgentRuntime, PathBuf); 2] {
    SUPPORTED_RUNTIMES.map(|runtime| (runtime, package_directory(home, runtime, config)))
}

/// The disclosure the first activation shows before anything is written, naming
/// the shared user-level targets.
pub fn disclosed_user_package_targets(
    home_directory: Option<&Path>,
    config: AgentConfigDirectories<'_>,
) -> String {
    let Some(home_directory) = home_directory else {
        return "unavailable: no user home directory resolved".to_owned();
    };
    let packages = user_package_directories(home_directory, config)
        .iter()
        .map(|(runtime, directory)| format!("{}: {}", runtime.as_str(), directory.display()))
        .collect::<Vec<_>>()
        .join(", ");
    format!(
        "{packages}, shell command: {}, PATH entries in zsh/bash startup files",
        home_directory.join(".local/bin/namedrop").display()
    )
}

/// What a package install writes outside its state directory.
pub(crate) fn package_targets(home: &Path, config: AgentConfigDirectories<'_>) -> Vec<PathBuf> {
    let mut targets = vec![home.join(".local/bin/namedrop")];
    targets.extend(command::shell_startup_files(home));
    for (_, directory) in user_package_directories(home, config) {
        targets.push(directory);
    }
    targets.push(crate::locator::install_record(home));
    targets
}

/// Read-only hook activation guidance for supported runtimes (`pi` and `agy`).
pub(crate) fn user_hook_activation_guidance(
    home_directory: Option<&Path>,
    config: AgentConfigDirectories<'_>,
    _kind: MuxKind,
) -> Value {
    let pi_path = home_directory.map(|home| package_directory(home, AgentRuntime::Pi, config));
    let agy_path = home_directory.map(|home| package_directory(home, AgentRuntime::Agy, config));
    json!({
        "pi": {
            "status": "loads_next_session",
            "path": pi_path,
            "steps": [
                "Start a new pi session (or reload extensions) in your Rex pane. Verify a request and reply; doctor alone cannot verify hooks."
            ]
        },
        "agy": {
            "status": "loads_next_session",
            "path": agy_path,
            "steps": [
                "Start a new Antigravity (agy) session in your Rex pane. Verify a request and reply; doctor alone cannot verify hooks."
            ]
        }
    })
}

pub fn native_session_setup(agent: AgentRuntime) -> Value {
    let explanation = match agent {
        AgentRuntime::Pi => {
            "Namedrop has no session identity for this Rex pane running pi. Submit the first prompt, then check registration. If identity is still missing after a turn, run Activate Namedrop again and restart pi so it loads the Namedrop extension."
        }
        AgentRuntime::Agy => {
            "Namedrop has no session identity for this Rex pane running Antigravity (agy). Submit the first prompt, then check registration. If identity is still missing after a turn, run Activate Namedrop again and restart agy so it loads the Namedrop plugin."
        }
    };
    json!({
        "status": "session_identity_missing",
        "runtime": agent.as_str(),
        "explanation": explanation,
    })
}

/// Installs one runtime's Agent Integration package under `home` using default
/// agent config directories.
pub fn install_integration_package(
    home: &Path,
    runtime: AgentRuntime,
    executable: &Path,
    state: &Path,
) -> Result<Value, String> {
    install_integration_package_with_config(
        home,
        runtime,
        executable,
        state,
        AgentConfigDirectories::default(),
    )
}

/// Installs one runtime's Agent Integration package under `home` and `config`,
/// writing only where the installed content differs from the packaged content.
///
/// A pre-existing target Namedrop does not own is refused without being
/// followed or modified.
pub fn install_integration_package_with_config(
    home: &Path,
    runtime: AgentRuntime,
    executable: &Path,
    state: &Path,
    config: AgentConfigDirectories<'_>,
) -> Result<Value, String> {
    let PreparedPackage {
        directory,
        subdirs,
        files,
    } = prepare_integration_package(home, runtime, executable, state, config)?;
    fs::create_dir_all(&directory)
        .map_err(|error| conflict(&directory, &format!("cannot be created: {error}")))?;
    for relative in subdirs {
        let path = directory.join(relative);
        fs::create_dir(&path)
            .or_else(|error| {
                if error.kind() == ErrorKind::AlreadyExists {
                    Ok(())
                } else {
                    Err(error)
                }
            })
            .map_err(|error| conflict(&path, &format!("cannot be created: {error}")))?;
    }
    // Publish ownership first so an interrupted refresh can be completed later.
    let mut changed = false;
    for (name, contents, mode) in files {
        changed |= replace_if_changed(&directory.join(name), &contents, mode)?;
    }
    let record = crate::locator::install_record(home);
    if let Err(error) = crate::locator::write_install_record(&record, state) {
        eprintln!(
            "Namedrop could not record its state directory in {}: {error}",
            record.display()
        );
    }
    Ok(json!({
        "runtime": runtime.as_str(),
        "installed": true,
        "path": directory,
        "changed": changed,
    }))
}

struct PreparedPackage {
    directory: PathBuf,
    subdirs: &'static [&'static str],
    files: Vec<(String, String, Option<u32>)>,
}

/// The same ownership, content and permission contract feeds installation and
/// read-only diagnosis. Preparing it never creates directories or files.
fn prepare_integration_package(
    home: &Path,
    runtime: AgentRuntime,
    executable: &Path,
    state: &Path,
    config: AgentConfigDirectories<'_>,
) -> Result<PreparedPackage, String> {
    if !executable.is_absolute() {
        return Err(format!(
            "the {} Agent Integration hook requires an absolute executable path, not {}",
            runtime.as_str(),
            executable.display()
        ));
    }
    if !state.is_absolute() {
        return Err(format!(
            "the {} Agent Integration hook requires an absolute state directory, not {}",
            runtime.as_str(),
            state.display()
        ));
    }
    let directory = verified_package_directory(home, runtime, config)?;
    let package = integration_package(runtime);
    let instructions = installed_instructions(package.instructions, runtime, executable, state)?;

    let mut files = vec![(
        OWNERSHIP_MARKER_FILE.to_owned(),
        ownership_marker(runtime),
        None,
    )];
    let subdirs: &'static [&'static str] = match runtime {
        AgentRuntime::Agy => {
            files.push((AGY_MANIFEST_FILE.to_owned(), agy_manifest(), None));
            files.push((
                AGY_MCP_CONFIG_FILE.to_owned(),
                agy_mcp_config(executable, state)?,
                None,
            ));
            files.push((
                AGY_HOOKS_FILE.to_owned(),
                agy_hooks_manifest(executable, state)?,
                None,
            ));
            let prefix = agy_command_prefix(executable, state)?;
            files.push((AGY_RULES_FILE.to_owned(), agy_rules(&prefix), None));
            files.push((
                "statusline".to_owned(),
                include_str!("../integrations/agy-plugin/statusline")
                    .replace("__NAMEDROP__", &prefix),
                Some(0o700),
            ));
            files.push((AGY_SKILL_FILE.to_owned(), instructions, None));
            for (name, content) in SKILL_REFERENCES {
                files.push((
                    format!("skills/namedrop/references/{name}"),
                    content.to_owned(),
                    None,
                ));
            }
            for (path, content) in WORKFLOW_SKILLS {
                files.push((path.to_owned(), content.to_owned(), None));
            }
            &[
                "rules",
                "skills",
                "skills/namedrop",
                "skills/namedrop/references",
                "skills/namedrop-orchestrate",
                "skills/namedrop-doctor",
            ]
        }
        AgentRuntime::Pi => {
            let descriptor =
                crate::integration::catalog_prose_for(MuxKind::Rex, package.tool_descriptor);
            let prompt_script = hook_script(runtime, executable, state)?;
            let session_script = session_start_script(runtime, executable, state)?;
            let stop = stop_script(executable, state)?;
            files.push((INSTRUCTIONS_FILE.to_owned(), instructions, None));
            for (name, content) in SKILL_REFERENCES {
                files.push((format!("references/{name}"), content.to_owned(), None));
            }
            for (path, content) in WORKFLOW_SKILLS {
                // In the pi package root, core SKILL.md and references/ sit two levels
                // above skills/<workflow>/SKILL.md rather than under skills/namedrop/.
                files.push((
                    path.to_owned(),
                    content.replace("../namedrop/", "../../"),
                    None,
                ));
            }
            files.push((DESCRIPTOR_FILE.to_owned(), descriptor, None));
            files.push((
                SESSION_START_SCRIPT_FILE.to_owned(),
                session_script,
                Some(0o700),
            ));
            files.push((HOOK_SCRIPT_FILE.to_owned(), prompt_script, Some(0o700)));
            files.push((STOP_SCRIPT_FILE.to_owned(), stop, Some(0o700)));
            files.push((PI_MANIFEST_FILE.to_owned(), pi_manifest(), None));
            files.push((
                PI_ENTRY_FILE.to_owned(),
                include_str!("../integrations/pi-extension/index.ts").to_owned(),
                None,
            ));
            files.push((
                PI_IPC_CLIENT_FILE.to_owned(),
                include_str!("../integrations/pi-extension/ipc-client.ts").to_owned(),
                None,
            ));
            files.push((
                PI_TOOLS_FILE.to_owned(),
                include_str!("../integrations/pi-extension/tools.ts").to_owned(),
                None,
            ));
            &[
                "scripts",
                "references",
                "skills",
                "skills/namedrop-orchestrate",
                "skills/namedrop-doctor",
            ]
        }
    };
    verify_owned_plugin_targets(&directory, subdirs, &files)?;
    Ok(PreparedPackage {
        directory,
        subdirs,
        files,
    })
}

pub fn inspect_integration_package(
    home: &Path,
    runtime: AgentRuntime,
    state: &Path,
    config: AgentConfigDirectories<'_>,
) -> Result<(), String> {
    let executable = PathBuf::from(crate::collaboration_executable()?);
    let prepared = prepare_integration_package(home, runtime, &executable, state, config)?;
    for (name, contents, mode) in prepared.files {
        inspect_installed_file(&prepared.directory.join(name), &contents, mode)?;
    }
    Ok(())
}

/// A diagnostic message when the install record names another state directory
/// than an installed `SessionStart` wrapper bakes.
pub(crate) fn install_record_mismatch(
    home: &Path,
    config: AgentConfigDirectories<'_>,
) -> Option<String> {
    let record = crate::locator::install_record(home);
    let recorded = crate::locator::read_install_record(&record)?;
    packages_bake_another_state_with_config(home, &recorded, config).then(|| {
        format!(
            "{} names {}, and an installed hook wrapper writes elsewhere, so Namedrop in a Rex pane would read a directory its hooks never write.",
            record.display(),
            recorded.display()
        )
    })
}

/// Whether an installed `SessionStart` wrapper bakes another state directory
/// than `expected_state`.
pub(crate) fn packages_bake_another_state(home: &Path, expected_state: &Path) -> bool {
    packages_bake_another_state_with_config(home, expected_state, AgentConfigDirectories::default())
}

fn packages_bake_another_state_with_config(
    home: &Path,
    expected_state: &Path,
    config: AgentConfigDirectories<'_>,
) -> bool {
    let Some(expected_str) = expected_state.to_str() else {
        return false;
    };
    let baked = format!("--state-directory {}", shell_single_quote(expected_str));
    let pi_mismatch = fs::read_to_string(
        package_directory(home, AgentRuntime::Pi, config).join(SESSION_START_SCRIPT_FILE),
    )
    .is_ok_and(|wrapper| !wrapper.contains(&baked));
    let agy_dir = package_directory(home, AgentRuntime::Agy, config);
    let agy_hooks_mismatch =
        fs::read_to_string(agy_dir.join(AGY_HOOKS_FILE)).is_ok_and(|manifest| {
            match serde_json::from_str::<Value>(&manifest) {
                Ok(parsed) => {
                    let mut commands = Vec::new();
                    if let Some(specs) = parsed.as_object() {
                        for spec in specs.values().filter_map(Value::as_object) {
                            for entries in spec.values() {
                                for hook in entries.as_array().into_iter().flatten() {
                                    if let Some(cmd) = hook["command"].as_str() {
                                        commands.push(cmd);
                                    }
                                }
                            }
                        }
                    }
                    commands.is_empty() || commands.iter().any(|cmd| !cmd.contains(&baked))
                }
                Err(_) => !manifest.contains(&baked),
            }
        });
    let agy_mcp_mismatch = fs::read_to_string(agy_dir.join(AGY_MCP_CONFIG_FILE))
        .ok()
        .and_then(|text| serde_json::from_str::<Value>(&text).ok())
        .is_some_and(|cfg| {
            cfg["mcpServers"]["namedrop"]["env"]["NAMEDROP_STATE_DIR"].as_str()
                != Some(expected_str)
        });
    pi_mismatch || agy_hooks_mismatch || agy_mcp_mismatch
}

/// Each installed `SessionStart` or `UserPromptSubmit` wrapper that sets no
/// `NAMEDROP_HOOK_RUNTIME`, so its hooks never bind a session in a Rex pane.
pub(crate) fn wrappers_without_runtime(home: &Path) -> Vec<String> {
    let config = AgentConfigDirectories::default();
    let expected = format!("{}=", crate::mux::home::HOOK_RUNTIME);
    let pi_dir = package_directory(home, AgentRuntime::Pi, config);
    let agy_dir = package_directory(home, AgentRuntime::Agy, config);
    [
        pi_dir.join(SESSION_START_SCRIPT_FILE),
        pi_dir.join(HOOK_SCRIPT_FILE),
        agy_dir.join(AGY_HOOKS_FILE),
    ]
    .into_iter()
    .filter(|path| fs::read_to_string(path).is_ok_and(|wrapper| !wrapper.contains(&expected)))
    .map(|path| path.display().to_string())
    .collect()
}

fn inspect_installed_file(path: &Path, expected: &str, mode: Option<u32>) -> Result<(), String> {
    let actual =
        fs::read(path).map_err(|error| conflict(path, &format!("cannot be read: {error}")))?;
    if actual != expected.as_bytes() {
        return Err(conflict(
            path,
            "does not match the current Namedrop executable and state; activate again to refresh it",
        ));
    }
    if let Some(mode) = mode {
        let metadata = fs::metadata(path).map_err(|error| conflict(path, &error.to_string()))?;
        if metadata.permissions().mode() & 0o777 != mode {
            return Err(conflict(
                path,
                "has incorrect permissions; activate again to repair them",
            ));
        }
    }
    Ok(())
}

fn installed_instructions(
    instructions: &str,
    runtime: AgentRuntime,
    executable: &Path,
    state: &Path,
) -> Result<String, String> {
    let instructions = instructions
        .split("<!-- namedrop-hc-only -->")
        .next()
        .unwrap_or(instructions)
        .trim_end()
        .replace("agents or terminals in Herdr", "agents or terminals in Rex")
        .replace(
            "Registration uses that prefix with Herdr flags.",
            "Registration uses that prefix with the location flags shown in the request.",
        );
    let (frontmatter, body) = instructions.split_once("\n---\n").ok_or_else(|| {
        format!(
            "the {} instructions have no frontmatter boundary",
            runtime.as_str()
        )
    })?;
    if !body.contains(INSTALLED_COMMAND_MARKER) {
        return Err(format!(
            "the {} instructions have no installed command marker",
            runtime.as_str()
        ));
    }
    let command_prefix = format!(
        "{} --plugin-state {}",
        shell_single_quote(&executable.to_string_lossy()),
        shell_single_quote(&state.to_string_lossy())
    );
    let body = body.replace(
        INSTALLED_COMMAND_MARKER,
        &format!(
            "Use this exact installed command prefix whenever these instructions name `namedrop`: `{command_prefix}`."
        ),
    );
    let invocation = "Use the installed executable directly with `--plugin-state` and `NAMEDROP_STATE_DIR` before the bound operation. Append `--endpoint`, `--space`, and `--pane` with the exact `NAMEDROP_ENDPOINT`, `NAMEDROP_SPACE_ID`, and `NAMEDROP_PANE_ID` values the delivery's lines or `control.tool.environment` show.";
    let runtime_note = match runtime {
        AgentRuntime::Pi => {
            "pi: Activation installs the Namedrop extension and skill under your pi extensions directory."
        }
        AgentRuntime::Agy => {
            "Antigravity (agy): Activation installs the Namedrop plugin, skill, and hooks under your agy plugins directory."
        }
    };
    Ok(format!(
        "{frontmatter}\n---\n{body}\n## Invocation\n\n{invocation} Keep operation tokens and flags as shown; single-quote literal values. For long JSON, write and verify a file in a separate tool call, then use `--input-json-file <absolute-path>` instead of `--input-json`; retain all bound fields. Use no environment prefix, shell substitution, pipes or wrappers.\n\n{runtime_note}\n"
    ))
}

/// The outcome of refreshing both shared user-level packages for one lifecycle
/// event. A runtime whose package failed must not be registered.
pub(crate) struct IntegrationPackageInstallation {
    outcomes: Vec<(AgentRuntime, Result<PathBuf, String>)>,
    /// Why the registered Rex module could not be rewritten. The module is no
    /// agent package, so its failure leaves both outcomes as they are.
    module: Option<String>,
}

impl IntegrationPackageInstallation {
    pub(crate) fn module_error(&self) -> Option<&str> {
        self.module.as_deref()
    }

    pub(crate) fn failed(&self, runtime: AgentRuntime) -> bool {
        self.outcomes
            .iter()
            .any(|(candidate, outcome)| *candidate == runtime && outcome.is_err())
    }

    pub(crate) fn report(
        &self,
        home_directory: Option<&Path>,
        _state: &Path,
        config: AgentConfigDirectories<'_>,
    ) -> Value {
        let mut report = serde_json::Map::new();
        for (runtime, outcome) in &self.outcomes {
            report.insert(
                runtime.as_str().to_owned(),
                json!({
                    "installed": outcome.is_ok(),
                    "path": home_directory.map(|home| package_directory(home, *runtime, config)),
                    "error": outcome.as_ref().err(),
                    "hook_verification": "unverified",
                    "configuration": if outcome.is_err() {
                        "installation_failed"
                    } else {
                        "loads_next_session"
                    },
                }),
            );
        }
        Value::Object(report)
    }

    pub(crate) fn hook_activation(
        &self,
        home_directory: Option<&Path>,
        config: AgentConfigDirectories<'_>,
        kind: MuxKind,
    ) -> Value {
        let mut guidance = user_hook_activation_guidance(home_directory, config, kind);
        for (runtime, outcome) in &self.outcomes {
            if let Err(error) = outcome {
                guidance[runtime.as_str()] = json!({
                    "status": "installation_failed",
                    "error": error,
                    "steps": ["Resolve the reported installation conflict, then activate Namedrop again."],
                });
            }
        }
        guidance
    }
}

/// Refreshes both shared user-level Agent Integration packages (`pi` and `agy`)
/// before onboarding. A failed package does not fail the lifecycle event: it
/// blocks onboarding for that runtime and leaves one durable Integration
/// Registration Attention Item naming the failed target.
pub(crate) fn refresh_user_integration_packages<M, C, I>(
    runtime: &LifecycleRuntime<'_, M, C, I>,
    discovered: &DiscoveredWorktree,
) -> Result<IntegrationPackageInstallation, String>
where
    M: crate::mux::Mux,
    C: crate::Clock,
    I: crate::IdGenerator,
{
    let executable = crate::collaboration_executable().map(PathBuf::from);
    let outcomes = SUPPORTED_RUNTIMES.map(|agent_runtime| {
        let outcome = match (runtime.home_directory, &executable) {
            (Some(home_directory), Ok(executable)) => install_integration_package_with_config(
                home_directory,
                agent_runtime,
                executable,
                runtime.state_directory,
                runtime.agent_config,
            )
            .map(|_| package_directory(home_directory, agent_runtime, runtime.agent_config)),
            (None, _) => Err(
                "no user home directory is available for the shared Agent Integration package"
                    .to_owned(),
            ),
            (_, Err(error)) => Err(error.clone()),
        };
        (agent_runtime, outcome)
    });
    let module = match (runtime.home_directory, &executable) {
        (Some(home), Ok(executable)) => {
            crate::rex_ui::refresh(home, executable, runtime.state_directory).err()
        }
        _ => None,
    };
    let namespace = discovered.namespace(runtime.session_socket_id);
    let attribution = MutationAttribution::new(
        crate::ActorKind::Plugin,
        "namedrop-integration-install",
        runtime.clock.now_unix_ms(),
    );
    StateStore::open(runtime.state_directory)
        .map_err(|error| error.to_string())?
        .transaction(|transaction| {
            for (agent_runtime, outcome) in &outcomes {
                let source_id = integration_package_attention_source(*agent_runtime);
                match outcome {
                    Ok(_) => {
                        transaction.resolve_attention_source(
                            &namespace,
                            AttentionSourceKind::IntegrationRegistration,
                            &source_id,
                            &attribution,
                        )?;
                    }
                    Err(error) => {
                        transaction.open_attention_item(
                            &namespace,
                            &AttentionItemDraft {
                                id: AttentionItemId::new(format!("attention-{source_id}")),
                                source_kind: AttentionSourceKind::IntegrationRegistration,
                                source_id: source_id.clone(),
                                summary: format!(
                                    "The {} Agent Integration package could not be installed, so this runtime cannot register and its queued work stays queued: {error}",
                                    agent_runtime.as_str()
                                ),
                            },
                            &attribution,
                        )?;
                    }
                }
            }
            Ok(())
        })
        .map_err(|error| error.to_string())?;
    Ok(IntegrationPackageInstallation {
        outcomes: outcomes.into_iter().collect(),
        module,
    })
}

/// The durable per-runtime readiness record a failed refresh opens and a
/// successful refresh resolves.
pub(crate) fn integration_package_attention_source(runtime: AgentRuntime) -> String {
    format!(
        "{}{}",
        crate::INTEGRATION_PACKAGE_ATTENTION_SOURCE_PREFIX,
        runtime.as_str()
    )
}

fn ownership_marker(runtime: AgentRuntime) -> String {
    format!(
        "{}\n",
        json!({
            "owner": PACKAGE_OWNER,
            "protocol_version": crate::INTEGRATION_PROTOCOL_VERSION,
            "runtime": runtime.as_str(),
        })
    )
}

fn agy_manifest() -> String {
    let manifest = json!({
        "name": PACKAGE_OWNER,
        "version": env!("CARGO_PKG_VERSION"),
        "description": "Name and @mention pi, agy, and terminal panes inside Rex and Rex Rune.",
    });
    format!(
        "{}\n",
        serde_json::to_string_pretty(&manifest).expect("plugin.json serializes")
    )
}

fn agy_mcp_config(executable: &Path, state_directory: &Path) -> Result<String, String> {
    let executable = executable.to_str().ok_or_else(|| {
        format!(
            "collaboration executable path is not valid UTF-8: {}",
            executable.display()
        )
    })?;
    let state_directory = state_directory.to_str().ok_or_else(|| {
        format!(
            "collaboration state directory path is not valid UTF-8: {}",
            state_directory.display()
        )
    })?;
    let config = json!({
        "mcpServers": {
            "namedrop": {
                "command": executable,
                "args": ["mcp"],
                "env": {
                    "NAMEDROP_STATE_DIR": state_directory,
                }
            }
        }
    });
    Ok(format!(
        "{}\n",
        serde_json::to_string_pretty(&config).map_err(|error| error.to_string())?
    ))
}

fn agy_hooks_manifest(executable: &Path, state_directory: &Path) -> Result<String, String> {
    let executable = shell_single_quote(executable.to_str().ok_or_else(|| {
        format!(
            "collaboration executable path is not valid UTF-8: {}",
            executable.display()
        )
    })?);
    let state = shell_single_quote(state_directory.to_str().ok_or_else(|| {
        format!(
            "collaboration state directory path is not valid UTF-8: {}",
            state_directory.display()
        )
    })?);
    let hook_cmd = |event: &str, prefix: &str| {
        format!(
            "{prefix}{}={} {executable} hook agy {event} --state-directory {state}",
            crate::mux::home::HOOK_RUNTIME,
            AgentRuntime::Agy.as_str(),
        )
    };
    let manifest = json!({
        "namedrop": {
            "SessionStart": [{
                "type": "command",
                "command": hook_cmd("session-start", ""),
                "timeout": 10,
            }],
            "PreInvocation": [{
                "type": "command",
                "command": hook_cmd("pre-invocation", ""),
                "timeout": 10,
            }],
            "Stop": [{
                "type": "command",
                "command": hook_cmd("stop", "NAMEDROP_REX_TIMEOUT_MS=250 "),
                "timeout": 2,
            }],
        }
    });
    Ok(format!(
        "{}\n",
        serde_json::to_string_pretty(&manifest).map_err(|error| error.to_string())?
    ))
}

fn agy_command_prefix(executable: &Path, state_directory: &Path) -> Result<String, String> {
    let executable = executable.to_str().ok_or_else(|| {
        format!(
            "collaboration executable path is not valid UTF-8: {}",
            executable.display()
        )
    })?;
    let state_directory = state_directory.to_str().ok_or_else(|| {
        format!(
            "collaboration state directory path is not valid UTF-8: {}",
            state_directory.display()
        )
    })?;
    Ok(format!(
        "{} --plugin-state {}",
        shell_single_quote(executable),
        shell_single_quote(state_directory)
    ))
}

fn agy_rules(prefix: &str) -> String {
    let base = include_str!("../integrations/agy-plugin/rules/AGENTS.md").trim_end();
    format!(
        "{base}\n\n## Installed CLI Prefix\n\nWhen invoking the CLI directly instead of MCP tools, use `{prefix}`.\n"
    )
}

fn pi_manifest() -> String {
    let manifest = json!({
        "name": "@caioniehues/pi-namedrop",
        "version": env!("CARGO_PKG_VERSION"),
        "private": true,
        "type": "module",
        "description": "Name and @mention pi, agy, and terminal panes inside Rex and Rex Rune.",
        "pi": {
            "extensions": ["./index.ts"],
            "skills": [
                "./SKILL.md",
                "./skills/namedrop-orchestrate/SKILL.md",
                "./skills/namedrop-doctor/SKILL.md",
            ],
        },
        "peerDependencies": {
            "@earendil-works/pi-agent-core": "*",
            "@earendil-works/pi-ai": "*",
            "@earendil-works/pi-coding-agent": "*",
            "@earendil-works/pi-tui": "*",
            "typebox": "*"
        }
    });
    format!(
        "{}\n",
        serde_json::to_string_pretty(&manifest).expect("package.json serializes")
    )
}

pub fn remove_all(
    home: &Path,
    state: &Path,
    config: AgentConfigDirectories<'_>,
) -> Result<Value, String> {
    let mut removed_packages = Vec::new();
    for agent in SUPPORTED_RUNTIMES {
        let directory = package_directory(home, agent, config);
        if directory.exists() {
            if fs::read_dir(&directory)
                .map_err(|error| error.to_string())?
                .next()
                .is_some()
            {
                verified_package_directory(home, agent, config)?;
                for entry in fs::read_dir(&directory).map_err(|error| error.to_string())? {
                    let entry = entry.map_err(|error| error.to_string())?;
                    if entry.file_name() == OWNERSHIP_MARKER_FILE {
                        continue;
                    }
                    let kind = entry.file_type().map_err(|error| error.to_string())?;
                    if kind.is_dir() {
                        fs::remove_dir_all(entry.path())
                    } else {
                        fs::remove_file(entry.path())
                    }
                    .map_err(|error| error.to_string())?;
                }
                fs::remove_file(directory.join(OWNERSHIP_MARKER_FILE))
                    .map_err(|error| error.to_string())?;
            }
            fs::remove_dir(&directory).map_err(|error| error.to_string())?;
            removed_packages.push(directory);
        }
    }
    let shell_path = home.join(".local/bin/namedrop");
    let shell_command_removed = if fs::symlink_metadata(&shell_path)
        .is_ok_and(|metadata| metadata.is_file())
        && fs::read(&shell_path).is_ok_and(|bytes| bytes.starts_with(SHELL_COMMAND_OWNER_PREFIX))
    {
        command::remove_shell_command(home, state)?
    } else {
        false
    };
    let record = crate::locator::install_record(home);
    let mut install_record_removed = false;
    if crate::locator::read_install_record(&record).as_deref() == Some(state) {
        fs::remove_file(&record).map_err(|error| error.to_string())?;
        install_record_removed = true;
    }
    Ok(json!({
        "removed_packages": removed_packages,
        "shell_command_removed": shell_command_removed,
        "install_record_removed": install_record_removed,
    }))
}

fn stop_script(executable: &Path, state_directory: &Path) -> Result<String, String> {
    let executable = shell_single_quote(
        executable
            .to_str()
            .ok_or("hook executable path is not UTF-8")?,
    );
    let state = shell_single_quote(
        state_directory
            .to_str()
            .ok_or("hook state path is not UTF-8")?,
    );
    Ok(format!(
        "#!/bin/sh\nexec >/dev/null 2>&1\nNAMEDROP_REX_TIMEOUT_MS=250 {executable} hook stop --state-directory {state} <&0 >/dev/null 2>&1\nexit 0\n"
    ))
}

fn hook_script(
    runtime: AgentRuntime,
    executable: &Path,
    state_directory: &Path,
) -> Result<String, String> {
    let executable = executable.to_str().ok_or_else(|| {
        format!(
            "collaboration executable path is not valid UTF-8: {}",
            executable.display()
        )
    })?;
    let state_directory = state_directory.to_str().ok_or_else(|| {
        format!(
            "collaboration state directory path is not valid UTF-8: {}",
            state_directory.display()
        )
    })?;
    let mut safe_context = crate::hook::failed_handoff_hook_outputs()
        .iter()
        .map(|output| {
            format!(
                "if [ \"$output\" = {} ]; then\n  printf '%s' \"$output\"\nfi\n",
                shell_single_quote(&output.to_string())
            )
        })
        .collect::<String>();
    for marker in [crate::persona::ROSTER_MARKER, crate::hook::DELIVERY_MARKER] {
        safe_context.push_str(&forward_marked_context("UserPromptSubmit", marker));
    }
    Ok(format!(
        "#!/bin/sh\noutput=$({}={} {} hook user-prompt-submit --state-directory {} 2>/dev/null) || exit 0\nif [ \"$output\" = '{{\"decision\":\"block\",\"reason\":\"Collaboration message sent.\"}}' ]; then\n  printf '%s' \"$output\"\n  exit 0\nfi\n{}exit 0\n",
        crate::mux::home::HOOK_RUNTIME,
        runtime.as_str(),
        shell_single_quote(executable),
        shell_single_quote(state_directory),
        safe_context,
    ))
}

/// The shell that forwards one dynamic context, recognized by the serialized
/// text either side of its fixed marker, which no other output carries.
fn forward_marked_context(event: &str, marker: &str) -> String {
    let (opening, closing) = crate::hook::context_bounds(event, marker);
    format!(
        "case \"$output\" in\n  {}*{}) printf '%s' \"$output\" ;;\nesac\n",
        shell_single_quote(&opening),
        shell_single_quote(&closing),
    )
}

/// The session-start wrapper. It forwards the Namedrop selection policy.
fn session_start_script(
    runtime: AgentRuntime,
    executable: &Path,
    state_directory: &Path,
) -> Result<String, String> {
    let executable = executable.to_str().ok_or_else(|| {
        format!(
            "collaboration executable path is not valid UTF-8: {}",
            executable.display()
        )
    })?;
    let state_directory = state_directory.to_str().ok_or_else(|| {
        format!(
            "collaboration state directory path is not valid UTF-8: {}",
            state_directory.display()
        )
    })?;
    Ok(format!(
        "#!/bin/sh\noutput=$({}={} {} hook session-start --state-directory {} 2>/dev/null) || exit 0\n{}exit 0\n",
        crate::mux::home::HOOK_RUNTIME,
        runtime.as_str(),
        shell_single_quote(executable),
        shell_single_quote(state_directory),
        forward_marked_context("SessionStart", crate::persona::POLICY_MARKER),
    ))
}

pub fn shell_single_quote(value: &str) -> String {
    format!("'{}'", value.replace('\'', r#"'"'"'"#))
}

fn verify_owned_plugin_targets(
    directory: &Path,
    subdirs: &[&str],
    files: &[(String, String, Option<u32>)],
) -> Result<(), String> {
    for relative in subdirs {
        let path = directory.join(relative);
        match fs::symlink_metadata(&path) {
            Ok(metadata) if metadata.is_symlink() => {
                return Err(conflict(&path, "is a symbolic link"));
            }
            Ok(metadata) if !metadata.is_dir() => {
                return Err(conflict(&path, "is not a directory"));
            }
            Ok(_) => {}
            Err(error) if error.kind() == ErrorKind::NotFound => {}
            Err(error) => return Err(conflict(&path, &format!("cannot be inspected: {error}"))),
        }
    }
    for (relative, _, _) in files {
        let path = directory.join(relative);
        match fs::symlink_metadata(&path) {
            Ok(metadata) if metadata.is_symlink() => {
                return Err(conflict(&path, "is a symbolic link"));
            }
            Ok(metadata) if !metadata.is_file() => {
                return Err(conflict(&path, "is not a regular file"));
            }
            Ok(_) => {}
            Err(error) if error.kind() == ErrorKind::NotFound => {}
            Err(error) => return Err(conflict(&path, &format!("cannot be inspected: {error}"))),
        }
    }
    Ok(())
}

/// Refuses every unowned target before anything is written, so a conflict never
/// follows or modifies what it found.
fn verified_package_directory(
    home: &Path,
    runtime: AgentRuntime,
    config: AgentConfigDirectories<'_>,
) -> Result<PathBuf, String> {
    if !home.is_absolute() {
        return Err(format!(
            "the {} Agent Integration package requires an absolute installation root, not {}",
            runtime.as_str(),
            home.display()
        ));
    }
    let directory = package_directory(home, runtime, config);
    if !directory.is_absolute() {
        return Err(format!(
            "the {} Agent Integration package requires an absolute target directory, not {}",
            runtime.as_str(),
            directory.display()
        ));
    }
    let (base, relative_components): (PathBuf, Vec<std::ffi::OsString>) =
        if let Ok(relative) = directory.strip_prefix(home) {
            (
                home.to_path_buf(),
                relative
                    .components()
                    .map(|component| component.as_os_str().to_owned())
                    .collect(),
            )
        } else {
            let base = match runtime {
                AgentRuntime::Agy => config.agy(home),
                AgentRuntime::Pi => config.pi(home),
            };
            let rel = match runtime {
                AgentRuntime::Agy => vec!["plugins".into(), "namedrop".into()],
                AgentRuntime::Pi => vec!["extensions".into(), "namedrop".into()],
            };
            (base, rel)
        };
    let mut path = base;
    for component in relative_components {
        path.push(component);
        match fs::symlink_metadata(&path) {
            Ok(metadata) if metadata.is_symlink() => {
                return Err(conflict(&path, "is a symbolic link"));
            }
            Ok(metadata) if !metadata.is_dir() => {
                return Err(conflict(&path, "is not a directory"));
            }
            Ok(_) => {}
            Err(error) if error.kind() == ErrorKind::NotFound => break,
            Err(error) => return Err(conflict(&path, &format!("cannot be inspected: {error}"))),
        }
    }
    if fs::symlink_metadata(&directory).is_ok() {
        verify_ownership(&directory)?;
    }
    Ok(directory)
}

/// A pre-existing package directory is only refreshed when it carries
/// Namedrop's ownership marker as a regular file naming `namedrop` as owner.
fn verify_ownership(directory: &Path) -> Result<(), String> {
    let marker = directory.join(OWNERSHIP_MARKER_FILE);
    let owned = fs::symlink_metadata(&marker).is_ok_and(|metadata| metadata.is_file())
        && fs::read_to_string(&marker)
            .ok()
            .and_then(|contents| serde_json::from_str::<Value>(&contents).ok())
            .and_then(|marker| {
                marker
                    .get("owner")
                    .and_then(Value::as_str)
                    .map(str::to_owned)
            })
            .is_some_and(|owner| owner == PACKAGE_OWNER);
    if !owned {
        return Err(conflict(
            directory,
            &format!("already exists without the {PACKAGE_OWNER} ownership marker"),
        ));
    }
    Ok(())
}

/// Replaces one owned file by staging it and renaming it over the target, and
/// only when its content or mode differs, returning `Ok(true)` if the file was
/// created or updated and `Ok(false)` if already current.
pub(crate) fn replace_if_changed(
    path: &Path,
    content: &str,
    mode: Option<u32>,
) -> Result<bool, String> {
    match fs::symlink_metadata(path) {
        Ok(metadata) if metadata.is_symlink() => {
            return Err(conflict(path, "is a symbolic link"));
        }
        Ok(metadata) if !metadata.is_file() => {
            return Err(conflict(path, "is not a regular file"));
        }
        _ => {}
    }
    if fs::read(path).is_ok_and(|installed| installed == content.as_bytes()) {
        if let Some(mode) = mode {
            let permissions = fs::metadata(path)
                .map_err(|error| conflict(path, &format!("cannot be inspected: {error}")))?
                .permissions();
            if permissions.mode() & 0o7777 != mode {
                fs::set_permissions(path, fs::Permissions::from_mode(mode)).map_err(|error| {
                    conflict(path, &format!("permissions cannot be updated: {error}"))
                })?;
                return Ok(true);
            }
        }
        return Ok(false);
    }
    let staged = staging_path(path)?;
    let mut options = fs::OpenOptions::new();
    options.write(true).create_new(true);
    if let Some(mode) = mode {
        options.mode(mode);
    }
    let staged_result = options
        .open(&staged)
        .and_then(|mut file| {
            file.write_all(content.as_bytes())?;
            if let Some(mode) = mode {
                file.set_permissions(fs::Permissions::from_mode(mode))?;
            }
            file.sync_all()
        })
        .and_then(|()| fs::rename(&staged, path));
    if let Err(error) = staged_result {
        let _ = fs::remove_file(&staged);
        return Err(conflict(path, &format!("cannot be replaced: {error}")));
    }
    if let Some(parent) = path.parent() {
        fs::File::open(parent)
            .and_then(|dir| dir.sync_all())
            .map_err(|error| {
                conflict(
                    path,
                    &format!("was replaced but directory sync failed: {error}"),
                )
            })?;
    }
    Ok(true)
}

/// A staging name inside the target's parent directory, so the replacement
/// rename is atomic and concurrent installers cannot stage over each other.
fn staging_path(target: &Path) -> Result<PathBuf, String> {
    static NEXT_STAGED: AtomicU64 = AtomicU64::new(1);
    let name = target
        .file_name()
        .and_then(|name| name.to_str())
        .ok_or_else(|| conflict(target, "has no file name"))?;
    Ok(target.with_file_name(format!(
        ".{name}.{}-{}.staged",
        std::process::id(),
        NEXT_STAGED.fetch_add(1, Ordering::Relaxed)
    )))
}

fn conflict(path: &Path, reason: &str) -> String {
    format!("{} {reason}", path.display())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_root(tag: &str) -> PathBuf {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let root = std::env::temp_dir().join(format!(
            "namedrop-install-{tag}-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(&root).unwrap();
        root
    }

    #[test]
    fn package_directories_resolve_pi_and_agy_defaults_and_overrides() {
        let home = Path::new("/home/dev");
        let defaults = AgentConfigDirectories::default();
        assert_eq!(
            package_directory(home, AgentRuntime::Pi, defaults),
            PathBuf::from("/home/dev/.pi/agent/extensions/namedrop")
        );
        assert_eq!(
            package_directory(home, AgentRuntime::Agy, defaults),
            PathBuf::from("/home/dev/.gemini/config/plugins/namedrop")
        );
        let custom = AgentConfigDirectories {
            agy: Some(Path::new("/opt/agy")),
            pi: Some(Path::new("/opt/pi")),
        };
        assert_eq!(
            package_directory(home, AgentRuntime::Pi, custom),
            PathBuf::from("/opt/pi/extensions/namedrop")
        );
        assert_eq!(
            package_directory(home, AgentRuntime::Agy, custom),
            PathBuf::from("/opt/agy/plugins/namedrop")
        );
    }

    #[test]
    fn install_inspect_and_remove_round_trip_for_pi_and_agy() {
        let root = temp_root("round-trip");
        let home = root.join("home");
        let state = root.join("state");
        fs::create_dir_all(&home).unwrap();
        fs::create_dir_all(&state).unwrap();
        let executable = root.join("namedrop");
        fs::write(&executable, "#!/bin/sh\n").unwrap();
        let config = AgentConfigDirectories::default();

        for runtime in SUPPORTED_RUNTIMES {
            let installed =
                install_integration_package(&home, runtime, &executable, &state).unwrap();
            assert_eq!(installed["runtime"], runtime.as_str());
            assert_eq!(installed["installed"], true);
            assert_eq!(installed["changed"], true);

            let second = install_integration_package(&home, runtime, &executable, &state).unwrap();
            assert_eq!(second["changed"], false);

            let dir = package_directory(&home, runtime, config);
            assert!(dir.join(OWNERSHIP_MARKER_FILE).is_file());
            match runtime {
                AgentRuntime::Pi => {
                    assert!(dir.join(INSTRUCTIONS_FILE).is_file());
                    for (name, _) in SKILL_REFERENCES {
                        assert!(dir.join("references").join(name).is_file());
                    }
                    for (path, _) in WORKFLOW_SKILLS {
                        let text = fs::read_to_string(dir.join(path)).unwrap();
                        assert!(text.contains("../../SKILL.md"), "{path}: {text}");
                        assert!(!text.contains("../namedrop/"), "{path}: {text}");
                    }
                    let pkg: Value = serde_json::from_str(
                        &fs::read_to_string(dir.join(PI_MANIFEST_FILE)).unwrap(),
                    )
                    .unwrap();
                    assert_eq!(
                        pkg["pi"]["skills"],
                        json!([
                            "./SKILL.md",
                            "./skills/namedrop-orchestrate/SKILL.md",
                            "./skills/namedrop-doctor/SKILL.md"
                        ])
                    );
                    assert!(dir.join(DESCRIPTOR_FILE).is_file());
                    assert!(dir.join(SESSION_START_SCRIPT_FILE).is_file());
                    assert!(dir.join(HOOK_SCRIPT_FILE).is_file());
                    assert!(dir.join(STOP_SCRIPT_FILE).is_file());
                    assert!(dir.join(PI_MANIFEST_FILE).is_file());
                    assert!(dir.join(PI_ENTRY_FILE).is_file());
                }
                AgentRuntime::Agy => {
                    assert!(dir.join(AGY_MANIFEST_FILE).is_file());
                    assert!(dir.join(AGY_MCP_CONFIG_FILE).is_file());
                    assert!(dir.join(AGY_HOOKS_FILE).is_file());
                    assert!(dir.join("statusline").is_file());
                    assert!(dir.join(AGY_RULES_FILE).is_file());
                    assert!(dir.join(AGY_SKILL_FILE).is_file());
                    for (name, _) in SKILL_REFERENCES {
                        assert!(dir.join("skills/namedrop/references").join(name).is_file());
                    }
                    for (path, _) in WORKFLOW_SKILLS {
                        let text = fs::read_to_string(dir.join(path)).unwrap();
                        assert!(text.contains("../namedrop/SKILL.md"), "{path}: {text}");
                    }
                    let mcp: Value = serde_json::from_str(
                        &fs::read_to_string(dir.join(AGY_MCP_CONFIG_FILE)).unwrap(),
                    )
                    .unwrap();
                    assert_eq!(
                        mcp["mcpServers"]["namedrop"]["command"],
                        executable.to_str().unwrap()
                    );
                    assert_eq!(mcp["mcpServers"]["namedrop"]["args"], json!(["mcp"]));
                    assert_eq!(
                        mcp["mcpServers"]["namedrop"]["env"]["NAMEDROP_STATE_DIR"],
                        state.to_str().unwrap()
                    );
                    let hooks: Value = serde_json::from_str(
                        &fs::read_to_string(dir.join(AGY_HOOKS_FILE)).unwrap(),
                    )
                    .unwrap();
                    assert!(hooks.get("hooks").is_none(), "{hooks}");
                    for (event, needle) in [
                        ("SessionStart", "hook agy session-start"),
                        ("PreInvocation", "hook agy pre-invocation"),
                        ("Stop", "hook agy stop"),
                    ] {
                        assert!(
                            hooks["namedrop"][event][0].get("hooks").is_none(),
                            "{event}: {hooks}"
                        );
                        assert!(
                            hooks["namedrop"][event][0]["command"]
                                .as_str()
                                .unwrap()
                                .contains(needle),
                            "{event}: {hooks}"
                        );
                    }
                }
            }
        }

        assert!(!packages_bake_another_state(&home, &state));
        assert!(packages_bake_another_state(&home, Path::new("/elsewhere")));
        assert!(install_record_mismatch(&home, config).is_none());
        assert!(wrappers_without_runtime(&home).is_empty());

        let agy_hooks = package_directory(&home, AgentRuntime::Agy, config).join(AGY_HOOKS_FILE);
        let original_agy_hooks = fs::read(&agy_hooks).unwrap();
        fs::write(
            &agy_hooks,
            json!({
                "hooks": {
                    "SessionStart": [{"hooks": [{"type": "command", "command": format!("--state-directory '{}'", state.display())}]}]
                }
            })
            .to_string(),
        )
        .unwrap();
        assert!(packages_bake_another_state(&home, &state));
        fs::write(&agy_hooks, original_agy_hooks).unwrap();

        crate::locator::write_install_record(
            &crate::locator::install_record(&home),
            Path::new("/elsewhere"),
        )
        .unwrap();
        assert!(install_record_mismatch(&home, config).is_some());

        crate::locator::write_install_record(&crate::locator::install_record(&home), &state)
            .unwrap();
        let removed = remove_all(&home, &state, config).unwrap();
        assert_eq!(removed["removed_packages"].as_array().unwrap().len(), 2);
        assert_eq!(removed["install_record_removed"], true);
        for runtime in SUPPORTED_RUNTIMES {
            assert!(!package_directory(&home, runtime, config).exists());
        }

        fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn context_and_stop_wrappers_set_rex_runtime_and_timeout() {
        for runtime in SUPPORTED_RUNTIMES {
            let prompt = hook_script(runtime, Path::new("/x/namedrop"), Path::new("/s")).unwrap();
            assert!(
                prompt.contains(&format!(
                    "NAMEDROP_HOOK_RUNTIME={} '/x/namedrop' hook user-prompt-submit --state-directory '/s'",
                    runtime.as_str()
                )),
                "{prompt}"
            );
            let session =
                session_start_script(runtime, Path::new("/x/namedrop"), Path::new("/s")).unwrap();
            assert!(
                session.contains(&format!(
                    "NAMEDROP_HOOK_RUNTIME={} '/x/namedrop' hook session-start --state-directory '/s'",
                    runtime.as_str()
                )),
                "{session}"
            );
        }
        let stop = stop_script(Path::new("/x/namedrop"), Path::new("/s")).unwrap();
        assert!(stop.contains("NAMEDROP_REX_TIMEOUT_MS=250"));
        assert!(!stop.contains("HERDR"));
    }
}
