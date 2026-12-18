//! Subagents: work the model hands off, and the bar that says it is happening.
//!
//! One row in `subagents` is one handoff. A turn calls `dispatch_agent`, a row is
//! written, and a background task runs a child turn with that prompt. The parent
//! does not wait: the whole point is that two things happen at once, so the tool
//! returns an id and the result lands on the row.
//!
//! Four rules live here rather than in a route, because there is more than one
//! caller and a rule that exists in one handler is a rule the next one forgets.
//!
//! - **A child is a turn.** Same provider, same system prompt, same persona, its
//!   own budget and its own usage. The way to have a subagent behave like a turn
//!   is to run a turn, not to write a second, smaller inference path that drifts.
//! - **A child has the parent's tools, minus dispatching.** [`child_settings`]
//!   leaves tool calling on and [`child_sandbox`] gives the child a writable
//!   workspace with its own process desk, so a task that needs a command, a file
//!   or a browser actually runs. The one thing a child is never offered is
//!   `dispatch_agent`: that failure is recursive, and a child that could dispatch
//!   would be an unbounded fan-out of processes on the operator's box.
//! - **Work is capped.** [`MAX_RUNNING`] at once and [`MAX_PER_TURN`] per parent
//!   turn, both counted in the same transaction that writes the row, so two
//!   dispatches racing cannot both pass the check.
//! - **A settled row is settled.** Every terminal write is conditional on the row
//!   still being `queued` or `running`. A child whose watchdog already failed it
//!   writes nothing when it eventually returns, so a recorded outcome is never
//!   overwritten by a later one.
//!
//! The bar is server-rendered from [`bar`], which is the same rows: no script
//! reads them, so an operator with JavaScript blocked still sees every subagent
//! and its result.

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::{Arc, LazyLock, Mutex};
use std::time::Duration;

use core_runtime::provider::{ChatMessage, ChatRole, ToolSpec};
use rusqlite::params;

use crate::db::{Db, DbError};
use crate::web::chat::{self, TurnConfig, TurnSettings};

/// The parent turns currently parked waiting for their children, and when the
/// wait ends. The phone reads the remaining seconds from the subagents route so
/// the badge can count down instead of only counting.
static WAITING: LazyLock<Mutex<HashMap<String, std::time::Instant>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));

/// Record that `parent` is waiting until `deadline`.
pub fn mark_waiting_until(parent: &str, deadline: std::time::Instant) {
    if let Ok(mut waiting) = WAITING.lock() {
        waiting.insert(parent.to_owned(), deadline);
    }
}

/// The wait is over, or it never started.
pub fn clear_waiting(parent: &str) {
    if let Ok(mut waiting) = WAITING.lock() {
        waiting.remove(parent);
    }
}

/// Seconds left before the check-in, when this parent is waiting.
#[must_use]
pub fn waiting_seconds(parent: &str) -> Option<u64> {
    let waiting = WAITING.lock().ok()?;
    let deadline = waiting.get(parent)?;
    Some(
        deadline
            .saturating_duration_since(std::time::Instant::now())
            .as_secs(),
    )
}

/// The `settings` row that turns dispatching off.
///
/// Default on: the tool is offered only in `Full` sandbox mode, and `Full` is
/// already an explicit opt-in, so a second switch that starts off would be a
/// feature nobody finds.
pub const SETTING_AGENTS_ENABLED: &str = "agents.enabled";

/// The tool name, in one place because the spec, the dispatcher and the tests all
/// have to agree about it.
pub const TOOL: &str = "dispatch_agent";

/// How many subagents may be running at once, across the whole daemon.
///
/// Counted globally rather than per conversation: the limit exists to bound
/// provider spend and child processes on one host, and neither of those is
/// per-conversation.
pub const MAX_RUNNING: i64 = 4;

/// How many one parent turn may dispatch in total, finished or not.
///
/// A per-turn cap is what stops a single turn from queueing a hundred children
/// one after another, which the running cap alone would not: each dispatch
/// returns immediately, so a model would otherwise be free to loop.
pub const MAX_PER_TURN: i64 = 8;

/// How long a child may run before the watchdog settles its row.
///
/// Short on purpose. A subagent is a bounded piece of work; a job that needs
/// longer belongs in the turn that started it, where the operator can see it
/// streaming and stop it.
pub const DEADLINE: Duration = Duration::from_secs(600);

/// The longest label the bar shows, in characters.
pub const MAX_LABEL_CHARS: usize = 60;

/// The largest result kept on a row, in characters.
///
/// The bar renders it in a `<pre>`, so this is also what bounds the page. A child
/// that produced more than this has its text clipped here rather than stored in
/// full and rendered truncated: one number, so what is shown and what is kept
/// cannot disagree.
pub const MAX_RESULT_CHARS: usize = 4_000;

/// The largest prompt accepted, in characters.
pub const MAX_PROMPT_CHARS: usize = 8_000;

/// How long a finished row stays in the bar.
pub const RECENT_MINUTES: i64 = 30;

/// How many rows the bar lists.
pub const BAR_LIMIT: usize = 6;

/// The stored value that turns dispatching off.
#[must_use]
pub fn enabled(stored: Option<&str>) -> bool {
    !matches!(stored.map(str::trim), Some("false"))
}

/// Where a subagent is in its life. The database spells these, and the bar prints
/// them, so there is one set of words.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Status {
    /// Written, not started.
    Queued,
    /// Running now.
    Running,
    /// Produced a result.
    Succeeded,
    /// Ended without one.
    Failed,
    /// Stopped before it could finish.
    Cancelled,
}

impl Status {
    /// The stored and rendered spelling.
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Queued => "queued",
            Self::Running => "running",
            Self::Succeeded => "succeeded",
            Self::Failed => "failed",
            Self::Cancelled => "cancelled",
        }
    }

    /// Parse a stored value. Anything outside the CHECK constraint is a fact about
    /// a hand-edited database, and it is reported rather than guessed at.
    pub fn parse(value: &str) -> Result<Self, DbError> {
        match value {
            "queued" => Ok(Self::Queued),
            "running" => Ok(Self::Running),
            "succeeded" => Ok(Self::Succeeded),
            "failed" => Ok(Self::Failed),
            "cancelled" => Ok(Self::Cancelled),
            other => Err(DbError::UnexpectedSubagentStatus {
                value: other.to_owned(),
            }),
        }
    }

    /// Whether this is an end state.
    #[must_use]
    pub fn settled(self) -> bool {
        matches!(self, Self::Succeeded | Self::Failed | Self::Cancelled)
    }
}

/// One dispatched subagent, as the table holds it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Subagent {
    /// Opaque id, and what the tool returns.
    pub id: String,
    /// The conversation whose turn dispatched it.
    pub parent_conversation: String,
    /// That turn's answer row, when there was one.
    pub parent_turn: Option<String>,
    /// What the bar calls it.
    pub label: String,
    /// What it was asked to do.
    pub prompt: String,
    /// Which model ran it.
    pub model: String,
    /// Where it is.
    pub status: Status,
    /// What it produced, or the sentence explaining why it did not.
    pub result: Option<String>,
    /// The short code a failure carries.
    pub error_code: Option<String>,
    /// Prompt tokens the provider reported.
    pub prompt_tokens: Option<u64>,
    /// Completion tokens the provider reported.
    pub completion_tokens: Option<u64>,
    /// When the row was written.
    pub created_at: String,
    /// When it started running.
    pub started_at: Option<String>,
    /// When it stopped.
    pub finished_at: Option<String>,
    /// Seconds from start (or creation) to now, computed by the query.
    pub elapsed_secs: i64,
}

impl Subagent {
    /// The elapsed time as the bar prints it: seconds under a minute, then
    /// minutes and seconds. Never a unit nobody asked for.
    #[must_use]
    pub fn elapsed_label(&self) -> String {
        elapsed_label(self.elapsed_secs)
    }

    /// The result, clipped for the bar. `None` while there is nothing to show.
    #[must_use]
    pub fn result_preview(&self) -> Option<&str> {
        self.result
            .as_deref()
            .map(str::trim)
            .filter(|text| !text.is_empty())
    }
}

/// Format a second count the way the bar reads it.
#[must_use]
pub fn elapsed_label(seconds: i64) -> String {
    let seconds = seconds.max(0);
    if seconds < 60 {
        return format!("{seconds}s");
    }
    format!("{}m {:02}s", seconds / 60, seconds % 60)
}

/// Why a dispatch was refused, in the two halves the model reads: a stable code
/// and a sentence that names the rule it hit.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Refusal {
    /// A short code the model and a test can match on.
    pub code: &'static str,
    /// The sentence, which names the cap rather than saying "denied".
    pub reason: String,
}

impl Refusal {
    fn new(code: &'static str, reason: impl Into<String>) -> Self {
        Self {
            code,
            reason: reason.into(),
        }
    }
}

impl std::fmt::Display for Refusal {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(&self.reason)
    }
}

/// One dispatch request, echoed into [`reserve`] so the signature stays readable.
#[derive(Debug, Clone, Copy)]
pub struct Request<'a> {
    /// The conversation whose turn is dispatching.
    pub conversation: &'a str,
    /// That turn's answer row, when one exists.
    pub parent_turn: Option<&'a str>,
    /// What the bar will call it.
    pub label: &'a str,
    /// The task itself.
    pub prompt: &'a str,
    /// The model that will run it.
    pub model: &'a str,
    /// The standing agent this dispatch names, when there is one. It lands in
    /// the label and the child's brief, not in a column of its own: the row
    /// shows who did the work through its label.
    pub agent: Option<&'a str>,
}

/// The columns every read shares, so a new field cannot be added to one query and
/// forgotten in another.
const COLUMNS: &str = "id, parent_conversation, parent_turn, label, prompt, model, status, \
                       result, error_code, prompt_tokens, completion_tokens, created_at, \
                       started_at, finished_at";

/// A token count SQLite stored as an integer, or `None` when it stored nothing.
///
/// SQLite has no unsigned integer, so the column is signed and the conversion
/// happens on the way out rather than being assumed. A negative value cannot come
/// from a provider; if one is there, the row has been edited, and reporting "not
/// measured" is more honest than reporting a number.
fn tokens(value: Option<i64>) -> Option<u64> {
    value.and_then(|count| u64::try_from(count).ok())
}

/// A `u64` count going into a signed column.
fn stored_tokens(value: Option<u64>) -> Option<i64> {
    value.and_then(|count| i64::try_from(count).ok())
}

/// Row to [`Subagent`]. The elapsed column is last so the two queries that select
/// it agree.
fn row_to_subagent(row: &rusqlite::Row<'_>) -> rusqlite::Result<Subagent> {
    let status: String = row.get(6)?;
    Ok(Subagent {
        id: row.get(0)?,
        parent_conversation: row.get(1)?,
        parent_turn: row.get(2)?,
        label: row.get(3)?,
        prompt: row.get(4)?,
        model: row.get(5)?,
        status: Status::parse(&status).map_err(|error| {
            rusqlite::Error::FromSqlConversionFailure(
                6,
                rusqlite::types::Type::Text,
                Box::new(std::io::Error::other(error.to_string())),
            )
        })?,
        result: row.get(7)?,
        error_code: row.get(8)?,
        prompt_tokens: tokens(row.get(9)?),
        completion_tokens: tokens(row.get(10)?),
        created_at: row.get(11)?,
        started_at: row.get(12)?,
        finished_at: row.get(13)?,
        elapsed_secs: row.get::<_, i64>(14)?,
    })
}

/// The elapsed-seconds expression, so every read measures time the same way.
///
/// A running row is measured to now, a settled one to its own finish, and a row
/// that never started is measured from creation: the bar should show how long the
/// operator has been waiting, not how long the child has been thinking.
const ELAPSED: &str = "CAST(ROUND((julianday(COALESCE(finished_at, \
                       strftime('%Y-%m-%dT%H:%M:%fZ', 'now'))) \
                       - julianday(COALESCE(started_at, created_at))) * 86400.0) AS INTEGER)";

/// Write one row for a dispatch, refusing when a cap is already spent.
///
/// The count and the insert are one transaction on one connection, which is what
/// makes the cap meaningful: two dispatches landing at the same instant are
/// serialized, and the second one sees the first one's row.
pub fn reserve(db: &Db, request: &Request<'_>) -> Result<String, ReserveError> {
    let prompt = request.prompt.trim();
    if prompt.is_empty() {
        return Err(ReserveError::Refused(Refusal::new(
            "subagent_prompt_empty",
            "a subagent needs a prompt describing the task",
        )));
    }
    let prompt = clip(prompt, MAX_PROMPT_CHARS);
    let label = label_for(request.label, prompt.as_str());
    let id = uuid::Uuid::now_v7().to_string();

    let id_for_insert = id.clone();
    let refused = db.with_conn(|conn| {
        let transaction = crate::db::Db::write_tx(conn)?;
        let running: i64 = transaction.query_row(
            "SELECT COUNT(*) FROM subagents WHERE status IN ('queued', 'running')",
            [],
            |row| row.get(0),
        )?;
        if running >= MAX_RUNNING {
            return Ok(Some(Refusal::new(
                "subagents_at_capacity",
                format!(
                    "{running} subagents are already running and the cap is {MAX_RUNNING}, \
                     so nothing was dispatched. Wait for one to finish, or do this work in \
                     this turn instead."
                ),
            )));
        }
        let spent: i64 = match request.parent_turn {
            Some(turn) => transaction.query_row(
                "SELECT COUNT(*) FROM subagents WHERE parent_turn = ?1",
                params![turn],
                |row| row.get(0),
            )?,
            None => transaction.query_row(
                "SELECT COUNT(*) FROM subagents WHERE parent_conversation = ?1",
                params![request.conversation],
                |row| row.get(0),
            )?,
        };
        if spent >= MAX_PER_TURN {
            return Ok(Some(Refusal::new(
                "turn_dispatch_budget_spent",
                format!(
                    "this turn has already dispatched {spent} subagents and the budget is \
                     {MAX_PER_TURN}, so nothing was dispatched. Ask for the work in this turn \
                     instead, or start a new one."
                ),
            )));
        }
        transaction.execute(
            "INSERT INTO subagents
                 (id, parent_conversation, parent_turn, label, prompt, model, status)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, 'queued')",
            params![
                id_for_insert,
                request.conversation,
                request.parent_turn,
                label,
                prompt,
                request.model,
            ],
        )?;
        transaction.commit()?;
        Ok(None)
    })?;

    match refused {
        Some(refusal) => Err(ReserveError::Refused(refusal)),
        None => Ok(id),
    }
}

/// Why [`reserve`] produced no row.
#[derive(Debug, thiserror::Error)]
pub enum ReserveError {
    /// A cap or an input rule refused the dispatch.
    #[error("{0}")]
    Refused(Refusal),
    /// The database could not answer, which is a refusal too: a dispatch that
    /// cannot be recorded is not a dispatch that should run.
    #[error("could not record the subagent: {0}")]
    Unavailable(#[from] DbError),
}

impl ReserveError {
    /// The code, for a caller that only has room for one string.
    #[must_use]
    pub fn code(&self) -> &'static str {
        match self {
            Self::Refused(refusal) => refusal.code,
            Self::Unavailable(_) => "subagent_unavailable",
        }
    }

    /// The sentence.
    #[must_use]
    pub fn reason(&self) -> String {
        match self {
            Self::Refused(refusal) => refusal.reason.clone(),
            Self::Unavailable(error) => {
                format!("the subagent row could not be written ({error}), so nothing ran")
            }
        }
    }
}

/// Claim a queued row for its own execution.
///
/// False means somebody else already settled it: the watchdog timed it out, or a
/// stop cancelled it. The child then does not run at all, which is the honest
/// reading of a row that is no longer queued.
pub fn mark_running(db: &Db, id: &str) -> Result<bool, DbError> {
    let changed = db.with_conn(|conn| {
        conn.execute(
            "UPDATE subagents
                SET status = 'running',
                    started_at = strftime('%Y-%m-%dT%H:%M:%fZ', 'now')
              WHERE id = ?1 AND status = 'queued'",
            params![id],
        )
    })?;
    Ok(changed == 1)
}

/// What a finished child leaves behind.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Outcome {
    /// The text, or the sentence explaining the failure.
    pub result: Option<String>,
    /// The short code a failure carries.
    pub error_code: Option<String>,
    /// Prompt tokens, when the provider reported any.
    pub prompt_tokens: Option<u64>,
    /// Completion tokens, when the provider reported any.
    pub completion_tokens: Option<u64>,
}

impl Outcome {
    /// A run that produced text.
    #[must_use]
    pub fn succeeded(text: &str, usage: &core_domain::Usage) -> Self {
        Self {
            result: Some(clip(text.trim(), MAX_RESULT_CHARS)),
            error_code: None,
            prompt_tokens: usage.input_tokens(),
            completion_tokens: usage.output_tokens(),
        }
    }

    /// A run that did not.
    #[must_use]
    pub fn failed(code: &str, message: &str) -> Self {
        Self {
            result: Some(clip(message.trim(), MAX_RESULT_CHARS)),
            error_code: Some(code.to_owned()),
            prompt_tokens: None,
            completion_tokens: None,
        }
    }
}

/// Settle a row, and report whether this call was the one that settled it.
///
/// The `WHERE` clause is the rule: a row that is already `succeeded`, `failed` or
/// `cancelled` is left exactly as the first writer left it.
pub fn finish(db: &Db, id: &str, status: Status, outcome: &Outcome) -> Result<bool, DbError> {
    let changed = db.with_conn(|conn| {
        conn.execute(
            "UPDATE subagents
                SET status = ?2,
                    result = ?3,
                    error_code = ?4,
                    prompt_tokens = ?5,
                    completion_tokens = ?6,
                    finished_at = strftime('%Y-%m-%dT%H:%M:%fZ', 'now')
              WHERE id = ?1 AND status IN ('queued', 'running')",
            params![
                id,
                status.as_str(),
                outcome.result,
                outcome.error_code,
                stored_tokens(outcome.prompt_tokens),
                stored_tokens(outcome.completion_tokens),
            ],
        )
    })?;
    Ok(changed == 1)
}

/// Settle every row a previous process left behind.
///
/// A `queued` or `running` row at boot belongs to a task that no longer exists.
/// Left alone it would spend the concurrency cap forever and sit in the bar
/// looking like work that is still happening.
pub fn fail_orphaned(db: &Db) -> Result<usize, DbError> {
    db.with_conn(|conn| {
        let changed = conn.execute(
            "UPDATE subagents
                SET status = 'failed',
                    error_code = 'interrupted',
                    result = 'the daemon stopped before this subagent finished',
                    finished_at = strftime('%Y-%m-%dT%H:%M:%fZ', 'now')
              WHERE status IN ('queued', 'running')",
            [],
        )?;
        Ok(changed)
    })
}

/// One row by id, for a caller that watched it be created.
pub fn get(db: &Db, id: &str) -> Result<Option<Subagent>, DbError> {
    let sql = format!(
        "SELECT {columns}, {elapsed} AS elapsed FROM subagents WHERE id = ?1",
        columns = COLUMNS,
        elapsed = ELAPSED,
    );
    let mut found: Option<Subagent> = None;
    db.with_conn(|conn| {
        let mut statement = conn.prepare(&sql)?;
        let mut rows = statement.query(params![id])?;
        if let Some(row) = rows.next()? {
            found = Some(row_to_subagent(row)?);
        }
        Ok(())
    })?;
    Ok(found)
}

/// Every child one parent turn dispatched, filtered by the statuses the caller
/// cares about. Used by the turn watchdog: the parent waits on the rows instead
/// of trusting the model to remember what it dispatched.
pub fn for_parent(db: &Db, parent: &str, statuses: &[&str]) -> Result<Vec<Subagent>, DbError> {
    if statuses.is_empty() {
        return Ok(Vec::new());
    }
    let placeholders = (0..statuses.len())
        .map(|index| format!("?{}", index + 2))
        .collect::<Vec<_>>()
        .join(", ");
    let sql = format!(
        "SELECT {columns}, {elapsed} AS elapsed
           FROM subagents
          WHERE parent_turn = ?1 AND status IN ({placeholders})
          ORDER BY created_at, id",
        columns = COLUMNS,
        elapsed = ELAPSED,
    );
    db.with_conn(|conn| {
        let mut statement = conn.prepare(&sql)?;
        let mut values: Vec<Box<dyn rusqlite::ToSql>> = vec![Box::new(parent.to_owned())];
        for status in statuses {
            values.push(Box::new((*status).to_owned()));
        }
        let refs: Vec<&dyn rusqlite::ToSql> = values.iter().map(AsRef::as_ref).collect();
        let rows = statement.query_map(refs.as_slice(), row_to_subagent)?;
        rows.collect()
    })
}

/// What the bar lists: anything still working, plus anything that finished
/// inside [`RECENT_MINUTES`]. Newest first, bounded.
///
/// A finished row ages out of the bar on its own. That is deliberate: the bar is a
/// live view, and a list that only grows is a list that stops being one.
pub fn bar(db: &Db, limit: usize) -> Result<Vec<Subagent>, DbError> {
    let sql = format!(
        "SELECT {columns}, {elapsed} AS elapsed
           FROM subagents
          WHERE status IN ('queued', 'running')
             OR finished_at >= strftime('%Y-%m-%dT%H:%M:%fZ', 'now', ?2)
          ORDER BY created_at DESC, id DESC
          LIMIT ?1",
        columns = COLUMNS,
        elapsed = ELAPSED,
    );
    let window = format!("-{RECENT_MINUTES} minutes");
    db.with_conn(|conn| {
        let mut statement = conn.prepare(&sql)?;
        let rows = statement.query_map(params![limit as i64, window], row_to_subagent)?;
        rows.collect()
    })
}

/// Every row one conversation dispatched, so a later turn can pick up work an
/// earlier turn started.
///
/// `all` is the whole history; without it the list is what still matters - the
/// rows still working, plus anything that settled inside [`RECENT_MINUTES`]. Newest
/// first, bounded by `limit`.
pub fn for_conversation(
    db: &Db,
    conversation: &str,
    all: bool,
    limit: usize,
) -> Result<Vec<Subagent>, DbError> {
    let where_recent = "AND (status IN ('queued', 'running')
             OR finished_at >= strftime('%Y-%m-%dT%H:%M:%fZ', 'now', ?3))";
    let sql = format!(
        "SELECT {columns}, {elapsed} AS elapsed
           FROM subagents
          WHERE parent_conversation = ?1
          {recent}
          ORDER BY created_at DESC, id DESC
          LIMIT ?2",
        columns = COLUMNS,
        elapsed = ELAPSED,
        recent = if all { "" } else { where_recent },
    );
    let window = format!("-{RECENT_MINUTES} minutes");
    db.with_conn(|conn| {
        let mut statement = conn.prepare(&sql)?;
        let rows = if all {
            statement
                .query_map(params![conversation, limit as i64], row_to_subagent)?
                .collect::<Result<Vec<_>, _>>()?
        } else {
            statement
                .query_map(params![conversation, limit as i64, window], row_to_subagent)?
                .collect::<Result<Vec<_>, _>>()?
        };
        Ok(rows)
    })
}

/// One row as the run tool reports it: the state, the age, and what it produced
/// or why it did not.
///
/// The result is carried whole: an operator asking for a finished run wants the
/// answer, not a preview of it. The prompt is not carried, because the row already
/// knows it and repeating it back to the model that wrote it is prompt weight.
#[must_use]
pub fn run_item(row: &Subagent) -> serde_json::Value {
    serde_json::json!({
        "id": row.id,
        "label": row.label,
        "status": row.status.as_str(),
        "age": row.elapsed_label(),
        "started_at": row.started_at,
        "finished_at": row.finished_at,
        "error_code": row.error_code,
        "result": row.result,
        "model": row.model,
    })
}

/// How many rows are working right now, for the shapes of a status line.
pub fn running_count(db: &Db) -> Result<i64, DbError> {
    db.with_conn(|conn| {
        conn.query_row(
            "SELECT COUNT(*) FROM subagents WHERE status IN ('queued', 'running')",
            [],
            |row| row.get(0),
        )
    })
}

// ---------------------------------------------------------------------------
// A child turn
// ---------------------------------------------------------------------------

/// What a standing agent's child carries, resolved before it starts.
///
/// Resolved at dispatch time rather than read again at run time, so the row and
/// the child are working from the same roster state: a row edited between the
/// two does not change what was dispatched.
#[derive(Debug, Clone)]
pub struct AgentContext {
    /// The canonical roster name, for the label and the run log.
    pub name: String,
    /// Its tool allowance.
    pub tool_policy: crate::roster::ToolPolicy,
    /// Where its file tools are rooted: the memory scope, or the workspace root.
    pub root: PathBuf,
}

/// What one child turn is asked for.
#[derive(Debug, Clone)]
pub struct RunRequest {
    /// Where the child sends its request.
    pub config: TurnConfig,
    /// The system prompt, which is the parent's: same persona, same assistant.
    pub system: Option<String>,
    /// The task.
    pub prompt: String,
    /// The parent's workspace. A plain child is confined to it and may not
    /// write to it, because it has no tools; see [`child_sandbox`]. A standing
    /// agent's child is rooted at its own resolved scope instead.
    pub workspace: PathBuf,
    /// The standing agent this child carries, when it was dispatched to one.
    pub agent: Option<AgentContext>,
    /// The daemon's database, which is what a child's process desk is recorded
    /// against.
    ///
    /// Without it a child is offered `process` and cannot use it: `run_command`
    /// with `background` and the `process` handle are both answered from a desk,
    /// and a desk needs somewhere to write. A child handed work that outlives one
    /// command is exactly the case that needs it.
    pub db: Db,
    /// The key the parent turn already resolved, when the caller supplied one.
    ///
    /// A child runs on the parent's provider and model, so re-reading the
    /// environment for the same reference buys nothing: it is the same value, and
    /// on a surface whose keys are injected (the phone's, in a test) the second
    /// read is a different answer than the one the parent used.
    pub key: Option<core_runtime::provider::SecretKey>,
}

/// What one child turn produced.
#[derive(Debug, Clone)]
pub struct RunOutput {
    /// The text.
    pub text: String,
    /// Usage the provider reported.
    pub usage: core_domain::Usage,
}

/// How a child turn is produced.
///
/// A seam rather than a direct call so a test can drive the whole lifecycle, and
/// the row writes around it, without a network. Production supplies
/// [`provider_runner`], which is the same `run_turn_with_key` the browser drives.
pub type Runner = dyn Fn(&RunRequest) -> Result<RunOutput, (String, String)> + Send + Sync;

/// Told about a status change, so a live page can recount the bar.
pub type Notify = Arc<dyn Fn(&Report<'_>) + Send + Sync>;

/// The three fields a live page needs. Nothing else crosses to the stream: a
/// result is read from the row, not pushed at a socket.
#[derive(Debug, Clone, Copy)]
pub struct Report<'a> {
    /// Which subagent changed.
    pub id: &'a str,
    /// What the bar calls it.
    pub label: &'a str,
    /// Where it is now.
    pub status: &'a str,
}

/// What a plain child turn is allowed to do: tools, but never dispatching.
///
/// A child is a real turn, so it gets the same tools its parent has. The one
/// thing it may not do is call `dispatch_agent`, which is what keeps the fan-out
/// bounded: a child that could dispatch would be an unbounded tree of provider
/// calls and processes on the operator's box.
#[must_use]
pub fn child_settings() -> TurnSettings {
    TurnSettings {
        tools: true,
        // Enough rounds to read, run, and then answer with what it found.
        max_rounds: 8,
        wall_clock: std::time::Duration::from_secs(crate::tools::DEFAULT_TURN_WALL_CLOCK_SECS),
        agents: false,
        index: true,
        // A child turn carries one prompt and no history, so its prompt cannot
        // grow past a window by itself. The budget the parent resolved does not
        // apply here, and inventing one would cut a result for no reason.
        context_budget: None,
        // No database and no conversation: a child turn is not offered the
        // `budget` tool, so there is nothing for it to read.
        db: None,
        conversation: None,
        soft_cap: None,
    }
}

/// What a standing agent's child turn is allowed to do.
///
/// Its tools come from its allowance; dispatching never does. The recursion
/// guard is the one rule that does not bend with the policy: a child that could
/// dispatch would be an unbounded fan-out of processes on the operator's box.
#[must_use]
pub fn agent_settings() -> TurnSettings {
    TurnSettings {
        tools: true,
        // Enough rounds to call a tool and then answer with what it returned.
        // Bounded because each round is a provider call; the watchdog is the
        // backstop for the whole child.
        max_rounds: 8,
        wall_clock: std::time::Duration::from_secs(crate::tools::DEFAULT_TURN_WALL_CLOCK_SECS),
        agents: false,
        index: true,
        context_budget: None,
        // No database and no conversation: a child turn is not offered the
        // `budget` tool, so there is nothing for it to read.
        db: None,
        conversation: None,
        soft_cap: None,
    }
}

/// The sandbox a child runs in: the parent's workspace, with the reach the parent
/// already had.
///
/// Dispatching is offered only from a `Full` turn, so a child that can use tools
/// can read and write what its parent can. The confinement that matters is the
/// missing `dispatch_agent`, not a mode the child never needed while it was
/// tool-less.
#[must_use]
pub fn child_sandbox(workspace: PathBuf) -> crate::tools::Sandbox {
    crate::tools::Sandbox::new(workspace, crate::tools::SandboxMode::Full)
}

/// [`child_sandbox`] with a process desk, so `run_command` with `background` and
/// the `process` handle work for a child the way they work for its parent.
///
/// The desk is the same one the browser and the phone use: it records against the
/// daemon's database and logs under the workspace, which is why the database has
/// to travel with the request.
#[must_use]
pub fn child_sandbox_with_desk(workspace: PathBuf, db: &Db) -> crate::tools::Sandbox {
    let desk = std::sync::Arc::new(crate::process::Desk::new(db.clone(), &workspace));
    child_sandbox(workspace).with_processes(desk)
}

/// The production runner: one tool-less turn through the same loop every other
/// turn uses.
fn run_child_turn(request: &RunRequest) -> Result<RunOutput, (String, String)> {
    let key = match request.key.clone() {
        Some(key) => key,
        None => crate::oauth::credential::resolve_key_now(&request.config.key_ref)
            .map_err(|error| (error.kind().to_owned(), error.to_string()))?,
    };
    let (sandbox, settings) = match &request.agent {
        // A standing agent's child is rooted at its resolved scope and runs its
        // allowance there: the tools reach only what the scope covers.
        Some(context) => (
            crate::tools::Sandbox::new(context.root.clone(), context.tool_policy.sandbox_mode()),
            agent_settings(),
        ),
        None => (
            child_sandbox_with_desk(request.workspace.clone(), &request.db),
            child_settings(),
        ),
    };
    // Nothing a plain child asks for may run, including a call that a provider
    // invented despite being offered an empty tool list. A standing agent's
    // child runs its calls inside its own sandbox, which is what confines them:
    // the allowance came from an operator's roster row, not from this turn.
    // A child may run what its tool list offers. `dispatch_agent` is not on that
    // list (child_settings keeps `agents` false), which is the recursion guard.
    let mut gate = |_call: &core_domain::ToolCall| chat::GateDecision::Run;
    let mut sink = |_part: chat::StreamPart<'_>| {};
    let mut poll = || chat::TurnSignal::Continue;
    let messages = vec![ChatMessage::text(ChatRole::User, request.prompt.clone())];
    let outcome = chat::run_turn_with_key(
        &request.config,
        &key,
        request.system.clone(),
        messages,
        &sandbox,
        &mut gate,
        None,
        None,
        None,
        None,
        // A child has no reply row of its own to attach a file to: its text lands
        // on the parent's row.
        None,
        // A child has no skills: the catalog belongs to the turn that decided to
        // dispatch, and a child that could read a procedure would be a second
        // place the operator's library is interpreted.
        None,
        // Nor the transcript: the history belongs to the turn that dispatched, and
        // a child searching it would be reading a scope it was never given.
        None,
        // No queue: a child has no conversation of its own to queue into.
        None,
        settings,
        // A child cannot ask: there is no surface holding its question, so
        // offering the tool would park a turn nobody is watching.
        None,
        &mut poll,
        &mut sink,
    )?;
    Ok(RunOutput {
        text: outcome.text,
        usage: outcome.usage,
    })
}

/// The runner production uses.
#[must_use]
pub fn provider_runner() -> Arc<Runner> {
    Arc::new(run_child_turn)
}

// ---------------------------------------------------------------------------
// The desk: one turn's dispatch surface
// ---------------------------------------------------------------------------

/// The dispatch surface handed to a turn that may dispatch.
///
/// Cheap to clone, because the background task owns one. Everything a child needs
/// is decided before it starts: the row is the request, and this is the context
/// around it.
#[derive(Clone)]
pub struct Desk {
    db: Db,
    conversation: String,
    parent_turn: Option<String>,
    config: TurnConfig,
    system: Option<String>,
    workspace: PathBuf,
    runner: Arc<Runner>,
    notify: Option<Notify>,
    key: Option<core_runtime::provider::SecretKey>,
}

impl Desk {
    /// A desk for one turn.
    #[must_use]
    pub fn new(
        db: Db,
        config: TurnConfig,
        system: Option<String>,
        workspace: PathBuf,
        conversation: String,
        parent_turn: Option<String>,
    ) -> Self {
        Self {
            db,
            conversation,
            parent_turn,
            config,
            system,
            workspace,
            runner: provider_runner(),
            notify: None,
            key: None,
        }
    }

    /// Hand the desk the key the parent turn already resolved.
    #[must_use]
    pub fn with_key(mut self, key: core_runtime::provider::SecretKey) -> Self {
        self.key = Some(key);
        self
    }

    /// Replace the runner. Used by the suites; production keeps the provider.
    #[must_use]
    pub fn with_runner(mut self, runner: Arc<Runner>) -> Self {
        self.runner = runner;
        self
    }

    /// Attach the stream the parent turn is writing to.
    #[must_use]
    pub fn with_notify(mut self, notify: Notify) -> Self {
        self.notify = Some(notify);
        self
    }

    /// The model a child will run on.
    #[must_use]
    pub fn model(&self) -> &str {
        &self.config.model
    }

    /// The database, for a caller that wants to read the row it just created.
    #[must_use]
    pub fn db(&self) -> &Db {
        &self.db
    }

    /// Dispatch one subagent and return its id without waiting for it.
    ///
    /// The row is written here, before anything is spawned, so a caller that gets
    /// an id back can read it: the id is not a promise, it is a row.
    pub fn dispatch(&self, label: &str, prompt: &str) -> Result<String, ReserveError> {
        self.dispatch_as(label, prompt, None)
    }

    /// Dispatch to a named standing agent, or plainly when `agent` is `None`.
    ///
    /// The roster row is resolved here rather than in [`reserve`] because the
    /// scope check needs the workspace root and the spawn needs the resolved
    /// allowance and root: one resolution, used by the row and the child. An
    /// unknown or disabled name is a refusal that lists who is enabled, not an
    /// "unknown tool".
    pub fn dispatch_as(
        &self,
        label: &str,
        prompt: &str,
        agent: Option<&str>,
    ) -> Result<String, ReserveError> {
        let resolved = match agent {
            Some(name) => Some(
                crate::roster::resolve_for_dispatch(&self.db, name, &self.workspace).map_err(
                    |error| ReserveError::Refused(Refusal::new(error.code(), error.reason())),
                )?,
            ),
            None => None,
        };
        let (prompt, label) = match &resolved {
            Some(row) => {
                // The task names the row; the brief leads the child. With no
                // task the brief alone is the prompt.
                let task = label_for(label, prompt);
                let prompt = if prompt.trim().is_empty() {
                    row.instructions.clone()
                } else {
                    format!("{}\n\n{}", row.instructions, prompt)
                };
                let label = clip(&format!("{}: {}", row.name, task), MAX_LABEL_CHARS);
                (prompt, label)
            }
            None => (prompt.to_owned(), label_for(label, prompt)),
        };
        let request = Request {
            conversation: &self.conversation,
            parent_turn: self.parent_turn.as_deref(),
            label: &label,
            prompt: &prompt,
            model: &self.config.model,
            agent: resolved.as_ref().map(|row| row.name.as_str()),
        };
        let id = reserve(&self.db, &request)?;
        let context = resolved.map(|row| AgentContext {
            name: row.name,
            tool_policy: row.tool_policy,
            root: row.root,
        });
        self.spawn(id.clone(), label, prompt, context);
        Ok(id)
    }

    /// Start the background task for a row that already exists.
    ///
    /// With a runtime the child runs on a blocking thread and a watchdog settles
    /// the row if it outlives [`DEADLINE`]. Without one - a unit test that drives
    /// the lifecycle by hand - the work still runs, just with nobody watching the
    /// clock.
    pub fn spawn(&self, id: String, label: String, prompt: String, agent: Option<AgentContext>) {
        let desk = self.clone();
        match tokio::runtime::Handle::try_current() {
            Ok(handle) => {
                let watcher = self.clone();
                let watched_id = id.clone();
                let watched_label = label.clone();
                handle.spawn(async move {
                    let child = tokio::task::spawn_blocking(move || {
                        desk.execute(&id, &label, &prompt, agent);
                    });
                    if tokio::time::timeout(DEADLINE, child).await.is_err() {
                        watcher.expire(&watched_id, &watched_label);
                    }
                });
            }
            Err(_) => {
                std::thread::spawn(move || {
                    desk.execute(&id, &label, &prompt, agent);
                });
            }
        }
    }

    /// Mark this desk's parent turn as parked until `deadline`.
    pub fn set_waiting(&self, deadline: std::time::Instant) {
        if let Some(turn) = self.parent_turn.as_deref() {
            mark_waiting_until(turn, deadline);
        }
    }

    /// The parent turn is no longer parked.
    pub fn clear_waiting(&self) {
        if let Some(turn) = self.parent_turn.as_deref() {
            clear_waiting(turn);
        }
    }

    /// The children this desk's parent turn dispatched that are still working.
    pub fn pending_for_turn(&self) -> Result<Vec<Subagent>, DbError> {
        match self.parent_turn.as_deref() {
            Some(turn) => for_parent(&self.db, turn, &["queued", "running"]),
            None => Ok(Vec::new()),
        }
    }

    /// The children this desk's parent turn dispatched that have settled.
    pub fn results_for_turn(&self) -> Result<Vec<Subagent>, DbError> {
        match self.parent_turn.as_deref() {
            Some(turn) => for_parent(&self.db, turn, &["succeeded", "failed", "cancelled"]),
            None => Ok(Vec::new()),
        }
    }

    /// Run one row to its end and settle it.
    ///
    /// Returns whether this call owned the row. A row that was already settled by
    /// the watchdog or a stop is not run, and its recorded outcome stands.
    pub fn execute(
        &self,
        id: &str,
        label: &str,
        prompt: &str,
        agent: Option<AgentContext>,
    ) -> bool {
        match mark_running(&self.db, id) {
            Ok(true) => {}
            // A row that cannot be claimed is a row somebody else owns. Not
            // running it is the whole point of the claim.
            _ => return false,
        }
        self.report(id, label, Status::Running);

        let request = RunRequest {
            config: self.config.clone(),
            system: self.system.clone(),
            prompt: prompt.to_owned(),
            workspace: self.workspace.clone(),
            agent,
            db: self.db.clone(),
            key: self.key.clone(),
        };
        let (status, outcome) = match (self.runner)(&request) {
            Ok(output) if output.text.trim().is_empty() => (
                Status::Failed,
                Outcome::failed("subagent_empty", "the subagent returned no text"),
            ),
            Ok(output) => (
                Status::Succeeded,
                Outcome::succeeded(&output.text, &output.usage),
            ),
            Err((code, message)) => (Status::Failed, Outcome::failed(&code, &message)),
        };
        if finish(&self.db, id, status, &outcome).unwrap_or(false) {
            self.report(id, label, status);
        }
        true
    }

    /// Settle a row that outlived its deadline.
    ///
    /// The provider request already in flight is not aborted: a blocking call has
    /// no seam to interrupt. What ends is the record, and the child's own write
    /// then finds a settled row and does nothing.
    fn expire(&self, id: &str, label: &str) {
        let outcome = Outcome::failed(
            "subagent_timeout",
            &format!(
                "the subagent passed its {} second deadline, so it was recorded as failed",
                DEADLINE.as_secs()
            ),
        );
        if finish(&self.db, id, Status::Failed, &outcome).unwrap_or(false) {
            self.report(id, label, Status::Failed);
        }
    }

    /// Tell the parent's stream, when anybody is listening.
    fn report(&self, id: &str, label: &str, status: Status) {
        if let Some(notify) = &self.notify {
            notify(&Report {
                id,
                label,
                status: status.as_str(),
            });
        }
    }
}

/// The tool that reads the dispatch table back.
///
/// `dispatch_agent` returns an id and nothing else: a run that is still going
/// when the turn ends used to be unreachable, because the only way to learn its
/// result was to be the reply it landed on. This is the read side. It answers
/// from the `subagents` table, so a later turn - and a later daemon - sees the
/// same rows.
pub const RUNS_TOOL: &str = "subagent_runs";

/// How many rows [`RUNS_TOOL`] lists at most. Enough to see a fan-out from a
/// previous turn without pasting a table nobody will read.
pub const RUNS_LIMIT: usize = 20;

/// The tool spec for [`RUNS_TOOL`].
#[must_use]
pub fn runs_spec() -> ToolSpec {
    ToolSpec {
        name: RUNS_TOOL.to_owned(),
        description: "List the subagents this conversation dispatched, with their state, \
                      age and the last thing they did, or fetch one run's full result by id. \
                      Use it to collect the work of a dispatch from an earlier turn, or to \
                      check on a run that is still going. Reads the daemon's own table, so it \
                      survives a restart and works on a later turn."
            .to_owned(),
        parameters: serde_json::json!({
            "type": "object",
            "properties": {
                "id": {
                    "type": "string",
                    "description": "One run's id, as `dispatch_agent` returned it. Omit to \
                                    list this conversation's runs."
                },
                "all": {
                    "type": "boolean",
                    "description": "List settled runs too, not only the ones still working \
                                    or finished in the last half hour."
                }
            }
        }),
    }
}

/// The tool spec for `dispatch_agent`.
///
/// The description states the three things a model needs to decide whether to use
/// it: that it returns immediately, that the child has no tools, and that the caps
/// are real. A model that does not know a subagent is tool-less will hand it work
/// that needs a command.
#[must_use]
pub fn spec() -> ToolSpec {
    ToolSpec {
        name: TOOL.to_owned(),
        description: format!(
            "Hand one self-contained task to a subagent and return immediately with its id. \
             The subagent is a separate model turn with this turn's system prompt and persona, \
             its own token budget and its own timeout, running in the background while this \
             turn carries on. It can use the same tools this turn can - read and write files, \
             run commands, browse, search - so give it real work, not just a prompt to answer. \
             It cannot dispatch another subagent, and its calls run in this turn's workspace. \
             With agent set to a standing agent's name it carries that agent's brief and tool \
             allowance, and works inside its own scope. At most {MAX_RUNNING} run at once and \
             {MAX_PER_TURN} per turn; beyond that the call is refused and says why. The result \
             appears on the subagents control in the top bar."
        ),
        parameters: serde_json::json!({
            "type": "object",
            "properties": {
                "label": {
                    "type": "string",
                    "description": format!(
                        "A few words naming the task, for the top bar. At most \
                         {MAX_LABEL_CHARS} characters."
                    )
                },
                "prompt": {
                    "type": "string",
                    "description": "The whole task, written as if to the model itself. The \
                                    subagent cannot ask a follow-up question. Required unless \
                                    a standing agent's instructions already are the task."
                },
                "agent": {
                    "type": "string",
                    "description": "The name of a standing agent from the roster to use, which \
                                    brings its standing brief and tool allowance. Omit for a \
                                    plain tool-less subagent. An unknown or disabled name is \
                                    refused and lists the enabled agents."
                }
            },
            "required": ["label"]
        }),
    }
}

/// A label for a dispatch that did not send one: the prompt's first line, clipped.
#[must_use]
pub fn label_for(label: &str, prompt: &str) -> String {
    let given = label.trim();
    if !given.is_empty() {
        return clip(given.lines().next().unwrap_or(given), MAX_LABEL_CHARS);
    }
    let first = prompt.trim().lines().next().unwrap_or("subagent").trim();
    if first.is_empty() {
        return "subagent".to_owned();
    }
    clip(first, MAX_LABEL_CHARS)
}

/// Cut a string to `max` characters, saying so when it was cut.
///
/// Characters rather than bytes, so a multi-byte prompt is not split mid-codepoint
/// and a truncated label stays readable.
#[must_use]
pub fn clip(text: &str, max: usize) -> String {
    if text.chars().count() <= max {
        return text.to_owned();
    }
    let mut out: String = text.chars().take(max).collect();
    out.push_str(" ...");
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn db() -> Db {
        Db::open_in_memory().expect("in-memory database")
    }

    fn request<'a>(
        conversation: &'a str,
        turn: Option<&'a str>,
        label: &'a str,
        prompt: &'a str,
    ) -> Request<'a> {
        Request {
            conversation,
            parent_turn: turn,
            label,
            prompt,
            model: "stub/model",
            agent: None,
        }
    }

    /// A desk whose child turn is a closure, so the whole lifecycle runs with no
    /// network and no provider.
    fn desk(db: &Db, runner: Arc<Runner>) -> Desk {
        let config = TurnConfig {
            base_url: "http://127.0.0.1:1/v1".to_owned(),
            key_ref: core_runtime::provider::SecretRef::try_from("env:KALLISTI_TEST_KEY")
                .expect("a valid reference"),
            model: "stub/model".to_owned(),
            dialect: core_domain::ApiDialect::ChatCompletions,
            reasoning_split: false,
            direct: false,
            project: None,
            session_header: None,
        };
        Desk::new(
            db.clone(),
            config,
            Some("you are eris".to_owned()),
            std::env::temp_dir(),
            "main".to_owned(),
            Some("answer-row".to_owned()),
        )
        .with_runner(runner)
    }

    fn answered(text: &str) -> RunOutput {
        RunOutput {
            text: text.to_owned(),
            usage: core_domain::Usage::reconcile(
                core_domain::CacheReadReporting::NotReported,
                Some(11),
                None,
                Some(5),
            ),
        }
    }

    fn quiet_runner(text: &'static str) -> Arc<Runner> {
        Arc::new(move |_request: &RunRequest| Ok(answered(text)))
    }

    /// The migration, the version, and the columns the feature actually reads.
    #[test]
    fn migration_fourteen_creates_the_subagent_row() {
        let db = db();
        // This test owns the "the binary and the file agree" claim, so it compares
        // the three numbers to each other rather than to a literal: a later
        // migration must not make it fail for a reason it is not about.
        assert_eq!(
            db.schema_version().expect("version"),
            crate::db::SCHEMA_VERSION,
            "the file is migrated to the version the binary declares"
        );
        assert_eq!(
            db.applied_migration_count().expect("count"),
            crate::db::SCHEMA_VERSION,
            "one row per migration, up to and including the newest"
        );
        // 0030 is the migration this test is about; a later one must not fail it.
        assert!(db.schema_version().expect("version") >= 30);
        assert!(
            crate::db::TABLES.contains(&"subagents"),
            "the table is in the documented list"
        );
        let columns = db.column_names("subagents").expect("subagents");
        for expected in [
            "id",
            "parent_conversation",
            "parent_turn",
            "label",
            "prompt",
            "status",
            "result",
            "error_code",
            "model",
            "prompt_tokens",
            "completion_tokens",
            "created_at",
            "started_at",
            "finished_at",
        ] {
            assert!(
                columns.iter().any(|column| column == expected),
                "subagents is missing {expected}: {columns:?}"
            );
        }
        assert_eq!(db.row_count("subagents").expect("rows"), 0);
    }

    /// The status column is a closed set, so a settled row cannot claim a name the
    /// bar does not know.
    #[test]
    fn the_status_column_refuses_a_value_outside_the_set() {
        let db = db();
        let id = reserve(&db, &request("main", Some("t1"), "one", "do a thing")).expect("queued");
        let refused = db.with_conn(|conn| {
            conn.execute(
                "UPDATE subagents SET status = 'paused' WHERE id = ?1",
                params![id],
            )
        });
        assert!(
            refused.is_err(),
            "an unknown status is a constraint failure"
        );
    }

    #[test]
    fn a_dispatch_over_the_running_cap_is_refused_by_name() {
        let db = db();
        for index in 0..MAX_RUNNING {
            let turn = format!("turn-{index}");
            let id = reserve(&db, &request("main", Some(&turn), "one", "work")).expect("queued");
            assert!(mark_running(&db, &id).expect("claimed"));
        }
        assert_eq!(running_count(&db).expect("count"), MAX_RUNNING);

        let refused = reserve(&db, &request("main", Some("turn-late"), "one", "work"))
            .expect_err("the cap refuses the fifth");
        assert_eq!(refused.code(), "subagents_at_capacity");
        assert!(
            refused.reason().contains(&MAX_RUNNING.to_string()),
            "the refusal names the cap: {}",
            refused.reason()
        );
        assert_eq!(
            db.row_count("subagents").expect("rows"),
            MAX_RUNNING,
            "a refused dispatch writes no row"
        );
    }

    #[test]
    fn a_dispatch_over_the_per_turn_budget_is_refused_by_name() {
        let db = db();
        // Finished rows, so the running cap is not what stops the ninth.
        for _ in 0..MAX_PER_TURN {
            let id = reserve(&db, &request("main", Some("turn-a"), "one", "work")).expect("queued");
            let outcome = Outcome::failed("stub", "nothing to do");
            assert!(finish(&db, &id, Status::Failed, &outcome).expect("settled"));
        }
        assert_eq!(running_count(&db).expect("running"), 0);

        let refused = reserve(&db, &request("main", Some("turn-a"), "one", "work"))
            .expect_err("the budget refuses the ninth");
        assert_eq!(refused.code(), "turn_dispatch_budget_spent");
        assert!(
            refused.reason().contains(&MAX_PER_TURN.to_string()),
            "the refusal names the budget: {}",
            refused.reason()
        );

        // A different turn still has its own budget, which is what makes the cap
        // per turn rather than per conversation.
        assert!(
            reserve(&db, &request("main", Some("turn-b"), "one", "work")).is_ok(),
            "another turn dispatches normally"
        );
    }

    /// The lifecycle the brief asks for: queued, then running, then succeeded,
    /// with the stub proving the row was `running` while the child was executing.
    #[test]
    fn a_row_runs_from_queued_through_running_to_succeeded() {
        let db = db();
        let seen = Arc::new(std::sync::Mutex::new(Vec::new()));
        let observer = Arc::clone(&seen);
        let watched = db.clone();
        let runner: Arc<Runner> = Arc::new(move |run: &RunRequest| {
            let rows = bar(&watched, 10).expect("rows");
            observer
                .lock()
                .expect("observer")
                .push(rows.first().map(|row| row.status));
            assert_eq!(run.prompt, "summarise the incident");
            assert_eq!(run.system.as_deref(), Some("you are eris"));
            Ok(answered("the incident was a stale lease"))
        });

        let id = reserve(
            &db,
            &request(
                "main",
                Some("answer-row"),
                "summary",
                "summarise the incident",
            ),
        )
        .expect("queued");
        let queued = get(&db, &id).expect("read").expect("one row");
        assert_eq!(queued.status, Status::Queued);
        assert_eq!(queued.model, "stub/model");
        assert_eq!(queued.parent_conversation, "main");
        assert_eq!(queued.parent_turn.as_deref(), Some("answer-row"));
        assert!(queued.finished_at.is_none());

        let desk = desk(&db, runner);
        assert!(desk.execute(&id, "summary", "summarise the incident", None));

        assert_eq!(
            *seen.lock().expect("observer"),
            vec![Some(Status::Running)],
            "the row is running while the child executes"
        );
        let done = get(&db, &id).expect("read").expect("one row");
        assert_eq!(done.status, Status::Succeeded);
        assert_eq!(
            done.result.as_deref(),
            Some("the incident was a stale lease")
        );
        assert_eq!(done.error_code, None);
        assert_eq!(done.prompt_tokens, Some(11));
        assert_eq!(done.completion_tokens, Some(5));
        assert!(done.started_at.is_some(), "the start is stamped");
        assert!(done.finished_at.is_some(), "the finish is stamped");
    }

    #[test]
    fn a_failed_child_records_its_code_and_still_carries_the_reason() {
        let db = db();
        let runner: Arc<Runner> = Arc::new(|_run: &RunRequest| {
            Err(("auth".to_owned(), "the key was refused".to_owned()))
        });
        let desk = desk(&db, runner);
        let id = reserve(&db, &request("main", Some("t"), "one", "work")).expect("queued");
        assert!(desk.execute(&id, "one", "work", None));

        let row = get(&db, &id).expect("read").expect("one row");
        assert_eq!(row.status, Status::Failed);
        assert_eq!(row.error_code.as_deref(), Some("auth"));
        assert_eq!(row.result.as_deref(), Some("the key was refused"));
    }

    /// A settled row is settled: a child that returns after its watchdog already
    /// failed it writes nothing.
    #[test]
    fn a_late_write_does_not_overwrite_a_settled_row() {
        let db = db();
        let desk = desk(&db, quiet_runner("late"));
        let id = reserve(&db, &request("main", Some("t"), "one", "work")).expect("queued");
        let expired = Outcome::failed("subagent_timeout", "the deadline passed");
        assert!(finish(&db, &id, Status::Failed, &expired).expect("settled"));

        assert!(
            !desk.execute(&id, "one", "work", None),
            "a claimed-and-settled row is not run"
        );
        let row = get(&db, &id).expect("read").expect("one row");
        assert_eq!(row.status, Status::Failed);
        assert_eq!(row.error_code.as_deref(), Some("subagent_timeout"));
    }

    /// A dispatch writes its row before spawning, and the id is a row rather than
    /// a promise.
    #[test]
    fn a_dispatch_returns_a_row_it_already_wrote() {
        let db = db();
        let desk = desk(&db, quiet_runner("done"));
        let id = desk
            .dispatch("nightly report", "summarise yesterday")
            .expect("dispatched");
        let row = get(&db, &id).expect("read").expect("the row exists");
        assert_eq!(row.label, "nightly report");
        assert_eq!(row.prompt, "summarise yesterday");
        assert_eq!(row.parent_turn.as_deref(), Some("answer-row"));
        assert_eq!(desk.model(), "stub/model");
    }

    /// No label, no problem: the prompt's first line names the row.
    #[test]
    fn a_label_falls_back_to_the_first_line_of_the_prompt() {
        assert_eq!(
            label_for("", "summarise the report\nand more"),
            "summarise the report"
        );
        assert_eq!(label_for("   ", "   "), "subagent");
        let long = "x".repeat(MAX_LABEL_CHARS + 20);
        let clipped = label_for("", &long);
        assert!(clipped.ends_with(" ..."), "{clipped}");
        assert_eq!(clipped.chars().count(), MAX_LABEL_CHARS + 4);
    }

    /// A desk over a workspace of the caller's choosing.
    fn desk_in(db: &Db, workspace: PathBuf, runner: Arc<Runner>) -> Desk {
        let config = TurnConfig {
            base_url: "http://127.0.0.1:1/v1".to_owned(),
            key_ref: core_runtime::provider::SecretRef::try_from("env:KALLISTI_TEST_KEY")
                .expect("a valid reference"),
            model: "stub/model".to_owned(),
            dialect: core_domain::ApiDialect::ChatCompletions,
            reasoning_split: false,
            direct: false,
            project: None,
            session_header: None,
        };
        Desk::new(
            db.clone(),
            config,
            Some("you are eris".to_owned()),
            workspace,
            "main".to_owned(),
            Some("answer-row".to_owned()),
        )
        .with_runner(runner)
    }

    fn roster_draft(name: &str, scope: Option<&str>) -> crate::roster::Draft {
        crate::roster::Draft {
            name: name.to_owned(),
            role: "watches the web".to_owned(),
            instructions: "Report findings with citations.".to_owned(),
            tool_policy: crate::roster::ToolPolicy::ReadOnly,
            model_role: None,
            memory_scope: scope.map(str::to_owned),
        }
    }

    /// A standing agent's dispatch leads with its brief and names the row
    /// `agent: task`, so the bar shows who is doing the work.
    #[test]
    fn a_standing_agent_dispatch_merges_the_brief_and_names_the_label() {
        let db = db();
        crate::roster::create(&db, &roster_draft("Scout", None)).expect("roster row");
        let desk = desk(&db, quiet_runner("done"));

        let id = desk
            .dispatch_as("probe", "check the feeds", Some("scout"))
            .expect("dispatched");
        let row = get(&db, &id).expect("read").expect("the row exists");
        assert_eq!(row.label, "scout: probe");
        assert_eq!(
            row.prompt, "Report findings with citations.\n\ncheck the feeds",
            "the brief leads and the task follows"
        );

        let bare = desk
            .dispatch_as("probe", "", Some("scout"))
            .expect("dispatched");
        let row = get(&db, &bare).expect("read").expect("the row exists");
        assert_eq!(
            row.prompt, "Report findings with citations.",
            "with no task the brief alone is the prompt"
        );
    }

    /// A roster scope that resolves outside the workspace refuses the dispatch
    /// by name and writes no row: a standing agent is not a way to hand a child
    /// a new root.
    #[test]
    fn a_scope_that_escapes_the_workspace_is_refused_by_name() {
        let db = db();
        let workspace =
            std::env::temp_dir().join(format!("subagent-scope-{}", uuid::Uuid::now_v7()));
        std::fs::create_dir_all(&workspace).expect("workspace");
        crate::roster::create(&db, &roster_draft("scout", Some(".."))).expect("roster row");
        let desk = desk_in(&db, workspace, quiet_runner("done"));

        let refused = desk
            .dispatch_as("probe", "check the feeds", Some("scout"))
            .expect_err("the scope escapes the workspace");
        assert_eq!(refused.code(), "roster_scope_outside_workspace");
        assert_eq!(
            db.row_count("subagents").expect("rows"),
            0,
            "a refused dispatch writes no row"
        );
    }

    /// A standing agent's child runs with its allowance and rooted at its scope;
    /// the resolved context is the one the dispatch resolved, not a fresh read.
    #[test]
    fn a_standing_agents_child_gets_its_allowance_and_scope() {
        let db = db();
        let workspace =
            std::env::temp_dir().join(format!("subagent-scope-{}", uuid::Uuid::now_v7()));
        std::fs::create_dir_all(workspace.join("scout-notes")).expect("workspace");
        crate::roster::create(&db, &roster_draft("scout", Some("scout-notes")))
            .expect("roster row");

        let seen: Arc<std::sync::Mutex<Vec<RunRequest>>> =
            Arc::new(std::sync::Mutex::new(Vec::new()));
        let capture = Arc::clone(&seen);
        let runner: Arc<Runner> = Arc::new(move |run: &RunRequest| {
            capture.lock().expect("seen").push(run.clone());
            Ok(answered("done"))
        });
        let desk = desk_in(&db, workspace.clone(), runner);

        let resolved =
            crate::roster::resolve_for_dispatch(&db, "scout", &workspace).expect("resolved");
        let context = AgentContext {
            name: resolved.name.clone(),
            tool_policy: resolved.tool_policy,
            root: resolved.root.clone(),
        };
        let prompt = format!("{}\n\n{}", resolved.instructions, "check the feeds");
        let id = reserve(
            &db,
            &request("main", Some("answer-row"), "scout: probe", &prompt),
        )
        .expect("queued");
        assert!(desk.execute(&id, "scout: probe", &prompt, Some(context)));

        let captured = seen.lock().expect("seen").clone();
        let run = captured.first().expect("the child ran");
        let agent = run.agent.as_ref().expect("the child carried its agent");
        assert_eq!(agent.name, "scout");
        assert_eq!(agent.tool_policy, crate::roster::ToolPolicy::ReadOnly);
        assert_eq!(
            agent.root,
            std::fs::canonicalize(workspace.join("scout-notes")).expect("canonical"),
            "the child is rooted at its scope"
        );
        assert_eq!(
            run.prompt,
            "Report findings with citations.\n\ncheck the feeds"
        );
    }

    /// The whole point of the caps: an interrupted daemon must not leave the
    /// concurrency budget spent forever.
    #[test]
    fn boot_settles_what_a_previous_process_left_running() {
        let db = db();
        let id = reserve(&db, &request("main", Some("t"), "one", "work")).expect("queued");
        assert!(mark_running(&db, &id).expect("claimed"));
        assert_eq!(fail_orphaned(&db).expect("swept"), 1);
        let row = get(&db, &id).expect("read").expect("one row");
        assert_eq!(row.status, Status::Failed);
        assert_eq!(row.error_code.as_deref(), Some("interrupted"));
        assert_eq!(running_count(&db).expect("running"), 0);
    }

    /// A child can actually run a tool. The list is not the claim: this drives the
    /// sandbox a child is given, writes a file and reads it back, which is what
    /// "a subagent is not tool-less" has to mean.
    #[test]
    fn a_child_sandbox_runs_a_real_tool() {
        let db = db();
        let root = std::env::temp_dir().join(format!("child-tools-{}", std::process::id()));
        std::fs::create_dir_all(&root).expect("scratch");
        let sandbox = child_sandbox_with_desk(root.clone(), &db);

        let wrote = crate::tools::execute(
            "write_file",
            &serde_json::json!({"path": "note.txt", "content": "the child wrote this"}),
            &sandbox,
        );
        assert!(!wrote.is_error, "a child may write: {wrote:?}");

        let read = crate::tools::execute(
            "read_file",
            &serde_json::json!({"path": "note.txt"}),
            &sandbox,
        );
        assert!(!read.is_error, "a child may read: {read:?}");
        assert!(
            read.content.contains("the child wrote this"),
            "the child's own write came back: {read:?}"
        );

        // The desk travels with the sandbox, so a command that outlives the round
        // has somewhere to be recorded. Without it `run_command` refuses the
        // `background` flag and the `process` handle answers "this turn has none".
        assert!(
            sandbox.processes().is_some(),
            "a child is given the process desk its parent has"
        );

        let _ = std::fs::remove_dir_all(&root);
    }

    /// A run is reachable after the turn that dispatched it: the row is durable, so
    /// a later turn reads it from the table rather than from memory.
    #[test]
    fn a_dispatched_run_is_readable_from_a_later_turn() {
        let db = db();
        let desk = desk(&db, quiet_runner("the answer is 42"));
        // Reserved and run by hand: a test has no runtime to hand the background
        // task to, and what is under test is the row a later turn reads back.
        let id = reserve(&db, &request("main", Some("t"), "one", "work")).expect("queued");
        assert!(desk.execute(&id, "one", "work", None));
        let row = get(&db, &id).expect("read").expect("one row");
        assert_eq!(row.status, Status::Succeeded);

        let listed = for_conversation(&db, "main", false, RUNS_LIMIT).expect("listed");
        assert_eq!(listed.len(), 1, "the run is in the conversation's list");
        let item = run_item(&listed[0]);
        assert_eq!(item["id"], id.as_str());
        assert_eq!(item["status"], "succeeded");
        assert_eq!(item["result"], "the answer is 42");
        assert!(item["age"].as_str().is_some_and(|age| !age.is_empty()));

        // And by id, which is what a model holding the id from an earlier turn does.
        let one = get(&db, &id).expect("read").expect("one row");
        assert_eq!(run_item(&one)["label"], "one");

        // Another conversation's rows are not this one's.
        assert!(
            for_conversation(&db, "elsewhere", true, RUNS_LIMIT)
                .expect("listed")
                .is_empty(),
            "the list is scoped to the conversation that dispatched"
        );
    }

    /// A subagent gets the parent's tools, but never the dispatcher. Both the
    /// capability and the recursion guard are asserted: a child that could
    /// dispatch would be an unbounded tree of provider calls.
    #[test]
    fn a_child_turn_has_tools_but_cannot_dispatch() {
        let settings = child_settings();
        assert!(settings.tools, "a subagent may use tools");
        assert!(
            !settings.agents,
            "a subagent cannot dispatch another subagent"
        );
        assert!(settings.max_rounds > 1, "a tool-using child needs rounds");

        let workspace = std::env::temp_dir();
        let child = child_sandbox(workspace);
        let names: Vec<String> = crate::tools::specs_offering(child.mode(), settings.agents)
            .into_iter()
            .map(|spec| spec.name)
            .collect();
        assert!(
            names.contains(&"run_command".to_owned()),
            "a child may run a command: {names:?}"
        );
        assert!(
            names.contains(&"read_file".to_owned()),
            "a child may read a file: {names:?}"
        );
        assert!(
            !names.contains(&TOOL.to_owned()),
            "a child is never offered dispatching: {names:?}"
        );

        // The parent is told what the child can do, so it hands over real work.
        let spec = spec();
        assert_eq!(spec.name, TOOL);
        assert!(
            spec.description.contains("same tools"),
            "the spec states that a subagent has tools: {}",
            spec.description
        );
        assert!(
            spec.description
                .contains("cannot dispatch another subagent"),
            "no recursion is stated: {}",
            spec.description
        );
        let required = spec
            .parameters
            .get("required")
            .and_then(serde_json::Value::as_array)
            .expect("required parameters");
        // Only label is required: a standing agent's instructions may already
        // be the task, so a prompt is optional whenever an agent is named.
        assert_eq!(required.len(), 1, "just label: {}", spec.parameters);
    }

    #[test]
    fn a_stored_false_is_the_only_way_dispatching_is_off() {
        assert!(enabled(None), "default on");
        assert!(enabled(Some("true")));
        assert!(enabled(Some("")));
        assert!(!enabled(Some("false")));
        assert!(!enabled(Some(" false ")), "a padded value still reads");
    }

    #[test]
    fn elapsed_reads_as_seconds_then_minutes() {
        assert_eq!(elapsed_label(0), "0s");
        assert_eq!(elapsed_label(59), "59s");
        assert_eq!(elapsed_label(60), "1m 00s");
        assert_eq!(elapsed_label(-5), "0s");
        assert_eq!(elapsed_label(4925), "82m 05s");
    }

    /// A child turn may not touch the curated tier. A delegated child has no
    /// operator watching it and its prompt is model-written, so a note it kept
    /// would land in the operator's own files with no one able to attribute it.
    #[test]
    fn a_child_turn_cannot_reach_the_memory_files() {
        let sandbox = child_sandbox(std::path::PathBuf::from("."));
        assert!(
            sandbox.memory().is_none(),
            "a child sandbox must not carry the curated files"
        );
        let refused = crate::tools::execute(
            "memory_manage",
            &serde_json::json!({
                "target": "memory",
                "action": "add",
                "text": "a child turn wrote this",
            }),
            &sandbox,
        );
        assert!(refused.is_error, "{}", refused.content);
        assert!(
            refused
                .content
                .contains("the memory files are not available to this turn"),
            "{}",
            refused.content
        );
    }
}
