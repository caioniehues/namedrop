//! Where an Antigravity CLI (`agy`) parent session stands between its turns,
//! as its own hooks saw it.
//!
//! `agy` keeps OSC 7501 terminal status as `working` while native background
//! subagents or non-daemon tasks run after the parent turn settles. Each turn
//! edge has its own monotonic file so a late hook never overwrites a newer
//! edge, and a column-0 `@mention` that `PreInvocation` terminated rolls back
//! to the prior prompt instead of leaving the parent marked busy.

use sha2::{Digest, Sha256};
use std::{
    fs::{self, OpenOptions},
    io::{Read, Write},
    os::unix::fs::{DirBuilderExt, OpenOptionsExt},
    path::{Path, PathBuf},
    sync::atomic::{AtomicU64, Ordering},
    time::Duration,
};

/// Last observed turn boundary of an `agy` parent session.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum TurnPhase {
    /// A prompt or continuation started a turn and no `Stop` has ended it.
    Prompted { at_ms: u64 },
    /// The parent execution loop stopped and no new turn has started since.
    Stopped { at_ms: u64 },
}

/// One lifecycle edge recorded by an `agy` hook.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum TurnEdge {
    Prompt,
    Stop,
    /// `PreInvocation` terminated the prompt recorded at `at_ms` (e.g. a
    /// column-0 `@mention`), so it started no turn.
    Blocked,
}

impl TurnEdge {
    fn extension(self) -> &'static str {
        match self {
            Self::Prompt => "prompt",
            Self::Stop => "stop",
            Self::Blocked => "blocked",
        }
    }
}

/// Sessions quiet for a week are pruned when new edges are recorded.
const FORGET_AFTER: Duration = Duration::from_secs(7 * 24 * 60 * 60);

/// Maximum bytes read from a single edge file (at most two `u64` timestamps).
const MAX_EDGE_FILE_BYTES: u64 = 64;

static NEXT_TEMP_SEQ: AtomicU64 = AtomicU64::new(1);

fn edge_path(state: &Path, socket: &str, session: &str, edge: TurnEdge) -> PathBuf {
    let key = serde_json::to_vec(&(socket, session)).unwrap_or_default();
    state.join("turn-phase").join(format!(
        "{}.{}",
        crate::lower_hex(&Sha256::digest(key)),
        edge.extension()
    ))
}

fn write_atomic(path: &Path, text: &str) {
    let seq = NEXT_TEMP_SEQ.fetch_add(1, Ordering::Relaxed);
    let mut next = path.as_os_str().to_owned();
    next.push(format!(".next.{}.{seq}", std::process::id()));
    let next = PathBuf::from(next);
    let written = OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC)
        .open(&next)
        .and_then(|mut file| file.write_all(text.as_bytes()));
    if written.is_ok() {
        let _ = fs::rename(&next, path);
    } else {
        let _ = fs::remove_file(next);
    }
}

fn edge_times(state: &Path, socket: &str, session: &str, edge: TurnEdge) -> Option<Vec<u64>> {
    let mut text = String::new();
    OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_CLOEXEC)
        .open(edge_path(state, socket, session, edge))
        .ok()?
        .take(MAX_EDGE_FILE_BYTES)
        .read_to_string(&mut text)
        .ok()?;
    text.split_whitespace()
        .map(|time| time.parse().ok())
        .collect::<Option<Vec<u64>>>()
        .filter(|times| !times.is_empty())
}

fn edge_at(state: &Path, socket: &str, session: &str, edge: TurnEdge) -> Option<u64> {
    edge_times(state, socket, session, edge)?.first().copied()
}

fn turn_prompt(state: &Path, socket: &str, session: &str) -> Option<u64> {
    let times = edge_times(state, socket, session, TurnEdge::Prompt)?;
    if edge_at(state, socket, session, TurnEdge::Blocked) == Some(times[0]) {
        times.get(1).copied()
    } else {
        Some(times[0])
    }
}

fn forget_old(directory: &Path) {
    let Ok(entries) = fs::read_dir(directory) else {
        return;
    };
    let cutoff = std::time::SystemTime::now().checked_sub(FORGET_AFTER);
    let Some(cutoff) = cutoff else {
        return;
    };
    for entry in entries.flatten() {
        let Ok(metadata) = entry.metadata() else {
            continue;
        };
        if metadata.is_file()
            && metadata
                .modified()
                .ok()
                .is_some_and(|modified| modified < cutoff)
        {
            let _ = fs::remove_file(entry.path());
        }
    }
}

/// Records that `session` passed `edge` at `at_ms`, ignoring out-of-order
/// writes older than or equal to the already-recorded edge timestamp.
pub(crate) fn record(state: &Path, socket: &str, session: &str, edge: TurnEdge, at_ms: u64) {
    let recorded = edge_at(state, socket, session, edge);
    if recorded.is_some_and(|recorded| recorded >= at_ms) {
        return;
    }
    let text = match (edge, turn_prompt(state, socket, session)) {
        (TurnEdge::Prompt, Some(before)) => format!("{at_ms} {before}"),
        _ => at_ms.to_string(),
    };
    let path = edge_path(state, socket, session, edge);
    let Some(directory) = path.parent() else {
        return;
    };
    if fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(directory)
        .is_err()
    {
        return;
    }
    if recorded.is_none() {
        forget_old(directory);
    }
    write_atomic(&path, &text);
}

/// Returns the last observed turn phase for `(socket, session)`, or `None` if
/// no hook edge has been recorded yet.
#[must_use]
pub(crate) fn read(state: &Path, socket: &str, session: &str) -> Option<TurnPhase> {
    let prompt = turn_prompt(state, socket, session);
    let stop = edge_at(state, socket, session, TurnEdge::Stop);
    match (prompt, stop) {
        (Some(p), Some(s)) if s >= p => Some(TurnPhase::Stopped { at_ms: s }),
        (Some(p), _) => Some(TurnPhase::Prompted { at_ms: p }),
        (None, Some(s)) => Some(TurnPhase::Stopped { at_ms: s }),
        (None, None) => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU64, Ordering};

    fn temp_state() -> PathBuf {
        static NEXT: AtomicU64 = AtomicU64::new(1);
        let dir = std::env::temp_dir().join(format!(
            "namedrop-turn-phase-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).expect("create temp state dir");
        dir
    }

    #[test]
    fn edges_track_prompt_stop_and_blocked_rollback() {
        let state = temp_state();
        assert_eq!(read(&state, "sock", "sess"), None);

        record(&state, "sock", "sess", TurnEdge::Prompt, 100);
        assert_eq!(
            read(&state, "sock", "sess"),
            Some(TurnPhase::Prompted { at_ms: 100 })
        );

        record(&state, "sock", "sess", TurnEdge::Stop, 200);
        assert_eq!(
            read(&state, "sock", "sess"),
            Some(TurnPhase::Stopped { at_ms: 200 })
        );

        // Late older prompt cannot overwrite newer prompt or stop.
        record(&state, "sock", "sess", TurnEdge::Prompt, 50);
        assert_eq!(
            read(&state, "sock", "sess"),
            Some(TurnPhase::Stopped { at_ms: 200 })
        );

        // A blocked column-0 @mention rolls back to the prior prompt so the
        // session stays Stopped.
        record(&state, "sock", "sess", TurnEdge::Prompt, 300);
        assert_eq!(
            read(&state, "sock", "sess"),
            Some(TurnPhase::Prompted { at_ms: 300 })
        );
        record(&state, "sock", "sess", TurnEdge::Blocked, 300);
        assert_eq!(
            read(&state, "sock", "sess"),
            Some(TurnPhase::Stopped { at_ms: 200 })
        );

        let _ = fs::remove_dir_all(&state);
    }

    #[test]
    fn first_blocked_prompt_leaves_no_phase() {
        let state = temp_state();
        record(&state, "sock", "sess", TurnEdge::Prompt, 100);
        record(&state, "sock", "sess", TurnEdge::Blocked, 100);
        assert_eq!(read(&state, "sock", "sess"), None);
        let _ = fs::remove_dir_all(&state);
    }

    #[test]
    fn prunes_stale_edges_older_than_seven_days() {
        let state = temp_state();
        record(&state, "sock", "old", TurnEdge::Stop, 100);
        record(&state, "sock", "recent", TurnEdge::Stop, 100);
        let stale_time = std::time::SystemTime::now() - FORGET_AFTER - Duration::from_secs(60);
        fs::File::options()
            .write(true)
            .open(edge_path(&state, "sock", "old", TurnEdge::Stop))
            .expect("open old edge")
            .set_modified(stale_time)
            .expect("backdate old edge");

        record(&state, "sock", "new", TurnEdge::Prompt, 200);
        assert_eq!(read(&state, "sock", "old"), None);
        assert_eq!(
            read(&state, "sock", "recent"),
            Some(TurnPhase::Stopped { at_ms: 100 })
        );
        let _ = fs::remove_dir_all(&state);
    }
}
