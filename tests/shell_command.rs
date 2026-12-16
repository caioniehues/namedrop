#[path = "support/binary.rs"]
mod binary;

#[path = "support/cleanup.rs"]
mod cleanup;
#[path = "support/executable.rs"]
mod executable;

use serde_json::{Value, json};
use std::{
    fs,
    io::{self, Read, Write},
    os::unix::{
        net::{UnixListener, UnixStream},
        process::CommandExt,
    },
    path::{Path, PathBuf},
    process::{Child, Command, Stdio},
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
    thread,
    time::Duration,
};

struct RexServer {
    socket: PathBuf,
    done: Arc<AtomicBool>,
    thread: Option<thread::JoinHandle<()>>,
}

impl RexServer {
    fn start(shell_pid: u32) -> Self {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let socket = std::env::temp_dir().join(format!(
            "nd-sh-rex-{}-{}.sock",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        let _ = fs::remove_file(&socket);
        let listener = UnixListener::bind(&socket).unwrap();
        let done = Arc::new(AtomicBool::new(false));
        let stop = Arc::clone(&done);
        let socket_str = socket.to_string_lossy().into_owned();
        let server_pid = std::process::id();
        let thread = thread::spawn(move || {
            for incoming in listener.incoming() {
                if stop.load(Ordering::Acquire) {
                    break;
                }
                let Ok(mut stream) = incoming else {
                    break;
                };
                let _ = serve_rex(&mut stream, server_pid, &socket_str, shell_pid);
            }
        });
        Self {
            socket,
            done,
            thread: Some(thread),
        }
    }
}

impl Drop for RexServer {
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

fn serve_rex(
    stream: &mut UnixStream,
    server_pid: u32,
    socket: &str,
    shell_pid: u32,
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
        let params = &request["payload"];
        let payload = match method {
            "server.status" => json!({
                "pid": server_pid,
                "host_id": "host:local",
                "listeners": [{"primary": true, "transport": "unix", "addresses": [socket]}]
            }),
            "session.list" => json!({
                "sessions": [{"session_id": "w1", "label": "work"}]
            }),
            "session.attach" => json!({
                "view": {"windows": [{"layers": [{"blocks": [{"block_id": "p1", "host_id": "host:local"}]}]}]}
            }),
            "session.list_blocks" => json!({
                "blocks": [{
                    "block_id": "p1",
                    "label": "shell",
                    "creator_name": "com.superlogical.terminal",
                    "host_id": "host:local",
                    "placement": "placed",
                    "window_id": "tab1"
                }]
            }),
            "target.resolve" => {
                if params["kinds"][0] == "window" {
                    json!({"results": [{
                        "status": "resolved",
                        "target": {"kind": "window", "session_id": "w1", "window_id": "tab1", "label": "Main"}
                    }]})
                } else {
                    json!({"results": [{
                        "status": "resolved",
                        "target": {"kind": "block", "session_id": "w1", "window_id": "tab1", "block_id": "p1", "label": "shell"}
                    }]})
                }
            }
            "com.superlogical.terminal.program_status" => json!({"records": []}),
            "com.superlogical.terminal.process" => json!({
                "child": {"pid": shell_pid, "name": "zsh", "path": "/bin/zsh"},
                "foreground": {"pid": shell_pid, "name": "zsh", "path": "/bin/zsh"}
            }),
            "session.set_block_label" | "session.set_window_label" => json!({}),
            other => {
                write_ws_frame(
                    stream,
                    &json!({
                        "type": "response",
                        "id": request["id"],
                        "seq": 1,
                        "error": {"code": "not_found", "message": format!("unexpected Rex method: {other}"), "status": 404}
                    }),
                )?;
                continue;
            }
        };
        write_ws_frame(
            stream,
            &json!({"type": "response", "id": request["id"], "seq": 1, "payload": payload}),
        )?;
    }
    Ok(())
}

struct Fixture {
    root: PathBuf,
    server: RexServer,
    shell_dummy: Child,
}

impl Fixture {
    fn new(label: &str) -> Self {
        let root = std::env::temp_dir().join(format!(
            "namedrop-shell-{}-{label} with 'quotes'",
            std::process::id()
        ));
        fs::create_dir_all(root.join("home")).unwrap();
        // Live solo process-group leader standing in for the pane's idle shell.
        let shell_dummy = Command::new("/bin/sleep")
            .arg("60")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .process_group(0)
            .spawn()
            .unwrap();
        let server = RexServer::start(shell_dummy.id());
        Self {
            root,
            server,
            shell_dummy,
        }
    }
    fn home(&self) -> PathBuf {
        self.root.join("home")
    }
    fn command(&self, executable: impl AsRef<std::ffi::OsStr>) -> Command {
        let mut command = crate::binary::command(executable);
        command
            .env("HOME", self.home())
            .env_remove("XDG_CONFIG_HOME")
            .env_remove("ZDOTDIR")
            .env_remove("NAMEDROP_STATE_DIR")
            .env_remove("REX_SERVER")
            .env_remove("REX_SESSION")
            .env_remove("REX_BLOCK")
            .env("SHELL", "/bin/zsh")
            .env("PATH", "/usr/bin:/bin")
            .env(
                "NAMEDROP_ENDPOINT",
                format!("rex:{}", self.server.socket.display()),
            )
            .env("NAMEDROP_SPACE_ID", "w1")
            .env("NAMEDROP_PANE_ID", "p1");
        command
    }
    fn activate(&self, binary: &std::path::Path) -> std::process::Output {
        self.activate_with_shell(binary, "/bin/zsh")
    }
    fn activate_with_shell(&self, binary: &std::path::Path, shell: &str) -> std::process::Output {
        let mut command = self.command(binary);
        command
            .env("SHELL", shell)
            .arg("--plugin-state")
            .arg(self.root.join("state"))
            .args(["activate", "--input-json", "{\"confirmed\":true}"]);
        command.output().unwrap()
    }
    fn cli(&self, args: &[&str]) -> std::process::Output {
        self.command(crate::binary::namedrop_path())
            .arg("--plugin-state")
            .arg(self.root.join("state"))
            .args(args)
            .output()
            .unwrap()
    }
    fn terminal(&self, args: &[&str]) -> std::process::Output {
        self.command("/usr/bin/python3")
            .args([
                "-c",
                r"
import errno, os, pty, subprocess, sys
master, slave = pty.openpty()
child = subprocess.Popen(sys.argv[1:], stdin=subprocess.DEVNULL, stdout=slave, stderr=slave)
os.close(slave)
try:
    while True:
        try:
            chunk = os.read(master, 65536)
        except OSError as error:
            if error.errno == errno.EIO: break
            raise
        if not chunk: break
        sys.stdout.buffer.write(chunk)
finally:
    os.close(master)
sys.exit(child.wait(timeout=10))
",
            ])
            .arg(crate::binary::namedrop_path())
            .arg("--plugin-state")
            .arg(self.root.join("state"))
            .args(args)
            .output()
            .unwrap()
    }
}
impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = self.shell_dummy.kill();
        let _ = self.shell_dummy.wait();
        let _ = cleanup::remove_fixture(&self.root);
    }
}
fn success(output: std::process::Output) -> String {
    assert!(output.status.success(), "{output:?}");
    String::from_utf8(output.stdout).unwrap()
}

#[test]
fn activation_makes_the_readme_command_work_in_a_fresh_shell_and_refreshes_its_path() {
    let f = Fixture::new("activation");
    let (shell, rc_name) = if Path::new("/bin/zsh").exists() {
        ("/bin/zsh", ".zshrc")
    } else {
        ("/bin/bash", ".bashrc")
    };
    fs::write(
        f.home().join(rc_name),
        "# existing settings\nexport KEEP_ME=yes\n",
    )
    .unwrap();
    let binary = std::path::Path::new(crate::binary::namedrop_path());
    success(f.activate_with_shell(binary, shell));
    let wrapper = f.home().join(".local/bin/namedrop");
    assert!(
        wrapper.is_file(),
        "activation must install the namedrop command"
    );
    let first_rc = fs::read(f.home().join(rc_name)).unwrap();
    let named = success(
        f.command(shell)
            .env("SHELL", shell)
            .args(["-ic", "namedrop name @build --type terminal"])
            .output()
            .unwrap(),
    );
    let named: serde_json::Value = serde_json::from_str(&named).unwrap();
    assert_eq!(named["data"]["alias"], "@build");
    assert_eq!(named["data"]["pane_type"], "terminal");
    assert!(f.root.join("state/namedrop.sqlite3").is_file());

    let next = f.root.join("replacement binary");
    executable::copy_executable(binary, &next);
    success(f.activate_with_shell(&next, shell));
    assert!(
        fs::read_to_string(&wrapper)
            .unwrap()
            .contains("replacement binary")
    );
    assert_eq!(fs::read(f.home().join(rc_name)).unwrap(), first_rc);
    let version = success(
        f.command(shell)
            .env("SHELL", shell)
            .args(["-ic", "namedrop --version; test \"$KEEP_ME\" = yes"])
            .output()
            .unwrap(),
    );
    assert_eq!(
        version.trim(),
        format!("namedrop {}", env!("CARGO_PKG_VERSION"))
    );
}

#[test]
fn activation_preserves_an_unrelated_command_and_shell_configuration() {
    let f = Fixture::new("conflict");
    fs::create_dir_all(f.home().join(".local/bin")).unwrap();
    let launcher = f.home().join(".local/bin/namedrop");
    fs::write(&launcher, "#!/bin/sh\necho user-owned\n").unwrap();
    fs::write(f.home().join(".zshrc"), "# untouched\n").unwrap();
    let result = f.activate(std::path::Path::new(crate::binary::namedrop_path()));
    assert!(!result.status.success());
    assert!(
        String::from_utf8(result.stdout)
            .unwrap()
            .contains("not owned by Namedrop")
    );
    assert_eq!(
        fs::read_to_string(launcher).unwrap(),
        "#!/bin/sh\necho user-owned\n"
    );
    assert_eq!(
        fs::read_to_string(f.home().join(".zshrc")).unwrap(),
        "# untouched\n"
    );
}

#[test]
fn activation_refuses_symlinked_startup_files_before_installing_the_command() {
    let f = Fixture::new("symlink");
    let original = f.root.join("user configuration");
    fs::write(&original, "# preserved\n").unwrap();
    std::os::unix::fs::symlink(&original, f.home().join(".zshrc")).unwrap();
    let result = f.activate(std::path::Path::new(crate::binary::namedrop_path()));
    assert!(!result.status.success());
    assert!(
        String::from_utf8(result.stdout)
            .unwrap()
            .contains("symbolic link")
    );
    assert!(!f.home().join(".local/bin/namedrop").exists());
    assert_eq!(fs::read_to_string(original).unwrap(), "# preserved\n");
}

#[test]
fn activation_reports_partial_installation_as_failure_in_json_and_human_output() {
    let f = Fixture::new("package-conflict");
    let skill = f.home().join(".pi/agent/extensions/namedrop");
    fs::create_dir_all(&skill).unwrap();
    fs::write(skill.join("SKILL.md"), "user-owned skill\n").unwrap();
    for human in [false, true] {
        let mut command = f.command(crate::binary::namedrop_path());
        command
            .arg("--plugin-state")
            .arg(f.root.join("state"))
            .args(["activate", "--input-json", "{\"confirmed\":true}"]);
        if human {
            command.arg("--human");
        } else {
            command.arg("--json");
        }
        let output = command.output().unwrap();
        assert_eq!(output.status.code(), Some(1), "{output:?}");
        if human {
            let message = String::from_utf8_lossy(&output.stderr);
            assert!(message.contains("integration needs attention"), "{message}");
            assert!(message.contains("State:"), "{message}");
        } else {
            let response: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
            assert_eq!(response["data"]["activated"], true);
            assert_eq!(
                response["data"]["integration_packages"]["pi"]["installed"],
                false
            );
        }
    }
    assert_eq!(
        fs::read_to_string(skill.join("SKILL.md")).unwrap(),
        "user-owned skill\n"
    );
}

#[test]
fn activation_supports_bash_login_and_interactive_shells_without_shadowing_profile() {
    let f = Fixture::new("bash");
    fs::write(f.home().join(".profile"), "export KEEP_ME=yes\n").unwrap();
    let activated = f
        .command(crate::binary::namedrop_path())
        .env("SHELL", "/bin/bash")
        .arg("--plugin-state")
        .arg(f.root.join("state"))
        .args(["activate", "--input-json", "{\"confirmed\":true}"])
        .output()
        .unwrap();
    success(activated);
    assert!(!f.home().join(".bash_profile").exists());
    for flag in ["-lc", "-ic"] {
        let output = success(
            f.command("/bin/bash")
                .args([flag, "namedrop --version"])
                .output()
                .unwrap(),
        );
        assert_eq!(
            output.trim(),
            format!("namedrop {}", env!("CARGO_PKG_VERSION"))
        );
    }
    success(
        f.command("/bin/bash")
            .args(["-lc", "test \"$KEEP_ME\" = yes"])
            .output()
            .unwrap(),
    );
}

#[test]
fn activation_honors_zdotdir_inside_the_isolated_home() {
    let f = Fixture::new("zdotdir");
    let zdotdir = f.home().join("zsh config");
    success(
        f.command(crate::binary::namedrop_path())
            .env("ZDOTDIR", &zdotdir)
            .arg("--plugin-state")
            .arg(f.root.join("state"))
            .args(["activate", "--input-json", "{\"confirmed\":true}"])
            .output()
            .unwrap(),
    );
    assert!(!f.home().join(".zshrc").exists());
    assert!(zdotdir.join(".zshrc").is_file());
    let output = if Path::new("/bin/zsh").exists() {
        success(
            f.command("/bin/zsh")
                .env("ZDOTDIR", &zdotdir)
                .args(["-ic", "namedrop --version"])
                .output()
                .unwrap(),
        )
    } else {
        success(
            f.command("/bin/sh")
                .env("ZDOTDIR", &zdotdir)
                .args(["-c", ". \"$ZDOTDIR/.zshrc\" && namedrop --version"])
                .output()
                .unwrap(),
        )
    };
    assert_eq!(
        output.trim(),
        format!("namedrop {}", env!("CARGO_PKG_VERSION"))
    );
}

#[test]
fn terminal_commands_are_readable_while_pipes_and_explicit_json_keep_the_protocol() {
    let f = Fixture::new("readable");
    success(f.activate(std::path::Path::new(crate::binary::namedrop_path())));
    let text = success(f.terminal(&["name", "@build", "--type", "terminal"]));
    assert!(text.contains("Named this terminal @build."), "{text}");
    assert!(text.contains("Ready to receive commands."));
    assert!(
        !text.contains("protocol_version") && !text.contains("registered"),
        "{text}"
    );
    for output in [
        f.cli(&["address", "list"]),
        f.terminal(&["address", "list", "--json"]),
    ] {
        let result: serde_json::Value = serde_json::from_str(&success(output)).unwrap();
        assert_eq!(result["protocol_version"], "collab/v1");
        assert_eq!(result["data"][0]["alias"], "build");
    }
    let text = success(f.terminal(&["address", "list"]));
    assert!(text.contains("bound") && !text.contains("empty"), "{text}");
    assert!(
        text.contains("NAME")
            && text.contains("@build")
            && text.contains("terminal")
            && text.contains("p1"),
        "{text}"
    );
    assert!(!text.contains("protocol_version"));
    let text = success(f.cli(&["group", "list", "--human"]));
    assert_eq!(text.trim(), "No saved groups in this Rex session.");
    let description: serde_json::Value =
        serde_json::from_str(&success(f.terminal(&["describe", "send"]))).unwrap();
    assert_eq!(description["protocol_version"], "collab/v1");
}

#[test]
fn human_health_and_errors_preserve_failure_status_and_json_can_be_forced() {
    let f = Fixture::new("health-output");
    success(f.activate(std::path::Path::new(crate::binary::namedrop_path())));
    success(f.cli(&["name", "@build", "--type", "terminal"]));
    assert!(success(f.terminal(&["space", "pause"])).contains("Messages will wait"));
    let report = f.cli(&["doctor", "--human"]);
    assert_eq!(report.status.code(), Some(1));
    assert_eq!(report.stdout, [] as [u8; 0]);
    let text = String::from_utf8(report.stderr).unwrap();
    assert!(
        text.contains("Namedrop needs attention") && text.contains("paused"),
        "{text}"
    );
    let report = f.terminal(&["doctor", "--json"]);
    assert_eq!(report.status.code(), Some(1));
    let report: serde_json::Value = serde_json::from_slice(&report.stdout).unwrap();
    assert_eq!(report["data"]["status"], "needs_attention");
    assert!(success(f.terminal(&["space", "resume"])).contains("Namedrop resumed"));
    assert!(success(f.terminal(&["doctor"])).contains("checks passed"));
    let invalid = f.cli(&["--human", "not-a-command"]);
    assert_eq!(invalid.status.code(), Some(64));
    assert_eq!(invalid.stdout, [] as [u8; 0]);
    assert!(
        String::from_utf8(invalid.stderr)
            .unwrap()
            .contains("unrecognized subcommand")
    );
    let invalid = f.terminal(&["--json", "not-a-command"]);
    assert_eq!(invalid.status.code(), Some(64));
    let invalid: serde_json::Value = serde_json::from_slice(&invalid.stdout).unwrap();
    assert_eq!(invalid["status"], "rejected");
}

#[test]
fn activation_succeeds_when_running_from_installed_binary_in_local_bin() {
    let f = Fixture::new("installed-binary");
    let local_bin = f.home().join(".local/bin");
    fs::create_dir_all(&local_bin).unwrap();
    let installed = local_bin.join("namedrop");
    executable::copy_executable(Path::new(crate::binary::namedrop_path()), &installed);
    let original_bytes = fs::read(&installed).unwrap();

    let output = f.activate(&installed);
    let stdout = success(output);
    let parsed: Value = serde_json::from_str(&stdout).unwrap();
    assert_eq!(parsed["data"]["activated"], true, "{parsed}");
    assert_eq!(
        parsed["data"]["shell_command"]["installed_binary"], true,
        "{parsed}"
    );
    assert_eq!(fs::read(&installed).unwrap(), original_bytes);
}
