//! The wake for a `cort remind` that came due (#48). A reminder is one project's, and one
//! project often has a session on several machines, so the reminder itself names the one to wake:
//! `wake`, `<host>/<session>`. One without it is only listed by cort and wakes nobody.
//!
//! A reminder is known by its id and its due instant: deferred, it is another one and is woken
//! for again; closed, it is gone. What was done is kept in a file of its own, not in the ensure
//! state file, which starts afresh at every boot: a reboot is no reason to be told again.
//!
//! Only the id is ever typed, logged or kept, never the reminder's text.
use super::{
    files_of, guard_of, save_outcome, submit_over_boot_text, typeable, wake_text, ClaudeId, Log,
    Look, BOARD_UNREAD_REMINDERS_MAX, BOARD_UNREAD_REMIND_SECS, BOARD_WAKE_MAX, NOT_SUBMITTED,
    SEND_REMIND, WOKEN,
};
use crate::fleet_ensure::{write_private, Env, StateFile};
use crate::fleet_sessions::{expand, SessionRow};
use crate::fleet_tmux::{run_bounded_capped, BoundedOutcome};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::path::Path;
use std::time::Duration;

/// How long cort may take to answer. One call is a read of the shared database, well under a
/// second.
const READ_TIMEOUT: Duration = Duration::from_secs(5);
/// The most of cort's answer that is read: it carries every open reminder's text.
const ANSWER_CAP: usize = 1024 * 1024;
/// How much of an id is typed: cort takes a unique prefix of 8 characters or more.
const ID_SHOWN: usize = 12;

/// `cort remind list --open` of the project in `dir`, as cort printed it. `Err` says why there is
/// none, in words that hold nothing of the answer.
pub fn read_cort(dir: &str) -> Result<String, String> {
    read_program(&crate::gate::cort_program().to_string_lossy(), dir)
}

fn read_program(program: &str, dir: &str) -> Result<String, String> {
    let args = [
        "remind", "list", "--open", "--root", dir, "--format", "json",
    ];
    match run_bounded_capped(program, &args, READ_TIMEOUT, ANSWER_CAP) {
        BoundedOutcome::Ran(status, out) if status.success() => Ok(out),
        BoundedOutcome::Ran(status, _) => Err(match status.code() {
            Some(code) => format!("cort exited {code}"),
            None => "cort was killed by a signal".to_owned(),
        }),
        BoundedOutcome::NotFound => Err("cort not found".to_owned()),
        BoundedOutcome::Failed => Err("cort did not answer in time".to_owned()),
    }
}

/// An open reminder that names the session to wake.
#[derive(Clone, Debug, PartialEq, Eq)]
struct Marked {
    id: String,
    /// Nanoseconds since the epoch.
    due_at: i128,
}

/// The reminders of cort's answer marked for `me` (`<host>/<session>`), the first due first, and
/// how many more are marked and cannot be used (an id that is not hex, no due instant): their id
/// would be typed into a pane.
fn marked_for(answer: &str, me: &str) -> Result<(Vec<Marked>, usize), String> {
    let wrong = || "cort's answer has no reminders".to_owned();
    let answer: serde_json::Value = serde_json::from_str(answer).map_err(|_| wrong())?;
    let mine: Vec<_> = answer["reminders"]
        .as_array()
        .ok_or_else(wrong)?
        .iter()
        .filter(|r| r["wake"].as_str() == Some(me))
        .collect();
    let mut found: Vec<Marked> = mine
        .iter()
        .filter_map(|r| {
            let id = r["id"].as_str().filter(|id| {
                (8..=128).contains(&id.len())
                    && id.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
            })?;
            Some(Marked {
                id: id.to_owned(),
                due_at: r["due_at"].as_str()?.parse().ok()?,
            })
        })
        .collect();
    found.sort_by(|a, b| (a.due_at, &a.id).cmp(&(b.due_at, &b.id)));
    let unusable = mine.len() - found.len();
    Ok((found, unusable))
}

/// What was done for one reminder at one due instant.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
struct Told {
    id: String,
    /// As cort prints it: a decimal too long for a JSON number.
    due_at: String,
    /// Tries that sent keys since the last confirmed wake.
    #[serde(default)]
    tries: u32,
    /// The text of a try that may still be in the input box: later tries type and compare
    /// exactly this, so it is never read as a person's draft.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    nudge: Option<String>,
    /// Confirmed wakes, and when the last one was.
    #[serde(default)]
    woken: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    at: Option<u64>,
    /// Nothing more is typed for it.
    #[serde(default)]
    over: bool,
}

impl Told {
    fn is_of(&self, r: &Marked) -> bool {
        self.id == r.id && self.due_at == r.due_at.to_string()
    }
}

/// The file: what was told, by session name.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
struct Memory {
    #[serde(default)]
    sessions: BTreeMap<String, Vec<Told>>,
}

impl Memory {
    /// No file is an empty one. A file that is there and cannot be read is an error: taken for
    /// empty, everything told would be told again.
    fn load(path: &Path) -> Result<Memory, String> {
        match std::fs::read(path) {
            Ok(bytes) => serde_json::from_slice(&bytes).map_err(|_| "not readable JSON".to_owned()),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Memory::default()),
            Err(e) => Err(e.kind().to_string()),
        }
    }

    fn save(&self, path: &Path) -> std::io::Result<()> {
        write_private(path, &serde_json::to_vec(self)?)
    }

    fn set(&mut self, session: &str, told: Told) {
        let all = self.sessions.entry(session.to_owned()).or_default();
        match all
            .iter_mut()
            .find(|t| t.id == told.id && t.due_at == told.due_at)
        {
            Some(entry) => *entry = told,
            None => all.push(told),
        }
    }
}

/// One round of the row's reminders, its claude idle: at most one is typed. `Some` is the action
/// where one was due and something was done or stood in the way. Text of it left in the box
/// (`StateFile::remind_left`) is known for claudecat's own by every wake after it, also once the
/// reminder is closed or given up on.
pub(super) fn round(
    env: &Env,
    state: &mut StateFile,
    row: &SessionRow,
    claude: &ClaudeId,
    log: &Log,
) -> Option<String> {
    let path = env.paths.reminders();
    let mut memory = match Memory::load(&path) {
        Ok(memory) => memory,
        Err(why) => {
            log.line(None, &format!("remind-memory-unreadable: {why}"));
            return None;
        }
    };
    let session = row.session.as_str();
    let left = |t: &Told| t.nudge.is_some();
    let me = format!("{}/{session}", row.host);
    let read = (env.reminders)(&expand(&row.dir, &env.home)).and_then(|a| marked_for(&a, &me));
    let marked = match read {
        Ok((marked, unusable)) => {
            if unusable > 0 {
                log.line(None, &format!("remind-unusable:{unusable}"));
            }
            marked
        }
        Err(why) => {
            log.line(None, &format!("remind-read-failed: {why}"));
            return None;
        }
    };
    // closed, deferred or no longer marked for this session: forgotten
    if let Some(all) = memory.sessions.get_mut(session) {
        let before = all.len();
        all.retain(|t| marked.iter().any(|r| t.is_of(r)));
        let changed = all.len() != before;
        if all.is_empty() {
            memory.sessions.remove(session);
        }
        if changed && memory.save(&path).is_err() {
            log.line(None, "remind-memory-unwritable");
        }
    }
    let now = env.clock.now();
    let told_of = |r: &Marked| {
        let all = memory.sessions.get(session)?;
        all.iter().find(|t| t.is_of(r)).cloned()
    };
    let mut due: Vec<Told> = marked
        .iter()
        .filter(|r| r.due_at <= i128::from(now) * 1_000_000_000)
        .map(|r| {
            told_of(r).unwrap_or_else(|| Told {
                id: r.id.clone(),
                due_at: r.due_at.to_string(),
                ..Told::default()
            })
        })
        .filter(|t| !t.over)
        .filter(|t| {
            left(t)
                || t.at
                    .is_none_or(|at| now.saturating_sub(at) >= BOARD_UNREAD_REMIND_SECS)
        })
        .collect();
    // the one already tried first, then the one due first
    due.sort_by_key(|t| !left(t));
    let mut next = None;
    for mut told in due {
        let id = shown(&told.id).to_owned();
        // told as often as it is going to be, or its tries were used by a run that was killed
        // before it said so
        let end = if told.woken > BOARD_UNREAD_REMINDERS_MAX {
            "remind-unhandled"
        } else if told.tries >= BOARD_WAKE_MAX {
            "remind-gave-up"
        } else {
            next = Some((told, id));
            break;
        };
        told.over = true;
        memory.set(session, told);
        if memory.save(&path).is_err() {
            log.line(None, "remind-memory-unwritable");
        }
        log.line(None, &format!("{end}:{id}"));
    }
    let (before, id) = next?;
    let skip = |why: String| {
        log.line(None, &why);
        Some(why)
    };
    // before the file is touched: a skip is no try, and the reminder waits for the next round
    if let Err(why) = target(env, row, claude) {
        return skip(why);
    }
    let nudge = before.nudge.clone().unwrap_or_else(|| {
        wake_text(
            &format!("cort 提醒 {id} 到期了，內容看 cort remind show {id}，處理完請關閉或延期"),
            &env.supervisor,
        )
    });
    // the try is written down first; a file that cannot be written means no keys
    let mut told = Told {
        tries: before.tries + 1,
        nudge: Some(nudge.clone()),
        ..before.clone()
    };
    memory.set(session, told.clone());
    // and so is the text, for whichever wake finds it in the box
    let left_before = state.remind_left.get(session).cloned();
    let texts = state.remind_left.entry(session.to_owned()).or_default();
    if !texts.contains(&nudge) {
        texts.push(nudge.clone());
    }
    let take_back = |memory: &mut Memory, state: &mut StateFile| {
        match &left_before {
            Some(texts) => state.remind_left.insert(session.to_owned(), texts.clone()),
            None => state.remind_left.remove(session),
        };
        save_outcome(env, state, log);
        memory.set(session, before.clone());
        if memory.save(&path).is_err() {
            log.line(None, "remind-memory-unwritable");
        }
    };
    if memory.save(&path).is_err() || state.save(&env.paths.state()).is_err() {
        take_back(&mut memory, state);
        return skip("skip:state-unwritable".to_owned());
    }
    // the last reading before the keys, after the files were synced (which is slow)
    let (pane_id, pane_pid, comm) = match target(env, row, claude) {
        Ok(found) => found,
        Err(why) => {
            take_back(&mut memory, state);
            return skip(why);
        }
    };
    let guard = guard_of(env, pane_pid, comm);
    let sent = submit_over_boot_text(
        env,
        state,
        session,
        &pane_id,
        claude,
        &nudge,
        None,
        SEND_REMIND,
        &guard,
    );
    let action = match sent {
        Ok(WOKEN) => {
            told.tries = 0;
            told.nudge = None;
            told.woken += 1;
            told.at = Some(now);
            log.line(None, &format!("remind-woken:{id}"));
            format!("{WOKEN} {id}")
        }
        Ok(_) => {
            state.remind_left.insert(session.to_owned(), vec![nudge]);
            log.line(None, NOT_SUBMITTED);
            NOT_SUBMITTED.to_owned()
        }
        Err(stop) => {
            log.line(None, &stop.action);
            if stop.revert {
                take_back(&mut memory, state);
                return Some(stop.action);
            }
            stop.action
        }
    };
    if told.tries >= BOARD_WAKE_MAX {
        told.over = true;
        log.line(None, &format!("remind-gave-up:{id}"));
    }
    memory.set(session, told);
    if memory.save(&path).is_err() {
        log.line(None, "remind-memory-unwritable");
    }
    save_outcome(env, state, log);
    Some(action)
}

/// A reminder of the row that is due and that nobody was woken for yet, by its short id: what a
/// session that is started on demand is started for. One it was woken for and left open is not.
pub(super) fn unheard(env: &Env, row: &SessionRow) -> Result<Option<String>, String> {
    let me = format!("{}/{}", row.host, row.session);
    let answer = (env.reminders)(&expand(&row.dir, &env.home))?;
    let (marked, _) = marked_for(&answer, &me)?;
    let memory = Memory::load(&env.paths.reminders())?;
    let told = memory.sessions.get(&row.session);
    let now = i128::from(env.clock.now()) * 1_000_000_000;
    let heard = |r: &Marked| {
        told.into_iter()
            .flatten()
            .any(|t| t.is_of(r) && (t.over || t.woken > 0))
    };
    Ok(marked
        .iter()
        .find(|r| r.due_at <= now && !heard(r))
        .map(|r| shown(&r.id).to_owned()))
}

fn shown(id: &str) -> &str {
    id.get(..ID_SHOWN).unwrap_or(id)
}

/// The row's own claude, ready to be typed into, from a reading made now.
fn target(env: &Env, row: &SessionRow, claude: &ClaudeId) -> Result<(String, u32, String), String> {
    let look = Look::now(env, &row.session).in_row(row);
    let files = files_of(env, &look.procs, claude.pid);
    typeable(env, &look, &files, claude, "skip:changed-since-remind-read")
}

#[cfg(test)]
mod tests {
    use super::*;

    const ID: &str = "0123456789abcdef";

    #[test]
    fn only_a_reminder_marked_for_this_very_session_is_taken() {
        let answer = serde_json::json!({"project_id": "p", "reminders": [
            {"id": "bbbbbbbbbbbb", "due_at": "20", "wake": "nuc/persona", "text": "later"},
            {"id": ID, "due_at": "10", "wake": "nuc/persona"},
            {"id": "aaaaaaaaaaaa", "due_at": "5"},
            {"id": "aaaaaaaaaaab", "due_at": "5", "wake": "red/persona"},
            {"id": "aaaaaaaaaaac", "due_at": "5", "wake": "persona"},
            {"id": "aaaaaaaaaaad", "due_at": "5", "wake": true},
            // not to be typed, or never due
            {"id": "x; rm -rf ~", "due_at": "5", "wake": "nuc/persona"},
            {"id": "aaaaaaaaaaae", "due_at": "soon", "wake": "nuc/persona"},
            {"id": "aaaaaaaaaaaf", "wake": "nuc/persona"},
        ]});
        let (found, unusable) = marked_for(&answer.to_string(), "nuc/persona").unwrap();
        assert_eq!(unusable, 3);
        let ids: Vec<_> = found.iter().map(|r| (r.id.as_str(), r.due_at)).collect();
        assert_eq!(ids, [(ID, 10), ("bbbbbbbbbbbb", 20)]);
        for bad in ["", "[]", "{}", r#"{"reminders": 1}"#] {
            assert!(marked_for(bad, "nuc/persona").is_err(), "{bad}");
        }
    }

    #[test]
    fn cort_is_asked_for_the_open_reminders_of_that_directory_and_read_whole() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let cort = dir.path().join("cort");
        // longer than the usual cap of a bounded run
        let script = "#!/bin/sh\n\
            [ \"$*\" = 'remind list --open --root /a b --format json' ] || exit 3\n\
            head -c 200000 /dev/zero | tr '\\0' x\n";
        std::fs::write(&cort, script).unwrap();
        std::fs::set_permissions(&cort, std::fs::Permissions::from_mode(0o755)).unwrap();
        let cort = cort.to_string_lossy();
        assert_eq!(read_program(&cort, "/a b").unwrap().len(), 200_000);
        assert_eq!(read_program(&cort, "/c"), Err("cort exited 3".to_owned()));
        assert_eq!(
            read_program(&format!("{cort}-none"), "/c"),
            Err("cort not found".to_owned())
        );
    }

    #[test]
    fn an_unreadable_file_is_not_an_empty_one() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("m.json");
        assert_eq!(Memory::load(&path), Ok(Memory::default()));
        std::fs::write(&path, "{").unwrap();
        assert!(Memory::load(&path).is_err());
    }
}
