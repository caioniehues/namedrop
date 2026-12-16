use super::*;
use crate::{
    AgentConfigDirectories, AgentRuntime, InheritedDirectories,
    cli::UiMode,
    mux::home::{Claimed, Inherited},
};
use std::{
    ffi::OsString,
    io,
    os::unix::fs::PermissionsExt,
    path::PathBuf,
    sync::atomic::{AtomicU64, Ordering},
};

struct Fixture(PathBuf);
impl Fixture {
    fn new() -> Self {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let root = std::env::temp_dir().join(format!(
            "nd-rex-ui-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        fs::create_dir_all(root.join(".config/namedrop")).unwrap();
        Self(root)
    }
}
impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

struct OfflineEnv {
    home: PathBuf,
    xdg_config: Option<PathBuf>,
}

impl Inherited for OfflineEnv {
    fn var(&self, name: &str) -> Option<OsString> {
        match name {
            "HOME" => Some(self.home.as_os_str().to_owned()),
            "XDG_CONFIG_HOME" => self
                .xdg_config
                .as_ref()
                .map(|path| path.as_os_str().to_owned()),
            _ => None,
        }
    }
    fn id(&self) -> u32 {
        std::process::id()
    }
    fn ancestors(&self) -> Vec<u32> {
        Vec::new()
    }
    fn peer(&self, _: &Path) -> io::Result<u32> {
        Err(io::ErrorKind::NotFound.into())
    }
    fn claimed(&self, _: &Path, _: &str) -> Result<Claimed, String> {
        Err("offline test".into())
    }
    fn incarnation(&self, _: u32) -> Option<String> {
        None
    }
}

#[test]
fn module_declares_rex_rune_mode_bindings_and_native_ui_actions() {
    let text = module_text(
        Path::new("/fixture/bin/namedrop"),
        Path::new("/fixture/state"),
    )
    .unwrap();
    assert_eq!(text.lines().next(), Some(MANAGED_LINE));
    assert!(text.contains(r#"local NAMEDROP = "/fixture/bin/namedrop""#));
    assert!(text.contains(r#"local STATE = "/fixture/state""#));
    assert!(text.contains(r#"rex.mode("namedrop", { exclusive = true })"#));
    assert!(text.contains(
        r#"rex.bind("ctrl+alt+n", "client.mode.enter", { name = "namedrop", once = true })"#
    ));
    for a in ACTIONS {
        assert!(
            text.contains(&format!(r#""{}""#, a.name)),
            "missing action {} in module",
            a.name
        );
        if let Some(key) = a.key {
            assert!(
                text.contains(&format!(r#""{key}""#)),
                "missing modal key {key} in module"
            );
        }
    }
    assert!(text.contains("rex.ui.input{"));
    assert!(text.contains("rex.ui.pick{"));
    assert!(text.contains(r#""session.set_block_label""#));
    assert!(text.contains(r#""session.focus_block""#));
    assert!(text.contains(r#""session.new_split""#));
    assert!(text.contains(r#""session.new_window""#));
    assert!(text.contains(r#"name = "namedrop_about""#));
    assert!(text.contains(r#"rex.exec.start({ NAMEDROP, "rex", "ensure", "--from-server" }"#));
    assert!(!text.contains("alt+shift+cmd+"));
    // Rex Rune forbids yielding from rex.ui inside pcall/xpcall.
    for line in text.lines() {
        assert!(
            !(line.contains("pcall") && line.contains("rex.ui")),
            "rex.ui must never be wrapped in pcall: {line}"
        );
    }
}

#[test]
fn module_quotes_paths_as_lua_51_bytes() {
    let text = module_text(Path::new("/a/\"\\\n雪9"), Path::new("/state")).unwrap();
    assert!(
        text.contains(r#"local NAMEDROP = "/a/\"\\\010\233\155\1709""#),
        "{text}"
    );
    assert!(module_text(Path::new("relative"), Path::new("/state")).is_err());
    let text = module_text(Path::new("/__STATE__"), Path::new("/__LAUNCHER__")).unwrap();
    assert!(text.contains("local NAMEDROP = \"/__STATE__\""));
    assert!(text.contains("local STATE = \"/__LAUNCHER__\""));
}

#[test]
fn palette_names_select_the_rex_rune_operations_and_modal_keys() {
    for (name, expected, expected_key) in [
        ("activate", Action::Activate, None),
        ("name", Action::Popup(UiMode::Name), Some("namedrop/i")),
        ("manage", Action::Popup(UiMode::Manage), Some("namedrop/m")),
        ("status", Action::Popup(UiMode::Status), Some("namedrop/s")),
        ("doctor", Action::Popup(UiMode::Doctor), Some("namedrop/h")),
        ("jump", Action::Jump, Some("namedrop/j")),
        ("spawn", Action::Spawn, Some("namedrop/a")),
        ("pause", Action::Pause, None),
        ("resume", Action::Resume, None),
        ("deactivate", Action::Deactivate, None),
    ] {
        assert_eq!(action(name).unwrap(), expected, "{name}");
        let def = ACTIONS.iter().find(|item| item.name == name).unwrap();
        assert_eq!(def.key, expected_key, "{name}");
    }
    assert_eq!(
        action("future").unwrap_err(),
        "This Namedrop has no action future. Run sh scripts/install.sh again."
    );
}

#[test]
fn palette_failure_decodes_the_envelope_and_stays_on_one_line() {
    assert_eq!(
        error_line(r#"{"status":"rejected","error":{"message":"First line.\nRepair here."}}"#),
        "First line. Repair here."
    );
    assert_eq!(error_line("plain\r\nrepair"), "plain repair");
}

#[test]
fn four_component_install_is_idempotent_and_remove_preserves_state() {
    let f = Fixture::new();
    let state = f.0.join("state");
    fs::create_dir_all(&state).unwrap();
    let rex_dir = f.0.join(".config/rex");
    fs::create_dir_all(&rex_dir).unwrap();
    let init_lua = rex_dir.join("init.lua");
    fs::write(&init_lua, "-- user rex config\n").unwrap();

    let directories = InheritedDirectories::for_home(f.0.clone());
    let env = OfflineEnv {
        home: f.0.clone(),
        xdg_config: None,
    };

    // Confirmation is required before writing anything.
    assert!(install(&state, &directories, &env, false, json!({})).is_err());
    assert_eq!(
        fs::read_to_string(&init_lua).unwrap(),
        "-- user rex config\n"
    );

    // First install writes all 4 components cleanly.
    let first = install(
        &state,
        &directories,
        &env,
        false,
        json!({"confirmed": true}),
    )
    .unwrap();
    assert_eq!(first["line"], "inserted");
    assert_eq!(first["rex_running"], false);
    assert!(
        first["reload_guidance"]
            .as_str()
            .unwrap()
            .contains("rex config check")
    );

    // 1. Shell command
    assert!(f.0.join(".local/bin/namedrop").is_file());
    // 2. Rex module + init.lua line + backup
    let module_path = rex_dir.join("namedrop.lua");
    assert!(module_path.is_file());
    let init_after = fs::read_to_string(&init_lua).unwrap();
    assert_eq!(init_after, format!("{CONFIG_LINE}\n-- user rex config\n"));
    let backups: Vec<_> = fs::read_dir(&rex_dir)
        .unwrap()
        .flatten()
        .filter(|entry| {
            entry.file_name().to_str().is_some_and(|name| {
                name.starts_with("init.lua.namedrop-")
                    && std::path::Path::new(name)
                        .extension()
                        .is_some_and(|ext| ext.eq_ignore_ascii_case("bak"))
            })
        })
        .collect();
    assert_eq!(backups.len(), 1);
    // 3. Antigravity plugin bundle
    let agy_dir =
        crate::package_directory(&f.0, AgentRuntime::Agy, AgentConfigDirectories::default());
    for file in [
        ".namedrop-package.json",
        "plugin.json",
        "mcp_config.json",
        "hooks.json",
        "rules/AGENTS.md",
        "skills/namedrop/SKILL.md",
        "skills/namedrop/references/tools.md",
        "skills/namedrop/references/handoffs-and-context.md",
        "skills/namedrop/references/envelopes-and-cli.md",
        "skills/namedrop/references/troubleshooting.md",
        "skills/namedrop-orchestrate/SKILL.md",
        "skills/namedrop-doctor/SKILL.md",
    ] {
        assert!(agy_dir.join(file).is_file(), "missing agy file {file}");
    }
    // 4. pi extension package
    let pi_dir =
        crate::package_directory(&f.0, AgentRuntime::Pi, AgentConfigDirectories::default());
    for file in [
        ".namedrop-package.json",
        "package.json",
        "index.ts",
        "SKILL.md",
        "references/tools.md",
        "references/handoffs-and-context.md",
        "references/envelopes-and-cli.md",
        "references/troubleshooting.md",
        "skills/namedrop-orchestrate/SKILL.md",
        "skills/namedrop-doctor/SKILL.md",
        "tool.json",
        "scripts/session-start",
        "scripts/user-prompt-submit",
        "scripts/stop",
    ] {
        assert!(pi_dir.join(file).is_file(), "missing pi file {file}");
    }

    // Second install is idempotent: CONFIG_LINE is not duplicated.
    let second = install(
        &state,
        &directories,
        &env,
        false,
        json!({"confirmed": true}),
    )
    .unwrap();
    assert_eq!(second["line"], "inserted");
    assert_eq!(
        fs::read_to_string(&init_lua).unwrap(),
        format!("{CONFIG_LINE}\n-- user rex config\n")
    );

    // Removal cleans up all 4 components and preserves state.
    let removed = remove(&state, &directories, &env).unwrap();
    assert_eq!(removed["removed"], true);
    assert_eq!(removed["state_preserved"], true);
    assert_eq!(removed["packages_removed"], true);
    assert!(!module_path.exists());
    assert_eq!(
        fs::read_to_string(&init_lua).unwrap(),
        "-- user rex config\n"
    );
    assert!(!agy_dir.exists());
    assert!(!pi_dir.exists());
    assert!(!f.0.join(".local/bin/namedrop").exists());
    assert!(!crate::locator::rex_registration(&f.0).exists());
    assert!(state.is_dir());
}

#[test]
fn refresh_follows_registration_and_preserves_the_persons_config() {
    let f = Fixture::new();
    let module = f.0.join("namedrop.lua");
    let config = f.0.join("custom.lua");
    fs::write(&config, "-- untouched\n").unwrap();
    let predecessors = json!([{"state":"/old", "sealed":true, "agents":[]}]);
    let path = crate::locator::rex_registration(&f.0);
    fs::write(
        &path,
        json!({
            "socket": "/tmp/fixture.sock",
            "config": config,
            "module": module,
            "line": "removed",
            "launcher": "/old/runtime/namedrop",
            "state": "/old",
            "predecessors": predecessors,
            "future": 42
        })
        .to_string(),
    )
    .unwrap();
    let state = f.0.join("state");
    refresh(&f.0, Path::new("/new/runtime/namedrop"), &state).unwrap();
    assert_eq!(
        fs::read_to_string(&module).unwrap(),
        module_text(Path::new("/new/runtime/namedrop"), &state).unwrap()
    );
    let saved = registration(&f.0).unwrap().unwrap();
    assert_eq!(saved["launcher"], "/new/runtime/namedrop");
    assert_eq!(saved["state"], json!(state));
    assert_eq!(saved["predecessors"], predecessors);
    assert_eq!(saved["future"], 42);
    assert_eq!(saved["line"], "removed");
    assert_eq!(fs::read_to_string(config).unwrap(), "-- untouched\n");
    let before = fs::read(&path).unwrap();
    refresh(&f.0, Path::new("/new/runtime/namedrop"), &state).unwrap();
    assert_eq!(before, fs::read(path).unwrap());
}

#[test]
fn absent_registration_keeps_refresh_and_inspection_inert() {
    let f = Fixture::new();
    refresh(&f.0, Path::new("/launcher"), &f.0.join("state")).unwrap();
    assert!(!f.0.join("namedrop.lua").exists());
    assert!(inspect(Some(&f.0), &Endpoint::parse("rex:/tmp/no-such-u6.sock")).is_none());
    assert_eq!(
        shortcuts(Some(&f.0), &Endpoint::parse("rex:/tmp/no-such-u6.sock")),
        json!({"status":"no_module", "repair":"Run sh scripts/install.sh."})
    );
    fs::write(
        crate::locator::rex_registration(&f.0),
        r#"{"predecessors":[]}"#,
    )
    .unwrap();
    refresh(&f.0, Path::new("/launcher"), &f.0.join("state")).unwrap();
    assert!(inspect(Some(&f.0), &Endpoint::parse("rex:/tmp/no-such-u6.sock")).is_none());
}

#[test]
fn refresh_refuses_an_unowned_module_and_malformed_registration() {
    let f = Fixture::new();
    let module = f.0.join("namedrop.lua");
    let path = crate::locator::rex_registration(&f.0);
    fs::write(&module, "-- mine\n").unwrap();
    fs::write(&path, json!({"module":module,"state":"/old"}).to_string()).unwrap();
    assert!(
        refresh(&f.0, Path::new("/launcher"), Path::new("/state"))
            .unwrap_err()
            .contains("not managed")
    );
    assert_eq!(fs::read_to_string(&module).unwrap(), "-- mine\n");
    assert_eq!(registration(&f.0).unwrap().unwrap()["state"], "/old");
    fs::write(&path, "[]").unwrap();
    assert!(registration(&f.0).unwrap_err().contains("not an object"));
    fs::write(&path, "{").unwrap();
    assert!(registration(&f.0).is_err());
}

#[test]
fn load_start_guard_accepts_only_the_server_parent() {
    use std::cell::RefCell;
    struct Start {
        server: Option<String>,
        peer: Option<u32>,
        calls: RefCell<Vec<PathBuf>>,
    }
    impl Inherited for Start {
        fn var(&self, name: &str) -> Option<OsString> {
            (name == "REX_SERVER")
                .then(|| self.server.clone())
                .flatten()
                .map(Into::into)
        }
        fn id(&self) -> u32 {
            panic!("no process survey")
        }
        fn ancestors(&self) -> Vec<u32> {
            panic!("no process survey")
        }
        fn peer(&self, socket: &Path) -> io::Result<u32> {
            self.calls.borrow_mut().push(socket.into());
            self.peer.ok_or_else(|| io::ErrorKind::NotFound.into())
        }
        fn claimed(&self, _: &Path, _: &str) -> Result<Claimed, String> {
            panic!("no host request")
        }
        fn incarnation(&self, _: u32) -> Option<String> {
            panic!("no process survey")
        }
    }
    let mut start = Start {
        server: Some("unix:///tmp/rex%20guard.sock".into()),
        peer: Some(123),
        calls: RefCell::default(),
    };
    let proved = RefCell::new(Vec::new());
    let prove = |socket: &Path| {
        proved.borrow_mut().push(socket.to_owned());
        Some(Endpoint::parse("rex:/private/tmp/rex guard.sock"))
    };
    assert_eq!(
        server_start_endpoint(&start, 123, prove).unwrap().key,
        "rex:/private/tmp/rex guard.sock"
    );
    assert_eq!(
        proved.borrow().as_slice(),
        [Path::new("/tmp/rex guard.sock")]
    );
    assert!(server_start_endpoint(&start, 123, |_| None).is_none());
    assert!(server_start_endpoint(&start, 456, prove).is_none());
    assert_eq!(
        start.calls.borrow().as_slice(),
        [
            Path::new("/tmp/rex guard.sock"),
            Path::new("/tmp/rex guard.sock"),
            Path::new("/tmp/rex guard.sock")
        ]
    );
    start.peer = None;
    assert!(server_start_endpoint(&start, 123, prove).is_none());
    start.server = Some("tcp://remote:7000".into());
    start.calls.borrow_mut().clear();
    assert!(server_start_endpoint(&start, 123, prove).is_none());
    assert!(start.calls.borrow().is_empty());
    start.server = None;
    assert!(server_start_endpoint(&start, 123, prove).is_none());
    assert!(start.calls.borrow().is_empty());
    assert_eq!(proved.borrow().len(), 1);
}

#[test]
fn refresh_remembers_a_removed_managed_line_without_restoring_it() {
    let f = Fixture::new();
    let config = f.0.join("init.lua");
    let module = f.0.join("namedrop.lua");
    fs::write(&config, "-- the person removed the line\n").unwrap();
    fs::write(
        crate::locator::rex_registration(&f.0),
        json!({"config":config,"module":module,"line":"inserted","predecessors":[{"state":"/old"}]})
            .to_string(),
    )
    .unwrap();
    refresh(&f.0, Path::new("/runtime/namedrop"), &f.0.join("state")).unwrap();
    let saved = registration(&f.0).unwrap().unwrap();
    assert_eq!(saved["line"], "removed");
    assert_eq!(saved["predecessors"], json!([{"state":"/old"}]));
    assert_eq!(
        fs::read_to_string(&config).unwrap(),
        "-- the person removed the line\n"
    );
}

#[test]
fn the_line_state_is_read_from_init_lua_each_time_and_a_failed_read_changes_nothing() {
    let f = Fixture::new();
    let config = f.0.join("init.lua");
    let module = f.0.join("namedrop.lua");
    let path = crate::locator::rex_registration(&f.0);
    let state = f.0.join("state");
    let refresh_with = |line: &str| {
        fs::write(
            &path,
            json!({"config":config,"module":module,"line":line}).to_string(),
        )
        .unwrap();
        refresh(&f.0, Path::new("/runtime/namedrop"), &state).unwrap();
        registration(&f.0).unwrap().unwrap()["line"].clone()
    };
    let confirmed =
        |record: &Value| Ok::<_, String>(json!({"confirmed":true,"line":record["line"]}));
    fs::create_dir(&config).unwrap();
    assert_eq!(refresh_with("inserted"), "inserted");
    assert_eq!(
        inspect_with(Some(&f.0), confirmed).unwrap().unwrap()["confirmed"],
        true
    );
    assert_eq!(refresh_with("removed"), "removed");
    fs::remove_dir(&config).unwrap();
    fs::write(&config, format!("{CONFIG_LINE}\n-- mine\n")).unwrap();
    fs::set_permissions(&config, fs::Permissions::from_mode(0o000)).unwrap();
    if fs::read(&config).is_err() {
        assert_eq!(refresh_with("inserted"), "inserted");
    }
    fs::set_permissions(&config, fs::Permissions::from_mode(0o600)).unwrap();
    assert_eq!(refresh_with("removed"), "inserted");
    fs::write(
        &path,
        json!({"config":config,"module":module,"line":"removed"}).to_string(),
    )
    .unwrap();
    let report = inspect_with(Some(&f.0), confirmed).unwrap().unwrap();
    assert_eq!(report["confirmed"], true, "{report}");
    assert_eq!(report["line"], "inserted");
    fs::write(&config, "-- mine\n").unwrap();
    assert_eq!(
        inspect_with(Some(&f.0), confirmed).unwrap().unwrap()["confirmed"],
        false
    );
    assert_eq!(refresh_with("inserted"), "removed");
    fs::remove_file(&config).unwrap();
    assert_eq!(refresh_with("inserted"), "removed");
    for line in ["present", "printed"] {
        assert_eq!(refresh_with(line), line);
    }
    assert!(!config.exists());
}

#[test]
fn shortcuts_name_keys_only_for_a_confirmed_module_and_a_reload_for_a_stale_one() {
    let f = Fixture::new();
    let module = f.0.join("namedrop.lua");
    let config = f.0.join("init.lua");
    let (launcher, state) = (Path::new("/new/runtime/namedrop"), Path::new("/new"));
    fs::write(&config, format!("{CONFIG_LINE}\n")).unwrap();
    fs::write(&module, module_text(launcher, state).unwrap()).unwrap();
    fs::write(
        crate::locator::rex_registration(&f.0),
        json!({"module":module,"config":config,"line":"inserted","launcher":launcher,"state":state})
            .to_string(),
    )
    .unwrap();
    let report = |confirmed: bool, loaded: &Path| {
        let about = json!({"module":format!("@{}", loaded.display()),"launcher":"/old/runtime/namedrop","state":"/old"});
        move |record: &Value| {
            Ok::<_, String>(
                json!({"confirmed":confirmed,"module":record["module"],"keys":["k"],"actions_complete":true,"about":about}),
            )
        }
    };
    let shortcuts = |confirmed, loaded: &Path| {
        shortcut_report(inspect_with(Some(&f.0), report(confirmed, loaded)))
    };
    assert_eq!(
        shortcuts(true, &module),
        json!({"status":"rex_module","path":module,"keys":["k"]})
    );
    let reload = json!({"status":"stale_module","path":module,"repair":RELOAD_REPAIR});
    assert_eq!(shortcuts(false, &module), reload);
    let reinstall = json!({"status":"no_module", "repair":"Run sh scripts/install.sh."});
    assert_eq!(shortcuts(false, &f.0.join("other/namedrop.lua")), reinstall);
    fs::write(
        &module,
        module_text(Path::new("/elsewhere"), state).unwrap(),
    )
    .unwrap();
    assert_eq!(shortcuts(false, &module), reinstall);
    fs::write(&module, module_text(launcher, state).unwrap()).unwrap();
    assert_eq!(shortcuts(false, &module), reload);
    fs::write(&config, "-- mine\n").unwrap();
    assert_eq!(shortcuts(true, &module), reinstall);
    assert_eq!(shortcuts(false, &module), reinstall);
}
