//! SQLite state: one file, WAL, embedded migrations.
//!
//! `~/.local/share/kallisti/eris.db` is the whole durable state of the daemon:
//! the setup state that `/healthz` reports, plus the tables the later phases fill
//! in. P5 shipped 0001; P6 adds 0002 with `auth_tokens`; P7 adds 0003 with
//! `admin_sessions`; P8 adds 0004, the turn columns on `jobs` and the idempotency
//! index. Each connection is opened with three pragmas that are not optional:
//!
//! - `journal_mode=WAL`, so a reader never blocks the single writer;
//! - `foreign_keys=ON`, because SQLite defaults it off per connection and the
//!   cascade from `jobs` to `job_events` is only real if it is on;
//! - `busy_timeout`, so a concurrent writer waits instead of returning
//!   `SQLITE_BUSY`.
//!
//! `synchronous=NORMAL` follows ADR 0002, which held that FULL was "wrong if this
//! ever becomes a high write-rate server". A daemon that writes a frame per event,
//! on a disk shared with other work, is that server: with FULL the daemon went
//! away without dying, because every commit held the WAL write lock while it
//! waited for a saturated disk. A power cut can lose the last commits and cannot
//! corrupt anything; the turn's own fsynced event log is unaffected.
//!
//! Migrations are an ordered list, each applied inside one transaction, guarded
//! by the highest version recorded in `schema_migrations`. Running the binary
//! twice therefore applies nothing the second time and inserts no duplicate row.
//! The DDL itself is also written `IF NOT EXISTS` with `INSERT OR IGNORE` seeds,
//! so even a hand-run of 0001 is safe.

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use rusqlite::Connection;

/// Highest schema version this binary understands.
pub const SCHEMA_VERSION: i64 = 45;

/// How long a blocked writer waits before SQLite returns `SQLITE_BUSY`.
/// How long a writer waits for the write lock before giving up.
///
/// The wait is what a second writer does while the first one is still in its
/// commit - and a commit fsyncs, so on a busy disk that wait is measured in
/// seconds, not milliseconds. Five seconds was short enough to fail a write that
/// would have succeeded a moment later, and the daemon used to wait for as long
/// as it took because everything shared one connection. Thirty seconds is longer
/// than any commit has been observed to take, and bounded, so a lock that is
/// never released fails instead of hanging the daemon.
pub const BUSY_TIMEOUT: Duration = Duration::from_secs(30);

/// The tables the migrations create. `schema_migrations` is created by the
/// runner, not by a migration. 0001 creates the first nine; 0002 adds
/// `auth_tokens`; 0003 adds `admin_sessions`; 0004 adds columns to `jobs` and no
/// table at all; 0005 adds `chat_messages`; 0008 adds `chat_attachments`; 0009
/// adds `approvals`; 0013 adds `projects`; 0014 adds `subagents`; 0015 adds the
/// opt-in `admin` flag to `pairing_codes` and no table at all; 0017 adds
/// `schedules` and `schedule_runs`; 0020 adds a column to `chat_conversations`
/// and no table at all; 0024 adds the three learning tables; 0029 adds the four
/// memory-tier tables. 0030 adds the standing roster. 0031 adds the webhook
/// triggers and the fires they record. 0043 adds the two talk tables.
pub const TABLES: [&str; 40] = [
    "admin_credential",
    "admin_sessions",
    "app_state",
    "approvals",
    "audit_log",
    "auth_tokens",
    "chat_attachments",
    "chat_conversations",
    "chat_messages",
    "curator_runs",
    "devices",
    "job_events",
    "jobs",
    "learning_runs",
    "mem_entries",
    "mem_intents",
    "mem_intents_fires",
    "mem_sweeps",
    "pairing_codes",
    "projects",
    "roster",
    "schedule_runs",
    "workboard_items",
    "schedules",
    "sessions",
    "settings",
    "skill_usage",
    "steward_duties",
    "steward_field_notes",
    "subagents",
    "trigger_fires",
    "triggers",
    // WP-17 (0041): the room surface - who exists to talk in a room, and who is in
    // one. These were created by the migration and left out of this list, so the
    // schema audit reported them as tables nobody declared.
    "bot_profiles",
    "rooms",
    "room_members",
    // 0043/0044: the delivery path a room message takes, and where it ended up.
    "comms_outbox",
    "delivery_journal",
    // 0045: what a path is allowed to touch.
    "sensitivity_map",
    // 0043: the spoken conversation - one row per session, one per turn.
    "talk_sessions",
    "talk_turns",
];

/// One forward migration. Never edited once released; add a new version.
struct Migration {
    version: i64,
    name: &'static str,
    sql: &'static str,
}

/// The migration list. Append only.
const MIGRATIONS: &[Migration] = &[
    Migration {
        version: 1,
        name: "0001_initial",
        sql: MIGRATION_0001,
    },
    Migration {
        version: 2,
        name: "0002_auth_tokens",
        sql: MIGRATION_0002,
    },
    Migration {
        version: 3,
        name: "0003_admin_sessions",
        sql: MIGRATION_0003,
    },
    Migration {
        version: 4,
        name: "0004_turn_columns",
        sql: MIGRATION_0004,
    },
    Migration {
        version: 5,
        name: "0005_chat_messages",
        sql: MIGRATION_0005,
    },
    Migration {
        version: 6,
        name: "0006_chat_accounting",
        sql: MIGRATION_0006,
    },
    Migration {
        version: 7,
        name: "0007_chat_conversations",
        sql: MIGRATION_0007,
    },
    Migration {
        version: 8,
        name: "0008_chat_attachments",
        sql: MIGRATION_0008,
    },
    Migration {
        version: 9,
        name: "0009_approvals",
        sql: MIGRATION_0009,
    },
    Migration {
        version: 10,
        name: "0010_chat_reasoning",
        sql: MIGRATION_0010,
    },
    Migration {
        version: 11,
        name: "0011_chat_tools",
        sql: MIGRATION_0011,
    },
    Migration {
        version: 12,
        name: "0012_approval_advice",
        sql: MIGRATION_0012,
    },
    Migration {
        version: 13,
        name: "0013_projects",
        sql: MIGRATION_0013,
    },
    Migration {
        version: 14,
        name: "0014_subagents",
        sql: MIGRATION_0014,
    },
    Migration {
        version: 15,
        name: "0015_pairing_admin",
        sql: MIGRATION_0015,
    },
    Migration {
        version: 16,
        name: "0016_turn_footer",
        sql: MIGRATION_0016,
    },
    Migration {
        version: 17,
        name: "0017_schedules",
        sql: MIGRATION_0017,
    },
    Migration {
        version: 18,
        name: "0018_context_tokens",
        sql: MIGRATION_0018,
    },
    Migration {
        version: 19,
        name: "0019_chat_message_identity",
        sql: MIGRATION_0019,
    },
    Migration {
        version: 20,
        name: "0020_conversation_model",
        sql: MIGRATION_0020,
    },
    Migration {
        version: 21,
        name: "0021_context_compression",
        sql: MIGRATION_0021,
    },
    Migration {
        version: 22,
        name: "0022_answer_capped",
        sql: MIGRATION_0022,
    },
    Migration {
        version: 23,
        name: "0023_wrapped_up",
        sql: MIGRATION_0023,
    },
    Migration {
        version: 24,
        name: "0024_learning_loop",
        sql: MIGRATION_0024,
    },
    Migration {
        version: 25,
        name: "0025_transcript_search",
        sql: MIGRATION_0025,
    },
    Migration {
        version: 26,
        name: "0026_schedule_delivery",
        sql: MIGRATION_0026,
    },
    Migration {
        version: 27,
        name: "0027_cost_index",
        sql: MIGRATION_0027,
    },
    Migration {
        version: 28,
        name: "0028_turn_chain",
        sql: MIGRATION_0028,
    },
    Migration {
        version: 29,
        name: "0029_memory_tiers",
        sql: MIGRATION_0029,
    },
    Migration {
        version: 30,
        name: "0030_roster",
        sql: MIGRATION_0030,
    },
    Migration {
        version: 31,
        name: "0031_triggers",
        sql: MIGRATION_0031,
    },
    Migration {
        version: 32,
        name: "0032_skill_archiving",
        sql: MIGRATION_0032,
    },
    Migration {
        version: 33,
        name: "0033_workboard",
        sql: MIGRATION_0033,
    },
    Migration {
        version: 34,
        name: "0034_steward",
        sql: MIGRATION_0034,
    },
    Migration {
        version: 35,
        name: "0035_steward_watch_rounds",
        sql: MIGRATION_0035,
    },
    Migration {
        version: 36,
        name: "0036_turn_ack",
        sql: MIGRATION_0036,
    },
    Migration {
        version: 37,
        name: "0037_token_minted_for",
        sql: MIGRATION_0037,
    },
    Migration {
        version: 38,
        name: "0038_sensitivity_map",
        sql: MIGRATION_0038,
    },
    Migration {
        version: 39,
        name: "0039_delivery_journal",
        sql: MIGRATION_0039,
    },
    Migration {
        version: 40,
        name: "0040_comms_outbox",
        sql: MIGRATION_0040,
    },
    Migration {
        version: 41,
        name: "0041_bots_and_rooms",
        sql: MIGRATION_0041,
    },
    Migration {
        version: 42,
        name: "0042_room_conversation",
        sql: MIGRATION_0042,
    },
    Migration {
        version: 43,
        name: "0043_talk_sessions",
        sql: MIGRATION_0043,
    },
    Migration {
        version: 44,
        name: "0044_job_source",
        sql: MIGRATION_0044,
    },
    Migration {
        version: 45,
        name: "0045_goal_per_conversation",
        sql: MIGRATION_0045,
    },
];

/// Migration 0001: the whole P5 schema in one transaction.
///
/// Rules baked into the columns rather than into a later layer:
/// `admin_credential` has a hash and no plaintext column anywhere;
/// `pairing_codes.code_hash` is a verifier, not a code; `jobs.status` is a
/// closed set; `job_events` is monotonic per job by `UNIQUE (job_id, seq)`.
const MIGRATION_0001: &str = r"
CREATE TABLE IF NOT EXISTS app_state (
    id          INTEGER PRIMARY KEY CHECK (id = 1),
    setup_state TEXT    NOT NULL DEFAULT 'setup'
                CHECK (setup_state IN ('setup', 'ready')),
    updated_at  TEXT    NOT NULL DEFAULT (strftime('%Y-%m-%dT%H:%M:%fZ', 'now'))
);

INSERT OR IGNORE INTO app_state (id, setup_state) VALUES (1, 'setup');

CREATE TABLE IF NOT EXISTS admin_credential (
    id            INTEGER PRIMARY KEY CHECK (id = 1),
    password_hash TEXT    NOT NULL,
    algorithm     TEXT    NOT NULL DEFAULT 'argon2id',
    created_at    TEXT    NOT NULL DEFAULT (strftime('%Y-%m-%dT%H:%M:%fZ', 'now')),
    updated_at    TEXT    NOT NULL DEFAULT (strftime('%Y-%m-%dT%H:%M:%fZ', 'now'))
);

CREATE TABLE IF NOT EXISTS devices (
    id           TEXT PRIMARY KEY NOT NULL,
    name         TEXT NOT NULL,
    platform     TEXT NOT NULL,
    public_key   TEXT,
    paired_at    TEXT,
    last_seen_at TEXT,
    revoked_at   TEXT,
    created_at   TEXT NOT NULL DEFAULT (strftime('%Y-%m-%dT%H:%M:%fZ', 'now'))
);

CREATE TABLE IF NOT EXISTS sessions (
    id           TEXT PRIMARY KEY NOT NULL,
    device_id    TEXT REFERENCES devices (id) ON DELETE SET NULL,
    user_agent   TEXT,
    created_at   TEXT NOT NULL DEFAULT (strftime('%Y-%m-%dT%H:%M:%fZ', 'now')),
    last_seen_at TEXT,
    expires_at   TEXT NOT NULL,
    revoked_at   TEXT
);

CREATE INDEX IF NOT EXISTS idx_sessions_device_id ON sessions (device_id);

CREATE TABLE IF NOT EXISTS pairing_codes (
    id          TEXT PRIMARY KEY NOT NULL,
    code_hash   TEXT NOT NULL,
    device_id   TEXT REFERENCES devices (id) ON DELETE CASCADE,
    created_at  TEXT NOT NULL DEFAULT (strftime('%Y-%m-%dT%H:%M:%fZ', 'now')),
    expires_at  TEXT NOT NULL,
    consumed_at TEXT,
    attempts    INTEGER NOT NULL DEFAULT 0 CHECK (attempts >= 0)
);

CREATE INDEX IF NOT EXISTS idx_pairing_codes_expires_at ON pairing_codes (expires_at);

CREATE TABLE IF NOT EXISTS jobs (
    id            TEXT PRIMARY KEY NOT NULL,
    kind          TEXT NOT NULL,
    status        TEXT NOT NULL DEFAULT 'queued'
                  CHECK (status IN ('queued', 'running', 'succeeded', 'failed', 'cancelled')),
    attempts      INTEGER NOT NULL DEFAULT 0 CHECK (attempts >= 0),
    error_code    TEXT,
    error_message TEXT,
    created_at    TEXT NOT NULL DEFAULT (strftime('%Y-%m-%dT%H:%M:%fZ', 'now')),
    updated_at    TEXT NOT NULL DEFAULT (strftime('%Y-%m-%dT%H:%M:%fZ', 'now')),
    started_at    TEXT,
    finished_at   TEXT
);

CREATE INDEX IF NOT EXISTS idx_jobs_status ON jobs (status);

CREATE TABLE IF NOT EXISTS job_events (
    id          INTEGER PRIMARY KEY AUTOINCREMENT,
    job_id      TEXT    NOT NULL REFERENCES jobs (id) ON DELETE CASCADE,
    seq         INTEGER NOT NULL CHECK (seq >= 1),
    kind        TEXT    NOT NULL,
    payload     TEXT,
    occurred_at TEXT    NOT NULL DEFAULT (strftime('%Y-%m-%dT%H:%M:%fZ', 'now')),
    UNIQUE (job_id, seq)
);

CREATE INDEX IF NOT EXISTS idx_job_events_job_id_seq ON job_events (job_id, seq);

CREATE TABLE IF NOT EXISTS settings (
    key        TEXT PRIMARY KEY NOT NULL,
    value      TEXT NOT NULL,
    created_at TEXT NOT NULL DEFAULT (strftime('%Y-%m-%dT%H:%M:%fZ', 'now')),
    updated_at TEXT NOT NULL DEFAULT (strftime('%Y-%m-%dT%H:%M:%fZ', 'now'))
);

CREATE TABLE IF NOT EXISTS audit_log (
    id          INTEGER PRIMARY KEY AUTOINCREMENT,
    occurred_at TEXT NOT NULL DEFAULT (strftime('%Y-%m-%dT%H:%M:%fZ', 'now')),
    actor       TEXT NOT NULL,
    action      TEXT NOT NULL,
    detail      TEXT
);

CREATE INDEX IF NOT EXISTS idx_audit_log_occurred_at ON audit_log (occurred_at);
";

/// Migration 0002: the P6 auth token table.
///
/// A row is one minted token: an Argon2id PHC verifier, the device it belongs to,
/// its kind, the scope set, and the three timestamps that decide whether it still
/// verifies. There is no column for the value itself, and no column that could
/// hold a reversible encoding of it. Both indexes exist for the two reads the
/// verifier path makes: all rows of a device, and the expiry sweep.
///
/// Every statement is `IF NOT EXISTS`, so a hand-run of this file is safe.
const MIGRATION_0002: &str = r"
CREATE TABLE IF NOT EXISTS auth_tokens (
    id         TEXT PRIMARY KEY NOT NULL,
    device_id  TEXT NOT NULL REFERENCES devices (id) ON DELETE CASCADE,
    kind       TEXT NOT NULL CHECK (kind IN ('access', 'refresh')),
    token_hash TEXT NOT NULL,
    scope      TEXT NOT NULL,
    created_at TEXT NOT NULL DEFAULT (strftime('%Y-%m-%dT%H:%M:%fZ', 'now')),
    expires_at TEXT NOT NULL,
    rotated_at TEXT,
    revoked_at TEXT
);

CREATE INDEX IF NOT EXISTS idx_auth_tokens_device_kind ON auth_tokens (device_id, kind);
CREATE INDEX IF NOT EXISTS idx_auth_tokens_expires_at ON auth_tokens (expires_at);
";

/// Migration 0003: the admin browser session, for the onboarding wizard and the
/// dashboard.
///
/// The cookie the browser holds is `<row id>.<secret>`. The row keeps an
/// Argon2id verifier of the secret and never the secret itself, so a copy of
/// `eris.db` cannot be replayed as a logged-in session. The id is a lookup key,
/// not a credential: a rotate or a revoke retires the row and the cookie dies
/// immediately because verification re-reads it on every request.
const MIGRATION_0003: &str = r"
CREATE TABLE IF NOT EXISTS admin_sessions (
    id         TEXT PRIMARY KEY NOT NULL,
    token_hash TEXT NOT NULL,
    created_at TEXT NOT NULL DEFAULT (strftime('%Y-%m-%dT%H:%M:%fZ', 'now')),
    expires_at TEXT NOT NULL,
    revoked_at TEXT
);

CREATE INDEX IF NOT EXISTS idx_admin_sessions_expires_at ON admin_sessions (expires_at);
";

/// Migration 0004: the turn columns `jobs` needs to be a device job.
///
/// Six columns, no new table:
///
/// - `device_id` and `session_id` say whose job it is; both are `ON DELETE SET
///   NULL`, so a revoked device or a pruned session does not take the job history
///   with it;
/// - `idempotency_key` is the client's `Idempotency-Key` header, verbatim;
/// - `request_text` is the prompt, kept so a claim after a restart still has
///   something to send: the device surface is the first caller that needs a job
///   to outlive the request that created it;
/// - `claimed_at` and `lease_expires_at` are the worker lease. An atomic
///   `UPDATE ... WHERE status = 'queued'` stamps both, so two workers cannot run
///   the same job.
///
/// The unique partial index is the idempotency guarantee in the only place it can
/// be trusted - the database - and it is partial because a job with no key must
/// not collide with another job with no key.
///
/// Unlike 0001-0003 this migration is not hand-runnable twice: SQLite has no
/// `ALTER TABLE ... ADD COLUMN IF NOT EXISTS`. The `schema_migrations` row the
/// runner writes is the guard, which is why the version row is inserted in the
/// same transaction as the DDL.
const MIGRATION_0004: &str = r"
ALTER TABLE jobs ADD COLUMN device_id TEXT REFERENCES devices (id) ON DELETE SET NULL;
ALTER TABLE jobs ADD COLUMN session_id TEXT REFERENCES sessions (id) ON DELETE SET NULL;
ALTER TABLE jobs ADD COLUMN idempotency_key TEXT;
ALTER TABLE jobs ADD COLUMN request_text TEXT;
ALTER TABLE jobs ADD COLUMN claimed_at TEXT;
ALTER TABLE jobs ADD COLUMN lease_expires_at TEXT;

CREATE UNIQUE INDEX IF NOT EXISTS idx_jobs_device_idempotency
    ON jobs (device_id, idempotency_key)
    WHERE idempotency_key IS NOT NULL;
";

/// Migration 0005: the browser chat transcript.
///
/// One row is one message in one conversation. The pair is deliberate: the body
/// is the operator's own words and the model's reply, so the row is the system of
/// record for what was said, and the conversation id is what lets a second
/// surface (a thread list, a shared chat) exist later without a rewrite.
///
/// `state` is a closed set for the same reason `jobs.status` is: a message is
/// either settled, still arriving, or refused, and a fourth value would be a bug
/// rather than a feature. `usage_json` keeps the provider's own token accounting
/// beside the reply it belongs to, and it is nullable because a refused turn has
/// no usage to report.
const MIGRATION_0005: &str = r"
CREATE TABLE IF NOT EXISTS chat_messages (
    id              TEXT PRIMARY KEY NOT NULL,
    conversation_id TEXT NOT NULL,
    role            TEXT NOT NULL CHECK (role IN ('user', 'assistant')),
    body            TEXT NOT NULL DEFAULT '',
    state           TEXT NOT NULL DEFAULT 'complete'
                    CHECK (state IN ('complete', 'streaming', 'failed')),
    error_code      TEXT,
    usage_json      TEXT,
    created_at      TEXT NOT NULL DEFAULT (strftime('%Y-%m-%dT%H:%M:%fZ', 'now'))
);

CREATE INDEX IF NOT EXISTS idx_chat_messages_conversation
    ON chat_messages (conversation_id, created_at);
";

/// Migration 0006: what a turn cost, on the row that was already there.
///
/// Six columns, no new table. `model` is the id that actually answered, which is
/// not always the default: the composer can pick one per turn. The three token
/// columns are the numbers the provider reported, kept beside `usage_json` (the
/// raw record) so a page can sum a transcript without parsing JSON per row.
/// `context_window` is the window the probe declared for that model, frozen onto
/// the row: a later probe against a different gateway must not retroactively
/// change what an old answer's percentage meant. `duration_ms` is wall time from
/// first byte to last, which is the only way to show tokens per second honestly.
const MIGRATION_0006: &str = r"
ALTER TABLE chat_messages ADD COLUMN model TEXT;
ALTER TABLE chat_messages ADD COLUMN prompt_tokens INTEGER;
ALTER TABLE chat_messages ADD COLUMN completion_tokens INTEGER;
ALTER TABLE chat_messages ADD COLUMN cached_tokens INTEGER;
ALTER TABLE chat_messages ADD COLUMN context_window INTEGER;
ALTER TABLE chat_messages ADD COLUMN duration_ms INTEGER;

CREATE INDEX IF NOT EXISTS idx_chat_messages_model ON chat_messages (model);
";

/// Migration 0007: conversations, so the rail has something to list.
///
/// 1.0.1-1.0.3 kept one transcript keyed by a constant. A session list needs real
/// rows: a title, and an `updated_at` the rail can sort by. The seed statement
/// backfills a row for every conversation the transcript already mentions, so an
/// upgrade does not lose the chat that was in progress.
const MIGRATION_0007: &str = r"
CREATE TABLE IF NOT EXISTS chat_conversations (
    id         TEXT PRIMARY KEY NOT NULL,
    title      TEXT NOT NULL DEFAULT 'New chat',
    created_at TEXT NOT NULL DEFAULT (strftime('%Y-%m-%dT%H:%M:%fZ', 'now')),
    updated_at TEXT NOT NULL DEFAULT (strftime('%Y-%m-%dT%H:%M:%fZ', 'now'))
);

CREATE INDEX IF NOT EXISTS idx_chat_conversations_updated_at
    ON chat_conversations (updated_at);

INSERT OR IGNORE INTO chat_conversations (id, title, created_at, updated_at)
    SELECT conversation_id, 'Earlier chat', MIN(created_at), MAX(created_at)
      FROM chat_messages
     GROUP BY conversation_id;
";

/// Migration 0008: files a message carries.
///
/// The bytes live in the workspace, not in the database: a row records where the
/// file is, what it was called when it arrived, and how big it was. `message_id`
/// is filled once the message it belonged to is written, so an upload that
/// arrives before its message is still traceable.
const MIGRATION_0008: &str = r"
CREATE TABLE IF NOT EXISTS chat_attachments (
    id              TEXT PRIMARY KEY NOT NULL,
    conversation_id TEXT NOT NULL,
    message_id      TEXT,
    name            TEXT NOT NULL,
    path            TEXT NOT NULL,
    size            INTEGER NOT NULL DEFAULT 0,
    media_type      TEXT,
    created_at      TEXT NOT NULL DEFAULT (strftime('%Y-%m-%dT%H:%M:%fZ', 'now'))
);

CREATE INDEX IF NOT EXISTS idx_chat_attachments_conversation
    ON chat_attachments (conversation_id, created_at);
";

/// Migration 0009: the approvals queue.
///
/// A row here is a write the model asked for and the operator has not answered.
/// It exists so `approval_policy = ask` is a boundary instead of a sentence: the
/// turn parks the call, says so to the model, and nothing touches the filesystem
/// until a decision is recorded.
///
/// `status` is a closed set, and a decision is one-way: the update that settles a
/// row also requires it to still be `pending`, so two operators racing cannot both
/// approve and deny the same call.
///
/// `arguments` holds what the model asked to do. It is operator data, not a
/// system secret: the same bytes would otherwise have been written to a file.
const MIGRATION_0009: &str = r"
CREATE TABLE IF NOT EXISTS approvals (
    id           TEXT PRIMARY KEY NOT NULL,
    conversation TEXT NOT NULL,
    tool         TEXT NOT NULL,
    arguments    TEXT NOT NULL,
    status       TEXT NOT NULL DEFAULT 'pending'
                 CHECK (status IN ('pending', 'approved', 'denied', 'expired')),
    created_at   TEXT NOT NULL DEFAULT (strftime('%Y-%m-%dT%H:%M:%fZ', 'now')),
    decided_at   TEXT,
    decided_by   TEXT
);

CREATE INDEX IF NOT EXISTS idx_approvals_status
    ON approvals (status, created_at);
";

/// Migration 0010: the model's own reasoning, kept beside the answer.
///
/// Some providers stream a separate reasoning stream that is not the reply. It is
/// stored so the UI can show it in a collapsed bubble and so a transcript stays
/// honest about how an answer was reached - but it is never part of `body`, never
/// counted as the answer, and never sent back into a later prompt.
///
/// Nullable on purpose: most providers send none, and a turn with none is normal
/// rather than an empty string pretending to be reasoning.
const MIGRATION_0010: &str = r"
ALTER TABLE chat_messages ADD COLUMN reasoning TEXT;
";

/// Migration 0011: what a turn did, beside what it said.
///
/// One JSON array of `{name, arguments, output, is_error}` records, in the order
/// the calls ran. Kept out of `body` for the same reason reasoning is: the answer
/// is what the operator asked for, and the command output is evidence for how it
/// was reached. Null when a turn called nothing, which is most turns.
const MIGRATION_0011: &str = r"
ALTER TABLE chat_messages ADD COLUMN tools TEXT;
";

/// Migration 0012: what the approval role thought of a parked call.
///
/// A recommendation, not a decision. The row still needs a human: the column
/// exists so the person deciding has the model's reading in front of them, which
/// is the whole point of the role. Nothing in the daemon reads this to decide
/// anything.
const MIGRATION_0012: &str = r"
ALTER TABLE approvals ADD COLUMN advice TEXT;
";

/// Migration 0013: named projects, so a conversation can be grouped.
///
/// A project is a name and nothing else: the grouping lives on the conversation,
/// in `chat_conversations.project_id`, because a conversation is in at most one
/// project and a join table would only make that uniqueness something a caller
/// has to remember. `NULL` is the honest default for every conversation that
/// existed before this migration, and for one the operator never filed.
///
/// `name` is `UNIQUE` in the database rather than only in the form handler: two
/// projects with one name would make the rail's headings ambiguous, and the
/// constraint is the only place a concurrent second create can be refused.
///
/// Like 0004 this migration is not hand-runnable twice, because SQLite has no
/// `ADD COLUMN IF NOT EXISTS`; the `schema_migrations` row the runner writes in
/// the same transaction is the guard.
const MIGRATION_0013: &str = r"
CREATE TABLE IF NOT EXISTS projects (
    id         TEXT PRIMARY KEY NOT NULL,
    name       TEXT NOT NULL UNIQUE,
    created_at TEXT NOT NULL DEFAULT (strftime('%Y-%m-%dT%H:%M:%fZ', 'now'))
);

ALTER TABLE chat_conversations ADD COLUMN project_id TEXT;

CREATE INDEX IF NOT EXISTS idx_chat_conversations_project
    ON chat_conversations (project_id);
";

/// Migration 0014: dispatched work, one row per subagent.
///
/// A row is the whole life of one handoff: what the model asked for, which
/// conversation and which answer it belongs to, what it cost, and how it ended.
/// The table is the record rather than a cache of one, so a row that finished
/// while nobody was looking is still readable afterwards.
///
/// Three columns carry rules rather than prose:
///
/// - `status` is a closed set, and the terminal transitions are conditional in
///   the queries, so a row cannot be resurrected by a late write. A watcher that
///   times a child out settles the row; the child's own write then finds nothing
///   to update and does nothing.
/// - `parent_turn` is the parent's answer row id, which is what the per-turn
///   dispatch budget counts. It is nullable because a turn may have no row yet,
///   and because the device surface has no browser answer to point at.
/// - the three token columns are nullable: a provider that reports no usage
///   leaves them null rather than recording a zero it did not measure.
///
/// There is no foreign key to `chat_conversations`, for the same reason
/// `chat_messages` has none: this is an audit record, and deleting a
/// conversation must not silently delete the evidence that work ran under it.
const MIGRATION_0014: &str = r"
CREATE TABLE IF NOT EXISTS subagents (
    id                  TEXT PRIMARY KEY NOT NULL,
    parent_conversation TEXT NOT NULL,
    parent_turn         TEXT,
    label               TEXT NOT NULL,
    prompt              TEXT NOT NULL,
    status              TEXT NOT NULL DEFAULT 'queued'
                        CHECK (status IN ('queued', 'running', 'succeeded', 'failed', 'cancelled')),
    result              TEXT,
    error_code          TEXT,
    model               TEXT NOT NULL,
    prompt_tokens       INTEGER,
    completion_tokens   INTEGER,
    cached_tokens       INTEGER,
    created_at          TEXT NOT NULL DEFAULT (strftime('%Y-%m-%dT%H:%M:%fZ', 'now')),
    started_at          TEXT,
    finished_at         TEXT
);

CREATE INDEX IF NOT EXISTS idx_subagents_status ON subagents (status);
CREATE INDEX IF NOT EXISTS idx_subagents_parent_turn ON subagents (parent_turn);
CREATE INDEX IF NOT EXISTS idx_subagents_created_at ON subagents (created_at);
";

/// Migration 0015: the pairing code remembers whether the operator asked for
/// administration to travel with it.
///
/// The decision belongs to the code, not to the device, because it is made once,
/// by a person, at the moment the code is minted. `0` is the default, so every
/// row written before this migration is an ordinary code and keeps behaving as
/// one: nothing is retroactively granted. The `CHECK` keeps the column a closed
/// two-value set rather than a flag that can hold anything.
const MIGRATION_0015: &str = r"
ALTER TABLE pairing_codes ADD COLUMN admin INTEGER NOT NULL DEFAULT 0
    CHECK (admin IN (0, 1));
";

/// Migration 0016: the rest of what a turn's footer reports.
///
/// `rounds` is how many tool rounds the turn ran; `quota_json` is the gateway's
/// limit state for the model that answered, read once at settle so a reloaded
/// transcript shows what the operator saw. Both nullable: an older row and a
/// turn with the quota line switched off carry neither.
const MIGRATION_0016: &str = r"
ALTER TABLE chat_messages ADD COLUMN rounds INTEGER;
ALTER TABLE chat_messages ADD COLUMN quota_json TEXT;
";

/// Migration 0017: cron schedules and their run history.
///
/// `next_fire_at` is a stored RFC 3339 UTC string rather than a computed column:
/// the claim that stops two ticks running one schedule twice is a conditional
/// update against this value, so it has to be a value. `status` is a closed set,
/// and `schedule_runs` cascades with its schedule so a delete leaves nothing
/// behind.
const MIGRATION_0017: &str = r"
CREATE TABLE schedules (
    id            TEXT PRIMARY KEY NOT NULL,
    name          TEXT NOT NULL,
    cron          TEXT NOT NULL,
    prompt        TEXT NOT NULL,
    enabled       INTEGER NOT NULL DEFAULT 1 CHECK (enabled IN (0, 1)),
    next_fire_at  TEXT,
    last_fired_at TEXT,
    last_status   TEXT CHECK (last_status IN ('running', 'ok', 'failed', 'refused')),
    last_error    TEXT,
    fired_count   INTEGER NOT NULL DEFAULT 0 CHECK (fired_count >= 0),
    created_at    TEXT NOT NULL DEFAULT (strftime('%Y-%m-%dT%H:%M:%fZ', 'now')),
    updated_at    TEXT NOT NULL DEFAULT (strftime('%Y-%m-%dT%H:%M:%fZ', 'now'))
);
CREATE INDEX idx_schedules_due ON schedules (enabled, next_fire_at);

CREATE TABLE schedule_runs (
    id              TEXT PRIMARY KEY NOT NULL,
    schedule_id     TEXT NOT NULL REFERENCES schedules (id) ON DELETE CASCADE,
    status          TEXT NOT NULL DEFAULT 'running'
                    CHECK (status IN ('running', 'ok', 'failed', 'refused')),
    conversation_id TEXT REFERENCES chat_conversations (id) ON DELETE SET NULL,
    summary         TEXT,
    error_code      TEXT,
    started_at      TEXT NOT NULL DEFAULT (strftime('%Y-%m-%dT%H:%M:%fZ', 'now')),
    finished_at     TEXT
);
CREATE INDEX idx_schedule_runs_schedule ON schedule_runs (schedule_id, started_at DESC);
";

/// Migration 0018: how big the window actually was on the last round trip.
///
/// `prompt_tokens` is a sum over every round of a turn, which is the right number
/// for what the turn cost and the wrong number for how full the window is: a turn
/// that ran a hundred tool rounds reported the sum as its context size and the
/// footer printed shares above 100%. This column carries the last round's own
/// prompt total, so the two questions have two answers.
const MIGRATION_0018: &str = r"
ALTER TABLE chat_messages ADD COLUMN context_tokens INTEGER;
";

/// Migration 0019: the identity a transcript row came from.
///
/// A transcript row has always been the daemon's own row with the daemon's own
/// id, which is fine for a reader and useless for a client that is trying to
/// reconcile the row it optimistically drew against the row the daemon wrote.
/// Without a shared handle the two can only be matched by guessing.
///
/// Two handles, both nullable because every row written before this existed has
/// neither:
///
/// - `client_message_id` is the operator's own id for the message. A device that
///   sends one gets it echoed on the user row, so a retry that deduplicates to
///   the same job still lands on the same row rather than a second one.
/// - `job_id` is the turn the row belongs to, stamped once the job exists. Both
///   rows of a turn carry it, which is what lets a client collapse an answer and
///   its reasoning into the one card the answer was rendered as.
const MIGRATION_0019: &str = r"
ALTER TABLE chat_messages ADD COLUMN client_message_id TEXT;
ALTER TABLE chat_messages ADD COLUMN job_id TEXT;

CREATE INDEX IF NOT EXISTS idx_chat_messages_job ON chat_messages (job_id);
";

/// Migration 0020: the model a conversation is running on.
///
/// A transcript row has always carried the model that answered it, which is the
/// right record and the wrong answer to "which model is this conversation on".
/// Without that answer the picker has nothing to restore, so resuming a session
/// silently put it back on the global default - and a conversation that had been
/// running on one model's prompt cache for ten turns was handed to another model
/// on the eleventh, paying to re-read its whole history and giving the new model
/// a context it never agreed to.
///
/// Nullable because every conversation written before this existed has no answer
/// to give: `NULL` means "never recorded", which the page reads as "use the
/// configured default", exactly as it did before.
const MIGRATION_0020: &str = r"
ALTER TABLE chat_conversations ADD COLUMN model TEXT;
";

/// Migration 0021: context that has been summarised stays summarised.
///
/// The compression role had no memory. Every turn re-summarised the same dropped
/// window from scratch and put the result in a prompt it then threw away, so a
/// conversation that had outgrown the window paid for one auxiliary call per turn
/// forever to learn the same thing. Two columns fix that: `summary` is the text,
/// and `summary_rows` is how many settled transcript rows it already covers.
///
/// `summary_rows` is a count rather than a row id because the transcript is
/// append-only within a conversation and `history` already thinks in positions.
/// A summary that covers fewer rows than the window now drops is stale and is
/// rebuilt; one that covers at least as many is current and costs nothing.
///
/// `context_summary` is nullable with no default: `NULL` means "this conversation
/// has never been compressed", which is every row written before this existed and
/// reads exactly as it did before.
const MIGRATION_0021: &str = r"
ALTER TABLE chat_conversations ADD COLUMN summary TEXT;
ALTER TABLE chat_conversations ADD COLUMN summary_rows INTEGER NOT NULL DEFAULT 0;
";

/// Migration 0022: an answer that was forced says so, permanently.
///
/// The turn loop has always known whether the tool budget, rather than the
/// model, ended a reply, and it has always told the browser in a live `notice`
/// frame. Nothing wrote it down. So the sentence "this turn hit its budget" was
/// true for exactly as long as the page stayed open: a reload showed a reply of
/// six thousand words with a footer reading `100 rounds` and no way to tell a
/// finished turn from a cut-off one. An operator reading that page cannot know
/// whether to send the next message, and the transcript is supposed to be the
/// record.
///
/// Nullable with no default, and only ever written as `1`. `NULL` means "this
/// row was written before the column existed, or the turn never reported", and
/// the page says nothing rather than printing a confident zero. Only a capped
/// turn sets it, so the column is a fact about a minority of rows instead of a
/// boolean every row has to carry.
const MIGRATION_0022: &str = r"
ALTER TABLE chat_messages ADD COLUMN capped INTEGER
    CHECK (capped IS NULL OR capped IN (0, 1));
";

/// Migration 0023: whether the engine stopped the turn early on purpose, so the
/// transcript can say `wrapped up` rather than `capped`.
///
/// A separate column from `capped` because they are separate facts: `capped` is
/// the budget ending the turn and the answer being forced, `wrapped_up` is the
/// engine taking the tools away two rounds early and the model writing the answer
/// itself. A row that finished on its own keeps NULL in both.
const MIGRATION_0023: &str = r"
ALTER TABLE chat_messages ADD COLUMN wrapped_up INTEGER
    CHECK (wrapped_up IS NULL OR wrapped_up IN (0, 1));
";

/// Migration 0024: the learning loop.
///
/// Three tables, one per concern the loop needs to keep apart:
///
/// - `skill_usage` is the ledger. A row is one skill the daemon has seen, who
///   made it (`operator` for anything already on disk when the learner first
///   looked, `agent` for what the learner wrote itself), how often a turn read
///   it, and its lifecycle state. Pinned rows are never touched by an automatic
///   transition, and an operator row is never edited or archived by the learner.
/// - `learning_runs` is the queue. One row per finished answer that is worth a
///   review, claimed with a lease so two ticks cannot review the same turn and a
///   daemon that died mid-review leaves a row the next tick re-claims. The
///   `UNIQUE (answer_id)` is what makes the sweeper idempotent.
/// - `curator_runs` is the report. One row per maintenance pass, so the page can
///   say what the last pass did rather than only what the ledger looks like now.
///
/// No column holds a secret: a run keeps the conversation and answer ids, the
/// action it took, the skill key and a bounded summary. The review itself is
/// never stored beyond that.
const MIGRATION_0024: &str = r"
CREATE TABLE IF NOT EXISTS skill_usage (
    key              TEXT PRIMARY KEY NOT NULL,
    use_count        INTEGER NOT NULL DEFAULT 0 CHECK (use_count >= 0),
    created_at       TEXT NOT NULL DEFAULT (strftime('%Y-%m-%dT%H:%M:%fZ', 'now')),
    last_used_at     TEXT,
    last_activity_at TEXT,
    created_by       TEXT NOT NULL DEFAULT 'operator'
                     CHECK (created_by IN ('agent', 'operator')),
    state            TEXT NOT NULL DEFAULT 'active'
                     CHECK (state IN ('active', 'stale', 'archived')),
    pinned           INTEGER NOT NULL DEFAULT 0 CHECK (pinned IN (0, 1)),
    description      TEXT,
    run_id           TEXT
);

CREATE INDEX IF NOT EXISTS idx_skill_usage_state ON skill_usage (state);
CREATE INDEX IF NOT EXISTS idx_skill_usage_last_activity ON skill_usage (last_activity_at);

CREATE TABLE IF NOT EXISTS learning_runs (
    id              TEXT PRIMARY KEY NOT NULL,
    conversation_id TEXT NOT NULL,
    answer_id       TEXT NOT NULL,
    status          TEXT NOT NULL DEFAULT 'queued'
                    CHECK (status IN ('queued', 'running', 'done', 'skipped', 'failed')),
    attempts        INTEGER NOT NULL DEFAULT 0 CHECK (attempts >= 0),
    created_at      TEXT NOT NULL DEFAULT (strftime('%Y-%m-%dT%H:%M:%fZ', 'now')),
    started_at      TEXT,
    finished_at     TEXT,
    lease_expires_at TEXT,
    model           TEXT,
    action          TEXT,
    skill_key       TEXT,
    summary         TEXT,
    error_code      TEXT,
    error_text      TEXT,
    result_json     TEXT,
    UNIQUE (answer_id)
);

CREATE INDEX IF NOT EXISTS idx_learning_runs_status ON learning_runs (status);
CREATE INDEX IF NOT EXISTS idx_learning_runs_created ON learning_runs (created_at);

CREATE TABLE IF NOT EXISTS curator_runs (
    id             TEXT PRIMARY KEY NOT NULL,
    started_at     TEXT NOT NULL,
    finished_at    TEXT,
    checked        INTEGER NOT NULL DEFAULT 0,
    marked_stale   INTEGER NOT NULL DEFAULT 0,
    archived       INTEGER NOT NULL DEFAULT 0,
    reactivated    INTEGER NOT NULL DEFAULT 0,
    report_json    TEXT
);
";

/// Migration 0025: the transcript becomes searchable.
///
/// External-content FTS5 over `chat_messages.body`, so the index stores terms
/// and not a second copy of the transcript. The table is a plain rowid table, so
/// `content_rowid = 'rowid'` addresses the row the message already had.
///
/// The triggers are the point. A backfill alone would go stale on the next turn,
/// and there is more than one write path into this table, so the index is kept
/// correct by the table rather than by every caller remembering it. That is also
/// why the three triggers are written out in full: an update has to remove the
/// old terms before adding the new ones, or the old words stay findable forever.
///
/// `rebuild` backfills the rows that already exist in the same transaction that
/// creates the index, so there is no window where a search returns nothing.
const MIGRATION_0025: &str = r"
CREATE VIRTUAL TABLE IF NOT EXISTS chat_messages_fts USING fts5(
    body,
    content='chat_messages',
    content_rowid='rowid',
    tokenize='porter unicode61'
);

INSERT INTO chat_messages_fts(chat_messages_fts) VALUES('rebuild');

CREATE TRIGGER IF NOT EXISTS chat_messages_fts_ai AFTER INSERT ON chat_messages BEGIN
  INSERT INTO chat_messages_fts(rowid, body) VALUES (new.rowid, new.body);
END;

CREATE TRIGGER IF NOT EXISTS chat_messages_fts_ad AFTER DELETE ON chat_messages BEGIN
  INSERT INTO chat_messages_fts(chat_messages_fts, rowid, body)
  VALUES ('delete', old.rowid, old.body);
END;

CREATE TRIGGER IF NOT EXISTS chat_messages_fts_au AFTER UPDATE ON chat_messages BEGIN
  INSERT INTO chat_messages_fts(chat_messages_fts, rowid, body)
  VALUES ('delete', old.rowid, old.body);
  INSERT INTO chat_messages_fts(rowid, body) VALUES (new.rowid, new.body);
END;
";

/// Migration 0026: delivery is part of a schedule, not an afterthought.
///
/// `deliver` names a channel from a closed set. It is a plain column with a
/// default rather than a CHECK constraint because SQLite cannot add a constrained
/// column to an existing table; the closed set is enforced where a value is
/// written, which is the only place it can be wrong.
///
/// The two run columns record what actually left the daemon. "The run finished"
/// and "the operator was told" are separate facts, and a schedules page that
/// conflates them cannot answer the only question worth asking of a cron entry.
const MIGRATION_0026: &str = r"
ALTER TABLE schedules ADD COLUMN deliver TEXT NOT NULL DEFAULT 'push';
ALTER TABLE schedule_runs ADD COLUMN delivered TEXT;
ALTER TABLE schedule_runs ADD COLUMN delivery_note TEXT;
";

/// Migration 0027: the index the cost panel reads through.
///
/// The panel asks one question per range: every finished answer since a cutoff,
/// grouped by model. The existing indexes lead on conversation, model and job, so
/// that question was a full table scan. `(created_at, model)` answers it from the
/// index alone, in range order, with the grouping key already adjacent.
const MIGRATION_0027: &str = r"
CREATE INDEX IF NOT EXISTS idx_chat_messages_created_model
    ON chat_messages (created_at, model);
";

/// Migration 0028: the turn that continues another one.
///
/// A job already names the device that asked for it; it did not name the
/// conversation it writes into, which is what a queue entry needs in order to be
/// drained onto the right transcript. `chain_depth` is how many turns this one is
/// downstream of, so a continuation that keeps capping can stop on a number
/// rather than on an operator noticing.
const MIGRATION_0028: &str = r"
ALTER TABLE jobs ADD COLUMN conversation_id TEXT REFERENCES chat_conversations (id) ON DELETE SET NULL;
ALTER TABLE jobs ADD COLUMN chain_depth INTEGER NOT NULL DEFAULT 0;
";

/// Migration 0029: the memory tiers below the curated files.
///
/// The two tier-1 files stay on disk and stay authoritative for the prompt block.
/// These tables are where the tiers that need provenance live: a consolidated
/// entry carries where it came from in a column, so "delete everything the model
/// wrote" and "show me the operator's own facts" are both SQL rather than a Rust
/// filter after a fetch.
///
/// `trusted` defaults to 0 on purpose. A row is untrusted until something in code
/// says otherwise, and imported content is never trusted: the operator's notes
/// arrived from a prior install and are recalled as evidence, not as fact.
///
/// `mem_sweeps` has no unique index on `outcome = 'running'`. A unique index is a
/// permanent latch - one crash between the claim and the finish blocks
/// consolidation until a human edits the table - so staleness is a timestamp the
/// claimant checks, and a reclaim is adoption rather than an INSERT that has to
/// win a race.
const MIGRATION_0029: &str = r"
CREATE TABLE IF NOT EXISTS mem_entries (
    id            TEXT PRIMARY KEY NOT NULL,
    tier          TEXT NOT NULL CHECK (tier IN ('curated', 'consolidated')),
    target        TEXT NOT NULL CHECK (target IN ('memory', 'user')),
    entry         TEXT NOT NULL CHECK (length(entry) BETWEEN 1 AND 400),
    origin        TEXT NOT NULL
                  CHECK (origin IN ('operator', 'model', 'tool_result', 'import', 'consolidation')),
    source_ref    TEXT,
    trusted       INTEGER NOT NULL DEFAULT 0 CHECK (trusted IN (0, 1)),
    content_hash  TEXT NOT NULL,
    created_at    TEXT NOT NULL,
    superseded_by TEXT,
    UNIQUE (target, content_hash)
);

CREATE INDEX IF NOT EXISTS mem_entries_live
    ON mem_entries (target, trusted, created_at DESC);

CREATE TABLE IF NOT EXISTS mem_intents (
    id                TEXT PRIMARY KEY NOT NULL,
    name              TEXT NOT NULL UNIQUE,
    body              TEXT NOT NULL,
    trigger_kind      TEXT NOT NULL CHECK (trigger_kind IN ('interval', 'manual')),
    cooldown_secs     INTEGER NOT NULL CHECK (cooldown_secs >= 300),
    budget_per_window INTEGER NOT NULL DEFAULT 3 CHECK (budget_per_window BETWEEN 1 AND 10),
    window_secs       INTEGER NOT NULL DEFAULT 86400,
    enabled           INTEGER NOT NULL DEFAULT 1 CHECK (enabled IN (0, 1)),
    created_at        TEXT NOT NULL
);

CREATE TABLE IF NOT EXISTS mem_intents_fires (
    id         TEXT PRIMARY KEY NOT NULL,
    intent_id  TEXT NOT NULL REFERENCES mem_intents (id) ON DELETE CASCADE,
    fired_at   TEXT NOT NULL,
    suppressed INTEGER NOT NULL DEFAULT 0 CHECK (suppressed IN (0, 1)),
    reason     TEXT,
    turn_id    TEXT
);

CREATE INDEX IF NOT EXISTS mem_intents_fires_recent
    ON mem_intents_fires (intent_id, fired_at DESC);

CREATE TABLE IF NOT EXISTS mem_sweeps (
    id              TEXT PRIMARY KEY NOT NULL,
    outcome         TEXT NOT NULL
                    CHECK (outcome IN ('running', 'completed', 'failed', 'abandoned')),
    claimed_at      TEXT NOT NULL,
    heartbeat_at    TEXT NOT NULL,
    finished_at     TEXT,
    preimage_sha256 TEXT,
    entries_in      INTEGER NOT NULL DEFAULT 0 CHECK (entries_in >= 0),
    entries_out     INTEGER NOT NULL DEFAULT 0 CHECK (entries_out >= 0),
    attempt         INTEGER NOT NULL DEFAULT 0 CHECK (attempt >= 0),
    note            TEXT
);

CREATE INDEX IF NOT EXISTS mem_sweeps_claim ON mem_sweeps (outcome, heartbeat_at);
";

/// Migration 0030: the standing roster. One row is one named agent the model may
/// hand work to. `tool_policy` is a closed set because it is read as a tool
/// allowance at dispatch time; `model_role` is stored now and resolved later;
/// `memory_scope` is a directory under the workspace, checked at dispatch.
const MIGRATION_0030: &str = r"
CREATE TABLE IF NOT EXISTS roster (
    id            TEXT PRIMARY KEY NOT NULL,
    name          TEXT NOT NULL,
    role          TEXT NOT NULL,
    instructions  TEXT NOT NULL,
    tool_policy   TEXT NOT NULL DEFAULT 'inherit'
                  CHECK (tool_policy IN ('inherit', 'read_only')),
    model_role    TEXT,
    memory_scope  TEXT,
    enabled       INTEGER NOT NULL DEFAULT 1 CHECK (enabled IN (0, 1)),
    created_at    TEXT NOT NULL DEFAULT (strftime('%Y-%m-%dT%H:%M:%fZ', 'now')),
    updated_at    TEXT NOT NULL DEFAULT (strftime('%Y-%m-%dT%H:%M:%fZ', 'now'))
);

CREATE UNIQUE INDEX IF NOT EXISTS idx_roster_name ON roster (name COLLATE NOCASE);
";

/// Migration 0031: webhook triggers, and one row per fire.
///
/// A trigger is a saved prompt with a minted token: one POST starts one durable
/// turn. The token is stored hashed and never in plaintext, so a leaked database
/// is not a leaked credential. `trigger_fires` is the ledger: it is what the rate
/// limit counts, what the dashboard shows, and how a refused fire is distinguishable
/// from a fire nobody made.
const MIGRATION_0031: &str = r"
CREATE TABLE IF NOT EXISTS triggers (
    id             TEXT PRIMARY KEY NOT NULL,
    name           TEXT NOT NULL,
    prompt         TEXT NOT NULL,
    token_hash     TEXT NOT NULL,
    token_prefix   TEXT NOT NULL,
    enabled        INTEGER NOT NULL DEFAULT 1 CHECK (enabled IN (0, 1)),
    max_per_hour   INTEGER NOT NULL DEFAULT 60 CHECK (max_per_hour BETWEEN 1 AND 600),
    fire_count     INTEGER NOT NULL DEFAULT 0,
    last_fired_at  TEXT,
    created_at     TEXT NOT NULL DEFAULT (strftime('%Y-%m-%dT%H:%M:%fZ', 'now')),
    updated_at     TEXT NOT NULL DEFAULT (strftime('%Y-%m-%dT%H:%M:%fZ', 'now'))
);

CREATE UNIQUE INDEX IF NOT EXISTS idx_triggers_name ON triggers (name COLLATE NOCASE);
CREATE INDEX IF NOT EXISTS idx_triggers_hash ON triggers (token_hash);

CREATE TABLE IF NOT EXISTS trigger_fires (
    id           TEXT PRIMARY KEY NOT NULL,
    trigger_id   TEXT NOT NULL REFERENCES triggers (id) ON DELETE CASCADE,
    status       TEXT NOT NULL DEFAULT 'queued'
                 CHECK (status IN ('queued', 'running', 'ok', 'failed', 'refused')),
    conversation TEXT,
    job_id       TEXT,
    note         TEXT,
    fired_at     TEXT NOT NULL DEFAULT (strftime('%Y-%m-%dT%H:%M:%fZ', 'now')),
    settled_at   TEXT
);

CREATE INDEX IF NOT EXISTS idx_trigger_fires_trigger ON trigger_fires (trigger_id, fired_at);
";

/// Migration 0032: why a skill left the catalog, and when.
///
/// The state column already said `archived`, which is enough to filter the
/// catalog and not enough to explain a row months later. Both columns are
/// nullable and neither is written for a skill that was never archived, so an
/// untouched row keeps exactly the shape it had.
const MIGRATION_0032: &str = r"
ALTER TABLE skill_usage ADD COLUMN archived_at TEXT;
ALTER TABLE skill_usage ADD COLUMN reason TEXT;
";

/// Migration 0033: tasks that survive the session that named them.
///
/// `status` is a closed set because "is this done" is the only question the board
/// exists to answer and a free-text status makes it unanswerable. `checks` is a
/// count of how many times the row was moved, which is the one cheap way to spot
/// a task that keeps being reopened.
const MIGRATION_0033: &str = r"
CREATE TABLE IF NOT EXISTS workboard_items (
    id                  TEXT PRIMARY KEY NOT NULL,
    title               TEXT NOT NULL,
    status              TEXT NOT NULL DEFAULT 'open'
                        CHECK (status IN ('open', 'doing', 'blocked', 'done')),
    project             TEXT,
    owner_kind          TEXT NOT NULL DEFAULT 'operator'
                        CHECK (owner_kind IN ('operator', 'agent')),
    created_at          TEXT NOT NULL DEFAULT (strftime('%Y-%m-%dT%H:%M:%fZ', 'now')),
    updated_at          TEXT NOT NULL DEFAULT (strftime('%Y-%m-%dT%H:%M:%fZ', 'now')),
    due                 TEXT,
    source_conversation TEXT,
    checks              INTEGER NOT NULL DEFAULT 0 CHECK (checks >= 0)
);

CREATE INDEX IF NOT EXISTS idx_workboard_status ON workboard_items (status, updated_at DESC);
CREATE INDEX IF NOT EXISTS idx_workboard_project ON workboard_items (project);
";

/// Migration 0034: the Steward duty and field-note tables.
///
/// A duty outlives the session that named it, so it lives here rather than in a
/// transcript. `revision` is the compare-and-set token every mutation checks.
/// Field notes are append-only: nothing in the daemon rewrites one.
const MIGRATION_0034: &str = r"
CREATE TABLE IF NOT EXISTS steward_duties (
    id                  TEXT PRIMARY KEY NOT NULL,
    created_at          TEXT NOT NULL,
    updated_at          TEXT NOT NULL,
    revision            INTEGER NOT NULL DEFAULT 1,
    statement           TEXT NOT NULL,
    phase               TEXT NOT NULL DEFAULT 'watching',
    every_seconds       INTEGER,
    next_wake_at        TEXT,
    blocker_code        TEXT,
    blocker_detail      TEXT,
    closed_outcome      TEXT,
    source_conversation TEXT
);

CREATE TABLE IF NOT EXISTS steward_field_notes (
    id      TEXT PRIMARY KEY NOT NULL,
    duty_id TEXT,
    at      TEXT NOT NULL,
    text    TEXT NOT NULL,
    tags    TEXT
);

CREATE INDEX IF NOT EXISTS idx_steward_duties_wake ON steward_duties (next_wake_at);
CREATE INDEX IF NOT EXISTS idx_steward_notes_duty ON steward_field_notes (duty_id, at);
";

/// Consecutive autonomous watch rounds a duty has taken. The watch loop counts
/// them and pauses the duty at `steward_max_rounds`.
const MIGRATION_0035: &str = r"
ALTER TABLE steward_duties ADD COLUMN watch_rounds INTEGER NOT NULL DEFAULT 0;
";

/// WP-07: the daemon instance a token was minted by, so a token lifted from
/// another install is refused here. Null means a row written before this column
/// existed, which is treated as "minted here" so a live phone is never locked out
/// by an upgrade.
///
/// Down path: `ALTER TABLE auth_tokens DROP COLUMN minted_for;`.
const MIGRATION_0037: &str = r"
ALTER TABLE auth_tokens ADD COLUMN minted_for TEXT;
";

/// WP-10: the operator's own answer about a context key, cached so the daemon
/// stops asking. A mapping change arrives as an ordinary upload.
///
/// Down path: `DROP TABLE sensitivity_map;`.
const MIGRATION_0038: &str = r"
CREATE TABLE sensitivity_map (
    key        TEXT PRIMARY KEY NOT NULL,
    level      TEXT NOT NULL,
    updated_at TEXT NOT NULL DEFAULT (strftime('%Y-%m-%dT%H:%M:%fZ', 'now'))
);
";

/// WP-14: one journal for both delivery paths, keyed so one event cannot arrive
/// twice through two channels.
///
/// Down path: `DROP TABLE delivery_journal;`.
const MIGRATION_0039: &str = r"
CREATE TABLE delivery_journal (
    id         TEXT PRIMARY KEY NOT NULL,
    dedupe_key TEXT NOT NULL UNIQUE,
    run_id     TEXT,
    channel    TEXT NOT NULL,
    status     TEXT NOT NULL,
    note       TEXT NOT NULL DEFAULT '',
    created_at TEXT NOT NULL DEFAULT (strftime('%Y-%m-%dT%H:%M:%fZ', 'now'))
);
CREATE INDEX idx_delivery_journal_run ON delivery_journal (run_id);
";

/// WP-16: messages the model wants to send, staged with the exact recipient that
/// was confirmed. Nothing here is a transport; it is the record that a send was
/// asked for, to whom, and what was agreed.
///
/// Down path: `DROP TABLE comms_outbox;`.
const MIGRATION_0040: &str = r"
CREATE TABLE comms_outbox (
    id         TEXT PRIMARY KEY NOT NULL,
    kind       TEXT NOT NULL,
    recipient  TEXT NOT NULL,
    body       TEXT NOT NULL,
    status     TEXT NOT NULL,
    note       TEXT NOT NULL DEFAULT '',
    created_at TEXT NOT NULL DEFAULT (strftime('%Y-%m-%dT%H:%M:%fZ', 'now'))
);
CREATE INDEX idx_comms_outbox_status ON comms_outbox (status, created_at DESC);
";

/// WP-17: bot profiles, rooms, and who is in them.
///
/// A room is a conversation with members, exactly as the brief says: room history
/// is the message table with a `room_id`, so there is no second store to keep in
/// step. A bot is a stored profile, not a separate agent loop.
///
/// Down path: `DROP TABLE room_members; DROP TABLE rooms; DROP TABLE bot_profiles;`.
const MIGRATION_0041: &str = r"
CREATE TABLE bot_profiles (
    id           TEXT PRIMARY KEY NOT NULL,
    name         TEXT NOT NULL UNIQUE,
    instructions TEXT NOT NULL DEFAULT '',
    model        TEXT,
    tools        TEXT NOT NULL DEFAULT '',
    picture      TEXT,
    created_at   TEXT NOT NULL DEFAULT (strftime('%Y-%m-%dT%H:%M:%fZ', 'now'))
);
CREATE TABLE rooms (
    id          TEXT PRIMARY KEY NOT NULL,
    name        TEXT NOT NULL,
    purpose     TEXT NOT NULL DEFAULT '',
    notes       TEXT NOT NULL DEFAULT '',
    policy      TEXT NOT NULL DEFAULT 'mention',
    lead_id     TEXT,
    max_turns   INTEGER NOT NULL DEFAULT 6,
    created_at  TEXT NOT NULL DEFAULT (strftime('%Y-%m-%dT%H:%M:%fZ', 'now'))
);
CREATE TABLE room_members (
    room_id TEXT NOT NULL REFERENCES rooms(id) ON DELETE CASCADE,
    bot_id  TEXT NOT NULL REFERENCES bot_profiles(id) ON DELETE CASCADE,
    PRIMARY KEY (room_id, bot_id)
);
";

/// WP-17: a room's history is a conversation, not a second message store.
///
/// `chat_messages.conversation_id` is NOT NULL and rebuilding that table to make
/// it nullable is a migration this daemon does not need: a room owns a
/// conversation, its history is that conversation's rows, and the dashboard, the
/// turn path and attachment claiming all keep working unchanged.
///
/// Down path: `ALTER TABLE rooms DROP COLUMN conversation_id;`.
const MIGRATION_0042: &str = r"
ALTER TABLE rooms ADD COLUMN conversation_id TEXT;
";

/// Talk sessions and their turns.
///
/// Down path: `DROP TABLE talk_turns; DROP TABLE talk_sessions;`. The rows are
/// a record of spoken conversation and nothing else reads them, so a drop loses
/// only history.
const MIGRATION_0043: &str = r"
CREATE TABLE IF NOT EXISTS talk_sessions (
    id          TEXT PRIMARY KEY,
    device_id   TEXT NOT NULL,
    status      TEXT NOT NULL DEFAULT 'open'
                CHECK (status IN ('open', 'ended', 'failed')),
    voice       TEXT NOT NULL DEFAULT 'amy',
    started_at  TEXT NOT NULL DEFAULT (strftime('%Y-%m-%dT%H:%M:%fZ', 'now')),
    ended_at    TEXT
);

CREATE TABLE IF NOT EXISTS talk_turns (
    id                 TEXT PRIMARY KEY,
    session_id         TEXT NOT NULL REFERENCES talk_sessions (id) ON DELETE CASCADE,
    client_turn_id     TEXT NOT NULL,
    role               TEXT NOT NULL CHECK (role IN ('user', 'assistant')),
    source             TEXT NOT NULL DEFAULT 'voice',
    text               TEXT NOT NULL,
    heard_text         TEXT,
    barge_in           INTEGER NOT NULL DEFAULT 0,
    created_at         TEXT NOT NULL DEFAULT (strftime('%Y-%m-%dT%H:%M:%fZ', 'now')),
    UNIQUE (session_id, client_turn_id)
);

CREATE INDEX IF NOT EXISTS talk_turns_by_session ON talk_turns (session_id, created_at);
";

/// Down path: `ALTER TABLE jobs DROP COLUMN acked_seq;`. Nothing else reads the
/// column, and dropping it loses only the marks, which a client re-sends by
/// acknowledging again after the next reconnect.
const MIGRATION_0036: &str = r"
ALTER TABLE jobs ADD COLUMN acked_seq INTEGER NOT NULL DEFAULT 0;
";

/// Where a turn came from: `phone`, `watch`, `browser` or `cli`.
///
/// Provenance only. The default is `phone` because every turn that exists today
/// was started from the phone, and an older client that sends nothing keeps the
/// value it would have had.
///
/// Down path: `ALTER TABLE jobs DROP COLUMN source;`. The column records where a
/// turn started and nothing reads it to make a decision, so dropping it loses the
/// label and nothing else.
const MIGRATION_0044: &str = r"
ALTER TABLE jobs ADD COLUMN source TEXT NOT NULL DEFAULT 'phone';
";

/// A goal belongs to the conversation it was set in.
///
/// `/goal` used to write one `goal.objective` row in `settings`, and every turn on every surface
/// read it: a daemon-wide standing instruction. One set on 14 December was still being injected
/// on 21 December into conversations that had nothing to do with it. The objective is now a
/// nullable column on the conversation's own row, so it is read only by that conversation's
/// turns and goes with the conversation when it is deleted.
///
/// The legacy row is deleted rather than migrated. Which conversation it was meant for is not
/// recorded and cannot be guessed, and copying a stale daemon-wide goal onto some conversation
/// would be the same bug with a different address. An operator who still wants it types `/goal`
/// into the conversation it belongs to.
///
/// Down path: `ALTER TABLE chat_conversations DROP COLUMN goal;`. Nothing else reads the column.
const MIGRATION_0045: &str = r"
ALTER TABLE chat_conversations ADD COLUMN goal TEXT;
DELETE FROM settings WHERE key = 'goal.objective';
";

/// Where 1.0 lives, for the reader who lands here first.
pub const DEFAULT_DB_RELATIVE_PATH: &str = ".local/share/kallisti/eris.db";
/// `setup` until onboarding completes, `ready` after.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SetupState {
    /// First boot, onboarding not finished.
    Setup,
    /// Onboarding finished.
    Ready,
}

impl SetupState {
    /// The wire and database spelling.
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Setup => "setup",
            Self::Ready => "ready",
        }
    }

    /// Parse a stored value. Anything outside the CHECK constraint is a bug or
    /// a hand-edited database, and both deserve a loud error.
    pub fn parse(value: &str) -> Result<Self, DbError> {
        match value {
            "setup" => Ok(Self::Setup),
            "ready" => Ok(Self::Ready),
            other => Err(DbError::UnexpectedSetupState {
                value: other.to_owned(),
            }),
        }
    }
}

/// Everything that can go wrong around the database.
#[derive(Debug, thiserror::Error)]
pub enum DbError {
    /// The state directory or another path could not be created.
    #[error("cannot prepare state directory {path}: {source}")]
    Io {
        /// Path that failed.
        path: PathBuf,
        /// Underlying I/O error.
        source: std::io::Error,
    },
    /// SQLite itself refused.
    #[error("sqlite error: {0}")]
    Sqlite(#[from] rusqlite::Error),
    /// The file was written by a newer binary. Refuse rather than corrupt it.
    #[error(
        "database schema version {found} is newer than the {supported} this binary understands; upgrade eris instead of downgrading the database"
    )]
    SchemaAhead {
        /// Version found in the file.
        found: i64,
        /// Version this binary supports.
        supported: i64,
    },
    /// A version row was written but its DDL is missing from the binary.
    #[error("schema version {version} was applied but this binary has no migration for it")]
    MissingMigration {
        /// Version that could not be found.
        version: i64,
    },
    /// `journal_mode=WAL` did not stick.
    #[error(
        "refusing to run: journal_mode is {actual:?}, not wal (SQLite needs a writable file, not memory)"
    )]
    NotWal {
        /// What SQLite reported.
        actual: String,
    },
    /// `app_state` has its one row removed.
    #[error("app_state has no row; the database was modified outside eris")]
    MissingAppState,
    /// `setup_state` holds a value outside the CHECK constraint.
    #[error("app_state.setup_state is {value:?}, which is neither 'setup' nor 'ready'")]
    UnexpectedSetupState {
        /// The value that was found.
        value: String,
    },
    /// The connection mutex was poisoned by a panic in another thread.
    #[error("database connection is unusable: a previous holder panicked")]
    Locked,
    /// A project name is outside the rule: empty, or longer than
    /// [`crate::projects::MAX_NAME_CHARS`].
    #[error("a project name must be {max} characters or fewer, and not blank")]
    InvalidProjectName {
        /// The ceiling that was applied.
        max: usize,
    },
    /// Two projects would carry one name, which the `UNIQUE` constraint refuses.
    #[error("a project named {name:?} already exists")]
    DuplicateProjectName {
        /// The name that collided.
        name: String,
    },
    /// `subagents.status` holds a value outside the CHECK constraint.
    #[error("subagents.status is {value:?}, which is not a status this build knows")]
    UnexpectedSubagentStatus {
        /// The value that was found.
        value: String,
    },
}

/// A handle to the one database. Cheap to clone; the connection is shared.
#[derive(Clone)]
pub struct Db {
    inner: Arc<Inner>,
}

/// A connection borrowed from the pool, returned when the guard is dropped.
///
/// The connection goes back however the caller leaves - an early return, a `?`, a
/// panic - because a pool that loses connections on an error path is a pool that
/// grows.
struct Pooled<'a> {
    pool: &'a Mutex<Vec<Connection>>,
    returned: &'a std::sync::Condvar,
    conn: Option<Connection>,
}

impl std::ops::Deref for Pooled<'_> {
    type Target = Connection;
    fn deref(&self) -> &Connection {
        self.conn.as_ref().expect("a pooled connection")
    }
}

impl std::ops::DerefMut for Pooled<'_> {
    fn deref_mut(&mut self) -> &mut Connection {
        self.conn.as_mut().expect("a pooled connection")
    }
}

impl Drop for Pooled<'_> {
    fn drop(&mut self) {
        const MAX_POOLED: usize = 8;
        if let Some(conn) = self.conn.take()
            && let Ok(mut pool) = self.pool.lock()
        {
            if pool.len() < MAX_POOLED {
                pool.push(conn);
            }
            // A caller waiting for a connection - which only an in-memory
            // database ever has - is woken now that one is back.
            drop(pool);
            self.returned.notify_one();
        }
    }
}

struct Inner {
    /// The connections the daemon reads and writes through.
    ///
    /// A pool, not one connection behind a mutex. WAL only buys its concurrency
    /// when the readers are on their OWN connections: with one connection every
    /// reader queues behind the writer, and the writer's commit fsyncs. On a busy
    /// disk that fsync took eight seconds once, and for those eight seconds the
    /// daemon answered nothing at all - both ports timed out and the service still
    /// said "active", because the process was alive and waiting rather than dead.
    ///
    /// A reader on a separate connection reads the last committed snapshot while
    /// the writer is still in its fsync, so a slow commit costs the commit and
    /// nobody else.
    pool: Mutex<Vec<Connection>>,
    /// Signalled when a connection goes back, so a caller waiting for one is
    /// woken rather than left to poll.
    returned: std::sync::Condvar,
    /// The file this database lives in, for opening a second connection.
    path: Option<PathBuf>,
}

/// A handle is described by its file, never by its contents.
///
/// `Db` is held by values that derive `Debug` (a skill access, a dispatch desk),
/// and the connection behind it is a mutex of a `rusqlite::Connection` that
/// cannot be formatted. Printing the path is what an operator needs in a panic
/// message and what the log may safely carry: no row, no token, no secret.
impl std::fmt::Debug for Db {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Db")
            .field("path", &self.inner.path)
            .finish_non_exhaustive()
    }
}

impl Db {
    /// Open (creating if needed), configure, and migrate the database file.
    pub fn open(path: impl AsRef<Path>) -> Result<Self, DbError> {
        let path = path.as_ref();
        if let Some(parent) = path.parent()
            && !parent.as_os_str().is_empty()
        {
            prepare_state_dir(parent)?;
        }
        let mut conn = Connection::open(path)?;
        configure(&conn)?;
        migrate(&mut conn)?;
        Ok(Self {
            inner: Arc::new(Inner {
                pool: Mutex::new(vec![conn]),
                returned: std::sync::Condvar::new(),
                path: Some(path.to_path_buf()),
            }),
        })
    }

    /// An in-memory database, for tests. WAL is not available to `:memory:`, so
    /// the two pragmas that are still meaningful are applied and the WAL check
    /// is skipped.
    pub fn open_in_memory() -> Result<Self, DbError> {
        let mut conn = Connection::open_in_memory()?;
        conn.execute_batch(&format!(
            "PRAGMA foreign_keys = ON; PRAGMA busy_timeout = {};",
            BUSY_TIMEOUT.as_millis()
        ))?;
        migrate(&mut conn)?;
        Ok(Self {
            inner: Arc::new(Inner {
                pool: Mutex::new(vec![conn]),
                returned: std::sync::Condvar::new(),
                path: None,
            }),
        })
    }

    /// The file this database lives in, when it is a file.
    #[must_use]
    pub fn path(&self) -> Option<&Path> {
        self.inner.path.as_deref()
    }

    /// Run one closure against the connection.
    ///
    /// This is the escape hatch for the modules that own their own tables (the
    /// auth store in P6). It hands out the live connection, so a caller must not
    /// stash it, and it maps a poisoned mutex to [`DbError::Locked`] rather than
    /// panicking a request thread.
    pub fn with_conn<T>(
        &self,
        run: impl FnOnce(&mut Connection) -> rusqlite::Result<T>,
    ) -> Result<T, DbError> {
        let mut guard = self.borrow()?;
        run(&mut guard).map_err(DbError::Sqlite)
    }

    /// Begin a write transaction.
    ///
    /// The lock is taken when the transaction starts, not when it first writes.
    /// SQLite will not call the busy handler for a deferred transaction that
    /// upgrades to a write - it answers `SQLITE_BUSY` at once rather than risk a
    /// deadlock - so a deferred transaction in a daemon with more than one
    /// connection fails instead of waiting for the writer ahead of it. Taking the
    /// lock up front makes the writer wait, which is what it did when everything
    /// shared one connection.
    pub fn write_tx(conn: &mut Connection) -> Result<rusqlite::Transaction<'_>, rusqlite::Error> {
        conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
    }

    /// Borrow a connection from the pool for as long as the guard lives.
    fn borrow(&self) -> Result<Pooled<'_>, DbError> {
        let mut pool = self.inner.pool.lock().map_err(|_| DbError::Locked)?;
        loop {
            if let Some(conn) = pool.pop() {
                return Ok(Pooled {
                    pool: &self.inner.pool,
                    returned: &self.inner.returned,
                    conn: Some(conn),
                });
            }
            if let Some(path) = self.inner.path.clone() {
                // A file database can always open another connection, so a reader
                // never has to wait for a writer's commit - which is the whole
                // point of the pool.
                let conn = Connection::open(&path)?;
                configure(&conn)?;
                return Ok(Pooled {
                    pool: &self.inner.pool,
                    returned: &self.inner.returned,
                    conn: Some(conn),
                });
            }
            // An in-memory database is one database: a second connection to
            // `:memory:` would be a different, empty one. So the connection is
            // waited for instead.
            pool = self
                .inner
                .returned
                .wait(pool)
                .map_err(|_| DbError::Locked)?;
        }
    }

    /// `"setup"` or `"ready"`, read from `app_state`.
    pub fn setup_state(&self) -> Result<SetupState, DbError> {
        self.with_conn(|conn| {
            let value: Option<String> = conn
                .query_row(
                    "SELECT setup_state FROM app_state WHERE id = 1",
                    [],
                    |row| row.get(0),
                )
                .optional()?;
            Ok(value)
        })
        .and_then(|value| match value {
            Some(value) => SetupState::parse(&value),
            None => Err(DbError::MissingAppState),
        })
    }

    /// Move the setup state. There is no route that calls this in P5; P7 owns
    /// that transition.
    pub fn set_setup_state(&self, state: SetupState) -> Result<(), DbError> {
        let mut guard = self.borrow()?;
        let conn = &mut *guard;
        let changed = conn.execute(
            "UPDATE app_state SET setup_state = ?1, updated_at = strftime('%Y-%m-%dT%H:%M:%fZ', 'now') WHERE id = 1",
            [state.as_str()],
        )?;
        if changed != 1 {
            return Err(DbError::MissingAppState);
        }
        Ok(())
    }

    /// The highest applied migration version.
    pub fn schema_version(&self) -> Result<i64, DbError> {
        let mut guard = self.borrow()?;
        let conn = &mut *guard;
        let version: i64 = conn.query_row(
            "SELECT COALESCE(MAX(version), 0) FROM schema_migrations",
            [],
            |row| row.get(0),
        )?;
        Ok(version)
    }

    /// Number of rows in `schema_migrations`. One per applied migration.
    pub fn applied_migration_count(&self) -> Result<i64, DbError> {
        let mut guard = self.borrow()?;
        let conn = &mut *guard;
        let count: i64 = conn.query_row("SELECT COUNT(*) FROM schema_migrations", [], |row| {
            row.get(0)
        })?;
        Ok(count)
    }

    /// The effective journal mode, lowercased.
    pub fn journal_mode(&self) -> Result<String, DbError> {
        let mut guard = self.borrow()?;
        let conn = &mut *guard;
        let mode: String = conn.query_row("PRAGMA journal_mode", [], |row| row.get(0))?;
        Ok(mode.to_ascii_lowercase())
    }

    /// Whether this connection enforces foreign keys.
    pub fn foreign_keys_enabled(&self) -> Result<bool, DbError> {
        let mut guard = self.borrow()?;
        let conn = &mut *guard;
        let enabled: i64 = conn.query_row("PRAGMA foreign_keys", [], |row| row.get(0))?;
        Ok(enabled == 1)
    }

    /// The durability pragma: 0 `off`, 1 `normal`, 2 `full`, 3 `extra`.
    pub fn synchronous_level(&self) -> Result<i64, DbError> {
        let mut guard = self.borrow()?;
        let conn = &mut *guard;
        let level: i64 = conn.query_row("PRAGMA synchronous", [], |row| row.get(0))?;
        Ok(level)
    }

    /// The configured busy timeout, in milliseconds.
    pub fn busy_timeout_ms(&self) -> Result<i64, DbError> {
        let mut guard = self.borrow()?;
        let conn = &mut *guard;
        let timeout: i64 = conn.query_row("PRAGMA busy_timeout", [], |row| row.get(0))?;
        Ok(timeout)
    }

    /// User table names, sorted, with SQLite's internal tables excluded.
    pub fn table_names(&self) -> Result<Vec<String>, DbError> {
        let mut guard = self.borrow()?;
        let conn = &mut *guard;
        let mut statement = conn.prepare(
            "SELECT name FROM sqlite_master WHERE type = 'table' AND name NOT LIKE 'sqlite\\_%' ESCAPE '\\' ORDER BY name",
        )?;
        let rows = statement.query_map([], |row| row.get::<_, String>(0))?;
        let mut names = Vec::new();
        for name in rows {
            names.push(name?);
        }
        Ok(names)
    }

    /// Column names of one table, in declaration order.
    pub fn column_names(&self, table: &str) -> Result<Vec<String>, DbError> {
        let mut guard = self.borrow()?;
        let conn = &mut *guard;
        let mut statement = conn.prepare(&format!("PRAGMA table_info({table})"))?;
        let rows = statement.query_map([], |row| row.get::<_, String>(1))?;
        let mut names = Vec::new();
        for name in rows {
            names.push(name?);
        }
        Ok(names)
    }

    /// Row count of one table.
    pub fn row_count(&self, table: &str) -> Result<i64, DbError> {
        let mut guard = self.borrow()?;
        let conn = &mut *guard;
        let count: i64 = conn.query_row(&format!("SELECT COUNT(*) FROM {table}"), [], |row| {
            row.get(0)
        })?;
        Ok(count)
    }

    /// `PRAGMA quick_check`: `"ok"` or the first problem SQLite reports.
    pub fn quick_check(&self) -> Result<String, DbError> {
        let mut guard = self.borrow()?;
        let conn = &mut *guard;
        let result: String = conn.query_row("PRAGMA quick_check", [], |row| row.get(0))?;
        Ok(result)
    }
}

/// `Option<T>` for a query that may match no row, without a crate for it.
trait OptionalRow<T> {
    fn optional(self) -> Result<Option<T>, rusqlite::Error>;
}

impl<T> OptionalRow<T> for Result<T, rusqlite::Error> {
    fn optional(self) -> Result<Option<T>, rusqlite::Error> {
        match self {
            Ok(value) => Ok(Some(value)),
            Err(rusqlite::Error::QueryReturnedNoRows) => Ok(None),
            Err(other) => Err(other),
        }
    }
}

/// Create the state directory if needed and make it owner-only.
fn prepare_state_dir(dir: &Path) -> Result<(), DbError> {
    let io_error = |path: &Path, source: std::io::Error| DbError::Io {
        path: path.to_path_buf(),
        source,
    };
    fs::create_dir_all(dir).map_err(|source| io_error(dir, source))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        // The database holds session and pairing verifiers. Nobody else on the
        // box needs to list it.
        fs::set_permissions(dir, fs::Permissions::from_mode(0o700))
            .map_err(|source| io_error(dir, source))?;
    }
    Ok(())
}

/// The three pragmas that are not optional.
fn configure(conn: &Connection) -> Result<(), DbError> {
    // `journal_mode` returns the mode it settled on, so it needs a query, not an
    // execute. On a file database that must be `wal`.
    let mode: String = conn.query_row("PRAGMA journal_mode=WAL", [], |row| row.get(0))?;
    if !mode.eq_ignore_ascii_case("wal") {
        return Err(DbError::NotWal { actual: mode });
    }
    // `synchronous = NORMAL` in WAL mode, and not FULL.
    //
    // FULL fsyncs the WAL on every commit. On a quiet disk that costs
    // microseconds. On a busy one it costs SECONDS: the fsync waits for the
    // filesystem's journal commit, which queues behind whatever else is writing.
    //
    // That is not a theory. A turn driving the headless browsers saturated the
    // disk's I/O pressure to ninety-seven per cent, and the daemon went away
    // without dying: every commit held the WAL write lock while it waited for
    // the journal, every other write queued behind that lock, the HTTP server
    // could not get a thread to accept its forty-deep queue, and the daemon took
    // two minutes and twenty seconds to start because its migrations fsynced one
    // at a time. The service said "active" the whole time and answered nothing.
    //
    // NORMAL does not fsync on commit; the WAL is fsynced at checkpoints, in the
    // background. A power cut can lose the last commits, and cannot corrupt
    // anything: the WAL recovers. The turn's own record - the fsynced event log
    // the ADR calls the durability record - is not affected.
    //
    // The ADR said FULL was "wrong if this ever becomes a high write-rate
    // server, which is out of scope". A daemon that writes a frame per event,
    // on a disk shared with other work, is that server.
    conn.execute_batch(&format!(
        "PRAGMA foreign_keys = ON; PRAGMA busy_timeout = {}; PRAGMA synchronous = NORMAL;",
        BUSY_TIMEOUT.as_millis()
    ))?;
    Ok(())
}

/// Apply every migration newer than the recorded version, one transaction each.
fn migrate(conn: &mut Connection) -> Result<(), DbError> {
    conn.execute_batch(
        "CREATE TABLE IF NOT EXISTS schema_migrations (
             version    INTEGER PRIMARY KEY NOT NULL,
             name       TEXT    NOT NULL,
             applied_at TEXT    NOT NULL DEFAULT (strftime('%Y-%m-%dT%H:%M:%fZ', 'now'))
         );",
    )?;

    let current: i64 = conn.query_row(
        "SELECT COALESCE(MAX(version), 0) FROM schema_migrations",
        [],
        |row| row.get(0),
    )?;

    if current > SCHEMA_VERSION {
        return Err(DbError::SchemaAhead {
            found: current,
            supported: SCHEMA_VERSION,
        });
    }

    for migration in MIGRATIONS.iter().filter(|m| m.version > current) {
        let transaction = crate::db::Db::write_tx(conn)?;
        transaction.execute_batch(migration.sql)?;
        transaction.execute(
            "INSERT INTO schema_migrations (version, name) VALUES (?1, ?2)",
            rusqlite::params![migration.version, migration.name],
        )?;
        transaction.commit()?;
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    /// A reader does not wait for a writer's commit.
    ///
    /// The daemon had one connection behind a mutex, so a reader queued behind the
    /// writer - and the writer's commit fsyncs. On a busy disk that fsync took
    /// eight seconds once, and for those eight seconds the daemon answered nothing:
    /// both ports timed out while the service still said "active".
    ///
    /// A reader on a connection of its own reads the last committed snapshot while
    /// the writer is still in its transaction, so a slow commit costs the commit
    /// and nobody else.
    #[test]
    fn a_reader_does_not_wait_for_a_writer() {
        let dir = tempfile::tempdir().expect("temp dir");
        let paths = crate::config::Paths::for_root(dir.path());
        let db = Db::open(&paths.db_file).expect("database");

        // A writer holds the write lock, the way a commit in flight does, and
        // holds it for as long as it likes.
        let (holding_tx, holding_rx) = std::sync::mpsc::channel::<()>();
        let (go_tx, go_rx) = std::sync::mpsc::channel::<()>();
        let writer_db = db.clone();
        let writer = std::thread::spawn(move || {
            let writer = writer_db.borrow().expect("a connection");
            writer
                .execute_batch("BEGIN IMMEDIATE")
                .expect("take the write lock");
            writer
                .execute(
                    "UPDATE app_state SET setup_state = 'ready' WHERE id = 1",
                    [],
                )
                .expect("write");
            holding_tx
                .send(())
                .expect("the writer is holding the connection");
            go_rx.recv().expect("let the writer go");
        });
        holding_rx
            .recv()
            .expect("the writer is holding the connection");

        // A reader must still be answered, and must see the last COMMITTED state.
        let seen = db
            .with_conn(|conn| {
                let value: String = conn.query_row(
                    "SELECT setup_state FROM app_state WHERE id = 1",
                    [],
                    |row| row.get(0),
                )?;
                Ok(value)
            })
            .expect("a reader must not wait for the writer");

        go_tx.send(()).ok();
        writer.join().ok();
        assert_eq!(seen, "setup", "the reader saw the last committed state");
    }

    use super::*;

    /// Migration 0023 adds the other half of the capped flag, and re-running the
    /// migration set changes nothing.
    ///
    /// The column is its own fact rather than a second meaning packed into
    /// `capped`: a turn the budget ended and a turn the engine stopped early can
    /// both be true of a conversation, and neither is the other.
    #[test]
    fn migration_0023_adds_wrapped_up_and_re_running_it_changes_nothing() {
        let db = Db::open_in_memory().expect("a database");
        assert_eq!(db.schema_version().expect("version"), SCHEMA_VERSION);
        assert!(
            db.column_names("chat_messages")
                .expect("columns")
                .iter()
                .any(|name| name == "wrapped_up"),
            "the answer row can record that the engine wrapped the turn up"
        );
        assert!(
            db.column_names("chat_messages")
                .expect("columns")
                .iter()
                .any(|name| name == "capped"),
            "and the capped flag it sits beside is untouched"
        );
        assert_eq!(
            db.applied_migration_count().expect("count"),
            MIGRATIONS.len() as i64,
            "one row per migration, and the new one is the last"
        );

        // The second half of the claim, and the one that matters on a real host:
        // a file that already has 0023 in it opens again without a second row
        // and without the ALTER failing on a column that is already there. An
        // in-memory database cannot answer this, because closing it throws the
        // schema away, so this is a file in a temporary directory.
        let dir = tempfile::tempdir().expect("temp dir");
        let path = dir.path().join("upgrade.db");
        let first = Db::open(&path).expect("first open");
        let applied = first.applied_migration_count().expect("count");
        assert_eq!(
            applied,
            MIGRATIONS.len() as i64,
            "one row per migration, on a fresh file"
        );
        assert_eq!(first.schema_version().expect("version"), SCHEMA_VERSION);
        drop(first);
        let second = Db::open(&path).expect("second open must not fail");
        assert_eq!(
            second.applied_migration_count().expect("count"),
            applied,
            "re-running migrations must not add a version row"
        );
        assert!(
            second
                .column_names("chat_messages")
                .expect("columns")
                .iter()
                .any(|name| name == "wrapped_up")
        );
    }

    /// Migration 0045 moves a goal onto its conversation and deletes the daemon-wide row.
    ///
    /// The row is deleted, not copied: nothing records which conversation it was meant for, and
    /// copying a stale standing goal onto one would be the same bug at a different address.
    #[test]
    fn migration_0045_adds_the_goal_column_and_deletes_the_legacy_row() {
        let dir = tempfile::tempdir().expect("temp dir");
        let path = dir.path().join("goal.db");
        let first = Db::open(&path).expect("first open");
        first
            .with_conn(|conn| {
                // Put the file back where a build-362 daemon left it: no column, a standing
                // goal row, and the migration not yet recorded.
                conn.execute_batch(
                    "ALTER TABLE chat_conversations DROP COLUMN goal;
                     DELETE FROM schema_migrations WHERE version = 45;
                     INSERT INTO settings (key, value) VALUES ('goal.objective', 'a stale goal');
                     INSERT INTO chat_conversations (id, title) VALUES ('c1', 'one');",
                )
            })
            .expect("the 362 shape");
        assert!(
            !first
                .column_names("chat_conversations")
                .expect("columns")
                .iter()
                .any(|name| name == "goal")
        );
        drop(first);

        let upgraded = Db::open(&path).expect("the upgrade opens");
        assert_eq!(upgraded.schema_version().expect("version"), SCHEMA_VERSION);
        assert!(
            upgraded
                .column_names("chat_conversations")
                .expect("columns")
                .iter()
                .any(|name| name == "goal"),
            "a conversation can now hold its own goal"
        );
        let legacy: i64 = upgraded
            .with_conn(|conn| {
                conn.query_row(
                    "SELECT COUNT(*) FROM settings WHERE key = 'goal.objective'",
                    [],
                    |row| row.get(0),
                )
            })
            .expect("a count");
        assert_eq!(legacy, 0, "the daemon-wide goal is gone");
        let existing: Option<String> = upgraded
            .with_conn(|conn| {
                conn.query_row(
                    "SELECT goal FROM chat_conversations WHERE id = 'c1'",
                    [],
                    |row| row.get(0),
                )
            })
            .expect("a row");
        assert_eq!(
            existing, None,
            "an existing conversation starts with no goal"
        );
    }

    #[test]
    fn setup_state_round_trips_and_rejects_junk() {
        assert_eq!(
            SetupState::parse("setup").expect("setup parses"),
            SetupState::Setup
        );
        assert_eq!(
            SetupState::parse("ready").expect("ready parses"),
            SetupState::Ready
        );
        assert!(matches!(
            SetupState::parse("onboarding"),
            Err(DbError::UnexpectedSetupState { .. })
        ));
        assert_eq!(SetupState::Setup.as_str(), "setup");
        assert_eq!(SetupState::Ready.as_str(), "ready");
    }

    /// Migration 0029 adds the four memory-tier tables. `TABLES` is what the
    /// doctor page compares a live file against, so a table that exists in the
    /// migration and not in that list reads as a missing table on a healthy host.
    #[test]
    fn migration_0029_adds_the_memory_tier_tables() {
        let db = Db::open_in_memory().expect("a database");
        let present = db.table_names().expect("tables");
        for table in [
            "mem_entries",
            "mem_intents",
            "mem_intents_fires",
            "mem_sweeps",
        ] {
            assert!(TABLES.contains(&table), "{table} is missing from TABLES");
            assert!(
                present.iter().any(|name| name == table),
                "{table} was not created by the migration"
            );
        }
        assert_eq!(db.schema_version().expect("version"), SCHEMA_VERSION);
        assert_eq!(TABLES.len(), 40, "the list and the schema agree on arity");
    }

    /// Migration 0031 adds the trigger tables, and `TABLES` names both.
    #[test]
    fn migration_thirty_one_adds_the_trigger_tables() {
        let db = Db::open_in_memory().expect("a database");
        let present = db.table_names().expect("tables");
        for table in ["triggers", "trigger_fires"] {
            assert!(TABLES.contains(&table), "{table} is missing from TABLES");
            assert!(
                present.iter().any(|name| name == table),
                "{table} was not created by the migration"
            );
        }
        assert_eq!(db.schema_version().expect("version"), SCHEMA_VERSION);
        assert_eq!(TABLES.len(), 40, "the list and the schema agree on arity");
    }

    /// Every migration after 42 has to apply to a file an older binary left at
    /// 42, not only to a fresh one. This file is rolled back the way a 42 binary
    /// left it - the rows, both talk tables and the source column gone - and then
    /// reopened. The runner applies `version > MAX(version)`, so the rows must go
    /// together: leaving 0044 in place would hide 0043 from the runner.
    #[test]
    fn migrations_after_forty_two_apply_to_a_forty_two_file() {
        let dir = tempfile::tempdir().expect("temp dir");
        let path = dir.path().join("v42.db");
        Db::open(&path).expect("first open");
        {
            let conn = rusqlite::Connection::open(&path).expect("raw open");
            conn.execute("DELETE FROM schema_migrations WHERE version >= 43", [])
                .expect("drop the rows");
            conn.execute_batch(
                "DROP TABLE IF EXISTS talk_turns;
                 DROP TABLE IF EXISTS talk_sessions;
                 ALTER TABLE jobs DROP COLUMN source;
                 ALTER TABLE chat_conversations DROP COLUMN goal;",
            )
            .expect("drop the schema the newer migrations added");
        }
        let db = Db::open(&path).expect("an upgrade from 42 must not fail");
        assert_eq!(db.schema_version().expect("version"), SCHEMA_VERSION);
        let present = db.table_names().expect("tables");
        for table in ["talk_sessions", "talk_turns"] {
            assert!(
                present.iter().any(|name| name == table),
                "{table} was not created by the upgrade"
            );
        }
        assert!(
            db.column_names("jobs")
                .expect("columns")
                .iter()
                .any(|name| name == "source"),
            "the upgrade adds the source column"
        );
        assert_eq!(
            db.applied_migration_count().expect("count"),
            MIGRATIONS.len() as i64,
            "the upgrade leaves one row per migration"
        );
    }
}

#[cfg(test)]
mod schema_gate_tests {
    use super::{MIGRATIONS, SCHEMA_VERSION};

    /// The gate and the migration list are two halves of one promise, and moving
    /// only one of them is exactly how build 188's first deploy crash-looped on
    /// its own database: 0036 applied, the gate still said 35, and every boot
    /// refused the file it had just written.
    ///
    /// This is a compile-time fact written as a test so a reviewer sees it.
    #[test]
    fn schema_version_matches_the_last_migration() {
        let last = MIGRATIONS.last().expect("a migration list").version;
        assert_eq!(
            SCHEMA_VERSION, last,
            "SCHEMA_VERSION must equal the last migration's version"
        );
    }
}

/// Read a settings value that may have been stored as bytes.
///
/// SQLite keeps a BLOB unchanged even in a `TEXT` column, so a value written as raw bytes
/// stays a BLOB and every reader that asks for a string fails on it with
/// "Invalid column type Blob at index: 0, name: value". That failure is not cosmetic: the
/// provider catalog lives in these rows, so the model picker reads as empty and the daemon
/// answers 503 rather than listing anything.
///
/// The bytes are a UTF-8 JSON document in every case observed, so the honest read is to
/// decode them. Treating a blob as unreadable instead would mean one bad write takes the
/// whole settings surface down, which is what happened.
#[must_use]
pub fn settings_value_to_text(value: rusqlite::types::Value) -> String {
    use rusqlite::types::Value;
    match value {
        Value::Text(text) => text,
        Value::Blob(bytes) => String::from_utf8_lossy(&bytes).into_owned(),
        Value::Integer(number) => number.to_string(),
        Value::Real(number) => number.to_string(),
        Value::Null => String::new(),
    }
}
