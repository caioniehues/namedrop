#[path = "support/binary.rs"]
mod binary;

use serde_json::{Value, json};
use std::{
    collections::BTreeMap,
    fs,
    io::{self, Read, Write},
    os::unix::{
        fs::PermissionsExt,
        net::{UnixListener, UnixStream},
    },
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
    thread,
    time::Duration,
};

const LINE: &str = r#"pcall(require, "namedrop");"#;

struct Fixture(PathBuf);
impl Fixture {
    fn new() -> Self {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let path = std::env::temp_dir().join(format!(
            "nd-u7-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        fs::create_dir_all(path.join("home")).unwrap();
        fs::create_dir_all(path.join("state")).unwrap();
        Self(path)
    }
}
impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

/// The U6 review's F2: the Rex module is no agent package, so a module the
/// owner's refresh cannot write is reported on its own and leaves both agent
/// packages (`pi` and `agy`) installed and activation successful.
#[cfg(feature = "test-support")]
#[test]
fn a_module_the_refresh_cannot_write_is_reported_alone_and_leaves_both_packages() {
    use namedrop::{
        AgentConfigDirectories, LifecycleRuntime, ProcessIds, SystemClock,
        execute_lifecycle_operation, mux::fake::FakeMux,
    };
    let endpoint = "rex:/tmp/u7-f2-never.sock";
    for shape in [
        "symlink",
        "unparsable",
        "unreadable",
        "missing-folder",
        "relative",
    ] {
        let f = Fixture::new();
        let home = f.0.join("home");
        let state = f.0.join("state");
        let config = f.0.join("cfg/init.lua");
        fs::create_dir_all(config.parent().unwrap()).unwrap();
        fs::write(&config, "-- person's config\n").unwrap();
        fs::create_dir_all(home.join(".config/namedrop")).unwrap();
        let registration = home.join(".config/namedrop/rex.json");
        let record = |module: &str| {
            fs::write(
                &registration,
                json!({"module":module,"config":config,"line":"inserted"}).to_string(),
            )
            .unwrap();
        };
        let linked = f.0.join("cfg/namedrop.lua");
        match shape {
            "symlink" => {
                let target = f.0.join("dotfiles-namedrop.lua");
                fs::write(&target, format!("{}\n", namedrop::rex_ui::MANAGED_LINE)).unwrap();
                std::os::unix::fs::symlink(&target, &linked).unwrap();
                record(linked.to_str().unwrap());
            }
            "unparsable" => fs::write(&registration, "{not json").unwrap(),
            "unreadable" => {
                record(linked.to_str().unwrap());
                fs::set_permissions(&registration, fs::Permissions::from_mode(0o000)).unwrap();
            }
            "missing-folder" => record(f.0.join("gone/namedrop.lua").to_str().unwrap()),
            _ => record("namedrop.lua"),
        }
        let mux = FakeMux::world()
            .endpoint(endpoint)
            .space("s1")
            .pane("p1")
            .build();
        let ids = ProcessIds::default();
        let runtime = LifecycleRuntime {
            state_directory: &state,
            home_directory: Some(&home),
            agent_config: AgentConfigDirectories::default(),
            cwd: &f.0,
            workspace_id: Some("s1"),
            current_pane_id: Some("p1"),
            session_socket_id: endpoint,
            mux: &mux,
            clock: &SystemClock,
            ids: &ids,
        };
        let report = execute_lifecycle_operation("activate", json!({"confirmed":true}), &runtime)
            .unwrap_or_else(|error| panic!("{endpoint} {shape}: {error}"));
        for agent in ["pi", "agy"] {
            let package = &report["integration_packages"][agent];
            assert_eq!(
                package["installed"], true,
                "{endpoint} {shape} {agent}: {report}"
            );
            assert_eq!(package["error"], Value::Null, "{endpoint} {shape} {agent}");
            assert_ne!(package["configuration"], "installation_failed");
            assert_ne!(
                report["agent_integration_hook_activation"][agent]["status"], "installation_failed",
                "{endpoint} {shape} {agent}"
            );
        }
        assert_eq!(report["rex_module"]["written"], false, "{endpoint} {shape}");
        assert!(
            report["rex_module"]["error"]
                .as_str()
                .is_some_and(|error| !error.is_empty()),
            "{endpoint} {shape}: {report}"
        );
        assert_eq!(fs::read_to_string(&config).unwrap(), "-- person's config\n");
        if shape == "unreadable" {
            fs::set_permissions(&registration, fs::Permissions::from_mode(0o600)).unwrap();
        }
    }
}

#[derive(Default)]
struct ServerConfig {
    reloads: usize,
    fail_before: bool,
    fail_at: Option<usize>,
    warning: bool,
    wrong: Option<&'static str>,
    edit_during_error: bool,
}

struct InstallServer {
    socket: PathBuf,
    state: Arc<Mutex<ServerConfig>>,
    done: Arc<AtomicBool>,
    thread: Option<thread::JoinHandle<()>>,
}

impl InstallServer {
    fn start(root: PathBuf, config: PathBuf) -> Self {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let socket = std::env::temp_dir().join(format!(
            "nd-ri-{}-{}.sock",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        let _ = fs::remove_file(&socket);
        let listener = UnixListener::bind(&socket).unwrap();
        let state = Arc::new(Mutex::new(ServerConfig::default()));
        let done = Arc::new(AtomicBool::new(false));
        let shared = Arc::clone(&state);
        let stop = Arc::clone(&done);
        let socket_str = socket.to_string_lossy().into_owned();
        let pid = std::process::id();
        let thread = thread::spawn(move || {
            for incoming in listener.incoming() {
                if stop.load(Ordering::Acquire) {
                    break;
                }
                let Ok(mut stream) = incoming else {
                    break;
                };
                let _ = serve_install(&mut stream, pid, &socket_str, &root, &config, &shared);
            }
        });
        Self {
            socket,
            state,
            done,
            thread: Some(thread),
        }
    }

    fn config(&self) -> std::sync::MutexGuard<'_, ServerConfig> {
        self.state.lock().unwrap()
    }
}

impl Drop for InstallServer {
    fn drop(&mut self) {
        self.done.store(true, Ordering::Release);
        let _ = UnixStream::connect(&self.socket);
        if let Some(handle) = self.thread.take() {
            let _ = handle.join();
        }
        let _ = fs::remove_file(&self.socket);
    }
}

fn read_ws_frame(stream: &mut UnixStream) -> io::Result<Option<Value>> {
    let mut header = [0u8; 2];
    stream.read_exact(&mut header)?;
    let opcode = header[0] & 0x0f;
    let masked = (header[1] & 0x80) != 0;
    let mut len = (header[1] & 0x7f) as usize;
    if len == 126 {
        let mut ext = [0u8; 2];
        stream.read_exact(&mut ext)?;
        len = u16::from_be_bytes(ext) as usize;
    } else if len == 127 {
        let mut ext = [0u8; 8];
        stream.read_exact(&mut ext)?;
        len = usize::try_from(u64::from_be_bytes(ext)).expect("a test frame fits memory");
    }
    let mut mask = [0u8; 4];
    if masked {
        stream.read_exact(&mut mask)?;
    }
    let mut payload = vec![0u8; len];
    stream.read_exact(&mut payload)?;
    if masked {
        for (i, byte) in payload.iter_mut().enumerate() {
            *byte ^= mask[i % 4];
        }
    }
    if opcode == 8 {
        return Ok(None);
    }
    serde_json::from_slice(&payload)
        .map(Some)
        .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))
}

fn write_ws_frame(stream: &mut UnixStream, value: &Value) -> io::Result<()> {
    let data = serde_json::to_vec(value)
        .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))?;
    let mut frame = Vec::with_capacity(data.len() + 10);
    frame.push(0x81);
    if data.len() < 126 {
        frame.push(u8::try_from(data.len()).expect("checked above"));
    } else if u16::try_from(data.len()).is_ok() {
        frame.push(126);
        frame.extend_from_slice(
            &u16::try_from(data.len())
                .expect("checked above")
                .to_be_bytes(),
        );
    } else {
        frame.push(127);
        frame.extend_from_slice(&(data.len() as u64).to_be_bytes());
    }
    frame.extend_from_slice(&data);
    stream.write_all(&frame)?;
    stream.flush()
}

fn config_loaded(config: &Path) -> bool {
    fs::read(config).is_ok_and(|bytes| {
        bytes
            .split(|b| *b == b'\n')
            .any(|line| std::str::from_utf8(line).is_ok_and(|s| s.trim() == LINE))
    })
}

fn serve_install(
    stream: &mut UnixStream,
    pid: u32,
    socket: &str,
    root: &Path,
    config: &Path,
    state: &Mutex<ServerConfig>,
) -> io::Result<()> {
    stream.set_read_timeout(Some(Duration::from_secs(5)))?;
    stream.set_write_timeout(Some(Duration::from_secs(5)))?;
    let mut head = Vec::new();
    let mut byte = [0u8; 1];
    while !head.ends_with(b"\r\n\r\n") {
        stream.read_exact(&mut byte)?;
        head.push(byte[0]);
    }
    stream.write_all(
        b"HTTP/1.1 101 Switching Protocols\r\n\
          Upgrade: websocket\r\n\
          Connection: Upgrade\r\n\
          Sec-WebSocket-Protocol: rex.control.v1\r\n\r\n",
    )?;
    stream.flush()?;
    let Some(hello) = read_ws_frame(stream)? else {
        return Ok(());
    };
    if hello["type"] != "hello" {
        return Ok(());
    }
    write_ws_frame(
        stream,
        &json!({
            "type": "welcome",
            "protocol": "rex.control.v1",
            "api_revision": 41,
            "limits": {"max_message_bytes": 4_194_304}
        }),
    )?;
    while let Some(request) = read_ws_frame(stream)? {
        let method = request["method"].as_str().unwrap_or_default();
        let payload = match method {
            "server.status" => json!({
                "pid": pid,
                "listeners": [{"primary": true, "transport": "unix", "addresses": [socket]}]
            }),
            "session.list" => json!({"sessions": []}),
            "client.keymap" => {
                let actions: Vec<Value> = if config_loaded(config) {
                    [
                        "activate",
                        "name",
                        "manage",
                        "status",
                        "doctor",
                        "jump",
                        "spawn",
                        "pause",
                        "resume",
                        "deactivate",
                        "about",
                    ]
                    .into_iter()
                    .map(|name| json!({"name": format!("namedrop_{name}")}))
                    .collect()
                } else {
                    Vec::new()
                };
                json!({
                    "config": {"path": config, "exists": config.exists()},
                    "actions": actions,
                    "bindings": [],
                    "diagnostics": []
                })
            }
            "server.config_reload" => {
                let mut guard = state.lock().unwrap();
                guard.reloads += 1;
                // Ensure Namedrop does not hold packages.lock across a Rex reload.
                let lock_path = root.join("home/.config/namedrop/packages.lock");
                if lock_path.exists() {
                    let lock = fs::OpenOptions::new()
                        .read(true)
                        .write(true)
                        .open(&lock_path)?;
                    lock.try_lock().map_err(|_| {
                        io::Error::other("packages.lock remained held during config_reload")
                    })?;
                    let _ = lock.unlock();
                }
                let failed = guard.fail_before || guard.fail_at == Some(guard.reloads);
                if failed && guard.edit_during_error {
                    let _ = fs::write(config, "-- edited by person\n");
                }
                let diagnostics = if failed {
                    json!([{"message": "fixture diagnostic", "severity": "error"}])
                } else if guard.warning {
                    json!([{"message": "fixture diagnostic", "severity": "warning"}])
                } else {
                    json!([])
                };
                json!({"generation": guard.reloads, "diagnostics": diagnostics})
            }
            "client.action" => {
                let wrong = state.lock().unwrap().wrong;
                let result = if config_loaded(config) {
                    let record: Value = serde_json::from_slice(
                        &fs::read(root.join("home/.config/namedrop/rex.json")).unwrap(),
                    )
                    .unwrap();
                    let mut about = json!({
                        "module": format!("@{}", record["module"].as_str().unwrap()),
                        "launcher": record["launcher"],
                        "state": record["state"],
                    });
                    if let Some(field) = wrong {
                        about[field] = json!("/another/install");
                    }
                    about
                } else {
                    Value::Null
                };
                json!({"result": result, "client_actions": []})
            }
            other => {
                return Err(io::Error::other(format!("unexpected method {other}")));
            }
        };
        write_ws_frame(
            stream,
            &json!({"type": "response", "id": request["id"], "seq": 1, "payload": payload}),
        )?;
    }
    Ok(())
}

fn snapshot_files(root: &Path) -> BTreeMap<PathBuf, Vec<u8>> {
    let mut out = BTreeMap::new();
    let mut stack = vec![root.to_path_buf()];
    while let Some(dir) = stack.pop() {
        let Ok(entries) = fs::read_dir(&dir) else {
            continue;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            let Ok(meta) = fs::symlink_metadata(&path) else {
                continue;
            };
            if meta.is_dir() {
                stack.push(path);
            } else if meta.is_file() {
                let rel = path.strip_prefix(root).unwrap().to_path_buf();
                out.insert(rel, fs::read(&path).unwrap());
            }
        }
    }
    out
}

fn backups_for(config: &Path) -> Vec<PathBuf> {
    let prefix = format!(
        "{}.namedrop-",
        config.file_name().unwrap().to_string_lossy()
    );
    let mut found: Vec<_> = fs::read_dir(config.parent().unwrap())
        .unwrap()
        .flatten()
        .map(|entry| entry.path())
        .filter(|path| {
            path.file_name()
                .and_then(|name| name.to_str())
                .is_some_and(|name| {
                    name.starts_with(&prefix)
                        && std::path::Path::new(name)
                            .extension()
                            .is_some_and(|ext| ext.eq_ignore_ascii_case("bak"))
                })
        })
        .collect();
    found.sort();
    found
}

fn make_case(
    base: &Path,
    name: &str,
    contents: Option<&[u8]>,
    custom: bool,
) -> (PathBuf, PathBuf, InstallServer) {
    let place = base.join(name);
    fs::create_dir_all(place.join("home")).unwrap();
    fs::create_dir_all(place.join("state")).unwrap();
    let config = if custom {
        place.join("custom/init.lua")
    } else {
        place.join("home/.config/rex/init.lua")
    };
    fs::create_dir_all(config.parent().unwrap()).unwrap();
    if let Some(bytes) = contents {
        fs::write(&config, bytes).unwrap();
    }
    let server = InstallServer::start(place.clone(), config.clone());
    (place, config, server)
}

fn run_install(
    place: &Path,
    server: &InstallServer,
    args: &[&str],
    expect_ok: bool,
) -> std::process::Output {
    let out = binary::namedrop()
        .env_clear()
        .env("HOME", place.join("home"))
        .env("PATH", "/usr/bin:/bin")
        .env("NAMEDROP_STATE_DIR", place.join("state"))
        .env("REX_SERVER", format!("unix://{}", server.socket.display()))
        .env("SHELL", "/bin/none")
        .args(["--json", "install"])
        .args(args)
        .args(["--input-json", "{\"confirmed\":true}"])
        .output()
        .unwrap();
    if expect_ok {
        assert!(out.status.success(), "{args:?}: {out:?}");
    } else {
        assert!(!out.status.success(), "{args:?}: {out:?}");
    }
    out
}

#[test]
fn installer_round_trips_guarded_config_and_rolls_back_rpc_errors() {
    let root = Fixture::new();

    // 1. Idempotent round-trip & removal across diverse init.lua shapes.
    let cases: [(&str, Option<&[u8]>); 7] = [
        ("absent", None),
        ("return", Some(b"return {}\n")),
        ("comment", Some(b"-- no newline")),
        ("paren", Some(b"(function() return 1 end)()\n")),
        ("crlf", Some(b"-- config\r\n")),
        ("comment-require", Some(b"-- require(\"namedrop\")\n")),
        (
            "string-require",
            Some(b"local s = 'require(\"namedrop\")'\n"),
        ),
    ];
    for (name, contents) in cases {
        let (place, config, server) = make_case(&root.0, name, contents, name == "return");
        run_install(&place, &server, &[], true);
        let after = snapshot_files(&place);
        run_install(&place, &server, &[], true);
        assert_eq!(
            snapshot_files(&place),
            after,
            "{name}: second install changed a file"
        );
        let record: Value = serde_json::from_slice(
            &fs::read(place.join("home/.config/namedrop/rex.json")).unwrap(),
        )
        .unwrap();
        assert_eq!(record["line"], "inserted");
        assert_eq!(record["config"], json!(config));
        assert_eq!(
            record["module"],
            json!(config.parent().unwrap().join("namedrop.lua"))
        );
        assert!(
            place
                .join("home/.pi/agent/extensions/namedrop/index.ts")
                .is_file()
        );
        assert!(
            place
                .join("home/.gemini/config/plugins/namedrop/plugin.json")
                .is_file()
        );
        assert!(place.join("home/.local/bin/namedrop").is_file());

        run_install(&place, &server, &["--remove"], true);
        assert_eq!(fs::read(&config).unwrap(), contents.unwrap_or(b""));
        assert!(!config.parent().unwrap().join("namedrop.lua").exists());
        assert!(!place.join("home/.config/namedrop/rex.json").exists());
        assert!(!place.join("home/.pi/agent/extensions/namedrop").exists());
        assert!(!place.join("home/.gemini/config/plugins/namedrop").exists());
        assert!(!place.join("home/.local/bin/namedrop").exists());
        assert!(place.join("state").is_dir());
    }

    // 2. Unmanaged namedrop.lua is never overwritten.
    {
        let (place, config, server) =
            make_case(&root.0, "ownership", Some(b"-- personal config\n"), false);
        fs::write(
            config.parent().unwrap().join("namedrop.lua"),
            "-- my module\n",
        )
        .unwrap();
        let out = run_install(&place, &server, &[], false);
        assert!(String::from_utf8_lossy(&out.stdout).contains("not managed"));
        assert_eq!(fs::read(&config).unwrap(), b"-- personal config\n");
    }

    // 3. --print-config and pre-existing user line are preserved on removal.
    {
        let (place, config, server) =
            make_case(&root.0, "printed", Some(b"-- personal config\n"), false);
        let original = fs::read(&config).unwrap();
        run_install(&place, &server, &["--print-config"], true);
        assert_eq!(fs::read(&config).unwrap(), original);
        let record_path = place.join("home/.config/namedrop/rex.json");
        let rec: Value = serde_json::from_slice(&fs::read(&record_path).unwrap()).unwrap();
        assert_eq!(rec["line"], "printed");
        fs::write(&config, format!("{LINE}\n-- personal config\n")).unwrap();
        run_install(&place, &server, &[], true);
        let rec: Value = serde_json::from_slice(&fs::read(&record_path).unwrap()).unwrap();
        assert_eq!(rec["line"], "present");
        run_install(&place, &server, &["--remove"], true);
        assert!(
            fs::read_to_string(&config).unwrap().starts_with(LINE),
            "personal line was removed"
        );
    }

    // 4. A person's own line deleted later is inserted by the next install; an
    //    inserted line removed by the person stays out.
    {
        let (place, config, server) = make_case(
            &root.0,
            "present-deleted",
            Some(format!("{LINE}\n-- personal config\n").as_bytes()),
            false,
        );
        let record_path = place.join("home/.config/namedrop/rex.json");
        run_install(&place, &server, &[], true);
        let rec: Value = serde_json::from_slice(&fs::read(&record_path).unwrap()).unwrap();
        assert_eq!(rec["line"], "present");
        fs::write(&config, "-- personal config\n").unwrap();
        run_install(&place, &server, &[], true);
        assert_eq!(
            fs::read_to_string(&config).unwrap(),
            format!("{LINE}\n-- personal config\n")
        );
        let rec: Value = serde_json::from_slice(&fs::read(&record_path).unwrap()).unwrap();
        assert_eq!(rec["line"], "inserted");
    }
    {
        let (place, config, server) = make_case(
            &root.0,
            "removed-line",
            Some(b"-- personal config\n"),
            false,
        );
        let record_path = place.join("home/.config/namedrop/rex.json");
        run_install(&place, &server, &[], true);
        fs::write(&config, "-- person removed it\n").unwrap();
        run_install(&place, &server, &[], true);
        assert_eq!(
            fs::read_to_string(&config).unwrap(),
            "-- person removed it\n"
        );
        let rec: Value = serde_json::from_slice(&fs::read(&record_path).unwrap()).unwrap();
        assert_eq!(rec["line"], "removed");
        run_install(&place, &server, &[], true);
        assert_eq!(
            fs::read_to_string(&config).unwrap(),
            "-- person removed it\n"
        );
    }

    // 5. Symlinked init.lua is never edited; replacing with a regular file works.
    {
        let (place, config, server) =
            make_case(&root.0, "symlink", Some(b"-- personal config\n"), false);
        let target = place.join("real.lua");
        fs::rename(&config, &target).unwrap();
        std::os::unix::fs::symlink(&target, &config).unwrap();
        run_install(&place, &server, &[], true);
        assert!(fs::symlink_metadata(&config).unwrap().is_symlink());
        assert_eq!(fs::read_to_string(&target).unwrap(), "-- personal config\n");
        assert!(config.parent().unwrap().join("namedrop.lua").is_file());
        fs::remove_file(&config).unwrap();
        fs::write(&config, "-- now regular\n").unwrap();
        run_install(&place, &server, &[], true);
        assert!(fs::read_to_string(&config).unwrap().starts_with(LINE));
    }

    // 6. Reload failures roll back cleanly and respect concurrent human edits.
    for scenario in ["before", "after", "warning", "person-change"] {
        let (place, config, server) =
            make_case(&root.0, scenario, Some(b"-- personal config\n"), false);
        let before = fs::read(&config).unwrap();
        {
            let mut cfg = server.config();
            cfg.fail_before = scenario == "before";
            cfg.fail_at = matches!(scenario, "after" | "person-change").then_some(2);
            cfg.warning = scenario == "warning";
            cfg.edit_during_error = scenario == "person-change";
        }
        run_install(&place, &server, &[], scenario == "warning");
        if matches!(scenario, "before" | "after") {
            assert_eq!(fs::read(&config).unwrap(), before, "{scenario}");
        }
        if scenario == "person-change" {
            assert_eq!(
                fs::read_to_string(&config).unwrap(),
                "-- edited by person\n"
            );
            assert_ne!(backups_for(&config), [] as [std::path::PathBuf; 0]);
        }
    }

    // 7. Reload rejection wording distinguishes edited vs unedited configs.
    for edited in [false, true] {
        let (place, config, server) = make_case(
            &root.0,
            &format!("reload-wording-{edited}"),
            Some(b"-- personal config\n"),
            false,
        );
        server.config().fail_at = Some(2);
        let args: &[&str] = if edited { &[] } else { &["--print-config"] };
        let out = run_install(&place, &server, args, false);
        let parsed: Value = serde_json::from_slice(&out.stdout).unwrap();
        let diagnostic = r#"{"diagnostics":[{"message":"fixture diagnostic","severity":"error"}],"generation":2}"#;
        let mut expected = if edited {
            format!("Rex rejected the edit: {diagnostic}")
        } else {
            format!("Rex rejected its configuration: {diagnostic}")
        };
        if edited {
            expected.push_str(&format!(". Restored {} byte for byte.", config.display()));
        }
        assert_eq!(parsed["error"]["message"], expected, "{parsed}");
    }

    // 8. Unconfirmed `about` rolls back every written artifact, then succeeds once fixed.
    let binary_path = fs::canonicalize(binary::namedrop_path()).unwrap();
    for field in ["module", "launcher", "state"] {
        for edited in [false, true] {
            let original: Vec<u8> = if edited {
                b"-- personal config\n".to_vec()
            } else {
                format!("{LINE}\n-- personal config\n").into_bytes()
            };
            let (place, config, server) = make_case(
                &root.0,
                &format!("wrong-{field}-{edited}"),
                Some(&original),
                false,
            );
            server.config().wrong = Some(field);
            let out = run_install(&place, &server, &[], false);
            let parsed: Value = serde_json::from_slice(&out.stdout).unwrap();
            let message = parsed["error"]["message"].as_str().unwrap();
            assert!(
                message.starts_with("Namedrop's module is not confirmed: "),
                "{message}"
            );
            if edited {
                assert!(
                    message.ends_with(&format!(". Restored {} byte for byte.", config.display())),
                    "{message}"
                );
            }
            let report_json = message
                .strip_prefix("Namedrop's module is not confirmed: ")
                .unwrap()
                .split(". Restored ")
                .next()
                .unwrap();
            let report: Value = serde_json::from_str(report_json).unwrap();
            assert_eq!(report["confirmed"], false);
            assert_eq!(report["actions_complete"], true);
            assert_eq!(report["launcher"], json!(binary_path));
            assert_eq!(report["about"][field], "/another/install");
            let keys: Vec<(&str, &str)> = report["keys"]
                .as_array()
                .unwrap()
                .iter()
                .map(|k| (k["key"].as_str().unwrap(), k["action"].as_str().unwrap()))
                .collect();
            assert_eq!(
                keys,
                vec![
                    ("namedrop/i", "namedrop_name"),
                    ("namedrop/m", "namedrop_manage"),
                    ("namedrop/s", "namedrop_status"),
                    ("namedrop/h", "namedrop_doctor"),
                    ("namedrop/j", "namedrop_jump"),
                    ("namedrop/a", "namedrop_spawn"),
                ]
            );
            assert_eq!(fs::read(&config).unwrap(), original);
            assert!(!place.join("home/.config/namedrop/rex.json").exists());
            assert!(!config.parent().unwrap().join("namedrop.lua").exists());
            assert!(!place.join("home/.pi/agent/extensions/namedrop").exists());
            assert!(!place.join("home/.gemini/config/plugins/namedrop").exists());
            assert!(!place.join("home/.local/bin/namedrop").exists());

            server.config().wrong = None;
            run_install(&place, &server, &[], true);
            assert!(place.join("home/.config/namedrop/rex.json").exists());
        }
    }

    // 9. Non-UTF-8 bytes are edited as bytes, restored on removal, and keep only newest backup.
    {
        let latin1: &[u8] = b"-- caf\xe9 config\nlocal x = 1\n";
        let (place, config, server) = make_case(&root.0, "latin1", Some(latin1), false);
        run_install(&place, &server, &[], true);
        let mut expected_inserted = format!("{LINE}\n").into_bytes();
        expected_inserted.extend_from_slice(latin1);
        assert_eq!(fs::read(&config).unwrap(), expected_inserted);
        let baks = backups_for(&config);
        assert_eq!(baks.len(), 1);
        assert_eq!(fs::read(&baks[0]).unwrap(), latin1);

        run_install(&place, &server, &["--remove"], true);
        assert_eq!(fs::read(&config).unwrap(), latin1);
        let baks = backups_for(&config);
        assert_eq!(baks.len(), 1, "older backups were kept");
        assert_eq!(fs::read(&baks[0]).unwrap(), expected_inserted);
    }

    // 10. An unwritable config folder falls back cleanly to --print-config behavior.
    // SAFETY: `geteuid` takes no pointers and has no preconditions.
    if unsafe { libc::geteuid() } != 0 {
        let (place, config, server) =
            make_case(&root.0, "unwritable", Some(b"-- personal config\n"), false);
        let before = fs::read(&config).unwrap();
        run_install(&place, &server, &["--print-config"], true);
        fs::set_permissions(config.parent().unwrap(), fs::Permissions::from_mode(0o555)).unwrap();
        let out = run_install(&place, &server, &[], true);
        fs::set_permissions(config.parent().unwrap(), fs::Permissions::from_mode(0o755)).unwrap();
        let data = &serde_json::from_slice::<Value>(&out.stdout).unwrap()["data"];
        assert_eq!(fs::read(&config).unwrap(), before);
        assert_eq!(backups_for(&config), [] as [std::path::PathBuf; 0]);
        assert_eq!(data["line"], "printed");
        assert_eq!(data["manual_config"], true);
        assert!(data["reason"].as_str().unwrap().contains("could not edit"));
        assert!(
            data["instruction"]
                .as_str()
                .unwrap()
                .contains(&config.display().to_string())
        );
        assert_eq!(data["config_line"], LINE);

        run_install(&place, &server, &[], true);
        assert_eq!(
            fs::read_to_string(&config).unwrap(),
            format!("{LINE}\n-- personal config\n")
        );
    }

    // 11. Removal succeeds over pre-existing config errors or unedited configs,
    //     and rolls back only when its own edit breaks reload.
    for name in ["remove-broken", "remove-unedited", "remove-rollback"] {
        let (place, config, server) =
            make_case(&root.0, name, Some(b"-- personal config\n"), false);
        let args: &[&str] = if name == "remove-unedited" {
            &["--print-config"]
        } else {
            &[]
        };
        run_install(&place, &server, args, true);
        let edited = fs::read(&config).unwrap();
        {
            let mut cfg = server.config();
            if name == "remove-rollback" {
                cfg.fail_at = Some(cfg.reloads + 2);
            } else {
                cfg.fail_before = true;
            }
        }
        let out = run_install(&place, &server, &["--remove"], name != "remove-rollback");
        if name == "remove-rollback" {
            assert_eq!(fs::read(&config).unwrap(), edited);
            assert!(String::from_utf8_lossy(&out.stdout).contains("Restored"));
            assert!(place.join("home/.config/namedrop/rex.json").exists());
            continue;
        }
        let data = &serde_json::from_slice::<Value>(&out.stdout).unwrap()["data"];
        assert_eq!(data["removed"], true, "{data}");
        assert_eq!(
            data.get("config_error").is_some(),
            name == "remove-broken",
            "{data}"
        );
        assert_eq!(fs::read(&config).unwrap(), b"-- personal config\n");
        assert!(!config.parent().unwrap().join("namedrop.lua").exists());
        assert!(!place.join("home/.config/namedrop/rex.json").exists());
    }

    // 12. --install-preview writes nothing and matches install's reported targets.
    for (shell, login) in [
        ("/bin/zsh", None),
        ("/bin/bash", Some(".bash_profile")),
        ("/bin/bash", None),
        ("/bin/sh", None),
    ] {
        let label = format!(
            "targets-{}-{}",
            shell.replace('/', "-"),
            login.unwrap_or("none")
        );
        let (place, config, server) =
            make_case(&root.0, &label, Some(b"-- personal config\n"), false);
        let home = place.join("home");
        if let Some(login) = login {
            fs::write(home.join(login), "# mine\n").unwrap();
        }
        let before = snapshot_files(&place);
        let preview_out = binary::namedrop()
            .env_clear()
            .env("HOME", &home)
            .env("PATH", "/usr/bin:/bin")
            .env("NAMEDROP_STATE_DIR", place.join("state"))
            .env("REX_SERVER", format!("unix://{}", server.socket.display()))
            .env("SHELL", shell)
            .arg("--install-preview")
            .output()
            .unwrap();
        assert!(preview_out.status.success(), "{shell}: {preview_out:?}");
        assert_eq!(snapshot_files(&place), before, "preview wrote a file");
        let preview: Value = serde_json::from_slice(&preview_out.stdout).unwrap();
        assert_eq!(preview["config"], json!(config));
        assert_eq!(
            preview["module"],
            json!(config.parent().unwrap().join("namedrop.lua"))
        );

        let install_out = binary::namedrop()
            .env_clear()
            .env("HOME", &home)
            .env("PATH", "/usr/bin:/bin")
            .env("NAMEDROP_STATE_DIR", place.join("state"))
            .env("REX_SERVER", format!("unix://{}", server.socket.display()))
            .env("SHELL", shell)
            .args(["--json", "install", "--input-json", "{\"confirmed\":true}"])
            .output()
            .unwrap();
        assert!(install_out.status.success(), "{shell}: {install_out:?}");
        let report = &serde_json::from_slice::<Value>(&install_out.stdout).unwrap()["data"];
        assert_eq!(
            report["targets"], preview["targets"],
            "install report targets diverged from --install-preview"
        );
        let listed: Vec<(&str, &str)> = preview["targets"]
            .as_array()
            .unwrap()
            .iter()
            .map(|t| (t["what"].as_str().unwrap(), t["path"].as_str().unwrap()))
            .collect();
        assert!(listed.contains(&(
            "pi extension",
            home.join(".pi/agent/extensions/namedrop").to_str().unwrap()
        )));
        assert!(
            listed.contains(&(
                "Antigravity plugin",
                home.join(".gemini/config/plugins/namedrop")
                    .to_str()
                    .unwrap()
            ))
        );
        for (_, path) in &listed {
            assert!(
                Path::new(path).exists(),
                "{shell}: listed target missing: {path}"
            );
        }
    }

    // 13. Explicit unreachable REX_SERVER stops --install-preview with exit 69 and writes nothing.
    {
        let place = root.0.join("no-server");
        fs::create_dir_all(place.join("home")).unwrap();
        fs::create_dir_all(place.join("state")).unwrap();
        let before = snapshot_files(&place);
        let out = binary::namedrop()
            .env_clear()
            .env("HOME", place.join("home"))
            .env("PATH", "/usr/bin:/bin")
            .env("NAMEDROP_STATE_DIR", place.join("state"))
            .env(
                "REX_SERVER",
                format!("unix://{}", place.join("gone.sock").display()),
            )
            .env("SHELL", "/bin/zsh")
            .arg("--install-preview")
            .output()
            .unwrap();
        assert_eq!(out.status.code(), Some(69), "{out:?}");
        assert_eq!(out.stdout, [] as [u8; 0]);
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(
            stderr.contains("Start Rex")
                && stderr.contains("sh scripts/install.sh again")
                && !stderr.contains('{'),
            "{stderr}"
        );
        assert_eq!(snapshot_files(&place), before);
    }
}
