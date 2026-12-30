//! Work one turn hands to the next turn in the same conversation.
//!
//! The engine gives a turn a finite tool budget, and a real job on this host
//! routinely needs more than one turn's worth. Before this module the only way to
//! continue was for the operator to type "continue": the wrap-up round had no
//! tools, so the model could report the remainder but not queue it. That is the
//! nudge loop this module exists to end.
//!
//! Two things are queued, and they are the same row:
//!
//! - A task the model asked for with `queue_task`. The model writes the prompt
//!   it would have asked next, and the turn that is running keeps working.
//! - A continuation the daemon adds when a turn ends capped and queued nothing.
//!   Its prompt carries the last answer so the next turn starts from where this
//!   one stopped instead of re-deriving it.
//!
//! A queued task is a `jobs` row of kind `task` with status `queued`, so it is
//! durable, visible beside every other turn, and stoppable by the same cancel
//! that stops a live one. It is drained by the worker that just finished, after
//! its own transcript row is settled, so two turns never write one conversation at
//! the same time.
//!
//! The chain is bounded on purpose. `chain_depth` counts how many turns downstream
//! of the operator's message this one is: an operator turn is zero, a queued task
//! is one more, and an automatic continuation stops at [`MAX_AUTO`]. A manual
//! queue stops at [`MAX_CHAIN`]. A job that keeps capping cannot spend a night of
//! tokens on its own.

use rusqlite::{OptionalExtension, params};

use crate::db::{Db, DbError};
use crate::tools::ToolResult;
use core_runtime::provider::ToolSpec;

/// The tool the model calls to hand work forward.
pub const TOOL: &str = "queue_task";

/// How many turns downstream of the operator a queued task may run.
///
/// Six is the size of a real multi-slice job and far short of a runaway: each
/// step is one turn, and every one of them is a row in `jobs` the operator can
/// see and stop.
pub const MAX_CHAIN: i64 = 6;

/// How many automatic continuations a capped turn may start.
///
/// Two: the turn that capped, plus one that finishes the work. A third would be
/// the daemon deciding to keep going long after the operator stopped reading.
///
/// That reasoning is right for an ordinary turn and wrong for a job the operator asked
/// for. A migration or an audit is not finished in three turns, and the operator was
/// explicit about wanting it done - so "the daemon kept going" is the outcome they asked
/// for, not the one to protect them from. [`SETTING_AUTO_ROUNDS`] is how far they want it
/// to go; this stays the default for every turn that did not ask for a long job.
pub const MAX_AUTO: i64 = 2;

/// `settings` row: how many automatic continuations a LONG-JOB turn may start.
pub const SETTING_AUTO_ROUNDS: &str = "queue.auto_rounds";

/// The default cap on automatic continuations for a long job.
///
/// Higher than [`MAX_AUTO`] because the two bound different things: `MAX_AUTO` protects
/// an ordinary turn from chaining, and this is how far a turn that asked for real work may
/// carry itself. Eight is a job of several slices, each one a visible row in `jobs` that
/// can be stopped, and it is not a night of tokens.
pub const DEFAULT_AUTO_ROUNDS: i64 = 8;

/// The most automatic continuations an operator may configure.
///
/// Bounded so a typo cannot authorise a thousand turns, and high enough that a real
/// multi-day job is not truncated. Every continuation is a `jobs` row, so the ceiling
/// bounds a visible list rather than a hidden loop.
pub const MAX_AUTO_ROUNDS: i64 = 32;

/// [`MAX_AUTO_ROUNDS`] in the form the settings surface bounds with.
///
/// `SettingKind::Int` takes `u32` bounds and the settings table is a const, so the two
/// spellings live together rather than a cast at the call site that would not compile.
pub const MAX_AUTO_ROUNDS_U32: u32 = 32;

/// How many automatic continuations this turn may start.
///
/// A long-job turn reads the operator's setting; everything else keeps [`MAX_AUTO`]. An
/// absent or unreadable row is the default rather than the maximum, so a corrupt setting
/// cannot authorise a chain the operator never asked for.
#[must_use]
pub fn auto_rounds(stored: Option<&str>, long_job: bool) -> i64 {
    if !long_job {
        return MAX_AUTO;
    }
    stored
        .map(str::trim)
        .and_then(|raw| raw.parse::<i64>().ok())
        .filter(|rounds| *rounds >= 1 && *rounds <= MAX_AUTO_ROUNDS)
        .unwrap_or(DEFAULT_AUTO_ROUNDS)
}

/// The longest prompt a queued task may carry.
pub const MAX_PROMPT_CHARS: usize = 8_000;

/// How much of the previous answer a continuation prompt quotes.
pub const CONTINUATION_TAIL_CHARS: usize = 1_500;

/// Where queued work is written, and how deep this turn already is.
#[derive(Debug, Clone)]
pub struct Sink {
    /// The database the jobs live in.
    pub db: Db,
    /// The conversation the queued turn must write into.
    pub conversation: String,
    /// The device that asked for the turn this queue belongs to.
    pub device_id: String,
    /// How many turns downstream of the operator this turn is.
    pub depth: i64,
    /// The session the parent turn belonged to.
    ///
    /// Carried so a queued task stays discoverable through `session.turns`: a
    /// continuation that names no session is a live turn no client can see, and
    /// the operator ends up watching a frozen chat while the daemon keeps working.
    pub session_id: Option<String>,
}

/// One queued task, read back for the worker that will run it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Queued {
    /// The `jobs` row id, which is also the turn id the drain spawns.
    pub id: String,
    /// What that turn is for.
    pub prompt: String,
    /// How deep it is in the chain.
    pub depth: i64,
}

/// The tool spec for `queue_task`.
///
/// The description has to say three things the model cannot infer: that the task
/// runs after this turn rather than now, that the current turn should keep
/// working, and that a queued task is not a substitute for doing the work that
/// fits.
#[must_use]
pub fn spec() -> ToolSpec {
    ToolSpec {
        name: TOOL.to_owned(),
        description: format!(
            "Queue one task to run as its own turn in this conversation, immediately after \
             this turn ends. Use it for work that will NOT fit in this turn's tool budget: \
             the task runs with a fresh budget and the same conversation, so it starts from \
             this transcript. Do not queue work you are about to do yourself, and do not \
             queue the same prompt twice. The task is durable (a jobs row), visible in the \
             daemon, and stoppable. At most {MAX_CHAIN} turns deep in one chain."
        ),
        parameters: serde_json::json!({
            "type": "object",
            "properties": {
                "prompt": {
                    "type": "string",
                    "description": "The whole task, written as if to yourself in the next \
                                    turn: what is left, what is already done, and how to \
                                    verify it. At most 8000 characters."
                },
                "label": {
                    "type": "string",
                    "description": "Optional few-word name, for the row."
                }
            },
            "required": ["prompt"]
        }),
    }
}

/// Run one `queue_task` call.
///
/// Refusals are tool results rather than errors: the model reads a sentence it can
/// act on and keeps going, which is the same contract every other tool follows.
#[must_use]
pub fn execute(sink: &Sink, arguments: &serde_json::Value) -> ToolResult {
    let prompt = arguments
        .get("prompt")
        .and_then(serde_json::Value::as_str)
        .unwrap_or_default()
        .trim();
    if prompt.is_empty() {
        return ToolResult::refused("a queued task needs a prompt: what the next turn is for");
    }
    if prompt.chars().count() > MAX_PROMPT_CHARS {
        return ToolResult::refused(&format!(
            "that prompt is longer than {MAX_PROMPT_CHARS} characters; split it into two tasks \
             or make it shorter"
        ));
    }
    let depth = sink.depth + 1;
    if depth > MAX_CHAIN {
        return ToolResult::refused(&format!(
            "this chain is already {MAX_CHAIN} turns deep, which is the limit; finish what is \
             left in this turn or report what still needs a human"
        ));
    }
    // A queued task that already exists is not queued twice: a model retrying a
    // call would otherwise run the same job on a new budget.
    match already_queued(&sink.db, &sink.conversation, prompt) {
        Ok(true) => {
            return ToolResult::ok(serde_json::json!({
                "status": "already_queued",
                "note": "An identical task is already waiting on this conversation. It was \
                         not added twice.",
            }));
        }
        Ok(false) => {}
        Err(error) => {
            return ToolResult::refused(&format!("could not read the queue: {error}"));
        }
    }
    match enqueue(
        &sink.db,
        &sink.conversation,
        &sink.device_id,
        sink.session_id.as_deref(),
        prompt,
        depth,
    ) {
        Ok(id) => ToolResult::ok(serde_json::json!({
            "status": "queued",
            "task_id": id,
            "depth": depth,
            "note": "It runs as its own turn in this conversation after this one ends. Keep \
                     working on this turn; do not do the queued task now.",
        })),
        Err(error) => ToolResult::refused(&format!("could not queue the task: {error}")),
    }
}

/// Write one queued task and return its job id.
pub fn enqueue(
    db: &Db,
    conversation: &str,
    device_id: &str,
    session_id: Option<&str>,
    prompt: &str,
    depth: i64,
) -> Result<String, DbError> {
    let id = uuid::Uuid::now_v7().to_string();
    let device = (!device_id.is_empty()).then_some(device_id);
    let session = session_id.map(str::trim).filter(|id| !id.is_empty());
    db.with_conn(|conn| {
        conn.execute(
            "INSERT INTO jobs
                 (id, kind, status, device_id, session_id, conversation_id, chain_depth, request_text)
             VALUES (?1, 'task', 'queued', ?2, ?3, ?4, ?5, ?6)",
            params![id, device, session, conversation, depth, prompt],
        )?;
        Ok(())
    })?;
    Ok(id)
}

/// The oldest queued task for a conversation, if any.
pub fn next(db: &Db, conversation: &str) -> Result<Option<Queued>, DbError> {
    db.with_conn(|conn| {
        conn.query_row(
            "SELECT id, request_text, chain_depth
               FROM jobs
              WHERE kind = 'task' AND status = 'queued' AND conversation_id = ?1
              ORDER BY created_at, id
              LIMIT 1",
            [conversation],
            |row| {
                Ok(Queued {
                    id: row.get(0)?,
                    prompt: row.get(1)?,
                    depth: row.get::<_, i64>(2)?,
                })
            },
        )
        .optional()
    })
}

/// How many tasks are waiting on one conversation.
pub fn pending(db: &Db, conversation: &str) -> Result<i64, DbError> {
    db.with_conn(|conn| {
        conn.query_row(
            "SELECT COUNT(*) FROM jobs
              WHERE kind = 'task' AND status = 'queued' AND conversation_id = ?1",
            [conversation],
            |row| row.get(0),
        )
    })
}

/// Whether an identical prompt is already waiting.
fn already_queued(db: &Db, conversation: &str, prompt: &str) -> Result<bool, DbError> {
    db.with_conn(|conn| {
        let found: Option<i64> = conn
            .query_row(
                "SELECT 1 FROM jobs
                  WHERE kind = 'task' AND status = 'queued' AND conversation_id = ?1
                    AND request_text = ?2
                  LIMIT 1",
                params![conversation, prompt],
                |row| row.get(0),
            )
            .optional()?;
        Ok(found.is_some())
    })
}

/// The prefix every queued task's prompt carries.
///
/// A queue_task prompt is the model talking to itself: a continuation, a
/// verification pass, a follow-up it decided to schedule. It is not something the
/// operator typed - and until this existed, `start_queued` wrote it into the
/// transcript as an ordinary user message, so a self-verifying turn filled the
/// chat with walls of machine text the operator never sent. Measured on
/// 2026-11-27: six rows of "Verify the FIHUNRAID wipe ..." in one conversation.
///
/// The marker lives at the front of the stored body rather than in a new column:
/// the transcript read already carries `body`, so a client can recognise it with
/// no schema change and no migration, and the model still sees the full prompt.
pub const TASK_PREFIX: &str = "[task] ";

/// Whether a stored user body is a queued task rather than operator speech.
#[must_use]
pub fn is_task_prompt(body: &str) -> bool {
    body.starts_with(TASK_PREFIX)
}

/// A queued task's prompt, marked.
#[must_use]
pub fn mark_task(prompt: &str) -> String {
    if is_task_prompt(prompt) {
        prompt.to_owned()
    } else {
        format!("{TASK_PREFIX}{}", prompt.trim_start())
    }
}

/// The prompt an automatic continuation carries.
///
/// It names the reason the last turn stopped, quotes what that turn reported, and
/// says plainly not to redo finished work. A continuation that re-explores costs
/// the same budget the cap just spent.
#[must_use]
pub fn continuation_prompt(previous: &str) -> String {
    let tail = tail_chars(previous, CONTINUATION_TAIL_CHARS);
    let mut out = String::from(
        "Continue this job. The previous turn ended at its tool-round cap, not because the \
         work was done.\n\nLast turn reported:\n",
    );
    out.push_str(&tail);
    out.push_str(
        "\n\nStart from that point: do not redo finished work, do not re-run commands whose \
         result is already quoted, and do not ask whether to continue. Finish the remainder, \
         verify it, and report what is proven. If the remainder will not fit in this turn's \
         budget either, queue the rest with queue_task before you answer.",
    );
    out
}

/// The last `limit` characters of `text`, cut on a character boundary.
fn tail_chars(text: &str, limit: usize) -> String {
    let trimmed = text.trim();
    if trimmed.chars().count() <= limit {
        return trimmed.to_owned();
    }
    let skip = trimmed.chars().count() - limit;
    trimmed.chars().skip(skip).collect()
}

/// A queued task's prompt is marked, and marking twice is harmless.
///
/// The marker is what lets a transcript tell the model's own scheduled work from
/// operator speech. It has to survive a re-mark: a prompt that already carries it
/// must not accumulate prefixes, or a requeued task would grow one per hop.
#[cfg(test)]
#[test]
fn a_queued_task_prompt_is_marked_exactly_once() {
    // Local to this module, so no path prefix.

    let plain = "Verify the FIHUNRAID wipe has finished.";
    assert!(!is_task_prompt(plain), "an operator prompt is not a task");

    let marked = mark_task(plain);
    assert!(is_task_prompt(&marked));
    assert_eq!(marked, format!("{TASK_PREFIX}{plain}"));
    // The model still receives every word of the original prompt.
    assert!(marked.ends_with(plain));

    // Re-marking does not stack.
    assert_eq!(mark_task(&marked), marked, "marking twice is a no-op");
    assert_eq!(mark_task(&marked).matches(TASK_PREFIX).count(), 1);

    // The continuation prompt the daemon generates is marked like any other.
    let continuation = continuation_prompt("did some work");
    assert!(!is_task_prompt(&continuation), "generated unmarked");
    assert!(is_task_prompt(&mark_task(&continuation)));
}

#[cfg(test)]
mod tests {

    #[test]
    fn a_long_job_reads_its_own_cap_and_an_ordinary_turn_does_not() {
        // The whole point of the setting is that it applies to a long job only. An
        // ordinary turn must keep the shipped protection, or a typo in one row would
        // authorise every question to chain.
        assert_eq!(super::auto_rounds(None, false), super::MAX_AUTO);
        assert_eq!(super::auto_rounds(Some("8"), false), super::MAX_AUTO);

        // A long job reads the row.
        assert_eq!(super::auto_rounds(None, true), super::DEFAULT_AUTO_ROUNDS);
        assert_eq!(super::auto_rounds(Some("16"), true), 16);

        // Nothing outside the range is obeyed, in either direction.
        for bad in ["0", "-4", "abc", "", "999"] {
            assert_eq!(
                super::auto_rounds(Some(bad), true),
                super::DEFAULT_AUTO_ROUNDS,
                "`{bad}` must fall back rather than authorise anything"
            );
        }
        assert_eq!(
            super::auto_rounds(Some(&super::MAX_AUTO_ROUNDS.to_string()), true),
            super::MAX_AUTO_ROUNDS
        );
    }

    #[test]
    fn the_default_long_job_cap_outlasts_an_ordinary_turn() {
        // Stated through the reader rather than as a constant comparison: if the default
        // ever drifted to `MAX_AUTO` the setting would ship as a no-op, and this catches
        // that as behaviour instead of as a vacuous assertion about two literals.
        let long_job = super::auto_rounds(None, true);
        let ordinary = super::auto_rounds(None, false);
        assert!(
            long_job > ordinary,
            "a long job must be able to outlast an ordinary turn: {long_job} vs {ordinary}"
        );
    }

    use super::*;

    fn fixture() -> (Db, String) {
        let db = Db::open_in_memory().expect("in-memory database");
        let conversation = crate::web::chat::create_conversation(&db).expect("conversation");
        (db, conversation)
    }

    #[test]
    fn a_queued_continuation_keeps_the_parent_session() {
        // A continuation with no session is invisible to `session.turns`, so the app
        // cannot find the turn that is running and shows no status for it. The parent
        // session id is what keeps the queued work discoverable while it is in flight.
        let (db, conversation) = fixture();
        db.with_conn(|conn| {
            conn.execute(
                "INSERT INTO sessions (id, expires_at) VALUES (?1, '2999-01-01T00:00:00Z')",
                params!["session-7"],
            )?;
            Ok(())
        })
        .expect("session");
        enqueue(&db, &conversation, "", Some("session-7"), "carry on", 1).expect("queued");
        let queued = next(&db, &conversation).expect("read").expect("one row");
        let session: Option<String> = db
            .with_conn(|conn| {
                conn.query_row(
                    "SELECT session_id FROM jobs WHERE id = ?1",
                    params![queued.id],
                    |row| row.get(0),
                )
            })
            .expect("session read");
        assert_eq!(session.as_deref(), Some("session-7"));
    }

    #[test]
    fn a_queued_task_round_trips_with_its_depth() {
        let (db, conversation) = fixture();
        let id = enqueue(&db, &conversation, "", None, "finish the parser", 1).expect("queued");
        let queued = next(&db, &conversation).expect("read").expect("one row");
        assert_eq!(queued.id, id);
        assert_eq!(queued.prompt, "finish the parser");
        assert_eq!(queued.depth, 1);
        assert_eq!(pending(&db, &conversation).expect("count"), 1);
    }

    #[test]
    fn a_finished_task_leaves_the_queue() {
        let (db, conversation) = fixture();
        let id = enqueue(&db, &conversation, "", None, "one", 1).expect("queued");
        db.with_conn(|conn| {
            conn.execute(
                "UPDATE jobs SET status = 'running' WHERE id = ?1",
                params![id],
            )?;
            Ok(())
        })
        .expect("claim");
        assert!(next(&db, &conversation).expect("read").is_none());
        assert_eq!(pending(&db, &conversation).expect("count"), 0);
    }

    #[test]
    fn a_chain_stops_at_the_limit() {
        let (db, conversation) = fixture();
        let sink = Sink {
            db,
            conversation,
            device_id: String::new(),
            depth: MAX_CHAIN,
            session_id: None,
        };
        let result = execute(&sink, &serde_json::json!({ "prompt": "keep going" }));
        assert!(result.is_error, "the refusal is a tool result, not a write");
        assert!(result.content.contains("limit"));
    }

    #[test]
    fn an_identical_prompt_is_not_queued_twice() {
        let (db, conversation) = fixture();
        let sink = Sink {
            db,
            conversation,
            device_id: String::new(),
            depth: 0,
            session_id: None,
        };
        let first = execute(&sink, &serde_json::json!({ "prompt": "same task" }));
        let second = execute(&sink, &serde_json::json!({ "prompt": "same task" }));
        assert!(!first.is_error);
        assert!(!second.is_error);
        assert!(second.content.contains("already_queued"));
        assert_eq!(pending(&sink.db, &sink.conversation).expect("count"), 1);
    }

    #[test]
    fn a_continuation_quotes_the_tail_and_forbids_a_restart() {
        let long = "x".repeat(CONTINUATION_TAIL_CHARS + 400);
        let prompt = continuation_prompt(&long);
        assert!(prompt.contains("not because the work was done"));
        assert!(prompt.contains("do not redo finished work"));
        assert!(prompt.contains("queue_task"));
        let quoted = prompt
            .split("Last turn reported:\n")
            .nth(1)
            .expect("the tail is quoted");
        assert!(quoted.chars().count() >= CONTINUATION_TAIL_CHARS);
    }
}
