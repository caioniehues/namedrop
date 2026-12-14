//! One bridge per Rex server. Rex runs no plugins, so this long-lived process
//! holds the server's event stream and turns its events into markers in each
//! space's status queue, whose worker handles them and then drains mail.

use crate::{
    SpaceId, StateStore,
    daemon::{self, Scope, Starter},
    locator::{Locator, Name},
    mux::{
        Endpoint, MuxEvent,
        rex::events::{Batch, Liveness, Next, Pending, RexEvents, Wake},
    },
    status_queue::{self, Marker},
};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::{
    collections::BTreeSet,
    fs, io,
    path::{Path, PathBuf},
    process::{Child, Command, ExitCode},
    sync::{Arc, Mutex, OnceLock},
    time::{Duration, Instant},
};

/// Runs the bridge for `endpoint` until SIGTERM or SIGINT, until its
/// server has been unreachable for two minutes, or until its state
/// directory is deleted or replaced. A second bridge for the same endpoint
/// exits at once.
pub fn run(state: &Path, endpoint: &Endpoint) -> ExitCode {
    let Ok(Some(lock)) = Lock::take(state, endpoint) else {
        return ExitCode::SUCCESS;
    };
    lock.write_pid();
    let Some(socket) = endpoint.unix_socket() else {
        return ExitCode::SUCCESS;
    };
    let Some(stop) = stop_on_signals() else {
        return ExitCode::SUCCESS;
    };
    let ipc = crate::ipc::start(state, endpoint).ok();
    let executable = crate::collaboration_executable().ok().and_then(|raw| {
        let path = PathBuf::from(raw);
        let id = file_identity(&path)?;
        Some((path, id))
    });
    let server = Socket {
        path: socket.to_owned(),
        state: state.to_owned(),
    };
    let workers = Workers::inherited();
    bridge(
        state,
        endpoint,
        &server,
        stop,
        &lock,
        &mut Processes {
            state,
            endpoint,
            workers,
            ipc,
            executable,
        },
        &Away::REX,
    );
    ExitCode::SUCCESS
}

/// Names the workers a bridge left running across an exec, so the new image,
/// still their parent, reaps them.
pub(crate) const INHERITED_WORKERS: &str = "NAMEDROP_REX_BRIDGE_WORKERS";

/// The workers a bridge started, or inherited across an exec, that have not
/// been reaped yet. A thread waits for each one so none stay zombies.
#[derive(Clone, Default)]
pub(crate) struct Workers(Arc<Mutex<BTreeSet<libc::pid_t>>>);

impl Workers {
    /// The workers the image this process replaced left running.
    pub(crate) fn inherited() -> Self {
        let workers = Self::default();
        for pid in named(&std::env::var(INHERITED_WORKERS).unwrap_or_default()) {
            workers.wait_for(pid);
        }
        workers
    }

    /// Waits for `worker` in a thread, so it never stays a zombie.
    pub(crate) fn reap(&self, worker: Child) {
        if let Ok(pid) = libc::pid_t::try_from(worker.id())
            && pid > 0
        {
            self.wait_for(pid);
        }
    }

    /// Waits for `pid`, a child of this process, in a thread. A pid already
    /// reaped is no child of this process, and its wait fails at once.
    fn wait_for(&self, pid: libc::pid_t) {
        lock(&self.0).insert(pid);
        let live = Arc::clone(&self.0);
        std::thread::spawn(move || {
            let mut status = 0;
            // SAFETY: waits only for `pid` and writes its status to a live
            // integer.
            while unsafe { libc::waitpid(pid, &mut status, 0) } == -1
                && io::Error::last_os_error().kind() == io::ErrorKind::Interrupted
            {}
            lock(&live).remove(&pid);
        });
    }

    /// The live workers, as `INHERITED_WORKERS` spells them.
    pub(crate) fn live(&self) -> String {
        lock(&self.0)
            .iter()
            .map(libc::pid_t::to_string)
            .collect::<Vec<_>>()
            .join(",")
    }
}

/// The pids `value` names as `INHERITED_WORKERS` spells them. Only a
/// positive one names a process: `waitpid` reads 0 or a negative pid as a
/// whole group, so it would reap a child that is not a worker.
fn named(value: &str) -> Vec<libc::pid_t> {
    value
        .split(',')
        .filter_map(|pid| pid.parse().ok())
        .filter(|pid| *pid > 0)
        .collect()
}

fn lock<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// Builds the detached `rex bridge` command for `endpoint`.
///
/// The bridge is a long-lived daemon that outlives its starter (including `Stop`
/// hooks running with `NAMEDROP_REX_TIMEOUT_MS=250`), so it scrubs caller
/// timeouts via [`Starter::DetachedWorker`].
///
/// # Errors
/// Returns an error if the collaboration executable path cannot be resolved.
pub fn bridge_command(state: &Path, endpoint: &Endpoint) -> Result<Command, String> {
    let executable = crate::collaboration_executable()?;
    let mut command = daemon::command(
        Path::new(&executable),
        Scope::Endpoint(endpoint),
        Starter::DetachedWorker,
    );
    command.args(["rex", "bridge", "--endpoint", &endpoint.key]);
    Locator::StateDir.pass(&mut command, Name::of(endpoint.kind), state);
    Ok(command)
}

/// Starts the bridge for `endpoint` unless one holds its lock, and says
/// whether it started one. The Rex runtime builder calls it, so any
/// Namedrop command or hook in a Rex block starts its server's bridge.
pub fn ensure(state: &Path, endpoint: &Endpoint) -> Result<bool, String> {
    if Lock::take(state, endpoint)
        .map_err(|error| error.to_string())?
        .is_none()
    {
        return Ok(false);
    }
    let mut command = bridge_command(state, endpoint)?;
    let mut bridge = command.spawn().map_err(|error| error.to_string())?;
    // A long-lived starter, such as a status worker, reaps the bridge when it
    // exits instead of keeping a zombie.
    std::thread::spawn(move || bridge.wait());
    Ok(true)
}

fn scope(endpoint: &Endpoint) -> String {
    crate::lower_hex(&Sha256::digest(endpoint.key.as_bytes()))
}

/// A bridge's hold on its endpoint: the locked file, and the path it was
/// opened at.
struct Lock {
    file: fs::File,
    path: PathBuf,
}

impl Lock {
    /// The lock, or `None` while another bridge holds it.
    fn take(state: &Path, endpoint: &Endpoint) -> io::Result<Option<Self>> {
        use std::os::unix::fs::OpenOptionsExt;
        let directory = state.join("rex-bridge");
        fs::create_dir_all(&directory)?;
        let path = directory.join(format!("{}.lock", scope(endpoint)));
        let file = fs::OpenOptions::new()
            .create(true)
            .read(true)
            .write(true)
            .truncate(false)
            .mode(0o600)
            .open(&path)?;
        Ok(file.try_lock().is_ok().then_some(Self { file, path }))
    }

    fn write_pid(&self) {
        use std::io::{Seek, SeekFrom, Write};
        let mut file = &self.file;
        if file.set_len(0).is_ok() && file.seek(SeekFrom::Start(0)).is_ok() {
            let _ = writeln!(file, "{}", std::process::id());
            let _ = file.flush();
        }
    }

    /// Whether the path still names the locked file. Once the state
    /// directory is deleted or replaced, another bridge could lock the new
    /// path, so this one stops.
    fn held(&self) -> bool {
        use std::os::unix::fs::MetadataExt;
        match (fs::metadata(&self.path), self.file.metadata()) {
            (Ok(path), Ok(file)) => (path.dev(), path.ino()) == (file.dev(), file.ino()),
            _ => false,
        }
    }
}

fn file_identity(path: &Path) -> Option<(u64, u64)> {
    use std::os::unix::fs::MetadataExt;
    let meta = fs::metadata(path).ok()?;
    meta.is_file().then_some((meta.dev(), meta.ino()))
}

/// Restarts a running bridge for `endpoint` if its executable on disk has been
/// replaced or deleted (for example by `sh scripts/install.sh`). Returns
/// `Ok(false)` when no bridge is running or an up-to-date bridge is already
/// running.
///
/// # Errors
/// Returns an error if restarting the bridge via [`ensure`] fails.
pub fn restart_if_stale(state: &Path, endpoint: &Endpoint) -> Result<bool, String> {
    let lock_path = state
        .join("rex-bridge")
        .join(format!("{}.lock", scope(endpoint)));
    let Ok(file) = fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open(&lock_path)
    else {
        return Ok(false);
    };
    if file.try_lock().is_ok() {
        return Ok(false);
    }
    drop(file);
    let Some(pid) = read_bridge_pid(state, endpoint) else {
        return Ok(false);
    };
    if !is_same_uid_namedrop_process(pid) || !is_bridge_stale(pid) {
        return Ok(false);
    }
    // SAFETY: `pid` is a validated positive `pid_t > 1` belonging to a same-UID
    // `namedrop` process other than self.
    unsafe { libc::kill(pid, libc::SIGTERM) };
    let deadline = Instant::now() + Duration::from_secs(2);
    while Instant::now() < deadline {
        if let Ok(Some(lock)) = Lock::take(state, endpoint) {
            drop(lock);
            break;
        }
        std::thread::sleep(Duration::from_millis(25));
    }
    ensure(state, endpoint)
}

fn read_bridge_pid(state: &Path, endpoint: &Endpoint) -> Option<libc::pid_t> {
    let self_pid = libc::pid_t::try_from(std::process::id()).ok()?;
    let lock_path = state
        .join("rex-bridge")
        .join(format!("{}.lock", scope(endpoint)));
    if let Ok(text) = fs::read_to_string(lock_path)
        && let Ok(pid) = text.trim().parse::<libc::pid_t>()
        && pid > 1
        && pid != self_pid
    {
        return Some(pid);
    }
    // Once older PID-less bridge binaries are no longer deployed, remove the
    // `<state>/ipc.sock` fallback or scope `ipc.sock` per endpoint hash.
    let ipc_path = crate::settings::ipc_socket_path(state);
    let stream = std::os::unix::net::UnixStream::connect(ipc_path).ok()?;
    let pid = libc::pid_t::try_from(crate::mux::rex::peer_pid(&stream).ok()?).ok()?;
    (pid > 1 && pid != self_pid).then_some(pid)
}

fn is_same_uid_namedrop_process(pid: libc::pid_t) -> bool {
    let Ok(self_pid) = libc::pid_t::try_from(std::process::id()) else {
        return false;
    };
    if pid <= 1 || pid == self_pid {
        return false;
    }
    #[cfg(target_os = "linux")]
    {
        use std::os::unix::fs::MetadataExt;
        let Ok(comm) = fs::read_to_string(format!("/proc/{pid}/comm")) else {
            return false;
        };
        if comm.trim() != "namedrop" {
            return false;
        }
        let Ok(meta) = fs::metadata(format!("/proc/{pid}")) else {
            return false;
        };
        // SAFETY: `geteuid()` is always safe to call.
        meta.uid() == unsafe { libc::geteuid() }
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = pid;
        false
    }
}

fn is_bridge_stale(pid: libc::pid_t) -> bool {
    #[cfg(target_os = "linux")]
    {
        let exe_link = PathBuf::from(format!("/proc/{pid}/exe"));
        let Ok(target) = fs::read_link(&exe_link) else {
            return true;
        };
        if target
            .to_str()
            .is_some_and(|text| text.ends_with(" (deleted)"))
        {
            return true;
        }
        let Some(current_id) = crate::collaboration_executable()
            .ok()
            .and_then(|path| file_identity(Path::new(&path)))
        else {
            return true;
        };
        file_identity(&exe_link) != Some(current_id)
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = pid;
        false
    }
}

/// The stop request SIGTERM and SIGINT make. A process has one.
fn stop_on_signals() -> Option<&'static Wake> {
    static STOP: OnceLock<Option<Wake>> = OnceLock::new();
    extern "C" fn on_signal(_: libc::c_int) {
        if let Some(Some(stop)) = STOP.get() {
            stop.wake();
        }
    }
    let stop = STOP.get_or_init(|| Wake::new().ok()).as_ref()?;
    let handler = on_signal as extern "C" fn(libc::c_int);
    for signal in [libc::SIGTERM, libc::SIGINT] {
        // SAFETY: the handler makes only async-signal-safe calls: an atomic
        // store and one `write(2)`.
        unsafe { libc::signal(signal, handler as libc::sighandler_t) };
    }
    Some(stop)
}

/// One connection's events, as `RexEvents` gives them. Tests script it.
trait Stream {
    fn host_id(&self) -> Option<&str>;
    fn next(&mut self, within: Duration) -> Next;
}

impl Stream for RexEvents<'_> {
    fn host_id(&self) -> Option<&str> {
        RexEvents::host_id(self)
    }

    fn next(&mut self, within: Duration) -> Next {
        RexEvents::next(self, within)
    }
}

/// The processes a bridge starts. Tests script them.
trait Host {
    /// Starts `space`'s status worker.
    fn spawn(&mut self, space: &SpaceId) -> Result<Child, String>;
    /// The workers that have not been reaped yet.
    fn workers(&self) -> &Workers;
    /// Replaces this bridge image in place when the installed binary changed.
    fn reexec_if_replaced(&mut self) {}
}

struct Processes<'a> {
    state: &'a Path,
    endpoint: &'a Endpoint,
    workers: Workers,
    ipc: Option<crate::ipc::ServerHandle>,
    executable: Option<(PathBuf, (u64, u64))>,
}

impl Host for Processes<'_> {
    fn spawn(&mut self, space: &SpaceId) -> Result<Child, String> {
        status_queue::spawn_worker(self.state, self.endpoint, space)
    }

    fn workers(&self) -> &Workers {
        &self.workers
    }

    fn reexec_if_replaced(&mut self) {
        use std::os::unix::process::CommandExt;
        let Some((path, initial_id)) = &self.executable else {
            return;
        };
        let Some(current_id) = file_identity(path) else {
            return;
        };
        if current_id == *initial_id || !path.is_file() {
            return;
        }
        drop(self.ipc.take());
        let mut cmd = std::process::Command::new(path);
        cmd.args(["rex", "bridge", "--endpoint", &self.endpoint.key]);
        Locator::StateDir.pass(&mut cmd, Name::of(self.endpoint.kind), self.state);
        cmd.env(INHERITED_WORKERS, self.workers.live());
        let _ = cmd.exec();
        self.ipc = crate::ipc::start(self.state, self.endpoint).ok();
    }
}

/// Where a bridge's streams come from.
trait Server {
    fn open<'w>(&'w self, stop: &'w Wake) -> Result<Box<dyn Stream + 'w>, String>;
}

struct Socket {
    path: PathBuf,
    state: PathBuf,
}

impl Server for Socket {
    fn open<'w>(&'w self, stop: &'w Wake) -> Result<Box<dyn Stream + 'w>, String> {
        Ok(Box::new(RexEvents::open(
            &self.path,
            &self.state,
            stop,
            Liveness::REX,
        )?))
    }
}

/// How long the bridge waits before each new try at its server, and when it
/// gives up. A connection that ends sooner than `steady` counts as a failed
/// try, so a server that hangs up at once is not dialed in a loop.
struct Away {
    delays: &'static [Duration],
    give_up: Duration,
    steady: Duration,
}

impl Away {
    const REX: Self = Self {
        delays: &[
            Duration::from_millis(100),
            Duration::from_millis(250),
            Duration::from_millis(500),
            Duration::from_secs(1),
            Duration::from_secs(5),
        ],
        give_up: Duration::from_secs(120),
        steady: Duration::from_secs(5),
    };

    fn delay(&self, tries: usize) -> Duration {
        self.delays[tries.min(self.delays.len() - 1)]
    }
}

/// How long one wait for an event lasts while nothing is pending, which is
/// also how long a bridge outlives its state directory. The stream pings on
/// its own schedule within it.
const IDLE: Duration = Duration::from_secs(60);

/// The bridge's loop. Each connection queues a `Resync` for every activated
/// space of the endpoint, unless the server's `host_id` changed, then
/// coalesces events into `Pending` and flushes them when they are due. A
/// stop flushes what is pending and returns. So does a server that has
/// stayed away for `away.give_up`, or one never reached at all. A lost lock
/// returns at once, because the state it would write to is gone, so the
/// lock is checked again after each wait and before each write.
fn bridge(
    state: &Path,
    endpoint: &Endpoint,
    server: &dyn Server,
    stop: &Wake,
    lock: &Lock,
    host: &mut dyn Host,
    away: &Away,
) {
    serve(state, endpoint, server, stop, lock, host, away);
}

fn serve(
    state: &Path,
    endpoint: &Endpoint,
    server: &dyn Server,
    stop: &Wake,
    lock: &Lock,
    host: &mut dyn Host,
    away: &Away,
) {
    let mut reached = false;
    let mut failing: Option<Instant> = None;
    let mut tries = 0;
    while !stop.is_set() && lock.held() {
        let failed = match server.open(stop) {
            Err(_) if !reached => return,
            Err(_) => true,
            Ok(_) if !lock.held() => return,
            Ok(mut stream) => {
                reached = true;
                let opened = Instant::now();
                let mut pending = Pending::default();
                let known = same_server(state, endpoint, stream.host_id());
                if known {
                    pending.resync_every_space(Instant::now());
                }
                loop {
                    if stop.is_set() {
                        flush(state, endpoint, &mut pending, host, lock);
                        return;
                    }
                    if !lock.held() {
                        return;
                    }
                    let now = Instant::now();
                    if pending.due().is_some_and(|due| due <= now) {
                        host.reexec_if_replaced();
                        if !flush(state, endpoint, &mut pending, host, lock) {
                            return;
                        }
                    }
                    let within = pending
                        .due()
                        .map_or(IDLE, |due| due.saturating_duration_since(now));
                    match stream.next(within) {
                        Next::Event(event) => pending.note(event, Instant::now()),
                        Next::Ended(_) => {
                            host.reexec_if_replaced();
                            if !flush(state, endpoint, &mut pending, host, lock) {
                                return;
                            }
                            break;
                        }
                        _ => {
                            host.reexec_if_replaced();
                        }
                    }
                }
                opened.elapsed() < away.steady
            }
        };
        if !failed {
            tries = 0;
            failing = None;
            continue;
        }
        let since = *failing.get_or_insert_with(Instant::now);
        if since.elapsed() >= away.give_up || stop.sleep(away.delay(tries)) {
            return;
        }
        tries += 1;
    }
}

/// How long a space whose events could not be queued waits for the next
/// try.
const RETRY: Duration = Duration::from_secs(1);

/// Queues the pending events of each activated space and starts each space's
/// worker once. The bridge outlives its workers, so it reaps each one as it
/// exits. A space whose events cannot be queued, because the store cannot be
/// read or a marker cannot be written, owes a `Resync` instead, tried `RETRY`
/// later.
fn flush(
    state: &Path,
    endpoint: &Endpoint,
    pending: &mut Pending,
    host: &mut dyn Host,
    lock: &Lock,
) -> bool {
    let batch = pending.take();
    if batch.is_empty() {
        return true;
    }
    if !lock.held() {
        return false;
    }
    let retry = Instant::now() + RETRY;
    let Some(activated) = activated_spaces(state, endpoint) else {
        // Which spaces are activated is unknown, so the next try resyncs
        // each one, which recovers every event of the batch.
        pending.resync_every_space(Instant::now());
        pending.wait_until(retry);
        return true;
    };
    for (space, events) in by_space(batch, &activated) {
        if !activated.contains(&space) {
            continue;
        }
        let mut queued = false;
        for event in events {
            if status_queue::enqueue(state, endpoint, &space, &Marker::Event(event)).is_err() {
                pending.note(MuxEvent::Resync(space.clone()), Instant::now());
                pending.wait_until(retry);
                break;
            }
            queued = true;
        }
        if queued {
            match host.spawn(&space) {
                Ok(worker) => host.workers().reap(worker),
                Err(_) => {
                    pending.note(MuxEvent::Resync(space.clone()), Instant::now());
                    pending.wait_until(retry);
                }
            }
        }
    }
    true
}

/// `batch`'s events by space, after a `Resync` of each `activated` space
/// when the batch owes one.
fn by_space(batch: Batch, activated: &[SpaceId]) -> Vec<(SpaceId, Vec<MuxEvent>)> {
    if !batch.every_space {
        return batch.spaces;
    }
    let mut pending = Pending::default();
    let now = Instant::now();
    for space in activated {
        pending.note(MuxEvent::Resync(space.clone()), now);
    }
    for event in batch.spaces.into_iter().flat_map(|(_, events)| events) {
        pending.note(event, now);
    }
    pending.take().spaces
}

/// The activated spaces of `endpoint`, or `None` when the store cannot be
/// read. A state directory with no store has none.
fn activated_spaces(state: &Path, endpoint: &Endpoint) -> Option<Vec<SpaceId>> {
    match StateStore::open_read_only(state) {
        Ok(None) => Some(Vec::new()),
        Ok(Some(mut store)) => store
            .transaction(|transaction| transaction.activated_spaces(&endpoint.key))
            .ok(),
        Err(_) => None,
    }
}

#[derive(Deserialize, Serialize)]
struct KnownServer {
    host_id: String,
}

/// Whether the server behind `endpoint` is the one the bridge knew. The
/// first `host_id` seen is stored, and nothing replaces it. Another server
/// at the same socket has other state, so on each connection to it the
/// bridge queues no `Resync`. `namedrop reconcile` in its blocks still
/// retires what is gone, but it does not record the new `host_id` either.
fn same_server(state: &Path, endpoint: &Endpoint, host_id: Option<&str>) -> bool {
    let path = state
        .join("rex/servers")
        .join(format!("{}.json", scope(endpoint)));
    let known = fs::read(&path)
        .ok()
        .and_then(|bytes| serde_json::from_slice::<KnownServer>(&bytes).ok());
    match (known, host_id) {
        (Some(known), Some(host_id)) => known.host_id == host_id,
        (None, Some(host_id)) => {
            let directory = path.parent().expect("a server file has a directory");
            let _ = fs::create_dir_all(directory).and_then(|()| {
                fs::write(
                    &path,
                    serde_json::to_vec(&KnownServer {
                        host_id: host_id.to_owned(),
                    })?,
                )
            });
            true
        }
        (_, None) => true,
    }
}

#[cfg(test)]
mod tests;
