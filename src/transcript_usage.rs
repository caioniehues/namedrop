//! How large an agent's context is now, from the latest usage its host
//! wrote to the session transcript.

use std::fs::{File, OpenOptions};
use std::os::unix::fs::{FileExt, OpenOptionsExt};
use std::path::{Path, PathBuf};

use serde::Deserialize;

use crate::{AgentConfigDirectories, AgentRuntime, AgentSessionId};

/// A transcript can accumulate non-usage entries after its latest
/// `PLANNER_RESPONSE`, so the read reaches back in doubling chunks until it
/// finds one or reaches the cap.
const FIRST_WINDOW: u64 = 64 * 1024;
const LAST_WINDOW: u64 = 8 * 1024 * 1024;

/// Context usage extracted from an Antigravity CLI (`agy`) `PLANNER_RESPONSE`
/// transcript record.
#[derive(Debug, Eq, PartialEq)]
struct TranscriptUsage {
    context_tokens: u64,
    #[allow(dead_code)]
    model: Option<String>,
}

/// The context the session's host last reported, or `None` when its
/// transcript cannot be found or holds no usage yet.
pub(crate) fn context_tokens(
    host: AgentRuntime,
    session: &AgentSessionId,
    _cwd: Option<&str>,
    home: Option<&Path>,
    _config: AgentConfigDirectories<'_>,
) -> Option<u64> {
    let session = session.as_str();
    // The id becomes a path segment, so it may not name anything else.
    if session.is_empty()
        || !session
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-' || byte == b'_')
    {
        return None;
    }
    let path = match host {
        AgentRuntime::Agy => agy_transcript(home?, session)?,
        AgentRuntime::Pi => return None,
    };
    latest_from_end(&open_transcript(&path)?).map(|usage| usage.context_tokens)
}

/// Locate an Antigravity CLI (`agy`) session transcript under `home`:
/// `<home>/.gemini/antigravity-cli/brain/<session>/.system_generated/logs/transcript.jsonl`
/// (falling back to `.gemini/antigravity`).
fn agy_transcript(home: &Path, session: &str) -> Option<PathBuf> {
    for app_dir in [".gemini/antigravity-cli", ".gemini/antigravity"] {
        let path = home
            .join(app_dir)
            .join("brain")
            .join(session)
            .join(".system_generated/logs/transcript.jsonl");
        if path.is_file() {
            return Some(path);
        }
    }
    None
}

/// A transcript path is built from the agent's own directories, so a symlink
/// or a FIFO there is refused instead of followed or blocked on.
fn open_transcript(path: &Path) -> Option<File> {
    if !path.is_absolute() {
        return None;
    }
    let file = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_CLOEXEC)
        .open(path)
        .ok()?;
    file.metadata().ok()?.is_file().then_some(file)
}

fn latest_from_end(file: &File) -> Option<TranscriptUsage> {
    let length = file.metadata().ok()?.len();
    let read_at = |bytes: &mut [u8], at| file.read_exact_at(bytes, at).ok();
    latest_reading(length, FIRST_WINDOW, LAST_WINDOW, read_at)
}

/// The latest reading in the last `cap` bytes of a transcript `length` bytes
/// long. Chunks are read from the end, the first `first` bytes long and each
/// later one as long as all before it. The line a chunk cuts at its start is
/// carried into the next chunk, so each byte is read and parsed once. A line
/// the cap cuts is never parsed, and one still being written at the end is
/// not a whole JSON object, so it does not parse and is passed over.
fn latest_reading(
    length: u64,
    first: u64,
    cap: u64,
    read_at: impl Fn(&mut [u8], u64) -> Option<()>,
) -> Option<TranscriptUsage> {
    let mut end = length;
    let mut cut = Vec::new();
    while end > 0 && length - end < cap {
        let start = end.saturating_sub((length - end).max(first));
        let mut bytes = vec![0; usize::try_from(end - start).ok()?];
        read_at(&mut bytes, start)?;
        bytes.extend_from_slice(&cut);
        let (cut_length, whole) = if start == 0 {
            (0, 0)
        } else {
            match bytes.iter().position(|byte| *byte == b'\n') {
                Some(newline) => (newline, newline + 1),
                None => (bytes.len(), bytes.len()),
            }
        };
        if let Some(found) = bytes[whole..]
            .rsplit(|byte| *byte == b'\n')
            .find_map(agy_reading)
        {
            return Some(found);
        }
        bytes.truncate(cut_length);
        cut = bytes;
        end = start;
    }
    None
}

#[derive(Deserialize)]
struct AgyEntry {
    #[serde(rename = "type")]
    kind: Option<String>,
    #[serde(alias = "inputTokens")]
    input_tokens: Option<u64>,
    #[serde(alias = "cacheReadTokens")]
    cache_read_tokens: Option<u64>,
    model: Option<String>,
}

/// One `PLANNER_RESPONSE` record's prompt context size (`input_tokens +
/// cache_read_tokens`) and reported model.
fn agy_reading(line: &[u8]) -> Option<TranscriptUsage> {
    let entry: AgyEntry = serde_json::from_slice(line).ok()?;
    if entry.kind.as_deref() != Some("PLANNER_RESPONSE") {
        return None;
    }
    let total = entry
        .input_tokens
        .unwrap_or(0)
        .saturating_add(entry.cache_read_tokens.unwrap_or(0));
    (total > 0).then_some(TranscriptUsage {
        context_tokens: total,
        model: entry.model,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::fs;

    fn lines(entries: &[serde_json::Value]) -> Vec<u8> {
        let mut bytes = Vec::new();
        for entry in entries {
            bytes.extend(entry.to_string().as_bytes());
            bytes.push(b'\n');
        }
        bytes
    }

    fn from_slice(source: &[u8]) -> impl Fn(&mut [u8], u64) -> Option<()> + '_ {
        |bytes, at| {
            let at = usize::try_from(at).ok()?;
            bytes.copy_from_slice(source.get(at..at + bytes.len())?);
            Some(())
        }
    }

    fn scan(transcript: &[u8], first: u64, cap: u64) -> Option<TranscriptUsage> {
        latest_reading(transcript.len() as u64, first, cap, from_slice(transcript))
    }

    fn latest(transcript: &[u8]) -> Option<TranscriptUsage> {
        scan(transcript, FIRST_WINDOW, LAST_WINDOW)
    }

    fn planner_response(input: u64, cache_read: u64, model: &str) -> serde_json::Value {
        json!({
            "type": "PLANNER_RESPONSE",
            "input_tokens": input,
            "cache_read_tokens": cache_read,
            "model": model
        })
    }

    #[test]
    fn agy_counts_the_latest_planner_response_prompt_and_model() {
        let transcript = lines(&[
            planner_response(1_200, 40_000, "gemini-2.5-pro"),
            planner_response(850, 64_469, "gemini-3-pro"),
            json!({"type": "USER_INPUT", "text": "next"}),
            json!({"type": "TOOL_RESULT", "tool": "read_file"}),
        ]);
        assert_eq!(
            latest(&transcript),
            Some(TranscriptUsage {
                context_tokens: 850 + 64_469,
                model: Some("gemini-3-pro".to_owned()),
            })
        );
    }

    #[test]
    fn agy_skips_non_planner_and_zero_usage_entries() {
        let transcript = lines(&[
            planner_response(300, 80_000, "gemini-3-pro"),
            planner_response(0, 0, "gemini-3-pro"),
            json!({"type": "PLANNER_RESPONSE", "model": "gemini-3-pro"}),
            json!({"type": "TOOL_CALL", "input_tokens": 99_999, "cache_read_tokens": 99_999}),
        ]);
        assert_eq!(
            latest(&transcript),
            Some(TranscriptUsage {
                context_tokens: 80_300,
                model: Some("gemini-3-pro".to_owned()),
            })
        );
    }

    #[test]
    fn a_line_the_cap_cuts_is_not_read_and_one_a_chunk_cuts_is_read_whole() {
        let whole = lines(&[planner_response(200, 800, "gemini-3-pro")]);
        let length = whole.len() as u64;
        assert_eq!(
            scan(&whole, length, length),
            Some(TranscriptUsage {
                context_tokens: 1_000,
                model: Some("gemini-3-pro".to_owned()),
            })
        );
        for cap in 1..length {
            assert_eq!(
                scan(&whole, cap, cap),
                None,
                "a line cut at byte {} was read",
                length - cap
            );
        }

        let mut writing = lines(&[
            planner_response(200, 800, "gemini-3-pro"),
            planner_response(500, 1_500, "gemini-3-pro"),
        ]);
        writing.extend(&lines(&[planner_response(1_000, 2_000, "gemini-3-pro")])[..20]);
        for first in 1..=writing.len() as u64 {
            assert_eq!(
                scan(&writing, first, u64::MAX),
                Some(TranscriptUsage {
                    context_tokens: 2_000,
                    model: Some("gemini-3-pro".to_owned()),
                }),
                "first chunk {first}"
            );
        }
    }

    #[test]
    fn usage_far_from_the_end_is_found_and_past_the_cap_is_not() {
        let root =
            std::env::temp_dir().join(format!("namedrop-transcript-usage-{}", std::process::id()));
        fs::create_dir_all(&root).unwrap();
        let request = json!({"type": "TOOL_RESULT", "content": "x".repeat(100 * 1024)});
        let mut near = lines(&[planner_response(3, 300_000, "gemini-3-pro")]);
        for _ in 0..3 {
            near.extend(lines(std::slice::from_ref(&request)));
        }
        let path = root.join("near.jsonl");
        fs::write(&path, &near).unwrap();
        assert!(near.len() as u64 > 3 * FIRST_WINDOW);
        assert_eq!(
            latest_from_end(&open_transcript(&path).unwrap()).map(|u| u.context_tokens),
            Some(300_003)
        );
        let read = std::cell::Cell::new(0);
        let counting = |bytes: &mut [u8], at| {
            read.set(read.get() + bytes.len());
            from_slice(&near)(bytes, at)
        };
        assert_eq!(
            latest_reading(near.len() as u64, FIRST_WINDOW, LAST_WINDOW, counting),
            Some(TranscriptUsage {
                context_tokens: 300_003,
                model: Some("gemini-3-pro".to_owned()),
            })
        );
        assert_eq!(read.get(), near.len(), "a byte was read twice");

        let mut far = lines(&[planner_response(3, 300_000, "gemini-3-pro")]);
        far.extend(vec![b' '; usize::try_from(LAST_WINDOW).unwrap()]);
        far.push(b'\n');
        fs::write(&path, &far).unwrap();
        assert_eq!(latest_from_end(&open_transcript(&path).unwrap()), None);

        std::os::unix::fs::symlink(&path, root.join("link.jsonl")).unwrap();
        assert!(open_transcript(&root.join("link.jsonl")).is_none());
        assert!(open_transcript(&root).is_none());
        assert!(open_transcript(Path::new("relative.jsonl")).is_none());
        fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn agy_transcript_is_resolved_from_home_and_pi_returns_none() {
        let root =
            std::env::temp_dir().join(format!("namedrop-transcript-home-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        let session = "53c74d13-bf73-43f0-8699-a77f29ef6076";
        let logs = root
            .join(".gemini/antigravity-cli/brain")
            .join(session)
            .join(".system_generated/logs");
        fs::create_dir_all(&logs).unwrap();
        fs::write(
            logs.join("transcript.jsonl"),
            lines(&[planner_response(1_200, 48_800, "gemini-3-pro")]),
        )
        .unwrap();

        assert_eq!(
            context_tokens(
                AgentRuntime::Agy,
                &AgentSessionId::new(session),
                None,
                Some(&root),
                AgentConfigDirectories::default(),
            ),
            Some(50_000)
        );
        assert_eq!(
            context_tokens(
                AgentRuntime::Pi,
                &AgentSessionId::new(session),
                None,
                Some(&root),
                AgentConfigDirectories::default(),
            ),
            None
        );
        assert_eq!(
            context_tokens(
                AgentRuntime::Agy,
                &AgentSessionId::new(session),
                None,
                None,
                AgentConfigDirectories::default(),
            ),
            None
        );
        assert_eq!(
            context_tokens(
                AgentRuntime::Agy,
                &AgentSessionId::new("../escape"),
                None,
                Some(&root),
                AgentConfigDirectories::default(),
            ),
            None
        );
        fs::remove_dir_all(&root).unwrap();
    }
}
