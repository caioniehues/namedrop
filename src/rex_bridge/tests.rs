use super::*;
use crate::mux::{PaneId, PaneSlot};
use crate::{
    ActorKind, MutationAttribution, PaneAddressDraft, PaneAddressId, PaneBindingId, PaneRoleId,
    StateNamespace,
};
use std::{
    collections::VecDeque,
    sync::{
        Mutex,
        atomic::{AtomicU64, Ordering},
    },
};

const REX: &str = "rex:/tmp/namedrop-bridge-tests.sock";

static NEXT: AtomicU64 = AtomicU64::new(0);

struct State(PathBuf);

impl State {
    /// `session:s` and `session:t` activated, and `session:u` deactivated.
    fn new() -> Self {
        let path = std::env::temp_dir().join(format!(
            "namedrop-rex-bridge-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        fs::create_dir_all(&path).unwrap();
        let attribution = MutationAttribution::new(ActorKind::Human, "test", 10);
        StateStore::open(&path)
            .unwrap()
            .transaction(|transaction| {
                for space in ["session:s", "session:t", "session:u"] {
                    transaction
                        .activate_worktree(&StateNamespace::for_space(REX, space), &attribution)?;
                }
                transaction.activate_worktree(
                    &StateNamespace::for_space("/tmp/h.sock", "w1"),
                    &attribution,
                )?;
                transaction
                    .deactivate_worktree(&StateNamespace::for_space(REX, "session:u"), &attribution)
            })
            .unwrap();
        Self(path)
    }

    /// The events queued for `space`, in queue order. A marker still being
    /// written is not queued yet.
    fn queued(&self, space: &str) -> Vec<MuxEvent> {
        let directory = status_queue::directory(&self.0, REX, space);
        let mut files: Vec<PathBuf> = fs::read_dir(directory)
            .map(|entries| {
                entries
                    .filter_map(|entry| Some(entry.ok()?.path()))
                    .filter(|path| {
                        path.file_name()
                            .is_some_and(|name| name.to_string_lossy().starts_with("pending-"))
                    })
                    .collect()
            })
            .unwrap_or_default();
        files.sort();
        files
            .iter()
            .map(|file| {
                match Marker::parse(serde_json::from_slice(&fs::read(file).unwrap()).unwrap())
                    .unwrap()
                {
                    Marker::Event(event) => event,
                    marker => panic!("{marker:?}"),
                }
            })
            .collect()
    }
}

impl Drop for State {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn endpoint() -> Endpoint {
    Endpoint::parse(REX)
}

fn slot(space: &str, pane: &str) -> PaneSlot {
    PaneSlot {
        space: SpaceId::new(space),
        pane: PaneId::new(pane),
        tab: None,
    }
}

fn resync(space: &str) -> MuxEvent {
    MuxEvent::Resync(SpaceId::new(space))
}

/// A connection's script: its `host_id` and what each `next` answers, after
/// which it ends.
struct Scripted<'w> {
    host: Option<&'static str>,
    nexts: VecDeque<Next>,
    stop: &'w Wake,
    /// Once the script runs out, waits for a stop instead of ending, and
    /// then hands on this last event that arrived as the stop did. It wakes
    /// every 20 ms meanwhile, as a real stream wakes at its idle time.
    hold: Option<MuxEvent>,
    waits: &'w Mutex<Vec<(Instant, Duration)>>,
}

impl Stream for Scripted<'_> {
    fn host_id(&self) -> Option<&str> {
        self.host
    }

    fn next(&mut self, within: Duration) -> Next {
        self.waits.lock().unwrap().push((Instant::now(), within));
        if let Some(next) = self.nexts.pop_front() {
            return next;
        }
        if self.hold.is_none() {
            return Next::Ended("the script ran out".into());
        }
        if self.stop.sleep(within.min(Duration::from_millis(20))) {
            self.hold
                .take()
                .map_or(Next::Ended("stopped".into()), Next::Event)
        } else {
            Next::Quiet
        }
    }
}

/// One connection of a script: its `host_id`, its answers, and the event
/// it hands on once a stop ends its wait, if it waits for one.
type Connection = (Option<&'static str>, Vec<Next>, Option<MuxEvent>);

/// Each `open` takes the next dial: a connection, or `None` for a refusal.
/// A server out of dials refuses every one.
struct Script {
    dials: Mutex<VecDeque<Option<Connection>>>,
    opened: AtomicU64,
    /// When each dial came, refused or not.
    dialed: Mutex<Vec<Instant>>,
    /// When each `next` came, and how long the bridge let it wait.
    waits: Mutex<Vec<(Instant, Duration)>>,
}

impl Script {
    fn new(connections: Vec<Connection>) -> Self {
        Self::dials(connections.into_iter().map(Some).collect())
    }

    fn dials(dials: Vec<Option<Connection>>) -> Self {
        Self {
            dials: Mutex::new(dials.into()),
            opened: AtomicU64::new(0),
            dialed: Mutex::new(Vec::new()),
            waits: Mutex::new(Vec::new()),
        }
    }

    /// Waits for the bridge to first let a `next` wait longer than a batch
    /// is held for, 250 ms, as it does only after a flush. Returns when the
    /// `next` before that one came, which is before the flush began, or
    /// `None` if the bridge has not waited so long 10 s on.
    fn before_first_flush(&self) -> Option<Instant> {
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            let wait = self
                .waits
                .lock()
                .unwrap()
                .windows(2)
                .find(|waits| waits[1].1 > Duration::from_millis(250))
                .map(|waits| waits[0].0);
            if wait.is_some() || Instant::now() >= deadline {
                return wait;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
    }
}

impl Server for Script {
    fn open<'w>(&'w self, stop: &'w Wake) -> Result<Box<dyn Stream + 'w>, String> {
        self.dialed.lock().unwrap().push(Instant::now());
        let (host, nexts, hold) = self
            .dials
            .lock()
            .unwrap()
            .pop_front()
            .flatten()
            .ok_or_else(|| "connection refused".to_owned())?;
        self.opened.fetch_add(1, Ordering::Relaxed);
        Ok(Box::new(Scripted {
            host,
            nexts: nexts.into(),
            stop,
            hold,
            waits: &self.waits,
        }))
    }
}

const NO_WAIT: Away = Away {
    delays: &[Duration::ZERO],
    give_up: Duration::ZERO,
    steady: Duration::ZERO,
};

/// A worker that exits at once.
fn worker() -> Result<Child, String> {
    std::process::Command::new("true")
        .spawn()
        .map_err(|error| error.to_string())
}

/// Starts workers that exit at once, and keeps the spaces they were
/// started for, in order, and their pids. The bridge reaps them as it
/// reaps real ones.
#[derive(Default)]
struct FakeHost {
    spawned: Vec<String>,
    pids: Vec<u32>,
    workers: Workers,
    fail_spawn: bool,
}

/// Requests a stop when dropped, so a helper thread that panics still ends
/// the bridge it watches.
struct StopOnDrop<'w>(&'w Wake);

impl Drop for StopOnDrop<'_> {
    fn drop(&mut self) {
        self.0.wake();
    }
}

impl Host for FakeHost {
    fn spawn(&mut self, space: &SpaceId) -> Result<Child, String> {
        self.spawned.push(space.as_str().to_owned());
        if self.fail_spawn {
            return Err("spawn failed".to_owned());
        }
        let worker = worker()?;
        self.pids.push(worker.id());
        Ok(worker)
    }

    fn workers(&self) -> &Workers {
        &self.workers
    }
}

/// Runs the bridge over `script`, away from its server as `away` says, on
/// `host`.
fn bridged_with(state: &State, script: &dyn Server, stop: &Wake, away: &Away, host: &mut FakeHost) {
    let lock = take(state);
    bridge(&state.0, &endpoint(), script, stop, &lock, host, away);
}

/// The bridge's lock on `state`, once no one holds it. A bridge that just
/// returned closed its lock, but a child another test is starting holds a
/// copy of the lock's descriptor from its `fork` until its `exec`.
fn take(state: &State) -> Lock {
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        match Lock::take(&state.0, &endpoint()).unwrap() {
            Some(lock) => return lock,
            None if Instant::now() < deadline => std::thread::sleep(Duration::from_millis(10)),
            None => panic!("the bridge's lock stayed held"),
        }
    }
}

fn bridged_away(state: &State, script: &Script, stop: &Wake, away: &Away) -> FakeHost {
    let mut workers = FakeHost::default();
    bridged_with(state, script, stop, away, &mut workers);
    workers
}

fn bridged(state: &State, script: &Script, stop: &Wake) -> Vec<String> {
    bridged_away(state, script, stop, &NO_WAIT).spawned
}

#[test]
fn a_second_bridge_for_a_server_exits_at_once_and_never_dials() {
    let state = State::new();
    let socket = state.0.join("r.sock");
    let listener = std::os::unix::net::UnixListener::bind(&socket).unwrap();
    listener.set_nonblocking(true).unwrap();
    let endpoint = Endpoint::parse(&format!("rex:{}", socket.display()));
    let _held = Lock::take(&state.0, &endpoint).unwrap().unwrap();
    let started = Instant::now();
    assert_eq!(run(&state.0, &endpoint), ExitCode::SUCCESS);
    assert!(started.elapsed() < Duration::from_secs(1));
    assert_eq!(
        listener.accept().map_err(|error| error.kind()).err(),
        Some(io::ErrorKind::WouldBlock),
        "the second bridge dialed the server"
    );
    assert_eq!(
        ensure(&state.0, &endpoint),
        Ok(false),
        "a held lock starts no second bridge"
    );
}

#[test]
fn each_connection_queues_one_resync_per_activated_space_and_a_server_never_reached_ends_it() {
    let state = State::new();
    let stop = Wake::new().unwrap();
    let script = Script::new(vec![
        (Some("host-a"), Vec::new(), None),
        (Some("host-a"), Vec::new(), None),
    ]);
    let spawned = bridged(&state, &script, &stop);
    assert_eq!(script.opened.load(Ordering::Relaxed), 2);
    assert_eq!(
        spawned,
        ["session:s", "session:t", "session:s", "session:t"]
    );
    for space in ["session:s", "session:t"] {
        assert_eq!(state.queued(space), [resync(space), resync(space)]);
    }
    assert!(state.queued("session:u").is_empty());
    assert!(state.queued("w1").is_empty());
    let empty = State(state.0.join("never"));
    assert!(bridged(&empty, &Script::new(Vec::new()), &stop).is_empty());
}

/// The bridge lives for days, so every worker it starts is reaped once it
/// exits rather than left a zombie, and is then no longer one a re-exec
/// would hand on.
#[test]
fn every_worker_the_bridge_starts_is_reaped_once_it_exits() {
    let state = State::new();
    let stop = Wake::new().unwrap();
    let script = Script::new(
        (0..20)
            .map(|_| (Some("host-a"), Vec::new(), None))
            .collect(),
    );
    let FakeHost {
        spawned,
        pids,
        workers,
        ..
    } = bridged_away(&state, &script, &stop, &NO_WAIT);
    assert_eq!(spawned.len(), 40);
    let deadline = Instant::now() + Duration::from_secs(5);
    let left = loop {
        // SAFETY: signal 0 only asks whether each process still exists, and
        // an exited child that nobody reaped still does.
        let left: Vec<u32> = pids
            .iter()
            .copied()
            .filter(|pid| unsafe { libc::kill(*pid as libc::pid_t, 0) } == 0)
            .collect();
        if (left.is_empty() && workers.live().is_empty()) || Instant::now() >= deadline {
            break left;
        }
        std::thread::sleep(Duration::from_millis(20));
    };
    assert!(left.is_empty(), "unreaped workers: {left:?}");
    assert_eq!(workers.live(), "", "reaped workers still handed on");
}

#[test]
fn a_connection_to_another_server_at_the_socket_queues_no_resync() {
    let state = State::new();
    let stop = Wake::new().unwrap();
    let script = Script::new(vec![
        (Some("host-a"), Vec::new(), None),
        (
            Some("host-b"),
            vec![Next::Event(MuxEvent::PaneClosed(slot(
                "session:s",
                "block:1",
            )))],
            None,
        ),
    ]);
    bridged(&state, &script, &stop);
    assert_eq!(
        state.queued("session:s"),
        [
            resync("session:s"),
            MuxEvent::PaneClosed(slot("session:s", "block:1"))
        ]
    );
    assert_eq!(state.queued("session:t"), [resync("session:t")]);
    let known: KnownServer = serde_json::from_slice(
        &fs::read(
            state
                .0
                .join("rex/servers")
                .join(format!("{}.json", scope(&endpoint()))),
        )
        .unwrap(),
    )
    .unwrap();
    assert_eq!(known.host_id, "host-a", "the first host_id stays");
}

#[test]
fn a_flush_queues_each_activated_space_s_events_and_starts_its_worker_once() {
    let state = State::new();
    let stop = Wake::new().unwrap();
    let status = |space, pane| Next::Event(MuxEvent::AgentStatusChanged(slot(space, pane)));
    let script = Script::new(vec![(
        None,
        vec![
            status("session:s", "block:1"),
            status("session:s", "block:1"),
            Next::Event(MuxEvent::PaneAppeared(slot("session:s", "block:2"))),
            Next::Quiet,
            status("session:t", "block:3"),
            status("session:u", "block:4"),
            Next::Event(MuxEvent::PaneClosed(slot("session:s", "block:2"))),
        ],
        None,
    )]);
    let spawned = bridged(&state, &script, &stop);
    assert_eq!(
        spawned,
        ["session:s", "session:t"],
        "one flush, one worker each"
    );
    assert_eq!(
        state.queued("session:s"),
        [
            resync("session:s"),
            MuxEvent::PaneAppeared(slot("session:s", "block:2")),
            MuxEvent::PaneClosed(slot("session:s", "block:2")),
        ]
    );
    assert_eq!(state.queued("session:t"), [resync("session:t")]);
    assert!(state.queued("session:u").is_empty());
}

/// SIGTERM lands while the bridge waits between flushes, as one more event
/// arrives. That event is queued, and the bridge returns without dialing
/// again.
#[test]
fn sigterm_stops_the_bridge_between_flushes() {
    let state = State::new();
    let stop = stop_on_signals().unwrap();
    let script = Script::new(vec![
        (
            None,
            vec![Next::Event(MuxEvent::PaneClosed(slot(
                "session:s",
                "block:1",
            )))],
            Some(MuxEvent::PaneAppeared(slot("session:s", "block:2"))),
        ),
        (None, Vec::new(), None),
    ]);
    let (returned, on_return) = std::sync::mpsc::channel();
    let (spawned, stopped) = std::thread::scope(|scope| {
        let script = &script;
        let signal = scope.spawn(move || {
            script.before_first_flush();
            // SAFETY: the bridge's handler is installed, so the signal stops
            // it rather than this process.
            unsafe { libc::kill(libc::getpid(), libc::SIGTERM) };
            let stopped = on_return.recv_timeout(Duration::from_secs(10)).is_ok();
            if !stopped {
                stop.wake();
            }
            stopped
        });
        let spawned = bridged(&state, script, stop);
        let _ = returned.send(());
        (spawned, signal.join().unwrap())
    });
    assert!(stopped, "the bridge ran on 10 s after SIGTERM");
    assert_eq!(script.opened.load(Ordering::Relaxed), 1);
    assert_eq!(spawned, ["session:s", "session:t", "session:s"]);
    assert_eq!(
        state.queued("session:s"),
        [
            resync("session:s"),
            MuxEvent::PaneClosed(slot("session:s", "block:1")),
            MuxEvent::PaneAppeared(slot("session:s", "block:2")),
        ]
    );
}

impl State {
    /// `session` activated, with the name `closed` bound to `block`.
    fn name(&self, session: &str, block: &str) {
        let namespace = StateNamespace::for_space(REX, session);
        let attribution = MutationAttribution::new(ActorKind::Human, "test", 10);
        let address = PaneAddressId::new("address-closed");
        StateStore::open(&self.0)
            .unwrap()
            .transaction(|transaction| {
                transaction.activate_worktree(&namespace, &attribution)?;
                transaction.create_pane_address(
                    &namespace,
                    &PaneAddressDraft {
                        id: address.clone(),
                        role_id: PaneRoleId::new("role-closed"),
                        role_name: "closed".into(),
                        role_description: "closed test role".into(),
                        alias: "closed".into(),
                    },
                    &attribution,
                )?;
                transaction.bind_pane(
                    &namespace,
                    &PaneBindingId::new("binding-closed"),
                    &address,
                    block,
                    &attribution,
                )
            })
            .unwrap();
    }

    /// Handles each event queued for `session`, as its status worker would,
    /// over a server where `session` has no blocks, and returns the aliases
    /// left in it.
    fn handle_queued(&self, session: &str) -> Vec<String> {
        let mux = crate::mux::fake::FakeMux::world()
            .endpoint(REX)
            .space(session)
            .checkout("/repo")
            .build();
        self.handle(session, &self.queued(session), &mux)
    }

    /// Handles `events` in `session` over `mux`, as the status worker
    /// would, and returns the aliases left in it.
    fn handle(
        &self,
        session: &str,
        events: &[MuxEvent],
        mux: &crate::mux::fake::FakeMux,
    ) -> Vec<String> {
        let ids = crate::ProcessIds::default();
        let home = self.0.join("home");
        let runtime = crate::LifecycleRuntime {
            state_directory: &self.0,
            home_directory: Some(&home),
            agent_config: crate::AgentConfigDirectories::default(),
            cwd: Path::new("/repo"),
            workspace_id: None,
            current_pane_id: None,
            session_socket_id: REX,
            mux,
            clock: &crate::SystemClock,
            ids: &ids,
        };
        for event in events {
            crate::handle_mux_event(&runtime, event).unwrap();
        }
        StateStore::open(&self.0)
            .unwrap()
            .transaction(|transaction| {
                transaction.list_pane_addresses(&StateNamespace::for_space(REX, session))
            })
            .unwrap()
            .into_iter()
            .map(|address| address.alias)
            .collect()
    }
}

/// A scratch server's events for `rex move` of the only block of one
/// window into another: `window_closed`, `active_window_changed`, and
/// `session_view_changed`, and no `block_closed`. Over the bridge's real
/// stream they come out as a `Resync` of the session, and the moved block,
/// last seen in the closed window, keeps its name.
#[test]
fn a_block_moved_out_of_a_window_it_was_alone_in_keeps_its_name() {
    use crate::mux::rex::events::tests_support::Scripted;
    const MOVED: &str = "block:01a1d894-8162-7ba4-a7a0-df247750b798";
    let lines: Vec<serde_json::Value> = include_str!("../mux/rex/fixtures/events/move.jsonl")
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();
    let window = |line: &serde_json::Value| {
        line["payload"]["event"]["payload"]["window_id"]
            .as_str()
            .unwrap()
            .to_owned()
    };
    let (closed, into) = (window(&lines[0]), window(&lines[1]));
    let session = lines[0]["payload"]["session_id"]
        .as_str()
        .unwrap()
        .to_owned();
    let state = State::new();
    state.name(&session, MOVED);
    let namespace = StateNamespace::for_space(REX, &session);
    StateStore::open(&state.0)
        .unwrap()
        .transaction(|transaction| {
            transaction.observe_pane_binding_location(
                &namespace,
                &PaneAddressId::new("address-closed"),
                MOVED,
                &closed,
            )
        })
        .unwrap();
    let stop = Wake::new().unwrap();
    let mut stream = Scripted::new("host-a", lines).events(&state.0, &stop);
    let mut decoded = Vec::new();
    while let Next::Event(event) = stream.next(Duration::from_millis(300)) {
        decoded.push(event);
    }
    assert_eq!(decoded, [MuxEvent::Resync(SpaceId::new(&session))]);
    let mux = crate::mux::fake::FakeMux::world()
        .endpoint(REX)
        .space(&session)
        .checkout("/repo")
        .pane(MOVED)
        .tab(&into)
        .tab_label(&into, "shell")
        .build();
    assert_eq!(state.handle(&session, &decoded, &mux), ["closed"]);
}

/// The fixture's `block_closed` line, with its session and block.
fn block_closed() -> (serde_json::Value, String, String) {
    let line: serde_json::Value = serde_json::from_str(
        include_str!("../mux/rex/fixtures/events/lifecycle.jsonl")
            .lines()
            .nth(28)
            .unwrap(),
    )
    .unwrap();
    let session = line["payload"]["session_id"].as_str().unwrap().to_owned();
    let block = line["payload"]["event"]["payload"]["block_id"]
        .as_str()
        .unwrap()
        .to_owned();
    (line, session, block)
}

/// Each `open` dials a scripted server over the bridge's real stream once.
struct Once<'s>(
    Mutex<Option<crate::mux::rex::events::tests_support::Scripted>>,
    &'s Path,
);

impl Server for Once<'_> {
    fn open<'w>(&'w self, stop: &'w Wake) -> Result<Box<dyn Stream + 'w>, String> {
        let server = self.0.lock().unwrap().take().ok_or("refused")?;
        Ok(Box::new(server.events(self.1, stop)))
    }
}

/// A real `block_closed` line, decoded by the bridge's real stream over a
/// scripted server, flushed to the space's queue, and handled as the status
/// worker handles a marker, retires the block's name.
#[test]
fn a_scripted_block_closed_retires_its_name_through_the_queue() {
    use crate::mux::rex::events::tests_support::Scripted;
    let (line, session, block) = block_closed();
    let state = State::new();
    state.name(&session, &block);
    let stop = Wake::new().unwrap();
    let server = Once(
        Mutex::new(Some(Scripted::new("host-a", vec![line]))),
        &state.0,
    );
    let mut workers = FakeHost::default();
    bridged_with(&state, &server, &stop, &NO_WAIT, &mut workers);
    assert!(workers.spawned.contains(&session), "{:?}", workers.spawned);
    assert_eq!(
        state.queued(&session),
        [
            MuxEvent::Resync(SpaceId::new(&session)),
            MuxEvent::PaneClosed(slot(&session, &block)),
        ]
    );
    assert!(state.handle_queued(&session).is_empty());
}

/// While the store cannot be read, or a marker cannot be written, a flush
/// queues nothing for the space, which owes one `Resync` instead. The
/// connection's own `Resync` of every activated space is owed too, even when
/// the store could not be read as it began. Both are queued at the next try,
/// a second later, once they can be.
#[test]
fn a_space_whose_events_a_flush_cannot_queue_owes_one_resync_until_they_can_be() {
    fn database(state: &State) -> PathBuf {
        state.0.join("namedrop.sqlite3")
    }
    fn queue(state: &State) -> PathBuf {
        status_queue::directory(&state.0, REX, "session:s")
    }
    type Change = fn(&State);
    let blocks: [(&str, Change, Change); 2] = [
        (
            "store",
            |state| {
                fs::rename(database(state), state.0.join("saved")).unwrap();
                fs::write(database(state), "not a database").unwrap();
            },
            |state| fs::rename(state.0.join("saved"), database(state)).unwrap(),
        ),
        (
            "queue",
            |state| {
                fs::create_dir_all(queue(state).parent().unwrap()).unwrap();
                fs::write(queue(state), "not a directory").unwrap();
            },
            |state| fs::remove_file(queue(state)).unwrap(),
        ),
    ];
    for (case, block, unblock) in blocks {
        let state = State::new();
        block(&state);
        let stop = Wake::new().unwrap();
        let script = Script::new(vec![(
            None,
            vec![Next::Event(MuxEvent::PaneAppeared(slot(
                "session:s",
                "block:2",
            )))],
            Some(resync("session:t")),
        )]);
        let (held, waited, queued) = std::thread::scope(|threads| {
            let held = threads.spawn(|| {
                let _stop = StopOnDrop(&stop);
                let flushed = script.before_first_flush();
                let held = state.queued("session:s").is_empty();
                unblock(&state);
                let deadline = Instant::now() + Duration::from_secs(10);
                let both = || ["session:s", "session:t"].map(|space| state.queued(space));
                while both().iter().any(Vec::is_empty) && Instant::now() < deadline {
                    std::thread::sleep(Duration::from_millis(20));
                }
                let waited = flushed.map(|before| before.elapsed());
                (held, waited, both())
            });
            bridged(&state, &script, &stop);
            held.join().unwrap()
        });
        assert!(held, "{case}: queued while blocked");
        assert!(
            waited.is_some_and(|waited| waited >= Duration::from_secs(1)),
            "{case}: tried again before a second passed: {waited:?}"
        );
        assert_eq!(
            queued,
            [[resync("session:s")], [resync("session:t")]],
            "{case}"
        );
    }
}

/// A server that answers after three refusals is dialed again after each,
/// each wait at least as long as the backoff says.
#[test]
fn a_server_away_for_a_while_is_dialed_again_after_each_backoff() {
    let state = State::new();
    let stop = Wake::new().unwrap();
    let script = Script::dials(vec![
        Some((Some("host-a"), Vec::new(), None)),
        None,
        None,
        None,
        Some((Some("host-a"), Vec::new(), Some(resync("session:s")))),
    ]);
    const AWAY: Away = Away {
        delays: &[Duration::from_millis(50), Duration::from_millis(100)],
        give_up: Duration::from_secs(5),
        steady: Duration::ZERO,
    };
    std::thread::scope(|scope| {
        scope.spawn(|| {
            let deadline = Instant::now() + Duration::from_secs(5);
            while script.opened.load(Ordering::Relaxed) < 2 && Instant::now() < deadline {
                std::thread::sleep(Duration::from_millis(10));
            }
            stop.wake();
        });
        bridged_away(&state, &script, &stop, &AWAY);
    });
    assert_eq!(script.opened.load(Ordering::Relaxed), 2);
    let dialed = script.dialed.lock().unwrap();
    let gaps: Vec<Duration> = dialed.windows(2).map(|at| at[1] - at[0]).collect();
    assert_eq!(gaps.len(), 4, "{gaps:?}");
    for (gap, least) in gaps[1..].iter().zip([50, 100, 100]) {
        assert!(*gap >= Duration::from_millis(least), "{gaps:?}");
    }
}

/// A server that attaches and hangs up at once is a failed try each time:
/// the bridge backs off between them and gives up as for a server away.
#[test]
fn a_connection_that_ends_at_once_counts_as_a_failed_try() {
    let state = State::new();
    let state = State(state.0.join("no-spaces"));
    let stop = Wake::new().unwrap();
    let script = Script::new(
        (0..200)
            .map(|_| (Some("host-a"), Vec::new(), None))
            .collect(),
    );
    const AWAY: Away = Away {
        delays: &[Duration::from_millis(20)],
        give_up: Duration::from_millis(300),
        steady: Duration::from_secs(1),
    };
    let started = Instant::now();
    bridged_away(&state, &script, &stop, &AWAY);
    let took = started.elapsed();
    let opened = script.opened.load(Ordering::Relaxed);
    assert!((3..40).contains(&opened), "{opened} connections");
    assert!(
        (Duration::from_millis(300)..Duration::from_secs(2)).contains(&took),
        "{took:?}"
    );
}

/// Deleting the state directory under a running bridge, or replacing its
/// lock file, ends that bridge, so the directory made again gets exactly
/// one.
#[test]
fn a_bridge_stops_once_its_state_directory_is_deleted_or_replaced() {
    for replaced in [false, true] {
        let state = State::new();
        let stop = Wake::new().unwrap();
        let held = || (Some("host-a"), Vec::new(), Some(resync("session:s")));
        let script = Script::new(vec![held(), held()]);
        let done = std::sync::atomic::AtomicBool::new(false);
        let (early, ended) = std::thread::scope(|threads| {
            threads.spawn(|| {
                bridged(&state, &script, &stop);
                done.store(true, Ordering::SeqCst);
            });
            let _stop = StopOnDrop(&stop);
            let deadline = Instant::now() + Duration::from_secs(5);
            while ["session:s", "session:t"]
                .iter()
                .any(|space| state.queued(space).is_empty())
                && Instant::now() < deadline
            {
                std::thread::sleep(Duration::from_millis(10));
            }
            let early = done.load(Ordering::SeqCst);
            if replaced {
                let lock = state
                    .0
                    .join("rex-bridge")
                    .join(format!("{}.lock", scope(&endpoint())));
                fs::write(state.0.join("new.lock"), "").unwrap();
                fs::rename(state.0.join("new.lock"), lock).unwrap();
            } else {
                fs::remove_dir_all(&state.0).unwrap();
            }
            let deadline = Instant::now() + Duration::from_secs(2);
            while !done.load(Ordering::SeqCst) && Instant::now() < deadline {
                std::thread::sleep(Duration::from_millis(10));
            }
            (early, done.load(Ordering::SeqCst))
        });
        assert!(!early, "the bridge ended early");
        assert!(ended, "replaced: {replaced}");
        assert_eq!(script.opened.load(Ordering::Relaxed), 1);
        let first = Lock::take(&state.0, &endpoint()).unwrap();
        assert!(first.is_some());
        assert!(Lock::take(&state.0, &endpoint()).unwrap().is_none());
    }
}

impl State {
    /// Moves the state directory aside, and makes a new one at its path
    /// with `session:s` activated and another bridge's lock, which is
    /// returned with where the old directory went.
    fn replace(&self) -> (Lock, PathBuf) {
        let aside = self.0.with_extension("old");
        fs::rename(&self.0, &aside).unwrap();
        fs::create_dir_all(&self.0).unwrap();
        StateStore::open(&self.0)
            .unwrap()
            .transaction(|transaction| {
                transaction.activate_worktree(
                    &StateNamespace::for_space(REX, "session:s"),
                    &MutationAttribution::new(ActorKind::Human, "test", 20),
                )
            })
            .unwrap();
        (Lock::take(&self.0, &endpoint()).unwrap().unwrap(), aside)
    }
}

/// When a server's dial or its wait for an event replaces the state
/// directory.
#[derive(Clone, Copy, Debug)]
enum Replacement {
    AtDial,
    InWait,
}

/// A server whose one connection replaces the state directory where
/// `Replacement` says, and then ends.
struct Replacing<'s> {
    state: &'s State,
    when: Replacement,
    new: Mutex<Option<(Lock, PathBuf)>>,
}

impl Replacing<'_> {
    fn replace(&self) {
        *self.new.lock().unwrap() = Some(self.state.replace());
    }
}

struct EndsAfterReplacing<'s>(&'s Replacing<'s>);

impl Stream for EndsAfterReplacing<'_> {
    fn host_id(&self) -> Option<&str> {
        Some("host-a")
    }

    fn next(&mut self, _: Duration) -> Next {
        if let Replacement::InWait = self.0.when {
            self.0.replace();
        }
        Next::Ended("the old connection ended".into())
    }
}

impl Server for Replacing<'_> {
    fn open<'w>(&'w self, _: &'w Wake) -> Result<Box<dyn Stream + 'w>, String> {
        if self.new.lock().unwrap().is_some() {
            return Err("refused".into());
        }
        if let Replacement::AtDial = self.when {
            self.replace();
        }
        Ok(Box::new(EndsAfterReplacing(self)))
    }
}

/// A state directory replaced while the bridge waits for its server or for an
/// event gets nothing from that bridge: no `host_id`, no marker, and no worker.
/// Another bridge holds the new directory's lock.
#[test]
fn a_bridge_whose_state_directory_is_replaced_while_it_waits_writes_nothing_there() {
    let nothing_written = |state: &State, host: &FakeHost, case: &str| {
        assert!(state.queued("session:s").is_empty(), "{case}");
        assert!(host.spawned.is_empty(), "{case}: {:?}", host.spawned);
        assert!(!state.0.join("rex/servers").exists(), "{case}");
    };
    for when in [Replacement::AtDial, Replacement::InWait] {
        let state = State::new();
        let stop = Wake::new().unwrap();
        let server = Replacing {
            state: &state,
            when,
            new: Mutex::new(None),
        };
        let mut host = FakeHost::default();
        bridged_with(&state, &server, &stop, &NO_WAIT, &mut host);
        let (_lock, aside) = server.new.lock().unwrap().take().unwrap();
        nothing_written(&state, &host, &format!("{when:?}"));
        fs::remove_dir_all(aside).unwrap();
    }
}

/// A queue that stays unwritable while blocks come and go keeps one
/// `Resync` for its space, not the history of every block.
#[test]
fn a_space_that_cannot_be_queued_for_a_while_keeps_one_resync() {
    let state = State::new();
    let queue = status_queue::directory(&state.0, REX, "session:s");
    fs::create_dir_all(queue.parent().unwrap()).unwrap();
    fs::write(&queue, "not a directory").unwrap();
    let lock = Lock::take(&state.0, &endpoint()).unwrap().unwrap();
    let mut host = FakeHost::default();
    let mut pending = Pending::default();
    for block in 0..200 {
        let block = format!("block:{block}");
        pending.note(
            MuxEvent::PaneAppeared(slot("session:s", &block)),
            Instant::now(),
        );
        pending.note(
            MuxEvent::PaneClosed(slot("session:s", &block)),
            Instant::now(),
        );
        flush(&state.0, &endpoint(), &mut pending, &mut host, &lock);
    }
    assert_eq!(
        pending.take(),
        Batch {
            every_space: false,
            spaces: vec![(SpaceId::new("session:s"), vec![resync("session:s")])],
        }
    );
    assert!(host.spawned.is_empty());
}

/// One dial of a `Dials` server.
#[derive(Clone, Copy)]
enum Dial {
    Refused,
    /// A connection that ends after this long, deleting the state
    /// directory as it ends when `deletes` says so.
    Lasts {
        lasts: Duration,
        deletes: bool,
    },
}

/// A server that answers its dials in order and refuses every dial after
/// them, and when each dial came.
struct Dials<'s> {
    state: &'s State,
    dials: Mutex<VecDeque<Dial>>,
    dialed: Mutex<Vec<Instant>>,
}

impl<'s> Dials<'s> {
    fn new(state: &'s State, dials: Vec<Dial>) -> Self {
        Self {
            state,
            dials: Mutex::new(dials.into()),
            dialed: Mutex::new(Vec::new()),
        }
    }

    fn dialed(&self) -> Vec<Instant> {
        self.dialed.lock().unwrap().clone()
    }
}

struct Lasting<'s> {
    state: &'s State,
    stop: &'s Wake,
    until: Instant,
    deletes: bool,
}

impl Stream for Lasting<'_> {
    fn host_id(&self) -> Option<&str> {
        Some("host-a")
    }

    fn next(&mut self, within: Duration) -> Next {
        let left = self.until.saturating_duration_since(Instant::now());
        if left.is_zero() || self.stop.sleep(within.min(left)) {
            if self.deletes {
                fs::remove_dir_all(&self.state.0).unwrap();
            }
            return Next::Ended("the connection ended".into());
        }
        Next::Quiet
    }
}

impl Server for Dials<'_> {
    fn open<'w>(&'w self, stop: &'w Wake) -> Result<Box<dyn Stream + 'w>, String> {
        self.dialed.lock().unwrap().push(Instant::now());
        match self.dials.lock().unwrap().pop_front() {
            None | Some(Dial::Refused) => Err("connection refused".into()),
            Some(Dial::Lasts { lasts, deletes }) => Ok(Box::new(Lasting {
                state: self.state,
                stop,
                until: Instant::now() + lasts,
                deletes,
            })),
        }
    }
}

/// The state of a bridge with no activated space, so a test can delete its
/// directory while it runs.
fn spaceless() -> State {
    let state = State::new();
    State(state.0.join("spaceless"))
}

/// A connection that lasted starts the bridge's tries over: its next
/// failure waits the shortest backoff, and it gives up only once the
/// server has been away for `give_up` since that failure.
#[test]
fn a_connection_that_lasted_starts_the_backoff_and_the_give_up_over() {
    let lasted = Dial::Lasts {
        lasts: Duration::from_millis(400),
        deletes: false,
    };
    const AWAY: Away = Away {
        delays: &[Duration::from_millis(20), Duration::from_secs(1)],
        give_up: Duration::from_millis(400),
        steady: Duration::from_millis(100),
    };
    let state = spaceless();
    let dials = Dials::new(&state, vec![lasted, Dial::Refused, Dial::Refused, lasted]);
    bridged_with(
        &state,
        &dials,
        &Wake::new().unwrap(),
        &AWAY,
        &mut FakeHost::default(),
    );
    let dialed = dials.dialed();
    assert!(dialed.len() >= 6, "{} dials", dialed.len());
    let after = dialed[5] - dialed[4];
    assert!(
        after < Duration::from_millis(700),
        "the first wait after a lasting connection took {after:?}"
    );
    let away = *dialed.last().unwrap() - dialed[4];
    assert!(
        away >= Duration::from_millis(350),
        "gave up {away:?} after the first failure since the second connection"
    );
}

/// A bridge waiting to dial again sees its state directory deleted, and
/// stops before its next dial rather than when it would give up.
#[test]
fn a_bridge_away_from_its_server_stops_once_its_state_directory_is_deleted() {
    const AWAY: Away = Away {
        delays: &[Duration::from_millis(20)],
        give_up: Duration::from_secs(5),
        steady: Duration::ZERO,
    };
    let state = spaceless();
    let dials = Dials::new(
        &state,
        vec![Dial::Lasts {
            lasts: Duration::ZERO,
            deletes: true,
        }],
    );
    let started = Instant::now();
    bridged_with(
        &state,
        &dials,
        &Wake::new().unwrap(),
        &AWAY,
        &mut FakeHost::default(),
    );
    assert!(
        started.elapsed() < Duration::from_secs(4),
        "{:?}",
        started.elapsed()
    );
    assert_eq!(dials.dialed().len(), 1);
}

/// A server the bridge never reached ends it at its first refusal, however
/// long the bridge would wait for a server it had reached.
#[test]
fn a_server_never_reached_ends_the_bridge_at_its_first_refusal() {
    const AWAY: Away = Away {
        delays: &[Duration::from_millis(20)],
        give_up: Duration::from_secs(5),
        steady: Duration::ZERO,
    };
    let state = spaceless();
    let dials = Dials::new(&state, Vec::new());
    let started = Instant::now();
    bridged_with(
        &state,
        &dials,
        &Wake::new().unwrap(),
        &AWAY,
        &mut FakeHost::default(),
    );
    assert!(
        started.elapsed() < Duration::from_secs(4),
        "{:?}",
        started.elapsed()
    );
    assert_eq!(dials.dialed().len(), 1);
}

/// Only a positive pid in `INHERITED_WORKERS` names a worker: `waitpid`
/// reads 0 or a negative pid as a whole process group.
#[test]
fn inherited_workers_name_only_positive_pids() {
    assert_eq!(named("12,0,-1,abc,,99999999999,7"), [12, 7]);
    assert!(named("").is_empty());
}

/// While the store cannot be read, a flush that fails owes one `Resync`
/// of every activated space, however many spaces its events named, and
/// the next good flush recovers them all.
#[test]
fn an_unreadable_store_owes_one_resync_of_every_space_not_one_per_space() {
    let state = State::new();
    let database = state.0.join("namedrop.sqlite3");
    fs::rename(&database, state.0.join("saved")).unwrap();
    fs::write(&database, "not a database").unwrap();
    let lock = take(&state);
    let mut host = FakeHost::default();
    let mut pending = Pending::default();
    for n in 0..50 {
        let space = format!("session:gone-{n}");
        pending.note(
            MuxEvent::PaneAppeared(slot(&space, "block:1")),
            Instant::now(),
        );
        pending.note(MuxEvent::SpaceClosed(SpaceId::new(&space)), Instant::now());
        flush(&state.0, &endpoint(), &mut pending, &mut host, &lock);
    }
    pending.note(
        MuxEvent::PaneAppeared(slot("session:s", "block:2")),
        Instant::now(),
    );
    flush(&state.0, &endpoint(), &mut pending, &mut host, &lock);
    let mut owed = Pending::default();
    std::mem::swap(&mut owed, &mut pending);
    let batch = owed.take();
    assert!(batch.every_space);
    assert!(batch.spaces.is_empty(), "{:?}", batch.spaces);
    fs::rename(state.0.join("saved"), &database).unwrap();
    pending = Pending::default();
    pending.resync_every_space(Instant::now());
    flush(&state.0, &endpoint(), &mut pending, &mut host, &lock);
    assert_eq!(state.queued("session:s"), [resync("session:s")]);
    assert_eq!(state.queued("session:t"), [resync("session:t")]);
}

/// A flush that could not queue tries again a second later, even as new
/// events keep coming in that second.
#[test]
fn a_failed_flush_waits_a_second_however_many_events_come() {
    let state = State::new();
    let queue = status_queue::directory(&state.0, REX, "session:s");
    fs::create_dir_all(queue.parent().unwrap()).unwrap();
    fs::write(&queue, "not a directory").unwrap();
    let lock = take(&state);
    let mut host = FakeHost::default();
    let mut pending = Pending::default();
    pending.note(
        MuxEvent::PaneAppeared(slot("session:s", "block:1")),
        Instant::now(),
    );
    let failed = Instant::now();
    flush(&state.0, &endpoint(), &mut pending, &mut host, &lock);
    pending.note(
        MuxEvent::PaneAppeared(slot("session:t", "block:2")),
        Instant::now(),
    );
    assert!(
        pending.due().unwrap() >= failed + RETRY,
        "an event brought the retry forward by {:?}",
        failed + RETRY - pending.due().unwrap()
    );
}

#[test]
fn a_flush_whose_worker_fails_to_spawn_schedules_a_resync_retry() {
    let state = State::new();
    let lock = take(&state);
    let mut host = FakeHost {
        fail_spawn: true,
        ..FakeHost::default()
    };
    let mut pending = Pending::default();
    pending.note(
        MuxEvent::PaneAppeared(slot("session:s", "block:1")),
        Instant::now(),
    );
    flush(&state.0, &endpoint(), &mut pending, &mut host, &lock);
    assert!(
        pending.due().is_some(),
        "spawn failure should schedule retry"
    );
    assert_eq!(
        pending.take(),
        Batch {
            every_space: false,
            spaces: vec![(SpaceId::new("session:s"), vec![resync("session:s")])],
        }
    );
}

#[test]
fn lock_write_pid_records_current_pid_and_preserves_lock_held() {
    let state = State::new();
    let lock = take(&state);
    lock.write_pid();
    assert!(lock.held());
    let contents = fs::read_to_string(&lock.path).unwrap();
    assert_eq!(contents.trim(), std::process::id().to_string());
}

#[test]
fn read_bridge_pid_rejects_self_init_negative_and_overflowing_pids() {
    let state = State::new();
    let lock = take(&state);
    let self_pid = format!("{}\n", std::process::id());
    let overflow_i32 = format!("{}\n", i64::from(libc::pid_t::MAX) + 1);
    let u32_max = format!("{}\n", u32::MAX);
    for invalid in [
        "",
        "not-a-pid\n",
        "-1\n",
        "-42\n",
        "0\n",
        "1\n",
        &self_pid,
        &overflow_i32,
        &u32_max,
    ] {
        fs::write(&lock.path, invalid).unwrap();
        assert_eq!(
            read_bridge_pid(&state.0, &endpoint()),
            None,
            "input {invalid:?} must be rejected"
        );
    }

    let valid: libc::pid_t = if std::process::id() == 42_424 {
        42_425
    } else {
        42_424
    };
    fs::write(&lock.path, format!("{valid}\n")).unwrap();
    assert_eq!(read_bridge_pid(&state.0, &endpoint()), Some(valid));
}

#[test]
fn is_same_uid_namedrop_process_rejects_non_positive_and_self_pids() {
    let self_pid = libc::pid_t::try_from(std::process::id()).unwrap();
    for pid in [-1, 0, 1, self_pid] {
        assert!(
            !is_same_uid_namedrop_process(pid),
            "pid {pid} must never pass same-UID namedrop check"
        );
    }
}

#[test]
fn restart_if_stale_returns_false_for_missing_unlocked_or_invalid_pid_locks() {
    let state = State::new();
    // 1. Missing lock file returns Ok(false) without spawning.
    assert_eq!(restart_if_stale(&state.0, &endpoint()), Ok(false));

    // 2. Unlocked lock file returns Ok(false) without spawning.
    let lock = take(&state);
    let lock_path = lock.path.clone();
    drop(lock);
    assert_eq!(restart_if_stale(&state.0, &endpoint()), Ok(false));

    // 3. Locked file with overflowing (u32::MAX -> would wrap to -1) or self PID
    //    returns Ok(false) without signaling or spawning.
    let lock = take(&state);
    for invalid in [
        format!("{}\n", u32::MAX),
        format!("{}\n", std::process::id()),
    ] {
        fs::write(&lock_path, &invalid).unwrap();
        assert_eq!(
            restart_if_stale(&state.0, &endpoint()),
            Ok(false),
            "lock contents {invalid:?} must return Ok(false)"
        );
    }

    // 4. Locked file naming a live non-namedrop process (parent test runner) returns Ok(false).
    // SAFETY: `getppid()` is always safe to call.
    let ppid = unsafe { libc::getppid() };
    if ppid > 1 && !is_same_uid_namedrop_process(ppid) {
        fs::write(&lock_path, format!("{ppid}\n")).unwrap();
        assert_eq!(restart_if_stale(&state.0, &endpoint()), Ok(false));
    }
    drop(lock);
}
