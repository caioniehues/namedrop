use super::{CONFIG_LINE, MANAGED_LINE, registration};
use crate::{
    AgentRuntime, Clock, InheritedDirectories, SystemClock,
    mux::{Endpoint, home::Inherited},
};
use serde_json::{Value, json};
use std::{
    fs,
    os::unix::fs::PermissionsExt,
    path::{Path, PathBuf},
    sync::atomic::{AtomicU64, Ordering},
    time::{Duration, Instant},
};

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum Line {
    Inserted,
    Present,
    Printed,
    Removed,
}
impl Line {
    fn word(self) -> &'static str {
        match self {
            Self::Inserted => "inserted",
            Self::Present => "present",
            Self::Printed => "printed",
            Self::Removed => "removed",
        }
    }
}

pub(super) fn has_line(bytes: &[u8]) -> bool {
    bytes
        .split(|b| *b == b'\n')
        .any(|line| std::str::from_utf8(line).is_ok_and(|line| line.trim() == CONFIG_LINE))
}

fn line_state(bytes: &[u8], previous: Option<&str>, regular: bool, print: bool) -> Line {
    if has_line(bytes) {
        // A line the person added back after removing it is the inserted
        // line again, as the refresh and Doctor read it.
        return if matches!(previous, Some("inserted" | "removed")) {
            Line::Inserted
        } else {
            Line::Present
        };
    }
    if matches!(previous, Some("inserted" | "removed")) {
        return Line::Removed;
    }
    if print || !regular {
        Line::Printed
    } else {
        Line::Inserted
    }
}

pub fn confirm_remove(input: &Value) -> Result<(), String> {
    if input["confirmed"] != true {
        return Err("removal requires confirmation: namedrop install --remove --input-json '{\"confirmed\":true}' removes the registered Rex module, inserted init.lua line, shared agent packages, shell command and install record, while preserving the state directory.".into());
    }
    Ok(())
}

pub fn install(
    state: &Path,
    directories: &InheritedDirectories,
    inherited: &dyn Inherited,
    print: bool,
    input: Value,
) -> Result<Value, String> {
    let home = directories
        .home()
        .ok_or("Namedrop install needs an absolute HOME")?;
    let Target {
        server: live_server,
        config,
        module,
    } = resolve_target(home, inherited, |error| {
        format!(
            "Start Rex, or set REX_SERVER to its Unix socket, then run namedrop install again.{}",
            error.map(|e| format!(" {e}")).unwrap_or_default()
        )
    })?;
    let launcher = PathBuf::from(crate::collaboration_executable()?);
    if input["confirmed"] != true {
        let writes = targets(home, directories.agent_config(), &config, &module)
            .iter()
            .map(|(what, path)| format!("{what}: {}", path.display()))
            .collect::<Vec<_>>()
            .join("; ");
        return Err(format!(
            "installation requires confirmation: state_directory={}, launcher={}, first line of the config {}, and {writes}. Run namedrop install --input-json '{{\"confirmed\":true}}'.",
            state.display(),
            launcher.display(),
            CONFIG_LINE,
        ));
    }
    crate::install::transaction::first(
        home,
        state,
        directories.agent_config(),
        &crate::locator::rex_registration(home),
        vec![module.clone()],
        |transaction| {
            managed_module(&module)?;
            if let Some(live) = &live_server {
                let baseline = rpc(&live.endpoint, "server.config_reload", None)?;
                if crate::mux::rex::config_errors(&baseline) {
                    return Err(format!(
                        "Rex's unedited configuration failed: {baseline}. Add {CONFIG_LINE} to {} after repairing it. No config was edited.",
                        config.display()
                    ));
                }
            }
            let (shell, edit, record, line, reason, saved) = transaction.write(|| {
                crate::locator::write_install_record(&crate::locator::install_record(home), state)
                    .map_err(|error| error.to_string())?;
                managed_module(&module)?;
                let mut record = registration(home)?.unwrap_or_else(|| json!({}));
                let metadata = fs::symlink_metadata(&config);
                let regular = match &metadata {
                    Ok(m) => m.is_file(),
                    Err(e) if e.kind() == std::io::ErrorKind::NotFound => live_server
                        .as_ref()
                        .is_none_or(|live| live.keymap["config"]["exists"] == false),
                    Err(e) => return Err(e.to_string()),
                };
                let bytes = match fs::read(&config) {
                    Ok(bytes) => bytes,
                    Err(e) if e.kind() == std::io::ErrorKind::NotFound => Vec::new(),
                    Err(e) if !regular => {
                        let _ = e;
                        Vec::new()
                    }
                    Err(e) => {
                        return Err(format!(
                            "Namedrop could not read {}: {e}. Nothing was changed. Make the file readable, or put {CONFIG_LINE} on its own line in it, then run namedrop install again.",
                            config.display()
                        ));
                    }
                };
                let previous = (record["config"] == json!(config))
                    .then(|| record["line"].as_str())
                    .flatten();
                let mut line = line_state(&bytes, previous, regular, print);
                let mut reason = match line {
                    Line::Printed if print => {
                        Some("namedrop install --print-config edits no Rex config file.".to_owned())
                    }
                    Line::Printed => Some(format!(
                        "{} is {}, and Namedrop edits only a regular file.",
                        config.display(),
                        if metadata.as_ref().is_ok_and(fs::Metadata::is_symlink) {
                            "a symbolic link"
                        } else {
                            "not a regular file"
                        }
                    )),
                    Line::Removed => Some(format!(
                        "The line Namedrop inserted was removed from {}, and Namedrop never adds it again.",
                        config.display()
                    )),
                    Line::Inserted | Line::Present => None,
                };
                let shell =
                    install_packages(home, state, &launcher, directories.agent_config())?;
                if let Some(parent) = module.parent() {
                    fs::create_dir_all(parent).map_err(|e| e.to_string())?;
                }
                crate::install::replace_if_changed(
                    &module,
                    &super::module_text(&launcher, state)?,
                    Some(0o600),
                )?;
                let edit = if !print && line == Line::Inserted && !has_line(&bytes) {
                    let newline = if bytes.windows(2).any(|s| s == b"\r\n") {
                        "\r\n"
                    } else {
                        "\n"
                    };
                    let mut after = format!("{CONFIG_LINE}{newline}").into_bytes();
                    after.extend_from_slice(&bytes);
                    // An edit that fails changes nothing, so the install goes on as
                    // --print-config does and says why.
                    match Edit::apply(
                        &config,
                        &bytes,
                        after,
                        metadata.as_ref().ok().map(|m| m.permissions().mode()),
                    ) {
                        Ok(edit) => Some(edit),
                        Err(error) => {
                            line = Line::Printed;
                            reason = Some(format!(
                                "Namedrop could not edit {}: {error}",
                                config.display()
                            ));
                            None
                        }
                    }
                } else {
                    None
                };
                record["server"] = match &live_server {
                    Some(live) => json!(live.endpoint.key),
                    None => Value::Null,
                };
                record["config"] = json!(config);
                record["module"] = json!(module);
                record["launcher"] = json!(launcher);
                record["state"] = json!(state);
                record["line"] = json!(line.word());
                let saved = save(home, &record);
                Ok((shell, edit, record, line, reason, saved))
            })?;
            let result = (|| {
                saved?;
                let (keys, confirmed, rex_running, reload_guidance) = if let Some(live) =
                    &live_server
                {
                    let rejection = if edit.is_some() {
                        "Rex rejected the edit"
                    } else {
                        "Rex rejected its configuration"
                    };
                    let reload = rpc(&live.endpoint, "server.config_reload", None)
                        .map_err(|error| format!("{rejection}: {}", json!({"error": error})))?;
                    if crate::mux::rex::config_errors(&reload) {
                        return Err(format!("{rejection}: {reload}"));
                    }
                    let report = rpc(&live.endpoint, "client.keymap", Some(&record))?;
                    if !matches!(line, Line::Printed | Line::Removed) && report["confirmed"] != true
                    {
                        return Err(format!("Namedrop's module is not confirmed: {report}"));
                    }
                    (
                        report["keys"].clone(),
                        report["confirmed"].clone(),
                        true,
                        "rex config check && rex config reload",
                    )
                } else {
                    (
                        json!([]),
                        json!(false),
                        false,
                        "Run `rex config check && rex config reload` (or start Rex) to load Namedrop.",
                    )
                };
                let packages = package_report(home, directories.agent_config());
                Ok(json!({
                    "state_directory": state,
                    "module": &module,
                    "config": &config,
                    "line": line.word(),
                    "config_line": CONFIG_LINE,
                    "manual_config": matches!(line, Line::Printed | Line::Removed),
                    "instruction": format!("Put {CONFIG_LINE} on its own line in {}.", config.display()),
                    "reason": reason,
                    "keys": keys,
                    "confirmed": &confirmed,
                    "rex_running": rex_running,
                    "reload_guidance": reload_guidance,
                    "integration_packages": &packages,
                    "shell_command": &shell,
                    "components": {
                        "shell_command": &shell,
                        "rex_module": {
                            "module": &module,
                            "config": &config,
                            "line": line.word(),
                            "confirmed": &confirmed,
                            "reload_guidance": reload_guidance,
                        },
                        "agy_plugin": &packages["agy"],
                        "pi_extension": &packages["pi"],
                    },
                    "agent_integration_hook_activation": crate::user_hook_activation_guidance(
                        Some(home),
                        directories.agent_config(),
                        crate::mux::MuxKind::Rex,
                    ),
                    "targets": listed(targets(home, directories.agent_config(), &config, &module)),
                }))
            })();
            if let Err(error) = result {
                return Err(restore(
                    home,
                    edit,
                    live_server.as_ref().map(|live| &live.endpoint),
                    &error,
                    !transaction.should_rollback(),
                )?);
            }
            if let Some(edit) = &edit {
                edit.keep_only_its_backup();
            }
            result
        },
    )
}

/// The Rex server `install` edits, found as `rex_claim` finds it, and the
/// config path it reports.
struct Server {
    endpoint: Endpoint,
    keymap: Value,
    config: PathBuf,
    module: PathBuf,
}

struct LiveServer {
    endpoint: Endpoint,
    keymap: Value,
}

struct Target {
    server: Option<LiveServer>,
    config: PathBuf,
    module: PathBuf,
}

fn default_rex_config_dir(home: &Path, inherited: &dyn Inherited) -> PathBuf {
    inherited
        .var("XDG_CONFIG_HOME")
        .filter(|value| !value.is_empty())
        .map(PathBuf::from)
        .filter(|path| path.is_absolute())
        .unwrap_or_else(|| home.join(".config"))
        .join("rex")
}

fn resolve_target(
    home: &Path,
    inherited: &dyn Inherited,
    unreachable: impl Fn(Option<&str>) -> String,
) -> Result<Target, String> {
    let explicit_server = inherited
        .var("REX_SERVER")
        .is_some_and(|value| !value.is_empty());
    match server(inherited, &unreachable) {
        Ok(found) => Ok(Target {
            server: Some(LiveServer {
                endpoint: found.endpoint,
                keymap: found.keymap,
            }),
            config: found.config,
            module: found.module,
        }),
        Err(error) if explicit_server => Err(error),
        Err(_) => {
            let dir = default_rex_config_dir(home, inherited);
            Ok(Target {
                server: None,
                config: dir.join("init.lua"),
                module: dir.join("namedrop.lua"),
            })
        }
    }
}

fn server(
    inherited: &dyn Inherited,
    unreachable: impl Fn(Option<&str>) -> String,
) -> Result<Server, String> {
    let socket = crate::mux::home::rex_socket(inherited).ok_or_else(|| unreachable(None))?;
    let endpoint = Endpoint::parse(&format!("rex:{}", socket.display()));
    let keymap = rpc(&endpoint, "client.keymap", None).map_err(|e| unreachable(Some(&e)))?;
    let config = keymap["config"]["path"]
        .as_str()
        .map(PathBuf::from)
        .filter(|p| p.is_absolute())
        .ok_or("Rex did not report an absolute config.path")?;
    let module = config
        .parent()
        .ok_or("Rex config has no directory")?
        .join("namedrop.lua");
    Ok(Server {
        endpoint,
        keymap,
        config,
        module,
    })
}

/// Everything a confirmed `install` writes outside the state directory, in
/// the order `install.sh` lists it.
fn targets(
    home: &Path,
    config_directories: crate::AgentConfigDirectories<'_>,
    config: &Path,
    module: &Path,
) -> Vec<(&'static str, PathBuf)> {
    let mut targets = vec![
        ("Rex module", module.to_owned()),
        (
            "Rex config line, with a backup beside it",
            config.to_owned(),
        ),
    ];
    let shell_command = home.join(".local/bin/namedrop");
    let pi_package = crate::package_directory(home, AgentRuntime::Pi, config_directories);
    let agy_package = crate::package_directory(home, AgentRuntime::Agy, config_directories);
    let install_record = crate::locator::install_record(home);
    for path in crate::install::package_targets(home, config_directories) {
        let label = if path == shell_command {
            "Shell command"
        } else if path == pi_package {
            "pi extension"
        } else if path == agy_package {
            "Antigravity plugin"
        } else if path == install_record {
            "Install record"
        } else {
            "PATH lines"
        };
        targets.push((label, path));
    }
    targets
}

fn listed(targets: Vec<(&'static str, PathBuf)>) -> Value {
    targets
        .into_iter()
        .map(|(what, path)| json!({"what": what, "path": path}))
        .collect()
}

const START_REX: &str =
    "Start Rex, or set REX_SERVER to its Unix socket, then run sh scripts/install.sh again.";

/// `install.sh`'s read-only look before it asks: the Rex server `install`
/// would use, by the same rule, and what `install` would write. It writes
/// nothing and takes no lock.
pub fn install_preview(
    directories: &InheritedDirectories,
    inherited: &dyn Inherited,
) -> Result<Value, String> {
    let home = directories
        .home()
        .ok_or("Namedrop install needs an absolute HOME.")?;
    let found = resolve_target(home, inherited, |error| match error {
        Some(error) => format!(
            "Namedrop found no running Rex server: {}. {START_REX}",
            super::error_line(error).trim_end_matches('.')
        ),
        None => format!("Namedrop cannot tell where Rex's server is. {START_REX}"),
    })?;
    Ok(json!({
        "server": found.server.as_ref().map(|live| live.endpoint.key.as_str()),
        "rex_running": found.server.is_some(),
        "config": &found.config,
        "module": &found.module,
        "targets": listed(targets(home, directories.agent_config(), &found.config, &found.module)),
    }))
}

pub(super) fn install_packages(
    home: &Path,
    state: &Path,
    launcher: &Path,
    config: crate::AgentConfigDirectories<'_>,
) -> Result<Value, String> {
    let shell_target = home.join(".local/bin/namedrop");
    let shell = if same_path(launcher, &shell_target) {
        json!({
            "path": shell_target,
            "installed_binary": true,
            "shell_startup_files": [],
            "path_configured": false,
            "current_shell": "export PATH=\"$HOME/.local/bin:$PATH\"",
            "next_step": "Ensure ~/.local/bin is on your PATH.",
        })
    } else {
        crate::install::install_shell_command(home, launcher, state)?
    };
    for agent in [AgentRuntime::Agy, AgentRuntime::Pi] {
        crate::install::install_integration_package_with_config(
            home, agent, launcher, state, config,
        )?;
    }
    Ok(shell)
}

fn package_report(home: &Path, config: crate::AgentConfigDirectories<'_>) -> Value {
    let mut report = json!({});
    for agent in [AgentRuntime::Pi, AgentRuntime::Agy] {
        report[agent.as_str()] = json!({
            "installed": true,
            "path": crate::package_directory(home, agent, config),
        });
    }
    report
}

pub(super) fn save(home: &Path, record: &Value) -> Result<(), String> {
    let path = crate::locator::rex_registration(home);
    if registration(home)?.as_ref() == Some(record) {
        return Ok(());
    }
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).map_err(|e| format!("{}: {e}", parent.display()))?;
    }
    let text = serde_json::to_string_pretty(record).map_err(|e| e.to_string())? + "\n";
    crate::install::replace_if_changed(&path, &text, Some(0o600))?;
    Ok(())
}

pub(super) fn managed_module(path: &Path) -> Result<(), String> {
    match fs::symlink_metadata(path) {
        Ok(m) if !m.is_file() => Err(format!(
            "{} is not a regular managed Namedrop module",
            path.display()
        )),
        Ok(_)
            if fs::read_to_string(path)
                .map_err(|e| e.to_string())?
                .lines()
                .next()
                != Some(MANAGED_LINE) =>
        {
            Err(format!("{} is not managed by Namedrop", path.display()))
        }
        Ok(_) => Ok(()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(e.to_string()),
    }
}

pub(super) fn rpc(
    endpoint: &Endpoint,
    method: &str,
    record: Option<&Value>,
) -> Result<Value, String> {
    crate::mux::rex::configuration(
        endpoint,
        method,
        record,
        Instant::now() + Duration::from_secs(25),
    )
}

fn utc_now() -> String {
    let ms = SystemClock.now_unix_ms();
    let secs = ms / 1000;
    let millis = ms % 1000;
    let days = secs / 86_400;
    let rem = secs % 86_400;
    let hour = rem / 3600;
    let min = (rem % 3600) / 60;
    let sec = rem % 60;
    // Howard Hinnant's civil_from_days
    let z = days + 719_468;
    let era = z / 146_097;
    let doe = z % 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = yoe + era * 400 + u64::from(month <= 2);
    format!("{year:04}{month:02}{day:02}T{hour:02}{min:02}{sec:02}{millis:03}Z")
}

fn same_path(left: &Path, right: &Path) -> bool {
    left == right
        || fs::canonicalize(left)
            .ok()
            .zip(fs::canonicalize(right).ok())
            .is_some_and(|(left, right)| left == right)
}

struct Edit {
    path: PathBuf,
    backup: Option<PathBuf>,
    after: Vec<u8>,
}
impl Edit {
    /// Replaces `path`'s bytes `before` with `after`, as bytes, so a file
    /// that is not UTF-8 is edited too. It fails having changed nothing:
    /// `path` keeps its bytes, and the backup it made is gone.
    fn apply(
        path: &Path,
        before: &[u8],
        after: Vec<u8>,
        mode: Option<u32>,
    ) -> Result<Self, String> {
        use std::io::Write;
        use std::os::unix::fs::OpenOptionsExt;
        static NEXT_TEMP: AtomicU64 = AtomicU64::new(1);
        let backup =
            mode.map(|_| path.with_file_name(format!("{}{}.bak", backup_prefix(path), utc_now())));
        if let (Some(backup), Some(mode)) = (&backup, mode) {
            let mut file = fs::OpenOptions::new()
                .create_new(true)
                .write(true)
                .open(backup)
                .map_err(|e| e.to_string())?;
            let written = file
                .write_all(before)
                .and_then(|_| file.set_permissions(fs::Permissions::from_mode(mode & 0o777)))
                .and_then(|_| file.sync_all());
            if let Err(error) = written {
                let _ = fs::remove_file(backup);
                return Err(error.to_string());
            }
        }
        let temporary = path.with_file_name(format!(
            ".namedrop-config-{}-{}-{}.tmp",
            std::process::id(),
            SystemClock.now_unix_ms(),
            NEXT_TEMP.fetch_add(1, Ordering::Relaxed),
        ));
        let replaced = fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(mode.unwrap_or(0o600) & 0o777)
            .open(&temporary)
            .and_then(|mut file| {
                let written = file
                    .write_all(&after)
                    .and_then(|_| {
                        file.set_permissions(fs::Permissions::from_mode(
                            mode.unwrap_or(0o600) & 0o777,
                        ))
                    })
                    .and_then(|_| file.sync_all())
                    .and_then(|_| fs::rename(&temporary, path));
                let _ = fs::remove_file(&temporary);
                written
            });
        if let Err(error) = replaced {
            if let Some(backup) = &backup {
                let _ = fs::remove_file(backup);
            }
            return Err(error.to_string());
        }
        // The edit stands once the rename is done. Syncing the folder only
        // makes it durable sooner.
        if let Some(folder) = path.parent() {
            let _ = fs::File::open(folder).and_then(|f| f.sync_all());
        }
        Ok(Self {
            path: path.to_owned(),
            backup,
            after,
        })
    }

    /// Once the edit stands, deletes the backups older than its own, so the
    /// folder keeps only the newest. A newer one, of an edit still running,
    /// stays.
    fn keep_only_its_backup(&self) {
        let (Some(folder), Some(name)) = (
            self.path.parent(),
            self.backup
                .as_ref()
                .and_then(|b| b.file_name())
                .and_then(|n| n.to_str()),
        ) else {
            return;
        };
        let prefix = backup_prefix(&self.path);
        for entry in fs::read_dir(folder).into_iter().flatten().flatten() {
            let file = entry.file_name();
            if file.to_str().is_some_and(|file| {
                file.starts_with(&prefix) && file.ends_with(".bak") && file < name
            }) && entry.file_type().is_ok_and(|t| t.is_file())
            {
                let _ = fs::remove_file(entry.path());
            }
        }
    }
}

/// `init.lua.namedrop-`: a backup's name is this and the UTC time, so names
/// sort in the order the backups were made.
fn backup_prefix(path: &Path) -> String {
    format!(
        "{}.namedrop-",
        path.file_name().unwrap_or_default().to_string_lossy()
    )
}

fn restore(
    home: &Path,
    edit: Option<Edit>,
    endpoint: Option<&Endpoint>,
    diagnostic: &str,
    update_record: bool,
) -> Result<String, String> {
    let Some(edit) = edit else {
        return Ok(diagnostic.to_owned());
    };
    let message = if fs::symlink_metadata(&edit.path).is_ok_and(|m| m.is_file())
        && fs::read(&edit.path).ok().as_ref() == Some(&edit.after)
    {
        if let Some(backup) = edit.backup {
            fs::rename(backup, &edit.path).map_err(|e| e.to_string())?;
        } else {
            fs::remove_file(&edit.path).map_err(|e| e.to_string())?;
        }
        if update_record
            && let Some(mut record) = registration(home)?
            && record["config"].as_str() == edit.path.to_str()
            && !fs::read(&edit.path).is_ok_and(|bytes| has_line(&bytes))
        {
            record["line"] = json!("printed");
            save(home, &record)?;
        }
        format!(
            "{diagnostic}. Restored {} byte for byte.",
            edit.path.display()
        )
    } else {
        format!(
            "{diagnostic}. {} changed meanwhile and was left alone; backup: {:?}.",
            edit.path.display(),
            edit.backup
        )
    };
    if let Some(endpoint) = endpoint {
        let _ = rpc(endpoint, "server.config_reload", None);
    }
    Ok(message)
}

pub fn remove(
    state: &Path,
    directories: &InheritedDirectories,
    _inherited: &dyn Inherited,
) -> Result<Value, String> {
    let home = directories
        .home()
        .ok_or("Namedrop removal needs an absolute HOME")?;
    if registration(home)?.is_some_and(|record| {
        record["state"]
            .as_str()
            .is_some_and(|registered| !same_path(Path::new(registered), state))
    }) {
        return Ok(json!({"removed": false, "state_preserved": true}));
    }
    // Rex's verdict on the file before the edit, so an error that was already
    // there is not taken for one the edit made.
    let failed_before = registration(home).ok().flatten().and_then(|record| {
        let (record, _) = planned_removal(record).ok()??;
        let reload = rpc(
            &Endpoint::parse(record["server"].as_str()?),
            "server.config_reload",
            None,
        )
        .ok()?;
        crate::mux::rex::config_errors(&reload).then_some(reload)
    });
    let record_owner = crate::locator::read_install_record(&crate::locator::install_record(home));
    let remove_packages = record_owner
        .as_deref()
        .is_none_or(|recorded| same_path(recorded, state));
    let record = registration(home)?;
    let planned = match record.clone() {
        Some(record) => planned_removal(record)?,
        None => None,
    };
    let edit = match planned {
        Some((record, before)) => {
            let config = PathBuf::from(record["config"].as_str().unwrap_or_default());
            let n = before
                .iter()
                .position(|b| *b == b'\n')
                .map_or(before.len(), |n| n + 1);
            Some(Edit::apply(
                &config,
                &before,
                before[n..].to_vec(),
                fs::metadata(&config).ok().map(|m| m.permissions().mode()),
            )?)
        }
        None => None,
    };
    if let Some(record) = &record
        && let Some(server) = record["server"].as_str()
    {
        let endpoint = Endpoint::parse(server);
        // Only an error the edit made fails removal: with no edit, or with a
        // file that already failed, removal goes on.
        if let Ok(reload) = rpc(&endpoint, "server.config_reload", None)
            && crate::mux::rex::config_errors(&reload)
            && edit.is_some()
            && failed_before.is_none()
        {
            return Err(restore(
                home,
                edit,
                Some(&endpoint),
                &format!("Rex rejected the edit: {reload}"),
                true,
            )?);
        }
    }
    if let Some(edit) = &edit {
        edit.keep_only_its_backup();
    }
    if remove_packages {
        crate::install::remove_all(home, state, directories.agent_config())?;
    }
    if let Some(record) = registration(home)? {
        if let Some(module) = record["module"].as_str().map(PathBuf::from)
            && fs::symlink_metadata(&module).is_ok_and(|m| m.is_file())
            && fs::read_to_string(&module)
                .is_ok_and(|text| text.lines().next() == Some(MANAGED_LINE))
        {
            fs::remove_file(module).map_err(|e| e.to_string())?;
        }
        let registration_path = crate::locator::rex_registration(home);
        match fs::remove_file(&registration_path) {
            Ok(()) => {}
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => return Err(error.to_string()),
        }
    }
    let mut report = json!({
        "removed": true,
        "state_preserved": true,
        "packages_removed": remove_packages,
        "message": if remove_packages {
            "Namedrop was removed from Rex. Its state directory was preserved."
        } else {
            "Removed only the Rex configuration. The shared packages and install record belong to another state directory."
        },
    });
    if let Some(diagnostic) = failed_before {
        report["config_error"] = json!(format!(
            "Rex's configuration failed before Namedrop removed its line, so that error is not Namedrop's: {diagnostic}"
        ));
    }
    Ok(report)
}

/// The record, its line state read again from `init.lua`, and the file's
/// bytes, when removal deletes the line: the line state is `inserted`, the
/// file is regular, and its first line is exactly the line. A file it cannot
/// read is an error, never a missing line.
fn planned_removal(mut record: Value) -> Result<Option<(Value, Vec<u8>)>, String> {
    super::reinspect_line(&mut record);
    let Some(config) = record["config"].as_str().map(PathBuf::from) else {
        return Ok(None);
    };
    if record["line"] != "inserted" || !fs::symlink_metadata(&config).is_ok_and(|m| m.is_file()) {
        return Ok(None);
    }
    let before = fs::read(&config).map_err(|e| format!("{}: {e}", config.display()))?;
    let n = before
        .iter()
        .position(|b| *b == b'\n')
        .map_or(before.len(), |n| n + 1);
    Ok(
        (before.get(..n) == Some(format!("{CONFIG_LINE}\n").as_bytes())
            || before.get(..n) == Some(format!("{CONFIG_LINE}\r\n").as_bytes()))
        .then_some((record, before)),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn config_edit_preserves_mode_under_restrictive_umask() {
        const CHILD: &str = "NAMEDROP_TEST_REX_CONFIG_MODE";
        if std::env::var_os(CHILD).is_none() {
            let output = std::process::Command::new("/bin/sh")
                .args(["-c", "umask 077; exec \"$@\"", "sh"])
                .arg(std::env::current_exe().unwrap())
                .args([
                    "--exact",
                    "rex_ui::install::tests::config_edit_preserves_mode_under_restrictive_umask",
                    "--nocapture",
                ])
                .env(CHILD, "1")
                .output()
                .unwrap();
            assert!(output.status.success(), "{output:?}");
            return;
        }
        let home = std::env::temp_dir().join(format!("nd-rex-config-mode-{}", std::process::id()));
        fs::create_dir_all(&home).unwrap();
        let config = home.join("init.lua");
        fs::write(&config, b"original\n").unwrap();
        fs::set_permissions(&config, fs::Permissions::from_mode(0o644)).unwrap();
        Edit::apply(&config, b"original\n", b"changed\n".to_vec(), Some(0o644)).unwrap();
        assert_eq!(fs::read(&config).unwrap(), b"changed\n");
        assert_eq!(
            fs::metadata(&config).unwrap().permissions().mode() & 0o777,
            0o644
        );
        fs::remove_dir_all(home).unwrap();
    }

    #[test]
    fn record_save_error_keeps_its_message_with_only_an_actual_restore_note() {
        let home = std::env::temp_dir().join(format!("nd-rex-save-error-{}", std::process::id()));
        let state = home.join("state");
        let record = crate::locator::rex_registration(&home);
        fs::create_dir_all(&record).unwrap();
        let config = home.join("init.lua");
        fs::write(&config, b"original\n").unwrap();
        let error = save(&home, &json!({"state": state})).unwrap_err();
        assert_eq!(
            error,
            format!(
                "Could not read {}: {}",
                record.display(),
                fs::read(&record).unwrap_err()
            )
        );
        let edit = Edit::apply(&config, b"original\n", b"changed\n".to_vec(), Some(0o600)).unwrap();
        let endpoint = Endpoint::parse(&format!("rex:{}", home.join("missing.sock").display()));
        assert_eq!(
            restore(&home, None, Some(&endpoint), &error, false).unwrap(),
            error
        );
        assert_eq!(
            restore(&home, Some(edit), Some(&endpoint), &error, false).unwrap(),
            format!("{error}. Restored {} byte for byte.", config.display())
        );
        assert_eq!(fs::read(&config).unwrap(), b"original\n");
        fs::remove_dir_all(home).unwrap();
    }

    #[test]
    fn whole_lines_and_prior_ownership_decide_the_edit() {
        for bytes in [
            b"-- require(\"namedrop\")\n".as_slice(),
            b"local s = 'pcall(require, \"namedrop\");'\n",
        ] {
            assert_eq!(line_state(bytes, None, true, false), Line::Inserted);
        }
        assert_eq!(
            line_state(
                format!("  {CONFIG_LINE} \r\n").as_bytes(),
                None,
                true,
                false
            ),
            Line::Present
        );
        for prior in ["inserted", "removed"] {
            assert_eq!(line_state(b"", Some(prior), true, false), Line::Removed);
            // The line the person added back, as Doctor said, is ours again.
            assert_eq!(
                line_state(CONFIG_LINE.as_bytes(), Some(prior), true, false),
                Line::Inserted
            );
        }
        // Only a line this install inserted stays out once removed. The
        // person asked to install, so their own line, or a printed one, that
        // is now gone is inserted.
        for prior in ["printed", "present"] {
            assert_eq!(line_state(b"", Some(prior), true, false), Line::Inserted);
        }
        assert_eq!(
            line_state(CONFIG_LINE.as_bytes(), Some("printed"), true, false),
            Line::Present
        );
        assert_eq!(line_state(b"", None, false, false), Line::Printed);
        assert_eq!(line_state(b"", None, true, true), Line::Printed);
    }
}
