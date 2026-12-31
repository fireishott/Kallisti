//! Turns: the durable event log, the worker lease, and the live fan-out.
//!
//! A turn is a row in `jobs` plus a growing series of rows in `job_events`. That
//! is the whole state machine, and it is in SQLite rather than in this process
//! for one reason: the device surface acks a turn with `202` before the provider
//! has said anything, so the record of what happened has to outlive the request
//! that started it.
//!
//! Four rules are enforced here rather than in a handler, because each one is a
//! race a handler cannot win on its own:
//!
//! 1. **The claim is one statement.** `UPDATE ... WHERE status = 'queued'` stamps
//!    `claimed_at`, `lease_expires_at = now + 60s` and `attempts + 1`. The second
//!    worker to try changes zero rows and gives up.
//! 2. **Event appends are guarded.** Every append is
//!    `INSERT ... SELECT ... WHERE EXISTS (job still queued or running)`, so a
//!    terminal frame can never be followed by a delta, even when cancellation
//!    lands between two provider fragments.
//! 3. **A terminal frame is written in the same transaction as the status
//!    change.** Readers therefore never see `succeeded` without its `done`.
//! 4. **`seq` is per job and never reused.** Pruning deletes old rows and keeps
//!    `MAX(seq)` alive, so the counter is `MAX(seq) + 1` and a client can tell
//!    what it missed from the ids alone. A client whose resume point is older
//!    than the oldest retained row is told so, and gets a snapshot URL instead of
//!    a silently partial stream.
//!
//! The provider call never runs on a worker that also writes: the stream sink
//! pushes fragments into an unbounded channel, and one blocking task owns every
//! database write for that job. That is what keeps a slow provider from holding
//! the SQLite mutex, and what makes the deltas ordered without a lock on the
//! request path.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use core_runtime::prompt::{PromptInputs, compile};
use core_runtime::provider::SecretRef;
use rusqlite::{Connection, OptionalExtension, params};
use tokio::sync::{broadcast, mpsc};
use uuid::Uuid;

use crate::auth::{format_timestamp, now, parse_timestamp};
use crate::db::{Db, DbError};
use crate::onboarding::{SETTING_MODEL, SETTING_PROVIDER_BASE_URL, SETTING_PROVIDER_KEY_REF};
use crate::persona::PersonaConfig;

/// How many events one job keeps by default. Older rows are pruned as new ones
/// land; `seq` keeps climbing.
pub const DEFAULT_SSE_BUFFER: usize = 512;

/// The environment variable that overrides [`DEFAULT_SSE_BUFFER`].
pub const SSE_BUFFER_ENV: &str = "KALLISTI_SSE_BUFFER";

/// How many reasoning frames one job keeps, separately from [`DEFAULT_SSE_BUFFER`].
///
/// Reasoning is the one frame kind that grows without bound relative to the
/// answer and is worth almost nothing on a resume. A provider that streams a
/// train of thought sends it in very small fragments: a measured turn on
/// MiniMax-M3.1-Flash wrote 8,188 reasoning frames averaging 12.8 characters
/// each - 105,209 characters of thinking against three frames of answer. When
/// both kinds share one retention number, the thinking spends the whole window
/// before the answer starts, and the frames a reconnecting phone actually needs
/// (the deltas, the tool records, the round markers) are the first pruned away.
///
/// A separate, smaller budget is what stops that. This is a tail, not a
/// transcript: enough for a client that attached late to show the current
/// thought, and no pretence of being all of it. The whole of it is still summed
/// onto the transcript row, which is what the operator reads after the turn.
pub const DEFAULT_REASONING_BUFFER: usize = 256;

/// The environment variable that overrides [`DEFAULT_REASONING_BUFFER`].
pub const REASONING_BUFFER_ENV: &str = "KALLISTI_SSE_REASONING_BUFFER";

/// Worker lease, in seconds. A claim that is not finished inside this window is
/// expirable by a later sweeper; P8 never re-claims a live job.
pub const LEASE_SECONDS: i64 = 60;

/// How long a device session lives before the device has to start a new one.
pub const SESSION_TTL: Duration = Duration::from_secs(24 * 60 * 60);

/// The model a phone's picker just chose, waiting for the turn that will use it.
///
/// `POST /v1/models` has written the daemon default since the control surface
/// existed, and a default is a thing every chat shares. This row is the pin that
/// write actually meant: taken by the next turn, cleared as it is taken, and
/// recorded on that turn's conversation so the chat keeps it afterwards.
pub const SETTING_PENDING_MODEL: &str = "device.model_pending";

/// Where a turn came from, when the client names nothing.
pub const DEFAULT_SOURCE: &str = "phone";

/// The origins a job may record.
///
/// A closed set on purpose: `source` is read by an operator looking at a row,
/// not by a decision, and a free-text column would collect `watchOS`, `Watch`
/// and `watch ` as three different origins.
pub const SOURCES: [&str; 4] = ["phone", "watch", "browser", "cli"];

/// The origin a word names, or [`DEFAULT_SOURCE`] when it names none of them.
///
/// Unknown is not an error here: a client that invents a word should still get
/// its turn, and the row it leaves is the value every turn had before the column.
#[must_use]
pub fn normalise_source(value: &str) -> &'static str {
    let value = value.trim();
    for known in SOURCES {
        if known.eq_ignore_ascii_case(value) {
            return known;
        }
    }
    DEFAULT_SOURCE
}

/// Which frame this is. The names are the wire names and the stored kinds, and
/// they are the same names the browser's turn stream sends for the same events.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FrameKind {
    /// The turn opened: which model is about to answer, and in which chat.
    ///
    /// The first frame of a turn, so a phone that attaches mid-way, or resumes
    /// after a background, can draw the header from the stream instead of
    /// guessing it from the next delta.
    Start,
    /// A step of the turn is starting: a tool call, a delegation, a plan beat.
    Step,
    /// A step finished, with its verdict and how long it took.
    StepResult,
    /// Files a step changed, in the shape the phone draws.
    Diff,
    /// A page a step wrote, ready for the phone to render.
    Page,
    /// The turn is waiting on the operator's answer to one question.
    Ask,
    /// A command is parked until a person allows or denies it.
    Approval,
    /// One assistant text fragment.
    Delta,
    /// One fragment of the model's own reasoning, when the provider streams one.
    Reasoning,
    /// One tool call that ran: its name, its arguments, its output, and whether
    /// it reported a failure.
    Tool,
    /// The turn finished, with the assembled text and the usage.
    Done,
    /// The turn failed.
    Error,
    /// The turn was cancelled.
    Cancelled,
    /// The turn asked the operator a question and is waiting on the answer.
    ///
    /// Not terminal: the turn is parked, not finished. The payload carries the
    /// request, and its `answer` is null until somebody settles it, after which the
    /// same kind is written again with the answer filled in. A client that missed
    /// the first frame can read the second one and still draw the card.
    Asked,
    /// A round is starting, before the model has said anything.
    ///
    /// The longest silence in a turn is the model call. Without this frame a
    /// surface can only say "streaming", which is the same thing it says while a
    /// command runs, while a turn waits on a person, and while nothing at all is
    /// happening. The count is the round about to run and whether it may still
    /// call tools, so a reader can tell thinking from working.
    Round,
    /// A file that landed on the reply this turn is writing.
    ///
    /// The transcript renders an attachment chip from the rows it loads, and the
    /// bubble a phone is watching arrived over the stream: no rows, no chip. This
    /// frame carries the four fields the chip needs and is journalled, so a
    /// reconnect replays it rather than losing it.
    Attachment,
    /// A tool call is about to run.
    ///
    /// [`FrameKind::Tool`] is a receipt: it lands after the call returned. A
    /// surface that wants to say "running `pytest`" while pytest runs needs to
    /// hear about the call first, otherwise the only trace of a two-minute
    /// command is the silence before its output.
    ToolStart,
    /// Output from a call that is still running.
    ///
    /// Live only, never journalled: a command can print megabytes, and a reader
    /// that reconnects reads the finished [`FrameKind::Tool`] frame, which
    /// carries the whole output the turn stored. This is the streaming view, not
    /// a second copy of the record.
    ToolOutput,
    /// One clause of the answer, already spoken.
    ///
    /// Live only, never journalled, and only on a stream that asked for audio: a
    /// reader that did not ask must see the same frames it always saw. The payload
    /// is `{turnID, index, mime, b64, text}`, one WAV per clause in the order the
    /// voice says them, so the first words are heard while the rest is written.
    SpeakClause,
}

impl FrameKind {
    /// Every kind, so a client can learn the vocabulary from `/v1/version`
    /// instead of pinning a build number.
    pub const ALL: [Self; 19] = [
        Self::Start,
        Self::Step,
        Self::StepResult,
        Self::Diff,
        Self::Page,
        Self::Ask,
        Self::Approval,
        Self::Delta,
        Self::Reasoning,
        Self::Tool,
        Self::Done,
        Self::Error,
        Self::Cancelled,
        Self::Asked,
        Self::Round,
        Self::ToolStart,
        Self::ToolOutput,
        Self::Attachment,
        Self::SpeakClause,
    ];

    /// The storage and wire spelling.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Start => "turn.start",
            Self::Step => "turn.step",
            Self::StepResult => "turn.step.result",
            Self::Diff => "turn.artifact.diff",
            Self::Page => "turn.artifact.page",
            Self::Ask => "turn.ask",
            Self::Approval => "turn.approval",
            Self::Delta => "delta",
            Self::Reasoning => "reasoning",
            Self::Tool => "tool",
            Self::Done => "done",
            Self::Error => "error",
            Self::Cancelled => "cancelled",
            Self::Asked => "asked",
            Self::Round => "round",
            Self::ToolStart => "tool_start",
            Self::ToolOutput => "tool_output",
            Self::Attachment => "attachment",
            Self::SpeakClause => "speak.clause",
        }
    }

    /// Parse the stored spelling. Anything else is a corrupt row.
    #[must_use]
    pub fn parse(text: &str) -> Option<Self> {
        match text {
            "turn.start" => Some(Self::Start),
            "turn.step" => Some(Self::Step),
            "turn.step.result" => Some(Self::StepResult),
            "turn.artifact.diff" => Some(Self::Diff),
            "turn.artifact.page" => Some(Self::Page),
            "turn.ask" => Some(Self::Ask),
            "turn.approval" => Some(Self::Approval),
            "delta" => Some(Self::Delta),
            "reasoning" => Some(Self::Reasoning),
            "tool" => Some(Self::Tool),
            "done" => Some(Self::Done),
            "error" => Some(Self::Error),
            "cancelled" => Some(Self::Cancelled),
            "asked" => Some(Self::Asked),
            "round" => Some(Self::Round),
            "tool_start" => Some(Self::ToolStart),
            "tool_output" => Some(Self::ToolOutput),
            "attachment" => Some(Self::Attachment),
            "speak.clause" => Some(Self::SpeakClause),
            _ => None,
        }
    }

    /// Whether this frame ends the stream. The last frame of a job is always one
    /// of the three terminal kinds.
    #[must_use]
    pub const fn is_terminal(self) -> bool {
        !matches!(
            self,
            Self::Start
                | Self::Step
                | Self::StepResult
                | Self::Diff
                | Self::Page
                | Self::Ask
                | Self::Approval
                | Self::Delta
                | Self::Reasoning
                | Self::Tool
                | Self::Attachment
                | Self::Asked
                | Self::Round
                | Self::ToolStart
                | Self::ToolOutput
                | Self::SpeakClause
        )
    }

    /// The job status a terminal frame moves the job to.
    const fn terminal_status(self) -> Option<&'static str> {
        match self {
            Self::Start
            | Self::Step
            | Self::StepResult
            | Self::Diff
            | Self::Page
            | Self::Ask
            | Self::Approval
            | Self::Delta
            | Self::Reasoning
            | Self::Tool
            | Self::Attachment
            | Self::Asked
            | Self::Round
            | Self::ToolStart
            | Self::ToolOutput
            | Self::SpeakClause => None,
            Self::Done => Some("succeeded"),
            Self::Error => Some("failed"),
            Self::Cancelled => Some("cancelled"),
        }
    }

    /// The frame that ends a job already in `status`: the inverse of
    /// [`FrameKind::terminal_status`].
    ///
    /// `None` for a status that is not terminal, so a reader can never
    /// synthesise a frame for a job that may still be written to.
    #[must_use]
    pub fn terminal_for_status(status: &str) -> Option<Self> {
        match status {
            "succeeded" => Some(Self::Done),
            "failed" => Some(Self::Error),
            "cancelled" => Some(Self::Cancelled),
            _ => None,
        }
    }
}

/// One event, as it is stored and as it goes on the wire.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TurnFrame {
    /// 1-based, monotonic per job.
    pub seq: i64,
    /// Which frame this is.
    pub kind: FrameKind,
    /// The `data:` payload.
    pub data: serde_json::Value,
}

impl TurnFrame {
    /// `true` when this frame ends its job.
    #[must_use]
    pub const fn is_terminal(&self) -> bool {
        self.kind.is_terminal()
    }
}

/// What a worker fragment turns into, before it is written.
#[derive(Debug)]
enum Signal {
    /// One provider text fragment.
    Delta(String),
    /// One fragment of the model's own reasoning.
    Reasoning(String),
    /// One tool call that ran.
    /// One file that landed on the reply.
    Attached {
        /// The attachment row id.
        id: String,
        /// The stored file name.
        name: String,
        /// Stored byte count.
        size: u64,
        /// What the daemon will serve it as.
        media_type: String,
    },
    Tool {
        /// The tool name.
        name: String,
        /// The arguments it was called with, as JSON.
        arguments: String,
        /// What it returned.
        output: String,
        /// Whether it reported a failure.
        is_error: bool,
    },
    /// A call parked for approval, before it has run.
    Approval {
        /// The approval row id the decision goes back with.
        approval_id: String,
        /// The tool that will run.
        tool: String,
        /// Its arguments, as JSON.
        arguments: String,
        /// The approval role's reading, when one is pinned.
        reason: Option<String>,
        /// When the call parked.
        created_at: String,
    },
    /// The turn asked a question and is now blocked waiting on the answer.
    Asked {
        /// What the model asked.
        request: crate::web::clarify::Request,
    },
    /// A round is starting, before the model has said anything.
    Round {
        /// Which round is starting, one-based.
        round: usize,
        /// The turn's tool budget.
        max_rounds: usize,
        /// Whether that round may still call tools.
        tools_allowed: bool,
    },
    /// A tool call is about to run, before it has produced anything.
    ToolStart {
        /// The tool name.
        name: String,
        /// The arguments it was called with, as JSON.
        arguments: String,
    },
    /// Output from a call that is still running. Live only.
    ToolOutput {
        /// The tool that is writing.
        name: String,
        /// What it wrote, this chunk.
        chunk: String,
    },
    /// The question was settled, by this device or by another surface.
    Answered {
        /// What the model asked.
        request: crate::web::clarify::Request,
        /// What the operator decided.
        answer: crate::web::clarify::Answer,
    },
    /// The provider finished.
    Done {
        /// The assembled reply.
        text: String,
        /// The usage the provider reported, as JSON.
        usage: serde_json::Value,
        /// Whether the tool budget, not the model, ended the turn.
        capped: bool,
        /// Whether the engine took the tools away early on purpose and the model
        /// wrote the answer itself.
        ///
        /// A separate fact from `capped`, not a shade of it, and it has to cross
        /// this boundary or the column is dead: the transcript row is written
        /// from this signal, so a field the signal does not carry can never be
        /// recorded no matter what the turn loop decided.
        wrapped_up: bool,
        /// How many tool rounds ran.
        rounds: u64,
        /// Wall time from the first round to the last byte.
        duration_ms: u64,
        /// The prompt size of the turn's last round trip, which is how full the
        /// window actually was. `None` when the loop could not measure it.
        ///
        /// Carried on the signal because the transcript row is written from this
        /// signal alone: the turn loop computed this figure and the value was
        /// dropped here for as long as the field existed, so every phone turn
        /// recorded `context_tokens = NULL` and the footer's context reading was
        /// blank on the device lane while the browser's was not.
        context_tokens: Option<u64>,
    },
    /// The provider failed.
    Failed {
        /// Stable code, from `LlmError::kind`.
        code: String,
        /// Human-readable detail.
        message: String,
    },
}

/// One job, as the worker and the routes need it.
#[derive(Debug, Clone)]
pub struct JobRow {
    /// Row id.
    pub id: String,
    /// Owning device, when it has one.
    pub device_id: Option<String>,
    /// Owning session, when it has one.
    pub session_id: Option<String>,
    /// The job status.
    pub status: String,
    /// The prompt this job was created for.
    pub request_text: Option<String>,
    /// The conversation this turn writes into, when it named one.
    ///
    /// A queued task needs it to land on the right transcript, and a drain needs
    /// it to know which transcript is busy.
    pub conversation_id: Option<String>,
    /// How many turns downstream of the operator this one is.
    pub chain_depth: i64,
}

/// One session row.
#[derive(Debug, Clone)]
pub struct SessionRow {
    /// Row id.
    pub id: String,
    /// Owning device.
    pub device_id: Option<String>,
    /// RFC 3339 expiry.
    pub expires_at: String,
    /// Set when the session was revoked.
    pub revoked_at: Option<String>,
}

/// One turn, as `GET /v1/sessions/{id}` reports it.
#[derive(Debug, Clone)]
pub struct TurnRow {
    /// Job id.
    pub job_id: String,
    /// Job status.
    pub status: String,
    /// When the job was created.
    pub created_at: String,
    /// When it finished, if it did.
    pub finished_at: Option<String>,
    /// The assembled reply, or the partial text of a turn that did not finish.
    pub text: String,
}

/// The provider settings a turn needs, read from `settings` at turn time.
#[derive(Debug, Clone)]
pub struct ProviderConfig {
    /// The registry id of the provider that serves this model.
    ///
    /// Carried so a caller can ask the *right* provider for a window or a shape
    /// instead of asking the primary: the composer can move a conversation to a
    /// second provider, and a phone turn must claim that provider's numbers.
    pub provider_id: String,
    /// OpenAI-compatible base URL.
    pub base_url: String,
    /// `env:NAME`, never a value.
    pub key_ref: SecretRef,
    /// The default model id.
    pub model: String,
    /// Which request shape this endpoint serves this model in.
    ///
    /// Read from the same per-provider probe row the browser reads, so a phone
    /// turn and a browser turn ask the same endpoint the same way. A row that
    /// does not name the shape leaves the OpenAI shape standing, which is what
    /// every provider here spoke before the field existed.
    pub dialect: core_domain::ApiDialect,
    /// Whether this endpoint must be asked to split reasoning from the answer.
    ///
    /// Read off the same registry entry as the dialect, so a phone turn asks the
    /// endpoint the same question a browser turn does.
    pub reasoning_split: bool,
    /// Whether this endpoint is the vendor's own API rather than a gateway. Read
    /// off the same entry for the same reason: a phone turn and a browser turn
    /// must send the same headers to the same provider.
    pub direct: bool,
    /// The cloud project an Antigravity turn is billed to, when the account's
    /// login discovered one.
    pub project: Option<String>,
    /// The header this endpoint wants on every request, when it wants one.
    ///
    /// Read off the same registry entry as the dialect, so a phone turn asks
    /// the endpoint the same way a browser turn does.
    pub session_header: Option<String>,
}

/// Everything about a turn that is decided before it starts.
///
/// The browser decides the same things in `web::routes::spawn_turn`; this is the
/// device's copy of that decision, resolved by the handler from the engine so the
/// hub itself stays a worker rather than a settings reader.
#[derive(Debug, Clone)]
pub struct TurnPolicy {
    /// Where a tool may work, and how much it may do there.
    pub sandbox: crate::tools::Sandbox,
    /// What happens to a call that is not simply run.
    pub approval_policy: crate::onboarding::permissions::ApprovalPolicy,
    /// Whether a turn may call tools at all.
    pub tools: bool,
    /// How many tool rounds it may take before the last one must answer.
    pub max_rounds: usize,
    /// The most a long-job turn may be raised to, resolved from
    /// `tools.goal_rounds_ceiling`.
    ///
    /// Separate from `max_rounds` because it bounds a different number: the
    /// budget above is what an ordinary turn gets, and this only caps the raise
    /// a turn that explicitly asked for a long job is handed.
    pub goal_rounds_ceiling: usize,
    /// How many tokens a device turn's prompt may occupy before the loop cuts
    /// tool results to fit. Resolved from the registry the same way the browser
    /// resolves it, so a phone turn protects the same window.
    pub context_budget: Option<u64>,
    /// Whether reasoning frames go out.
    pub show_reasoning: bool,
    /// Whether tool frames go out.
    pub show_tool_log: bool,
    /// Whether the operator's dispatch switch is on.
    ///
    /// The switch alone is not enough to dispatch: the desk is built only when the
    /// sandbox is Full and the turn owns an answer row to count children against.
    pub agents_enabled: bool,
}

impl Default for TurnPolicy {
    /// The narrowest policy: a read-only workspace, writes refused rather than
    /// parked, tools on, the documented round budget, and both displays on. A
    /// caller that has no engine to read gets this rather than a permissive
    /// guess.
    fn default() -> Self {
        Self {
            sandbox: crate::tools::Sandbox::new(
                std::path::PathBuf::from("."),
                crate::onboarding::permissions::SandboxMode::ReadOnly,
            ),
            approval_policy: crate::onboarding::permissions::ApprovalPolicy::Ask,
            tools: true,
            max_rounds: crate::tools::DEFAULT_TOOL_ROUNDS,
            goal_rounds_ceiling: crate::tools::DEFAULT_GOAL_ROUNDS_CEILING,
            // No engine, no window: the loop runs exactly as it did before the
            // budget existed rather than cutting a result against a guess.
            context_budget: None,
            show_reasoning: true,
            show_tool_log: true,
            agents_enabled: false,
        }
    }
}

impl TurnPolicy {
    /// Resolve the policy from the settings the dashboard last saved.
    ///
    /// Every read is resolved the way the browser resolves it, and a read that
    /// fails falls back to the narrow end rather than the permissive one: an
    /// unreadable sandbox row is read-only, and an unreadable approval row asks.
    #[must_use]
    pub fn from_engine(engine: &crate::onboarding::SetupEngine) -> Self {
        let workspace = engine
            .workspace_path()
            .unwrap_or_else(|_| std::path::PathBuf::from("."));
        let permissions = engine.permissions().ok();
        let mode = permissions
            .map(|permissions| permissions.sandbox_mode)
            .unwrap_or(crate::onboarding::permissions::SandboxMode::ReadOnly);
        let approval_policy = permissions
            .map(|permissions| permissions.approval_policy)
            .unwrap_or(crate::onboarding::permissions::ApprovalPolicy::Ask);
        let setting = |key: &str| engine.setting(key).ok().flatten();
        // A phone can start background work too, and it lands in the same jobs
        // table and the same log directory as the browser's.
        let desk = std::sync::Arc::new(crate::process::Desk::new(engine.db().clone(), &workspace));
        // The same files the prompt block at turn start reads. Without this the
        // device lane lists `memory_manage` and can never write through it, so the
        // refusal at dispatch reads to the model as a permission problem.
        let memory = std::sync::Arc::new(
            crate::selfmemory::Access::new(&engine.paths().state_dir).with_db(engine.db().clone()),
        );
        Self {
            sandbox: crate::tools::Sandbox::new(workspace, mode)
                .with_processes(desk)
                .with_memory(memory)
                // A phone turn delegates to the same configured harness the
                // browser does.
                .with_harness(crate::tools::harness::config(engine.db())),
            approval_policy,
            tools: crate::tools::enabled(setting(crate::tools::SETTING_TOOLS_ENABLED).as_deref()),
            max_rounds: crate::tools::max_rounds(
                setting(crate::tools::SETTING_TOOL_ROUNDS).as_deref(),
            ),
            goal_rounds_ceiling: crate::tools::goal_rounds_ceiling(
                setting(crate::tools::SETTING_GOAL_ROUNDS_CEILING).as_deref(),
            ),
            // The same window the browser sizes against, resolved through the
            // registry entry the model pin names. A device turn that ignored the
            // budget would be the one surface where a long tool turn overflows.
            context_budget: crate::web::chat::context_budget_for(
                engine,
                setting(crate::web::chat::SETTING_CONTEXT_SHARE).as_deref(),
            ),
            show_reasoning: crate::web::chat::show_reasoning(
                setting(crate::web::chat::SETTING_SHOW_REASONING).as_deref(),
            ),
            show_tool_log: crate::web::chat::show_tool_log(
                setting(crate::web::chat::SETTING_SHOW_TOOL_LOG).as_deref(),
            ),
            agents_enabled: crate::subagents::enabled(
                setting(crate::subagents::SETTING_AGENTS_ENABLED).as_deref(),
            ),
        }
    }
}

/// The environment lookup a hub resolves `env:NAME` against. Injected so a test
/// can prove the turn path without mutating the process environment.
pub type KeyLookup = Arc<dyn Fn(&str) -> Option<String> + Send + Sync>;

/// The turn store: one database handle, one retention number per frame kind.
#[derive(Clone)]
pub struct TurnStore {
    db: Db,
    buffer: usize,
    reasoning_buffer: usize,
}

impl TurnStore {
    /// Wrap the state database. `buffer` is the per-job retention for the frames
    /// a resume needs, and reasoning keeps [`DEFAULT_REASONING_BUFFER`] of its
    /// own. [`Self::with_reasoning_buffer`] changes that second number.
    #[must_use]
    pub fn new(db: Db, buffer: usize) -> Self {
        Self {
            db,
            buffer: buffer.max(1),
            reasoning_buffer: DEFAULT_REASONING_BUFFER.max(1),
        }
    }

    /// Set how many reasoning frames a job keeps.
    ///
    /// Reasoning is pruned on its own budget rather than the shared one so a
    /// long train of thought cannot evict the answer. This is a builder because
    /// almost every caller wants the default and only the env-driven
    /// construction and the tests differ.
    #[must_use]
    pub fn with_reasoning_buffer(mut self, reasoning_buffer: usize) -> Self {
        self.reasoning_buffer = reasoning_buffer.max(1);
        self
    }

    /// The configured retention.
    #[must_use]
    pub fn buffer(&self) -> usize {
        self.buffer
    }

    /// The configured reasoning retention.
    #[must_use]
    pub fn reasoning_buffer(&self) -> usize {
        self.reasoning_buffer
    }

    /// The database underneath.
    #[must_use]
    pub fn db(&self) -> &Db {
        &self.db
    }

    /// Retention from the environment, with the documented default.
    #[must_use]
    pub fn buffer_from_env() -> usize {
        std::env::var(SSE_BUFFER_ENV)
            .ok()
            .and_then(|value| value.trim().parse::<usize>().ok())
            .unwrap_or(DEFAULT_SSE_BUFFER)
            .max(1)
    }

    /// Reasoning retention from the environment, with the documented default.
    #[must_use]
    pub fn reasoning_buffer_from_env() -> usize {
        std::env::var(REASONING_BUFFER_ENV)
            .ok()
            .and_then(|value| value.trim().parse::<usize>().ok())
            .unwrap_or(DEFAULT_REASONING_BUFFER)
            .max(1)
    }

    /// Both retentions from the environment, in one call.
    ///
    /// The two numbers are read together because a store built from one and not
    /// the other is a store whose reasoning budget silently reverts to the
    /// default: the operator sets an env var and nothing happens.
    #[must_use]
    pub fn from_env(db: Db) -> Self {
        Self::new(db, Self::buffer_from_env())
            .with_reasoning_buffer(Self::reasoning_buffer_from_env())
    }

    /// Create one queued job.
    pub fn create_job(
        &self,
        device_id: &str,
        session_id: &str,
        idempotency_key: Option<&str>,
        request_text: &str,
    ) -> Result<String, DbError> {
        self.create_job_in(
            device_id,
            session_id,
            idempotency_key,
            request_text,
            None,
            0,
            DEFAULT_SOURCE,
        )
    }

    /// Create one queued job that records what it belongs to.
    ///
    /// `conversation` and `depth` are what a queued task needs: the transcript it
    /// must land on, and how far down a continuation chain it is. An operator's own
    /// turn passes `None` and zero, which is the row this table always held.
    // Seven inputs and the id it returns. A parameter struct would be one more
    // type for two callers and would hide the two fields that are new here.
    #[allow(clippy::too_many_arguments)]
    pub fn create_job_in(
        &self,
        device_id: &str,
        session_id: &str,
        idempotency_key: Option<&str>,
        request_text: &str,
        conversation: Option<&str>,
        depth: i64,
        source: &str,
    ) -> Result<String, DbError> {
        let id = Uuid::now_v7().to_string();
        let source = normalise_source(source);
        self.db.with_conn(|conn| {
            conn.execute(
                "INSERT INTO jobs
                     (id, kind, status, device_id, session_id, idempotency_key, request_text, \
                      conversation_id, chain_depth, source)
                 VALUES (?1, 'chat', 'queued', ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
                params![
                    id,
                    device_id,
                    session_id,
                    idempotency_key,
                    request_text,
                    conversation,
                    depth,
                    source
                ],
            )?;
            Ok(())
        })?;
        Ok(id)
    }

    /// The origin recorded on one job.
    ///
    /// An unreadable row answers `phone`, which is the value every turn had
    /// before the column existed: a stream that cannot say where a turn came from
    /// is not a reason to drop the frame that announces it.
    #[must_use]
    pub fn job_source(&self, job_id: &str) -> String {
        self.db
            .with_conn(|conn| {
                conn.query_row(
                    "SELECT source FROM jobs WHERE id = ?1",
                    params![job_id],
                    |row| row.get::<_, String>(0),
                )
                .optional()
            })
            .ok()
            .flatten()
            .unwrap_or_else(|| DEFAULT_SOURCE.to_owned())
    }

    /// Move this job's lease forward.
    ///
    /// The claim stamps a sixty-second lease, and nothing used to renew it: a turn
    /// that ran eleven minutes looked dead to every reader of the row from its
    /// second minute on. `deploy.sh` is one of those readers, so a deploy killed
    /// the turn it was told nobody was running. Renewing while the turn works is
    /// what makes the lease mean "a worker is here" instead of "a worker started".
    pub fn renew(&self, job_id: &str) -> Result<(), DbError> {
        renew_lease(&self.db, job_id)
    }

    /// The job a client already created for this `(device, key)` pair.
    pub fn find_idempotent(
        &self,
        device_id: &str,
        idempotency_key: &str,
    ) -> Result<Option<String>, DbError> {
        self.db.with_conn(|conn| {
            conn.query_row(
                "SELECT id FROM jobs WHERE device_id = ?1 AND idempotency_key = ?2",
                params![device_id, idempotency_key],
                |row| row.get(0),
            )
            .optional()
        })
    }

    /// Claim a queued job and stamp the lease. `false` means somebody else has
    /// it, or it is no longer queued.
    pub fn claim(&self, job_id: &str) -> Result<bool, DbError> {
        let lease = format!("+{LEASE_SECONDS} seconds");
        let changed = self.db.with_conn(|conn| {
            conn.execute(
                "UPDATE jobs \
                    SET status = 'running', \
                        attempts = attempts + 1, \
                        claimed_at = strftime('%Y-%m-%dT%H:%M:%fZ', 'now'), \
                        lease_expires_at = strftime('%Y-%m-%dT%H:%M:%fZ', 'now', ?2), \
                        updated_at = strftime('%Y-%m-%dT%H:%M:%fZ', 'now') \
                  WHERE id = ?1 AND status = 'queued'",
                params![job_id, lease],
            )
        })?;
        Ok(changed == 1)
    }

    /// Running jobs whose lease has run out.
    ///
    /// A lease is a heartbeat, so a row still `running` past its expiry is a
    /// worker that stopped renewing: the row is the only evidence left that the
    /// turn was ever claimed. Reading them is the first half of a reclaim; the
    /// second half is a decision about who is allowed to take the turn back,
    /// which this daemon has not made yet - the boot sweep settles them as
    /// interrupted instead. Naming them here is what lets that decision be made
    /// against a number rather than a guess.
    pub fn lease_expired_jobs(&self) -> Result<Vec<String>, DbError> {
        self.db.with_conn(|conn| {
            let mut statement = conn.prepare(
                "SELECT id FROM jobs \
                  WHERE status = 'running' \
                    AND lease_expires_at IS NOT NULL \
                    AND lease_expires_at < strftime('%Y-%m-%dT%H:%M:%fZ', 'now') \
                  ORDER BY created_at",
            )?;
            let mut rows = statement.query([])?;
            let mut out = Vec::new();
            while let Some(row) = rows.next()? {
                out.push(row.get(0)?);
            }
            Ok(out)
        })
    }

    /// One job, when it exists.
    pub fn job(&self, job_id: &str) -> Result<Option<JobRow>, DbError> {
        self.db.with_conn(|conn| {
            conn.query_row(
                "SELECT id, device_id, session_id, status, request_text, conversation_id, chain_depth \
                   FROM jobs WHERE id = ?1",
                params![job_id],
                |row| {
                    Ok(JobRow {
                        id: row.get(0)?,
                        device_id: row.get(1)?,
                        session_id: row.get(2)?,
                        status: row.get(3)?,
                        request_text: row.get(4)?,
                        conversation_id: row.get(5)?,
                        chain_depth: row.get(6)?,
                    })
                },
            )
            .optional()
        })
    }

    /// One job's status.
    pub fn status(&self, job_id: &str) -> Result<Option<String>, DbError> {
        self.db.with_conn(|conn| {
            conn.query_row(
                "SELECT status FROM jobs WHERE id = ?1",
                params![job_id],
                |row| row.get(0),
            )
            .optional()
        })
    }

    /// The lowest retained `seq` for a job. `None` means nothing was recorded
    /// yet, which is not the same as "everything was pruned".
    pub fn min_seq(&self, job_id: &str) -> Result<Option<i64>, DbError> {
        self.db.with_conn(|conn| {
            conn.query_row(
                "SELECT MIN(seq) FROM job_events WHERE job_id = ?1",
                params![job_id],
                |row| row.get(0),
            )
            .optional()
            .map(Option::flatten)
        })
    }

    /// The highest `seq` a job has written, or `None` when it has written none.
    ///
    /// What a fresh connection to a running turn needs: it has no resume point,
    /// so it should watch from here rather than be told its position is stale.
    pub fn max_seq(&self, job_id: &str) -> Result<Option<i64>, DbError> {
        self.db.with_conn(|conn| {
            conn.query_row(
                "SELECT MAX(seq) FROM job_events WHERE job_id = ?1",
                params![job_id],
                |row| row.get(0),
            )
            .optional()
            .map(Option::flatten)
        })
    }

    /// Record how far a client has consumed this turn, and release what it saw.
    ///
    /// An acknowledgement is the client's promise that every frame at or below
    /// `acked_seq` arrived and was rendered, which is what lets the daemon drop
    /// those journal rows instead of holding a whole turn's history for a phone
    /// that may never come back. It only moves forward: a replayed older ack is
    /// ignored rather than rewinding the mark and re-pruning what is gone.
    ///
    /// `Ok(None)` means the job is not this device's. The caller refuses that by
    /// name instead of pretending to have acknowledged something.
    pub fn acknowledge(
        &self,
        job_id: &str,
        device_id: &str,
        acked_seq: i64,
    ) -> Result<Option<i64>, DbError> {
        self.db.with_conn(|conn| {
            let owned: Option<String> = conn
                .query_row(
                    "SELECT id FROM jobs WHERE id = ?1 AND device_id = ?2",
                    params![job_id, device_id],
                    |row| row.get(0),
                )
                .optional()?;
            if owned.is_none() {
                return Ok(None);
            }
            conn.execute(
                "UPDATE jobs SET acked_seq = MAX(acked_seq, ?2), \
                 updated_at = strftime('%Y-%m-%dT%H:%M:%fZ', 'now') WHERE id = ?1",
                params![job_id, acked_seq.max(0)],
            )?;
            conn.execute(
                "DELETE FROM job_events WHERE job_id = ?1 AND seq <= ?2",
                params![job_id, acked_seq.max(0)],
            )?;
            conn.query_row(
                "SELECT acked_seq FROM jobs WHERE id = ?1",
                params![job_id],
                |row| row.get(0),
            )
            .optional()
            .map(Option::flatten)
        })
    }

    /// Every retained event with `seq > after`, ascending.
    pub fn events_after(&self, job_id: &str, after: i64) -> Result<Vec<TurnFrame>, DbError> {
        self.db.with_conn(|conn| {
            let mut statement = conn.prepare(
                "SELECT seq, kind, payload FROM job_events \
                  WHERE job_id = ?1 AND seq > ?2 ORDER BY seq",
            )?;
            let mut rows = statement.query(params![job_id, after])?;
            let mut out = Vec::new();
            while let Some(row) = rows.next()? {
                let seq: i64 = row.get(0)?;
                let kind: String = row.get(1)?;
                let payload: Option<String> = row.get(2)?;
                out.push(TurnFrame {
                    seq,
                    kind: FrameKind::parse(&kind).unwrap_or(FrameKind::Error),
                    data: payload
                        .map(|text| serde_json::from_str(&text).unwrap_or(serde_json::Value::Null))
                        .unwrap_or(serde_json::Value::Null),
                });
            }
            Ok(out)
        })
    }

    /// Append one non-terminal event. `None` means the job was already terminal
    /// and nothing was written, which is the normal way a late delta is dropped.
    pub fn append(
        &self,
        job_id: &str,
        kind: FrameKind,
        data: &serde_json::Value,
    ) -> Result<Option<i64>, DbError> {
        if kind.is_terminal() {
            // A terminal frame goes through `finish`, which moves the status in
            // the same transaction. Reaching this branch is a bug in the caller.
            return Ok(None);
        }
        let payload = data.to_string();
        let buffer = i64::try_from(self.buffer).unwrap_or(i64::MAX);
        let reasoning_buffer = i64::try_from(self.reasoning_buffer).unwrap_or(i64::MAX);
        self.db.with_conn(|conn| {
            let seq: Option<i64> = conn
                .query_row(APPEND_SQL, params![job_id, kind.as_str(), payload], |row| {
                    row.get(0)
                })
                .optional()?;
            if let Some(seq) = seq {
                prune(conn, job_id, seq, buffer, reasoning_buffer)?;
            }
            Ok(seq)
        })
    }

    /// Write the terminal frame and move the status, in one transaction.
    pub fn finish(
        &self,
        job_id: &str,
        kind: FrameKind,
        data: &serde_json::Value,
    ) -> Result<Option<i64>, DbError> {
        let Some(status) = kind.terminal_status() else {
            return Ok(None);
        };
        let payload = data.to_string();
        let buffer = i64::try_from(self.buffer).unwrap_or(i64::MAX);
        let reasoning_buffer = i64::try_from(self.reasoning_buffer).unwrap_or(i64::MAX);
        self.db.with_conn(|conn| {
            finish_transaction(
                conn,
                job_id,
                kind,
                &payload,
                status,
                buffer,
                reasoning_buffer,
            )
        })
    }

    /// The device's live session, or a new one. A device gets one session at a
    /// time so `GET /v1/sessions/{id}` has more than one turn to report.
    pub fn ensure_session(&self, device_id: &str) -> Result<String, DbError> {
        let existing: Option<(String, String)> = self.db.with_conn(|conn| {
            conn.query_row(
                "SELECT id, expires_at FROM sessions \
                  WHERE device_id = ?1 AND revoked_at IS NULL \
                  ORDER BY created_at DESC, id DESC LIMIT 1",
                params![device_id],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .optional()
        })?;
        if let Some((id, expires_at)) = existing {
            let live = parse_timestamp(&expires_at)
                .map(|at| now() < at)
                .unwrap_or(false);
            if live {
                return Ok(id);
            }
        }
        let id = Uuid::now_v7().to_string();
        let expires_at =
            format_timestamp(now() + time::Duration::seconds(SESSION_TTL.as_secs() as i64));
        self.db.with_conn(|conn| {
            conn.execute(
                "INSERT INTO sessions (id, device_id, expires_at, last_seen_at) \
                 VALUES (?1, ?2, ?3, ?4)",
                params![id, device_id, expires_at, format_timestamp(now())],
            )?;
            Ok(())
        })?;
        Ok(id)
    }

    /// One session, when it exists.
    pub fn session(&self, session_id: &str) -> Result<Option<SessionRow>, DbError> {
        self.db.with_conn(|conn| {
            conn.query_row(
                "SELECT id, device_id, expires_at, revoked_at FROM sessions WHERE id = ?1",
                params![session_id],
                |row| {
                    Ok(SessionRow {
                        id: row.get(0)?,
                        device_id: row.get(1)?,
                        expires_at: row.get(2)?,
                        revoked_at: row.get(3)?,
                    })
                },
            )
            .optional()
        })
    }

    /// Every turn of a session, oldest first, with the text to show for it.
    pub fn session_turns(&self, session_id: &str) -> Result<Vec<TurnRow>, DbError> {
        let rows = self.db.with_conn(|conn| {
            let mut statement = conn.prepare(
                "SELECT id, status, created_at, finished_at FROM jobs \
                  WHERE session_id = ?1 ORDER BY created_at, id",
            )?;
            let mut rows = statement.query(params![session_id])?;
            let mut out = Vec::new();
            while let Some(row) = rows.next()? {
                out.push((
                    row.get::<_, String>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, String>(2)?,
                    row.get::<_, Option<String>>(3)?,
                ));
            }
            Ok(out)
        })?;
        let mut turns = Vec::with_capacity(rows.len());
        for (job_id, status, created_at, finished_at) in rows {
            let text = self.reply_text(&job_id)?;
            turns.push(TurnRow {
                job_id,
                status,
                created_at,
                finished_at,
                text,
            });
        }
        Ok(turns)
    }

    /// The reply to show for a job: the `done` payload when there is one, else
    /// the retained deltas joined.
    pub fn reply_text(&self, job_id: &str) -> Result<String, DbError> {
        let done: Option<String> = self.db.with_conn(|conn| {
            conn.query_row(
                "SELECT payload FROM job_events \
                  WHERE job_id = ?1 AND kind = 'done' ORDER BY seq DESC LIMIT 1",
                params![job_id],
                |row| row.get(0),
            )
            .optional()
        })?;
        if let Some(payload) = done {
            let parsed: serde_json::Value =
                serde_json::from_str(&payload).unwrap_or(serde_json::Value::Null);
            if let Some(text) = parsed.get("text").and_then(serde_json::Value::as_str) {
                return Ok(text.to_owned());
            }
        }
        let mut text = String::new();
        self.db.with_conn(|conn| {
            let mut statement = conn.prepare(
                "SELECT payload FROM job_events \
                  WHERE job_id = ?1 AND kind = 'delta' ORDER BY seq",
            )?;
            let mut rows = statement.query(params![job_id])?;
            while let Some(row) = rows.next()? {
                let payload: Option<String> = row.get(0)?;
                let parsed: serde_json::Value = payload
                    .map(|text| serde_json::from_str(&text).unwrap_or(serde_json::Value::Null))
                    .unwrap_or(serde_json::Value::Null);
                if let Some(fragment) = parsed.get("text").and_then(serde_json::Value::as_str) {
                    text.push_str(fragment);
                }
            }
            Ok(())
        })?;
        Ok(text)
    }

    /// The provider settings a turn needs. `None` means onboarding never stored
    /// them, which is a configuration failure rather than a provider one.
    ///
    /// Resolved through the provider registry, by the same rule the browser's
    /// `turn_config` applies: the model pin is read as `provider/model` when its
    /// first segment is a registry id, and the endpoint, the key and the request
    /// shape all come from that provider's own entry.
    ///
    /// This used to read the three legacy rows and only strip the provider prefix
    /// off the model id, which made a phone turn and a browser turn on the same
    /// pin talk to two different endpoints: the browser honoured the registry and
    /// the phone went to whatever `provider.base_url` said last. On an install
    /// whose primary is not the legacy endpoint that is a 404 from one surface and
    /// a 400 from the other, for one stored value. The legacy rows are still read,
    /// but only to seed a registry on an install that has none - exactly what they
    /// are for.
    pub fn provider_config(&self) -> Result<Option<ProviderConfig>, DbError> {
        self.provider_config_for(None)
    }

    /// A turn's provider settings, where the model belongs to the conversation.
    ///
    /// A phone picked a model once and every chat moved to it, because the picker
    /// writes the daemon's default and the turn read only that. Two chats on two
    /// providers then fought over one row: the second pick retargeted the first
    /// conversation's next turn, and the first chat's own model was never read at
    /// all. Handing a turn the model of the conversation it is writing into is what
    /// makes two chats independent.
    ///
    /// The order is: the pin the picker just made, taken once and only by a turn;
    /// then what this conversation last answered with; then the daemon default,
    /// which is what a brand-new chat starts on.
    pub fn provider_config_for(
        &self,
        conversation: Option<&str>,
    ) -> Result<Option<ProviderConfig>, DbError> {
        let read = |conn: &mut Connection, key: &str| -> rusqlite::Result<Option<String>> {
            conn.query_row(
                "SELECT value FROM settings WHERE key = ?1",
                params![key],
                |row| row.get(0),
            )
            .optional()
        };
        let (legacy_url, legacy_key, stored_model, registry, primary) =
            self.db.with_conn(|conn| {
                Ok((
                    read(conn, SETTING_PROVIDER_BASE_URL)?,
                    read(conn, SETTING_PROVIDER_KEY_REF)?,
                    read(conn, SETTING_MODEL)?,
                    read(conn, crate::providers::SETTING_REGISTRY)?,
                    read(conn, crate::providers::SETTING_PRIMARY)?,
                ))
            })?;
        let Some(stored_model) = self.turn_model(conversation, stored_model)? else {
            return Ok(None);
        };
        // A registry that does not parse is a configuration mistake the settings
        // page already refuses to save, and one this read cannot repair. Falling
        // back to the legacy rows is the historical behaviour and keeps a turn
        // answering on an install whose registry is empty rather than dead.
        let registry = registry
            .and_then(|raw| crate::providers::parse(&raw).ok())
            .filter(|providers| !providers.is_empty())
            .or_else(|| {
                legacy_url
                    .as_deref()
                    .zip(legacy_key.as_deref())
                    .map(|(base_url, key_ref)| crate::providers::seed(base_url, key_ref))
            })
            .unwrap_or_default();
        let primary = primary.unwrap_or_default();
        let stored_model = self.qualify_model(&stored_model, &registry, &primary);
        let choice = crate::web::chat::split_model_value(&stored_model, &registry, &primary);
        // The chosen provider's own entry. A registry with entries and no match
        // falls back the way `resolve` does, so the endpoint a turn reaches is the
        // one the settings page says is in force.
        let Some(chosen) = registry
            .iter()
            .find(|provider| provider.id == choice.provider_id)
            .or_else(|| crate::providers::resolve(&registry, &primary))
        else {
            return Ok(None);
        };
        let Ok(key_ref) = SecretRef::try_from(chosen.key_ref.as_str()) else {
            return Ok(None);
        };
        let dialect = self.db.with_conn(|conn| {
            read(
                conn,
                &crate::onboarding::SetupEngine::provider_dialects_key(&chosen.id),
            )
        })?;
        let dialect = dialect
            .and_then(|raw| {
                serde_json::from_str::<std::collections::BTreeMap<String, core_domain::ApiDialect>>(
                    &raw,
                )
                .ok()
            })
            .and_then(|map| map.get(&choice.model).copied())
            .unwrap_or_else(|| crate::providers::dialect_of(chosen));
        // A provider that is out of credits is not asked again.
        //
        // Every model behind one provider shares one balance, so changing the model
        // does not change the account and the operator was moved from one refusal to
        // the same refusal. The daemon remembers the exhaustion and starts the turn
        // on the fallback instead of failing the primary first.
        if crate::onboarding::provider_is_exhausted(&self.db, &chosen.id)
            && let Some(fallback) =
                crate::web::chat::aux_pinned_config_from_db(&self.db, "fallback")
            && fallback.base_url != chosen.base_url
        {
            let fallback_provider = registry
                .iter()
                .find(|provider| provider.base_url == fallback.base_url);
            if let Some(fallback_provider) = fallback_provider {
                let Ok(fallback_key) = SecretRef::try_from(fallback_provider.key_ref.as_str())
                else {
                    return Ok(None);
                };
                let fallback_dialect = self
                    .db
                    .with_conn(|conn| {
                        read(
                            conn,
                            &crate::onboarding::SetupEngine::provider_dialects_key(
                                &fallback_provider.id,
                            ),
                        )
                    })?
                    .and_then(|raw| {
                        serde_json::from_str::<
                            std::collections::BTreeMap<String, core_domain::ApiDialect>,
                        >(&raw)
                        .ok()
                    })
                    .and_then(|map| map.get(&fallback.model).copied())
                    .unwrap_or_else(|| crate::providers::dialect_of(fallback_provider));
                return Ok(Some(ProviderConfig {
                    provider_id: fallback_provider.id.clone(),
                    base_url: fallback_provider.base_url.clone(),
                    key_ref: fallback_key,
                    model: fallback.model,
                    dialect: fallback_dialect,
                    reasoning_split: crate::providers::reasoning_split_of(fallback_provider),
                    direct: crate::providers::direct_of(fallback_provider),
                    project: crate::providers::project_of(fallback_provider),
                    session_header: crate::providers::session_header_of(fallback_provider),
                }));
            }
        }
        Ok(Some(ProviderConfig {
            provider_id: chosen.id.clone(),
            base_url: chosen.base_url.clone(),
            key_ref,
            model: choice.model,
            dialect,
            reasoning_split: crate::providers::reasoning_split_of(chosen),
            direct: crate::providers::direct_of(chosen),
            project: crate::providers::project_of(chosen),
            session_header: crate::providers::session_header_of(chosen),
        }))
    }

    /// A model id with the provider that actually serves it in front of it.
    ///
    /// Conversations written before a turn could name its own provider recorded a
    /// bare id, because the picker's value was split on the way out and only the
    /// model half was kept. Re-read as a bare id it resolves to the primary, which
    /// on an install whose primary has moved sends a MiniMax model to a gateway
    /// that never served one.
    ///
    /// The rule itself lives in [`crate::web::chat::qualify_with`], because the
    /// browser reads the same recorded value and had the same trap: `deepseek` is
    /// both a provider on this daemon and a publisher name inside CommandCode's
    /// own model ids. What this adds is the catalogue lookup, from the settings
    /// rows the probe writes.
    fn qualify_model(
        &self,
        model: &str,
        registry: &[crate::providers::Provider],
        primary: &str,
    ) -> String {
        crate::web::chat::qualify_with(model, registry, primary, |provider, model| {
            let key = crate::onboarding::SetupEngine::provider_catalog_key(provider);
            self.db
                .with_conn(|conn| {
                    conn.query_row(
                        "SELECT value FROM settings WHERE key = ?1",
                        params![key],
                        |row| row.get::<_, String>(0),
                    )
                    .optional()
                })
                .ok()
                .flatten()
                .and_then(|json| serde_json::from_str::<Vec<String>>(&json).ok())
                .is_some_and(|catalogue| catalogue.iter().any(|id| id == model))
        })
    }

    /// Which model a turn should run on, or `None` when the daemon has no default
    /// and no conversation to consult.
    ///
    /// The picker in a phone's chat writes one model for the daemon, because that
    /// is the only row it has ever written. Taking it here, once, and only for a
    /// turn, is what turns that write into a pin for the chat the operator is in
    /// rather than a switch that moves every other chat. The floor under it is the
    /// conversation's own record, and under that the default a new chat starts on.
    fn turn_model(
        &self,
        conversation: Option<&str>,
        stored: Option<String>,
    ) -> Result<Option<String>, DbError> {
        let clean = |model: Option<String>| {
            model
                .map(|model| model.trim().to_owned())
                .filter(|model| !model.is_empty())
        };
        // A read that names no conversation is a settings read, not a turn, and it
        // must not swallow the pin: `/v1/models` answering its own question would
        // spend the picker's write before any turn could use it.
        if let Some(conversation) = conversation {
            if let Some(pinned) = self.take_pending_model()? {
                return Ok(Some(pinned));
            }
            if let Some(recorded) = crate::web::chat::conversation_model(self.db(), conversation)? {
                return Ok(Some(recorded));
            }
        }
        Ok(clean(stored))
    }

    /// The model the picker pinned for the next turn, consumed.
    ///
    /// Read and cleared in one statement so two turns cannot both take it: a pin
    /// belongs to one chat, and a second turn that also claimed it would put the
    /// first chat's pick on the second chat's transcript.
    fn take_pending_model(&self) -> Result<Option<String>, DbError> {
        self.db.with_conn(|conn| {
            let found: Option<String> = conn
                .query_row(
                    "SELECT value FROM settings WHERE key = ?1",
                    params![SETTING_PENDING_MODEL],
                    |row| row.get(0),
                )
                .optional()?;
            conn.execute(
                "DELETE FROM settings WHERE key = ?1",
                params![SETTING_PENDING_MODEL],
            )?;
            Ok(found
                .map(|model| model.trim().to_owned())
                .filter(|model| !model.is_empty()))
        })
    }

    /// Every job of one device that has not settled yet, newest first.
    ///
    /// This is what a `/stop` over `/v1` cancels: the device's own live turns and
    /// nobody else's, which is the same ownership rule every job route enforces.
    pub fn live_jobs(&self, device_id: &str) -> Result<Vec<String>, DbError> {
        self.db.with_conn(|conn| {
            let mut statement = conn.prepare(
                "SELECT id FROM jobs \
                  WHERE device_id = ?1 AND status IN ('queued', 'running') \
                  ORDER BY created_at DESC, id DESC",
            )?;
            let mut rows = statement.query(params![device_id])?;
            let mut out = Vec::new();
            while let Some(row) = rows.next()? {
                out.push(row.get::<_, String>(0)?);
            }
            Ok(out)
        })
    }

    /// The operator's persona switch, as the dashboard last saved it.
    ///
    /// `None` means no row: the `[persona] enabled` key in `config.toml` decides.
    /// Read per turn rather than cached, so the dashboard toggle takes effect on
    /// the next turn without a restart.
    pub fn persona_enabled(&self) -> Result<Option<String>, DbError> {
        self.db.with_conn(|conn| {
            conn.query_row(
                "SELECT value FROM settings WHERE key = ?1",
                params![crate::persona::SETTING_PERSONA_ENABLED],
                |row| row.get(0),
            )
            .optional()
        })
    }
}

/// The guarded append. One statement, so it is atomic against a concurrent
/// terminal write from the same connection.
const APPEND_SQL: &str = "
INSERT INTO job_events (job_id, seq, kind, payload)
SELECT ?1, COALESCE((SELECT MAX(seq) FROM job_events WHERE job_id = ?1), 0) + 1, ?2, ?3
 WHERE EXISTS (SELECT 1 FROM jobs WHERE id = ?1 AND status IN ('queued', 'running'))
RETURNING seq";

/// Keep at most `buffer` rows per job, newest kept, with reasoning held to its
/// own smaller `reasoning_buffer`. `newest` is the seq that was just written, so
/// `MAX(seq)` can never be pruned away and the counter survives.
///
/// Two numbers, not one, because the two frame families do not compete for the
/// same meaning. Deltas, tool records and round markers are the answer's history
/// and a resume needs them. Reasoning is a tail: a turn can emit thousands of
/// fragments of it, and when it shares one budget with the answer it spends that
/// budget first, evicting the frames a reconnecting phone came back for.
///
/// The shared cap is applied on its own, so the total cannot grow without bound
/// even if reasoning is set very high; the reasoning cap then trims the
/// reasoning rows independently of where they sit in the sequence.
fn prune(
    conn: &Connection,
    job_id: &str,
    newest: i64,
    buffer: i64,
    reasoning_buffer: i64,
) -> rusqlite::Result<()> {
    // The shared window first, over every kind. `newest` is the row just written,
    // so this can never remove the row whose seq the counter reads.
    let cutoff = newest.saturating_sub(buffer);
    if cutoff >= 1 {
        conn.execute(
            "DELETE FROM job_events WHERE job_id = ?1 AND seq <= ?2",
            params![job_id, cutoff],
        )?;
    }
    // Then the reasoning tail, which is usually the smaller number and is the
    // reason a long train of thought cannot evict the answer. Positioned so the
    // Nth-newest reasoning row is kept and everything older goes: the threshold
    // is the seq of that row, and a job with fewer than `reasoning_buffer`
    // reasoning rows yields no row at all, so nothing is deleted.
    conn.execute(
        "DELETE FROM job_events
          WHERE job_id = ?1 AND kind = ?2 AND seq < ?3",
        params![
            job_id,
            FrameKind::Reasoning.as_str(),
            reasoning_cutoff(conn, job_id, reasoning_buffer)?
        ],
    )?;
    Ok(())
}

/// The seq at or below which reasoning rows are no longer worth keeping.
///
/// Returns the seq of the `reasoning_buffer`-th newest reasoning row, so every
/// older one is pruned. A value of zero (no such row, or a budget of zero) makes
/// the delete a no-op, which is what an empty job and a generous budget both
/// want.
fn reasoning_cutoff(
    conn: &Connection,
    job_id: &str,
    reasoning_buffer: i64,
) -> rusqlite::Result<i64> {
    if reasoning_buffer < 1 {
        return Ok(0);
    }
    let cutoff: Option<i64> = conn
        .query_row(
            "SELECT seq FROM job_events
              WHERE job_id = ?1 AND kind = ?2
              ORDER BY seq DESC
              LIMIT 1 OFFSET ?3",
            params![
                job_id,
                FrameKind::Reasoning.as_str(),
                reasoning_buffer.saturating_sub(1)
            ],
            |row| row.get(0),
        )
        .optional()?;
    // The kept row is the boundary itself, so the delete removes strictly older
    // rows (`< cutoff`) and the tail stays exactly `reasoning_buffer` long.
    Ok(cutoff.unwrap_or(0))
}

/// Append the terminal frame and move the status together.
fn finish_transaction(
    conn: &mut Connection,
    job_id: &str,
    kind: FrameKind,
    payload: &str,
    status: &str,
    buffer: i64,
    reasoning_buffer: i64,
) -> rusqlite::Result<Option<i64>> {
    let transaction = crate::db::Db::write_tx(conn)?;
    let seq: Option<i64> = transaction
        .query_row(APPEND_SQL, params![job_id, kind.as_str(), payload], |row| {
            row.get(0)
        })
        .optional()?;
    let Some(seq) = seq else {
        // Already terminal: nothing was written and nothing may be.
        return Ok(None);
    };
    prune(&transaction, job_id, seq, buffer, reasoning_buffer)?;
    let changed = transaction.execute(
        "UPDATE jobs SET status = ?2, finished_at = strftime('%Y-%m-%dT%H:%M:%fZ', 'now'), \
                updated_at = strftime('%Y-%m-%dT%H:%M:%fZ', 'now') \
          WHERE id = ?1 AND status IN ('queued', 'running')",
        params![job_id, status],
    )?;
    if changed == 0 {
        return Ok(None);
    }
    transaction.commit()?;
    Ok(Some(seq))
}

/// Settle every turn the previous process left unfinished, at boot.
///
/// A `queued` or `running` job at boot belongs to a worker this process never
/// started, and nothing will ever claim it. Left alone it is worse than a stale
/// row: `GET /v1/turns/{id}/events` replays the frames that exist, finds no
/// The contract's `turn.approval` payload for one parked call.
///
/// `scope` is the tool and `command` is its arguments, which is what the person
/// deciding is actually looking at: the daemon has no separate notion of a shell
/// command line, and inventing one would show them a string nothing will run.
/// `cwd` and `deadline` are null because this queue has neither - nothing sweeps a
/// parking row, so a deadline here would be a timestamp this daemon invented.
fn approval_payload(
    turn_id: &str,
    approval_id: &str,
    tool: &str,
    arguments: &str,
    reason: Option<&str>,
    created_at: &str,
) -> serde_json::Value {
    serde_json::json!({
        "turn_id": turn_id,
        "approval_id": approval_id,
        "scope": tool,
        "command": arguments,
        "cwd": serde_json::Value::Null,
        "reason": reason,
        "created_at": created_at,
        "deadline": serde_json::Value::Null,
    })
}

/// The contract's `turn.ask` frames for one clarify request.
///
/// The daemon's own frame is a single `asked` carrying `{request, answer}`,
/// because a clarify call may ask several questions and the browser draws them
/// as one card. The contract speaks one question per frame, so the same request
/// is published that way too and a phone can render a tappable list. `ask_id` is
/// the turn id plus the question's index, which stays stable for the life of the
/// parked call.
fn ask_frames(turn_id: &str, request: &crate::web::clarify::Request) -> Vec<serde_json::Value> {
    request
        .questions
        .iter()
        .enumerate()
        .map(|(index, question)| {
            serde_json::json!({
                "turn_id": turn_id,
                "ask_id": format!("{turn_id}.{index}"),
                "question": question.question,
                "choices": question
                    .choices
                    .iter()
                    .map(|choice| choice.label.clone())
                    .collect::<Vec<_>>(),
                // The schema always accepts free text, so the card can always
                // carry one; `multi` is what changes the control.
                "allow_text": true,
                "multi": question.multi,
                // The wait is the same deadline the turn itself blocks on, stated
                // rather than discovered: a phone can render "expires in 58m"
                // instead of a card that looks like it will sit there forever.
                "deadline": (time::OffsetDateTime::now_utc()
                    + crate::web::clarify::DEFAULT_TIMEOUT)
                    .format(&time::format_description::well_known::Rfc3339)
                    .unwrap_or_default(),
            })
        })
        .collect()
}

/// Put a dead turn's request back in its conversation, or say why not.
///
/// `false` for a row with no conversation (nothing to rejoin), a row already at
/// the continuation cap, or a failed insert. A reclaim that cannot be delivered
/// leaves the ordinary `lease_expired` settle in place, which is still true.
fn requeue_reclaimed(store: &TurnStore, job_id: &str) -> bool {
    let Ok(Some(job)) = store.job(job_id) else {
        return false;
    };
    let Some(conversation) = job.conversation_id.as_deref() else {
        return false;
    };
    let Some(text) = job
        .request_text
        .as_deref()
        .filter(|text| !text.trim().is_empty())
    else {
        return false;
    };
    // A reclaimed turn is continued work, so it is held to the operator's
    // continuation setting, not the ordinary two-turn ceiling. Using MAX_AUTO here
    // meant a long job that lost its process stopped after two turns even with
    // `queue.auto_rounds` set higher.
    let cap = crate::queue::auto_rounds(
        crate::web::store::settings_get(store.db(), crate::queue::SETTING_AUTO_ROUNDS)
            .ok()
            .flatten()
            .as_deref(),
        true,
    );
    if job.chain_depth >= cap {
        return false;
    }
    match crate::queue::enqueue(
        store.db(),
        conversation,
        job.device_id.as_deref().unwrap_or_default(),
        job.session_id.as_deref(),
        text,
        job.chain_depth + 1,
    ) {
        Ok(_) => {
            tracing::warn!(%job_id, %conversation, "reclaimed a dead turn: request requeued");
            true
        }
        Err(error) => {
            tracing::error!(%error, %job_id, "could not requeue a reclaimed turn");
            false
        }
    }
}

/// terminal one, and then tails a broadcast channel nobody publishes on, so a
/// client that reconnects to resume the turn waits forever.
///
/// Each job is finished through [`TurnStore::finish`], so the status change and
/// its terminal `error` frame are one transaction (rules 2 and 3 at the top of
/// this file) and the retention window is pruned exactly as a live failure
/// would prune it. The `WHERE status IN ('queued', 'running')` guard in that
/// statement means a job a concurrent canceller settled first is not clobbered.
pub fn fail_orphaned(db: &Db) -> Result<usize, DbError> {
    let store = TurnStore::from_env(db.clone());
    // How many of these stopped renewing rather than being caught by the
    // restart: the difference between "the daemon came back and found work" and
    // "a worker died mid-turn". One number in the boot log is what makes a
    // crash-looping worker visible without reading every row.
    let expired_leases: std::collections::HashSet<String> = store
        .lease_expired_jobs()
        .unwrap_or_default()
        .into_iter()
        .collect();
    if !expired_leases.is_empty() {
        tracing::warn!(
            count = expired_leases.len(),
            "turns outlived their lease before the restart; settling them as expired"
        );
    }
    let interrupted = db.with_conn(|conn| {
        let mut statement = conn.prepare(
            // Kind `tool` is a background process, not a chat turn: it has its own
            // sweep, which knows to check whether the pid survived the restart.
            "SELECT id FROM jobs WHERE status IN ('queued', 'running') AND kind != 'tool' \
              ORDER BY created_at, id",
        )?;
        let rows = statement.query_map([], |row| row.get::<_, String>(0))?;
        rows.collect::<rusqlite::Result<Vec<_>>>()
    })?;

    let mut settled = 0usize;
    for job_id in interrupted {
        // Two different deaths, and a reader can act on only one of them. A turn
        // the restart caught still held a live lease: the daemon went away under
        // it. A turn whose lease had already run out lost its worker earlier, and
        // nothing noticed until now - that is the contract's `expired`, and a
        // client that sees `interrupted` for both cannot tell a deploy from a
        // crashed worker.
        let lease_expired = expired_leases.contains(&job_id);
        // A turn whose worker died is requeued when the row still names a chat to
        // put it in. That is the reclaim: the same request, run again as a task,
        // rather than the same job row resumed. A dead worker cannot be handed
        // back a half-written stream, so the honest recovery is to ask the
        // question again in the conversation that lost the answer. The existing
        // drain picks it up after the next successful turn in that chat, and
        // `chain_depth` bounds it exactly as it bounds every other continuation.
        let requeued = lease_expired && requeue_reclaimed(&store, &job_id);
        let data = if requeued {
            serde_json::json!({
                "code": "lease_expired",
                "message": "the worker stopped renewing this turn's lease; the request was requeued",
            })
        } else if lease_expired {
            serde_json::json!({
                "code": "lease_expired",
                "message": "the worker stopped renewing this turn's lease before it finished",
            })
        } else {
            serde_json::json!({
                "code": "interrupted",
                "message": "the daemon stopped before this turn finished",
            })
        };
        match store.finish(&job_id, FrameKind::Error, &data) {
            Ok(Some(_)) => settled += 1,
            // A terminal job is not settled twice: `finish` wrote nothing.
            Ok(None) => {}
            // One unreadable job must not keep the others hanging.
            Err(error) => {
                tracing::error!(%error, %job_id, "could not settle an interrupted turn");
            }
        }
    }
    Ok(settled)
}

/// Move one job's lease forward, from a turn that is still working.
///
/// The worker cannot reach the hub from inside its blocking task, so this is a
/// free function over the database it already holds. `TurnStore::renew` delegates
/// here, which keeps one statement for both callers.
pub fn renew_lease(db: &Db, job_id: &str) -> Result<(), DbError> {
    let lease = format!("+{LEASE_SECONDS} seconds");
    db.with_conn(|conn| {
        conn.execute(
            "UPDATE jobs SET lease_expires_at = strftime('%Y-%m-%dT%H:%M:%fZ', 'now', ?2), \
                    updated_at = strftime('%Y-%m-%dT%H:%M:%fZ', 'now')
              WHERE id = ?1 AND status = 'running'",
            params![job_id, lease],
        )?;
        Ok(())
    })
}

/// Where a turn's answer is also written, when the client named a conversation.
///
/// A device turn is a row in `jobs` and a series of `job_events`; a conversation
/// is the browser's transcript. A client that wants history after the stream ends
/// has to have both, so a turn that names a conversation writes the assistant row
/// the browser would have written, and settles it with the same text, reasoning
/// and tool records the stream carried.
#[derive(Debug, Clone)]
pub struct ConversationTurn {
    /// The conversation the turn belongs to.
    pub conversation: String,
    /// The operator's question row, created before the provider is called.
    ///
    /// Empty when the row could not be read back, which is not a reason to fail a
    /// turn that is already queued: an unstamped turn is a turn whose rows are
    /// not grouped, not a turn that did not happen.
    pub question_id: String,
    /// The assistant row, created before the provider is called.
    pub answer_id: String,
    /// What the operator asked, as the transcript stored it.
    ///
    /// Carried so the settled turn can hand the same two halves to the naming
    /// role the browser hands it. Reading it back from the row instead would work
    /// and would race a concurrent steer, so the text travels with the turn.
    pub question: String,
    /// The naming role, when the operator pinned one.
    ///
    /// Resolved by the handler from the engine, for the same reason the browser's
    /// `spawn_turn` resolves it there: the hub is a worker, not a settings reader.
    /// `None` means the role is on the primary, which is a no-op by design, so a
    /// device turn that never pinned a naming model behaves exactly as before.
    pub title: Option<crate::web::chat::TurnConfig>,
    /// The files this turn carries, as their transcript rows.
    ///
    /// Carried so the worker can ask the vision role about them. The request
    /// cannot: that call takes seconds, and a phone waiting on it inside
    /// `POST /v1/turns` times out before the turn is queued - which is exactly
    /// how every picture-bearing turn was lost.
    pub files: Vec<crate::web::chat::Attachment>,
    /// The vision role, when the operator pinned one. `None` means the role is
    /// on the primary, which is a no-op by design.
    pub vision: Option<crate::web::chat::TurnConfig>,
}

/// The live fan-out and the worker.
///
/// One `broadcast` sender per running job, created before the `202` is answered,
/// so a subscriber that connects immediately always sees the whole stream. The
/// sender is dropped once the job reaches a terminal frame, which is what ends
/// every subscriber's stream without a "is it done yet" loop.
pub struct TurnHub {
    store: TurnStore,
    channels: Mutex<HashMap<String, broadcast::Sender<TurnFrame>>>,
    key_lookup: KeyLookup,
    persona: Mutex<Option<PersonaConfig>>,
    /// The web dashboard's table of running turns. A turn named for a conversation
    /// registers here so a page that asks about that conversation is told the
    /// truth - "a turn is running" - instead of failing the row as orphaned.
    live: Mutex<Option<crate::web::live::LiveHub>>,
    /// The daemon's parked-question registry, when one was handed over.
    ///
    /// Shared with the dashboard, so a question asked by a phone turn can be
    /// answered from either surface. `None` means this hub cannot ask, and a turn
    /// here is told so rather than parking a question no route can reach.
    clarify: Mutex<Option<Arc<crate::web::clarify::Registry>>>,
    /// The APNs sender, when this host is configured to deliver push.
    ///
    /// Held here rather than read at the end of a turn so a finished reply costs
    /// one lock acquisition, not an environment read per turn.
    apns: Mutex<Option<Arc<crate::apns::ApnsSender>>>,
    /// The push store, when it opened. Used to find the registrations of the
    /// device that asked for the turn that just finished.
    push: Mutex<Option<crate::push::PushStore>>,
    /// The daemon's MCP pool, when one was handed over.
    ///
    /// A device turn offers the same MCP tools the browser does, under the same
    /// approval gate. `None` means this hub was built without a pool, and a turn
    /// here is told so rather than being offered a tool nothing can run.
    mcp: Mutex<Option<Arc<crate::mcp::Pool>>>,
    /// Which key each job's question is parked under.
    ///
    /// A device turn asks under the conversation it is writing into, because that
    /// is what the dashboard's answer route knows it by, and falls back to the job
    /// id for a turn that names no conversation. The route that answers is
    /// addressed by job, so it needs this to find the question it was asked about.
    ask_keys: Mutex<HashMap<String, String>>,
}

impl TurnHub {
    /// The real key resolution: the daemon's own environment, plus the values a
    /// provider form minted into `eris.env` after this process started. Without
    /// the second half a key pasted into the dashboard would need a service
    /// restart before the first turn could use it.
    #[must_use]
    pub fn new(db: Db, buffer: usize) -> Self {
        Self::with_key_lookup(db, buffer, Arc::new(crate::oauth::credential::env_value))
    }

    /// A hub with an injected environment lookup, so tests can prove a turn path
    /// without mutating the process environment (which edition 2024 makes
    /// `unsafe`, and this workspace forbids unsafe).
    #[must_use]
    pub fn with_key_lookup(db: Db, buffer: usize, key_lookup: KeyLookup) -> Self {
        Self {
            store: TurnStore::new(db, buffer),
            channels: Mutex::new(HashMap::new()),
            key_lookup,
            persona: Mutex::new(None),
            live: Mutex::new(None),
            clarify: Mutex::new(None),
            apns: Mutex::new(None),
            push: Mutex::new(None),
            mcp: Mutex::new(None),
            ask_keys: Mutex::new(HashMap::new()),
        }
    }

    /// Set how many reasoning frames one job keeps.
    ///
    /// Reasoning is pruned on its own budget so a long train of thought cannot
    /// evict the answer from the replay window. Kept as a builder rather than a
    /// fourth constructor argument because almost every caller wants the default
    /// and only the env-driven construction and the tests differ.
    #[must_use]
    pub fn with_reasoning_buffer(mut self, reasoning_buffer: usize) -> Self {
        self.store = self.store.clone().with_reasoning_buffer(reasoning_buffer);
        self
    }

    /// Resolve one key reference: the injected environment for `env:`, the
    /// daemon's credential resolver for `token:`.
    fn resolve_key(
        &self,
        reference: &SecretRef,
    ) -> Result<core_runtime::provider::SecretKey, core_domain::LlmError> {
        match reference {
            SecretRef::Token(_) => crate::oauth::credential::resolve_key_now(reference),
            SecretRef::Env(name) => core_runtime::provider::resolve_api_key_with(reference, |_| {
                self.key_lookup.as_ref()(name)
            }),
        }
    }

    /// Give this hub an identity. Without one there is no system message, which
    /// is the right default for a hub a test built for another purpose.
    #[must_use]
    pub fn with_persona(self, persona: PersonaConfig) -> Self {
        self.set_persona(persona);
        self
    }

    /// Replace the identity. Takes effect on the next turn's file read.
    pub fn set_persona(&self, persona: PersonaConfig) {
        if let Ok(mut slot) = self.persona.lock() {
            *slot = Some(persona);
        }
    }

    /// Attach the web dashboard's live table, so a device turn that names a
    /// conversation is visible there for as long as it runs.
    pub fn set_live(&self, live: crate::web::live::LiveHub) {
        if let Ok(mut slot) = self.live.lock() {
            *slot = Some(live);
        }
    }

    /// Attach the daemon's parked-question registry, so a turn here can ask.
    pub fn set_clarify(&self, clarify: Arc<crate::web::clarify::Registry>) {
        if let Ok(mut slot) = self.clarify.lock() {
            *slot = Some(clarify);
        }
    }

    /// Attach the APNs sender, so a finished device turn is announced.
    pub fn set_apns(&self, apns: Arc<crate::apns::ApnsSender>) {
        if let Ok(mut slot) = self.apns.lock() {
            *slot = Some(apns);
        }
    }

    /// Attach the push store, so a finished device turn can find its phone.
    pub fn set_push(&self, push: crate::push::PushStore) {
        if let Ok(mut slot) = self.push.lock() {
            *slot = Some(push);
        }
    }

    /// The parked-question registry, when this hub was handed one.
    #[must_use]
    pub fn clarify(&self) -> Option<Arc<crate::web::clarify::Registry>> {
        self.clarify.lock().ok().and_then(|slot| slot.clone())
    }

    /// Attach the daemon's MCP pool, so a turn here is offered the same tools the
    /// browser is offered instead of a tool list with the servers missing.
    pub fn set_mcp(&self, pool: Arc<crate::mcp::Pool>) {
        if let Ok(mut slot) = self.mcp.lock() {
            *slot = Some(pool);
        }
    }

    /// The MCP pool this hub was handed, if any.
    #[must_use]
    pub fn mcp(&self) -> Option<Arc<crate::mcp::Pool>> {
        self.mcp.lock().ok().and_then(|slot| slot.clone())
    }

    /// The key a job's question is parked under, if it is waiting on one.
    #[must_use]
    pub fn ask_key(&self, job_id: &str) -> Option<String> {
        self.ask_keys
            .lock()
            .ok()
            .and_then(|keys| keys.get(job_id).cloned())
    }

    /// Record which key a job's question is parked under.
    fn note_ask(&self, job_id: &str, key: &str) {
        if let Ok(mut keys) = self.ask_keys.lock() {
            keys.insert(job_id.to_owned(), key.to_owned());
        }
    }

    /// The identity this hub would use, when it has one.
    #[must_use]
    pub fn persona(&self) -> Option<PersonaConfig> {
        self.persona.lock().ok().and_then(|slot| slot.clone())
    }

    /// The store underneath.
    #[must_use]
    pub fn store(&self) -> &TurnStore {
        &self.store
    }

    /// Register a job's channel. Called once per turn, before the `202`.
    pub fn begin(&self, job_id: &str) -> broadcast::Sender<TurnFrame> {
        let (sender, _) = broadcast::channel(256);
        if let Ok(mut channels) = self.channels.lock() {
            channels.insert(job_id.to_owned(), sender.clone());
        }
        sender
    }

    /// Subscribe to a job's live frames. `None` means no worker is publishing for
    /// it (it finished, or it is a job from a previous process), so the caller
    /// answers from the log alone.
    #[must_use]
    pub fn subscribe(&self, job_id: &str) -> Option<broadcast::Receiver<TurnFrame>> {
        let channels = self.channels.lock().ok()?;
        channels.get(job_id).map(broadcast::Sender::subscribe)
    }

    /// Cancel a job and tell whoever is listening right now. `Some(seq)` when
    /// this call is the one that cancelled it, `None` when the job was already
    /// terminal (which is what makes a second cancel a `409`).
    pub fn cancel(&self, job_id: &str) -> Result<Option<i64>, DbError> {
        let data = serde_json::json!({ "reason": "cancel" });
        let seq = self.store.finish(job_id, FrameKind::Cancelled, &data)?;
        if let Some(seq) = seq
            && let Ok(channels) = self.channels.lock()
            && let Some(sender) = channels.get(job_id).cloned()
        {
            publish(&sender, seq, FrameKind::Cancelled, data);
        }
        Ok(seq)
    }

    /// Drop a job's channel once its worker is done.
    ///
    /// The ask key goes with it: a question whose turn has ended cannot be
    /// answered, and leaving the mapping behind would let a later route look up a
    /// conversation and settle somebody else's question.
    fn retire(&self, job_id: &str) {
        if let Ok(mut channels) = self.channels.lock() {
            channels.remove(job_id);
        }
        if let Ok(mut keys) = self.ask_keys.lock() {
            keys.remove(job_id);
        }
    }

    /// Claim the job, run the provider, and write every event.
    ///
    /// The provider stream is awaited on the runtime; every database write
    /// happens on a blocking task fed by a channel, so a slow provider never
    /// holds the connection and a slow disk never holds the provider.
    ///
    /// `policy` is everything about the turn that was decided before it started:
    /// where a tool may work, whether it may write, whether tools and their run
    /// log and the reasoning are offered at all, and how many rounds it may take.
    pub fn spawn(
        self: &Arc<Self>,
        job_id: String,
        sender: broadcast::Sender<TurnFrame>,
        policy: TurnPolicy,
        conversation: Option<ConversationTurn>,
    ) {
        let hub = Arc::clone(self);
        tokio::spawn(async move {
            hub.run(job_id, sender, policy, conversation).await;
        });
    }

    /// Start the next queued task in a conversation as its own turn.
    ///
    /// The rows are written here rather than by the model, so a queued task is an
    /// ordinary turn: a question row, an answer row, the job id stamped on both,
    /// and the same policy the turn that queued it ran under. The job already
    /// exists (it is the row the queue was read from), so `run` claims it exactly
    /// as it claims a turn the phone just asked for.
    async fn start_queued(
        self: &Arc<Self>,
        policy: &TurnPolicy,
        conversation: &str,
        queued: crate::queue::Queued,
    ) {
        let db = self.store.db();
        let prepared = (|| -> Result<ConversationTurn, DbError> {
            // Marked, because this is not operator speech.
            //
            // A queued task is the model scheduling its own next work: a
            // continuation after a capped turn, or a verification pass it decided
            // to run. Writing it as a plain user row put machine text in the chat
            // that the operator never typed - six "Verify the FIHUNRAID wipe ..."
            // rows in one conversation on 2026-11-27. The marker keeps the prompt
            // (the model still needs every word of it) while letting the transcript
            // - and any client reading it - tell the two apart.
            crate::web::chat::append(
                db,
                conversation,
                crate::web::chat::Role::User,
                &crate::queue::mark_task(&queued.prompt),
                crate::web::chat::State::Complete,
            )?;
            let question_id = crate::web::chat::question_id(db, conversation)?.unwrap_or_default();
            let model = crate::web::chat::conversation_model(db, conversation)
                .ok()
                .flatten()
                .unwrap_or_default();
            let answer_id = crate::web::chat::append_answer(db, conversation, &model, None)?;
            let _ = crate::web::chat::touch_conversation(db, conversation);
            Ok(ConversationTurn {
                conversation: conversation.to_owned(),
                question_id,
                answer_id,
                question: queued.prompt.clone(),
                title: None,
                files: Vec::new(),
                vision: None,
            })
        })();
        match prepared {
            Ok(turn) => {
                let sender = self.begin(&queued.id);
                self.spawn(queued.id, sender, policy.clone(), Some(turn));
            }
            Err(error) => {
                tracing::warn!(%error, "could not start the queued task");
            }
        }
    }

    /// The worker body. Split out so the spawned future stays small.
    async fn run(
        self: Arc<Self>,
        job_id: String,
        sender: broadcast::Sender<TurnFrame>,
        policy: TurnPolicy,
        conversation: Option<ConversationTurn>,
    ) {
        // A turn that named a conversation registers in the dashboard's live table
        // for as long as it runs, so a page asking about that conversation is told
        // a turn is running rather than failing the row as orphaned. Dropping the
        // handle here unregisters it on every way out of this function.
        let _live = conversation
            .as_ref()
            .zip(self.live.lock().ok().and_then(|slot| slot.clone()))
            .map(|(conversation, hub)| {
                hub.begin(&conversation.conversation, &conversation.answer_id)
            });
        let store = self.store.clone();
        // The job exists now, which is the moment both transcript rows of this
        // turn can say which turn they are. Stamped before the claim so a device
        // that refetches while the provider is still warming up already sees the
        // two rows grouped, and so a row is never left carrying half a turn.
        let stampable = conversation
            .as_ref()
            .filter(|write| !write.question_id.is_empty());
        if let Some(write) = stampable {
            let db = store.db();
            if let Err(error) =
                crate::web::chat::stamp_turn(db, &write.question_id, &write.answer_id, &job_id)
            {
                // Not fatal: the turn answers either way, and the only thing lost
                // is the client's ability to group the two rows.
                tracing::warn!(
                    job = %job_id,
                    "could not stamp the turn id onto the transcript rows: {error}"
                );
            }
        }
        let claim = {
            let store = store.clone();
            let job_id = job_id.clone();
            tokio::task::spawn_blocking(move || store.claim(&job_id)).await
        };
        let claimed = matches!(claim, Ok(Ok(true)));
        if !claimed {
            // Somebody else has it, or it was cancelled before it started.
            self.retire(&job_id);
            return;
        }

        let job = {
            let store = store.clone();
            let job_id = job_id.clone();
            tokio::task::spawn_blocking(move || store.job(&job_id)).await
        };
        let Ok(Ok(Some(job))) = job else {
            let _ = self
                .fail_early(
                    &job_id,
                    &sender,
                    "job_unreadable",
                    "the job row disappeared",
                )
                .await;
            self.retire(&job_id);
            return;
        };

        // The conversation this turn writes into, named before the provider is
        // resolved so the model can be that conversation's rather than the
        // daemon's. A turn with no conversation is a session of its own and has no
        // record to prefer, which leaves it on the default.
        let turn_conversation = conversation
            .as_ref()
            .map(|write| write.conversation.clone());
        let config = {
            let store = store.clone();
            let turn_conversation = turn_conversation.clone();
            tokio::task::spawn_blocking(move || {
                store.provider_config_for(turn_conversation.as_deref())
            })
            .await
        };
        // The fallback the phone never had.
        //
        // A phone turn ran the primary and nothing else. When the provider was out
        // of credits - or unreachable, or refusing - the turn simply failed, even
        // with a fallback pinned, because the fallback was only ever consulted by
        // the browser's turn. The operator changed the model and hit the same
        // exhausted account, because every model behind one provider shares one
        // balance.
        //
        // So the phone runs the same resilient turn the browser runs: the primary,
        // and on its failure the fallback once.
        let fallback = crate::web::chat::aux_pinned_config_from_db(store.db(), "fallback");
        // The audit below happens inside the turn's own task, which takes the store
        // with it, so the database is cloned here.
        let fallback_db = store.db().clone();
        let mut config = match config {
            Ok(Ok(Some(config))) => config,
            _ => {
                let _ = self
                    .fail_early(
                        &job_id,
                        &sender,
                        "provider_not_configured",
                        "no provider is stored: finish onboarding and pick an endpoint and model",
                    )
                    .await;
                self.retire(&job_id);
                return;
            }
        };

        // Which model this turn actually runs on. The conversation decided the
        // default above; the routing layer may point the turn at the model the
        // operator pinned for the intent the prompt falls into. With nothing
        // pinned it hands the same model back, so a turn keeps its
        // conversation's model unless routing was deliberately configured.
        //
        // The prompt is read from the job row rather than from anything the
        // client sent a second time, so a turn claimed after a restart is routed
        // on the same words it was queued with.
        let route = crate::web::chat::routed_turn(
            store.db(),
            job.request_text.as_deref().unwrap_or_default(),
            &config.model,
        );
        if let Some(model) = &route.model {
            config.model.clone_from(model);
        }

        // Which endpoint and model this turn resolved to, and for which chat.
        // One line per turn, and the only record that answers "why did it go
        // there" without a second round trip: a model that lands on the wrong
        // provider is a 400 from an API the operator never chose, and the error
        // body names the model but not the endpoint that refused it.
        tracing::info!(
            provider = %config.provider_id,
            model = %config.model,
            intent = route.intent.as_str(),
            route_reason = %route.reason,
            conversation = turn_conversation.as_deref().unwrap_or("-"),
            "device turn resolved its provider"
        );

        // The turn announces itself before the model is called, so the phone
        // draws the header from the stream rather than from the next delta.
        // Additive: a client that does not know `turn.start` ignores it, and a
        // client that does not know `route` still reads the model and profile it
        // always did.
        // The model this turn ends up on, captured before the turn body moves
        // `config` into its blocking closure. The receipt under the answer names
        // it, and `config.model` is no longer reachable from the writer once the
        // turn has taken ownership of the config.
        let turn_model = config.model.clone();
        let opening = serde_json::json!({
            "model": config.model,
            "profile": config.provider_id,
            "source": store.job_source(&job_id),
            "route": route.json(),
        });
        if let Ok(Some(seq)) = store.append(&job_id, FrameKind::Start, &opening) {
            publish(&sender, seq, FrameKind::Start, opening);
        }
        // Phase clock for the work between "the turn exists" and "the provider is asked".
        //
        // A turn that sits here emits one `turn.start` frame and nothing else, so from the
        // phone it is indistinguishable from a provider that never answered - and the
        // report was "both models stall", which cannot be a provider. Naming the phase is
        // the difference between a diagnosis and a guess.
        let prep = std::time::Instant::now();
        let phase = |name: &str| {
            tracing::info!(
                phase = name,
                ms = prep.elapsed().as_millis() as u64,
                "turn preparation"
            );
        };

        // The identity: read from the file now, on this turn, so an edit is live
        // without a restart. `None` is the ordinary "no persona" case and the
        // turn goes ahead with no system message at all.
        let stored_enabled = {
            let store = store.clone();
            tokio::task::spawn_blocking(move || store.persona_enabled()).await
        };
        let stored_enabled = match stored_enabled {
            Ok(Ok(value)) => value,
            _ => {
                let _ = self
                    .fail_early(
                        &job_id,
                        &sender,
                        "persona_setting_unreadable",
                        "the persona switch could not be read from the settings table",
                    )
                    .await;
                self.retire(&job_id);
                return;
            }
        };
        let persona_text = match self.persona() {
            None => None,
            Some(persona) => {
                match tokio::task::spawn_blocking(move || persona.load(stored_enabled.as_deref()))
                    .await
                {
                    Ok(Ok(text)) => text,
                    Ok(Err(error)) => {
                        // A persona file that exists and cannot be used is a
                        // configuration mistake, not an absent persona: refuse
                        // the turn with the numbers instead of sending a prompt
                        // nobody wrote.
                        let _ = self
                            .fail_early(&job_id, &sender, error.code(), &error.to_string())
                            .await;
                        self.retire(&job_id);
                        return;
                    }
                    Err(join) => {
                        let _ = self
                            .fail_early(
                                &job_id,
                                &sender,
                                "persona_task_failed",
                                &format!("the persona read did not finish: {join}"),
                            )
                            .await;
                        self.retire(&job_id);
                        return;
                    }
                }
            }
        };

        let inputs = PromptInputs {
            persona: persona_text,
            ..PromptInputs::default()
        };
        let compiled = match compile(&inputs) {
            Ok(compiled) => compiled,
            Err(error) => {
                let _ = self
                    .fail_early(&job_id, &sender, "persona_too_large", &error.to_string())
                    .await;
                self.retire(&job_id);
                return;
            }
        };
        // A length, never the text: the persona is the operator's own words and
        // does not belong in a log line.
        tracing::debug!(
            system_bytes = compiled.bytes(),
            has_persona = !compiled.is_empty(),
            "the turn system prompt is compiled"
        );
        let system = (!compiled.is_empty()).then(|| compiled.as_str().to_owned());
        // A phone reads the same transcript, so the same note about drawing a
        // workspace file belongs in this prompt too.
        let system = crate::persona::PersonaConfig::with_capabilities(system);

        // The operator's skill library, offered exactly as the browser offers it.
        //
        // The old shape said the phone had "no view for" a procedure. That stopped
        // being true when the learning loop started writing skills: the surface
        // that catches most of the operator's work is the one that most needs the
        // lesson, and `read_skill` is a read with no approval to park. The catalog
        // is names and descriptions only; a body is read on demand, within the
        // same caps as the dashboard.
        phase("persona");
        let skills_enabled = crate::skills::enabled(
            crate::web::store::settings_get(store.db(), crate::skills::SETTING_ENABLED)
                .ok()
                .flatten()
                .as_deref(),
        );
        let skills_dir = crate::web::store::settings_get(store.db(), crate::skills::SETTING_DIR)
            .ok()
            .flatten();
        // Ranked against the operator's message, exactly as the browser ranks.
        // A divergence here is the defect the browser comment warns about: the two
        // surfaces must offer the same digest and the same tools.
        let skills_catalog = crate::skills::catalog_for_query(
            store.db(),
            skills_enabled,
            skills_dir.as_deref(),
            conversation.as_ref().map(|turn| turn.question.as_str()),
        );
        phase("skills_catalog");
        let skills = skills_catalog
            .is_some()
            .then(|| crate::skills::Access::new(store.db().clone(), skills_dir.clone()));
        // The standing roster, listed for a phone turn exactly as the browser
        // is: names and roles, and the sentence that says how to dispatch. No
        // roster, no block.
        let roster_block = crate::roster::describe_for_prompt(store.db())
            .ok()
            .filter(|text| !text.is_empty())
            .map(|text| {
                format!(
                    "## Standing agents\n\n{text}\n\nDispatch to one with `dispatch_agent` \
                     and the `agent` field."
                )
            });
        // The native memory backend, on the same terms as the browser: the
        // configured backend is asked what it knows before the model answers, and
        // a backend failure is recorded rather than allowed to fail the turn. The
        // phone uses the same setting and the same recall path as the browser.
        let question = conversation
            .as_ref()
            .map(|turn| turn.question.as_str())
            .unwrap_or_default();
        let memory_backend = crate::memory::backend(
            crate::web::store::settings_get(store.db(), crate::memory::SETTING_BACKEND)
                .ok()
                .flatten()
                .as_deref(),
        );
        let memory_vault =
            crate::web::store::settings_get(store.db(), crate::memory::SETTING_VAULT)
                .ok()
                .flatten();
        let gbrain_setting =
            crate::web::store::settings_get(store.db(), crate::memory::SETTING_GBRAIN_BIN)
                .ok()
                .flatten();
        let memory_gbrain = crate::memory::gbrain_binary(gbrain_setting.as_deref());
        let viking_setting =
            crate::web::store::settings_get(store.db(), crate::memory::SETTING_OPENVIKING_BIN)
                .ok()
                .flatten();
        let memory_openviking = crate::memory::openviking_binary(viking_setting.as_deref());
        let (external, recall_error) = crate::memory::recall_with(
            memory_backend,
            memory_gbrain.as_deref(),
            memory_vault.as_deref().map(std::path::Path::new),
            memory_openviking.as_deref(),
            question,
            crate::memory::MAX_RECALLS,
        );
        let lane_a = external.len();
        let consolidated =
            crate::memory::consolidated(store.db(), question, crate::memory::MAX_RECALLS);
        let lane_b = consolidated.len();
        let recalls = crate::memory::merge(external, consolidated, crate::memory::MAX_RECALLS);
        let detail = crate::memory::recall_detail(
            memory_backend.as_str(),
            recalls.len(),
            lane_a,
            lane_b,
            recall_error.as_deref(),
        );
        let _ = crate::auth::AuthStore::new(store.db().clone()).audit(
            "device",
            "memory.recall",
            Some(&detail),
        );
        let recalled = crate::memory::render(&recalls);
        let system = match (system, (!recalled.is_empty()).then_some(recalled)) {
            (Some(system), Some(recalled)) => Some(format!("{system}\n\n{recalled}")),
            (None, Some(recalled)) => Some(recalled),
            (system, None) => system,
        };
        // The state directory is the database file's own directory, which this
        // lane holds rather than the full paths struct.
        let state_dir = store
            .db()
            .path()
            .and_then(std::path::Path::parent)
            .map(std::path::Path::to_path_buf)
            .unwrap_or_else(|| std::path::PathBuf::from("."));
        let memory = crate::selfmemory::Access::new(&state_dir);
        let system = match memory.block() {
            Some(block) => Some(match system {
                Some(system) => format!("{system}\n\n{block}"),
                None => block,
            }),
            None => system,
        };
        let system = match skills_catalog {
            Some(catalog) => Some(match system {
                Some(system) => format!("{system}\n\n{catalog}"),
                None => catalog,
            }),
            None => system,
        };
        // The standing roster rides right behind the skill catalog: named
        // agents the model may hand work to, as `name - role` lines with the one
        // sentence that says how to dispatch to one. An empty roster adds no
        // block at all.
        let system = match roster_block {
            Some(block) => Some(match system {
                Some(system) => format!("{system}\n\n{block}"),
                None => block,
            }),
            None => system,
        };

        phase("memory_and_roster");
        // The database the dispatch desk will write with. Cloned here because
        // `store` itself is moved into the writer below.
        let desk_db = store.db().clone();
        // The writer: one blocking task owns every row this job writes.
        let (tx, mut rx) = mpsc::unbounded_channel::<Signal>();
        // What the writer learned about the end of the turn, read once it has
        // settled: whether the budget ended it, and the text it produced. The
        // drain needs both, and neither is in the job row yet when the turn ends.
        let last_turn: Arc<Mutex<Option<(bool, String)>>> = Arc::new(Mutex::new(None));
        let writer = {
            let store = store.clone();
            let sender = sender.clone();
            let writer_job = job_id.clone();
            // When this writer started, so the done frame can carry a real
            // duration into the diagnostic buffer.
            let turn_started = std::time::Instant::now();
            let last_turn = Arc::clone(&last_turn);
            // The worker owns one copy of the conversation target; `run` keeps the
            // other, so a turn that never reached the provider can still be closed
            // in the transcript once the worker is done.
            let write_target = conversation.clone();
            tokio::task::spawn_blocking(move || {
                // What the conversation row needs, accumulated as the stream
                // passes: the same reasoning and the same tool records the frames
                // carry, so a device transcript and a device stream cannot
                // disagree about what a turn did.
                let mut streamed = String::new();
                let mut reasoning = String::new();
                let mut tools: Vec<crate::web::chat::ToolRecord> = Vec::new();
                // When each step started, so the result frame can state how long
                // the step took instead of leaving the phone to guess from
                // arrival times it does not keep.
                let mut step_started: std::collections::HashMap<String, std::time::Instant> =
                    std::collections::HashMap::new();
                while let Some(signal) = rx.blocking_recv() {
                    match signal {
                        Signal::Delta(text) => {
                            streamed.push_str(&text);
                            let data = serde_json::json!({ "text": text });
                            if let Ok(Some(seq)) =
                                store.append(&writer_job, FrameKind::Delta, &data)
                            {
                                publish(&sender, seq, FrameKind::Delta, data);
                            }
                        }
                        Signal::Reasoning(text) => {
                            reasoning.push_str(&text);
                            let data = serde_json::json!({ "text": text });
                            if let Ok(Some(seq)) =
                                store.append(&writer_job, FrameKind::Reasoning, &data)
                            {
                                publish(&sender, seq, FrameKind::Reasoning, data);
                            }
                        }
                        // The same four fields the browser sends for a finished
                        // call. The browser's extra `term` reading is a rendering
                        // of these four for its own terminal window, and a device
                        // that wants one can build it from the output it has.
                        Signal::Tool {
                            name,
                            arguments,
                            output,
                            is_error,
                        } => {
                            tools.push(crate::web::chat::ToolRecord {
                                name: name.clone(),
                                arguments: arguments.clone(),
                                output: output.clone(),
                                is_error,
                                asked: None,
                            });
                            // Kept because the diff below is read from the tool's
                            // own result, and the frame data takes the value.
                            let full_output = output.clone();
                            let data = serde_json::json!({
                                "name": name,
                                "arguments": arguments,
                                "output": output,
                                "is_error": is_error,
                            });
                            if let Ok(Some(seq)) = store.append(&writer_job, FrameKind::Tool, &data)
                            {
                                publish(&sender, seq, FrameKind::Tool, data);
                            }
                            // The step closes with a verdict and a duration. The
                            // summary is the same output preview the transcript
                            // keeps, so the phone can show what the step did
                            // without re-reading the whole transcript.
                            let duration_ms = step_started.remove(&name).map(|at| {
                                i64::try_from(at.elapsed().as_millis()).unwrap_or(i64::MAX)
                            });
                            let summary: String = output.chars().take(280).collect();
                            let result = serde_json::json!({
                                "turn_id": writer_job,
                                "step_id": name,
                                "status": if is_error { "error" } else { "ok" },
                                "summary": summary,
                                "duration_ms": duration_ms,
                            });
                            if let Ok(Some(seq)) =
                                store.append(&writer_job, FrameKind::StepResult, &result)
                            {
                                publish(&sender, seq, FrameKind::StepResult, result);
                            }
                            // A write's own diff, if the tool produced one. The
                            // payload is the tool's JSON result, so the frame is
                            // built from the same record the transcript keeps and
                            // never from a second reading of the file.
                            if name == "write_file"
                                && let Some(diff) =
                                    serde_json::from_str::<serde_json::Value>(&full_output)
                                        .ok()
                                        .and_then(|value| {
                                            let diff = value.get("diff")?;
                                            (!diff.is_null()).then(|| diff.clone())
                                        })
                            {
                                let artifact = serde_json::json!({
                                    "turn_id": writer_job,
                                    "files": [diff],
                                });
                                if let Ok(Some(seq)) =
                                    store.append(&writer_job, FrameKind::Diff, &artifact)
                                {
                                    publish(&sender, seq, FrameKind::Diff, artifact);
                                }
                            }
                            // A page the step wrote, in the same read of the same
                            // result. Only an HTML file publishes one, and its
                            // height cap rides along so the phone never has to
                            // guess how tall a card may grow.
                            if name == "write_file"
                                && let Some(page) =
                                    serde_json::from_str::<serde_json::Value>(&full_output)
                                        .ok()
                                        .and_then(|value| {
                                            let page = value.get("page")?;
                                            if page.is_null() {
                                                None
                                            } else {
                                                Some(page.clone())
                                            }
                                        })
                            {
                                let artifact = serde_json::json!({
                                    "turn_id": writer_job,
                                    "html": page.get("html").cloned().unwrap_or(serde_json::Value::Null),
                                    "height_cap": page.get("height_cap").cloned().unwrap_or(serde_json::Value::Null),
                                });
                                if let Ok(Some(seq)) =
                                    store.append(&writer_job, FrameKind::Page, &artifact)
                                {
                                    publish(&sender, seq, FrameKind::Page, artifact);
                                }
                            }
                        }
                        // The round about to run. Stored: a reader that joins a
                        // long turn mid-way wants to know which round it walked
                        // in on, and there are a handful of these per turn.
                        Signal::Round {
                            round,
                            max_rounds,
                            tools_allowed,
                        } => {
                            let data = serde_json::json!({
                                "round": round,
                                "max_rounds": max_rounds,
                                "tools_allowed": tools_allowed,
                            });
                            if let Ok(Some(seq)) =
                                store.append(&writer_job, FrameKind::Round, &data)
                            {
                                publish(&sender, seq, FrameKind::Round, data);
                            }
                        }
                        // The call about to run. Stored, for the same reason: a
                        // surface that reconnects mid-command has to be able to
                        // see that a command is running.
                        Signal::ToolStart { name, arguments } => {
                            let data = serde_json::json!({
                                "name": name,
                                "arguments": arguments,
                            });
                            if let Ok(Some(seq)) =
                                store.append(&writer_job, FrameKind::ToolStart, &data)
                            {
                                publish(&sender, seq, FrameKind::ToolStart, data);
                            }
                            // The same event in the contract's step vocabulary.
                            // `step_id` is the tool's name, which is unique
                            // within one turn's step list, so a result frame
                            // can name the step it closes.
                            step_started.insert(name.clone(), std::time::Instant::now());
                            let step = serde_json::json!({
                                "turn_id": writer_job,
                                "step_id": name,
                                "step_type": "tool_call",
                                "label": name,
                                "started_at": time::OffsetDateTime::now_utc()
                                    .format(&time::format_description::well_known::Rfc3339)
                                    .unwrap_or_default(),
                            });
                            if let Ok(Some(seq)) = store.append(&writer_job, FrameKind::Step, &step)
                            {
                                publish(&sender, seq, FrameKind::Step, step);
                            }
                        }
                        // Output as it arrives. Deliberately NOT journalled: a
                        // command can print megabytes, and the finished `tool`
                        // frame already carries what the turn stored. Seq 0 is
                        // the contract for "live only, nothing to resume from".
                        Signal::ToolOutput { name, chunk } => {
                            let data = serde_json::json!({ "name": name, "chunk": chunk });
                            publish(&sender, 0, FrameKind::ToolOutput, data);
                        }
                        // The question, written before the turn blocks on it. A
                        // client that was not watching when the frame went out can
                        // read it back from the log, which is the whole reason a
                        // device question is a stored frame and not a signal.
                        Signal::Approval {
                            approval_id,
                            tool,
                            arguments,
                            reason,
                            created_at,
                        } => {
                            let data = approval_payload(
                                &writer_job,
                                &approval_id,
                                &tool,
                                &arguments,
                                reason.as_deref(),
                                &created_at,
                            );
                            if let Ok(Some(seq)) =
                                store.append(&writer_job, FrameKind::Approval, &data)
                            {
                                publish(&sender, seq, FrameKind::Approval, data);
                            }
                        }
                        Signal::Asked { request } => {
                            let data = serde_json::json!({
                                "request": &request,
                                "answer": serde_json::Value::Null,
                            });
                            if let Ok(Some(seq)) =
                                store.append(&writer_job, FrameKind::Asked, &data)
                            {
                                publish(&sender, seq, FrameKind::Asked, data);
                            }
                            // The same question in the contract's vocabulary, one
                            // frame per question so a phone can draw a tappable
                            // list instead of parsing the browser's card shape.
                            for ask in ask_frames(&writer_job, &request) {
                                if let Ok(Some(seq)) =
                                    store.append(&writer_job, FrameKind::Ask, &ask)
                                {
                                    publish(&sender, seq, FrameKind::Ask, ask);
                                }
                            }
                        }
                        // The same kind again, now carrying the decision. Written
                        // rather than amended: the log is append-only, and a reader
                        // that takes the last `asked` frame for a job has both the
                        // question and what was decided about it.
                        Signal::Answered { request, answer } => {
                            let data = serde_json::json!({
                                "request": &request,
                                "answer": &answer,
                            });
                            if let Ok(Some(seq)) =
                                store.append(&writer_job, FrameKind::Asked, &data)
                            {
                                publish(&sender, seq, FrameKind::Asked, data);
                            }
                        }
                        Signal::Attached {
                            id,
                            name,
                            size,
                            media_type,
                        } => {
                            let data = serde_json::json!({
                                "id": &id,
                                "name": &name,
                                "size": size,
                                "media_type": &media_type,
                            });
                            if let Ok(Some(seq)) =
                                store.append(&writer_job, FrameKind::Attachment, &data)
                            {
                                publish(&sender, seq, FrameKind::Attachment, data);
                            }
                        }
                        Signal::Done {
                            text,
                            usage,
                            capped,
                            wrapped_up,
                            rounds,
                            duration_ms,
                            context_tokens,
                        } => {
                            if let Ok(mut last) = last_turn.lock() {
                                *last = Some((capped, text.clone()));
                            }
                            // `status` is the contract's terminal word, carried
                            // on the frame this daemon has always called `done`.
                            // Renaming the frame would break every shipped
                            // client; adding the word costs nothing and lets a
                            // reader tell a finished turn from a stopped one
                            // without inferring it from the text.
                            // The receipt the phone draws under the answer.
                            //
                            // The footer needs more than the provider's usage
                            // object: it names the model, the round count, the
                            // wall time, the context size and - when the operator
                            // has declared a price - the turn's cost. None of
                            // those travelled on this frame, so a footer drawn
                            // from the live stream had no numbers until the chat
                            // was reopened and read back from the transcript.
                            // Every value here is the same one written to the row
                            // a moment later, so the live view and the reopened
                            // one cannot disagree.
                            let receipt = receipt_for(
                                store.db(),
                                &turn_model,
                                &usage,
                                rounds,
                                duration_ms,
                                context_tokens,
                                &tools,
                            );
                            let data = serde_json::json!({
                                "text": &text,
                                "usage": &usage,
                                "status": "ok",
                                // The same object the transcript sends as
                                // `accounting`, so one decoder on the client reads
                                // a live turn and a reopened one identically.
                                "accounting": receipt,
                            });
                            // The turn's own duration, recorded only when it
                            // crossed the slow watermark: a diagnostic buffer
                            // full of fast turns hides the slow one.
                            crate::diagnostics::record_turn(
                                turn_started.elapsed().as_millis() as i64,
                                &writer_job,
                            );
                            match store.finish(&writer_job, FrameKind::Done, &data) {
                                // The transcript row is written only by the worker
                                // that won the terminal frame. A turn cancelled
                                // while the provider was still answering is not
                                // settled: the operator already ended it, and an
                                // answer landing afterwards would overwrite that
                                // decision. The row is closed below, from the
                                // status the cancel left.
                                Ok(Some(seq)) => {
                                    if let Some(write) = &write_target {
                                        let _ = crate::web::chat::settle(
                                            store.db(),
                                            &write.answer_id,
                                            &text,
                                            Some(&reasoning),
                                            &tools,
                                            Some(&usage),
                                            accounting_from(
                                                &usage,
                                                capped,
                                                wrapped_up,
                                                rounds,
                                                duration_ms,
                                                context_tokens,
                                            ),
                                        );
                                        // Then, and only then, the name. A title
                                        // is a nicety and never sits between the
                                        // operator and the reply, which is the same
                                        // order the browser publishes in. Without
                                        // this a conversation started from the
                                        // phone kept its truncated first sentence
                                        // forever while the browser's got a real
                                        // name - and that reading is exactly the
                                        // one the rail shows.
                                        if let Some(config) = &write.title
                                            && crate::web::chat::title_is_provisional(
                                                store.db(),
                                                &write.conversation,
                                                &write.question,
                                            )
                                            .unwrap_or(false)
                                        {
                                            let suggested = crate::web::chat::suggest_title(
                                                config,
                                                &write.question,
                                                &text,
                                            );
                                            let renamed = suggested.as_deref().and_then(|title| {
                                                crate::web::chat::set_title(
                                                    store.db(),
                                                    &write.conversation,
                                                    &write.question,
                                                    title,
                                                )
                                                .ok()
                                                .map(|rows| (title, rows))
                                            });
                                            // Recorded either way: a role that
                                            // never lands is the kind of quiet
                                            // no-op this platform refuses to ship.
                                            let detail = match &renamed {
                                                Some((title, rows)) => {
                                                    format!("title=`{title}`; rows={rows}")
                                                }
                                                None => "no title suggested".to_owned(),
                                            };
                                            let _ = crate::auth::AuthStore::new(store.db().clone())
                                                .audit("device", "chat.title", Some(&detail));
                                        }
                                    }
                                    publish(&sender, seq, FrameKind::Done, data);
                                }
                                Ok(None) => {}
                                Err(_) => {}
                            }
                        }
                        Signal::Failed { code, message } => {
                            let data = serde_json::json!({ "code": &code, "message": &message });
                            match store.finish(&writer_job, FrameKind::Error, &data) {
                                Ok(Some(seq)) => {
                                    if let Some(write) = &write_target {
                                        // The partial text is kept, as the browser
                                        // keeps it: a message that failed mid-answer
                                        // is worth more with the fragment that
                                        // arrived than with nothing at all. A turn
                                        // that failed before it streamed anything -
                                        // a protocol refusal, a provider that never
                                        // answered - has only the failure itself to
                                        // show, so the row says that. An empty body
                                        // is a bubble with no text in it.
                                        let body = if streamed.trim().is_empty() {
                                            &message
                                        } else {
                                            &streamed
                                        };
                                        let _ = crate::web::chat::fail(
                                            store.db(),
                                            &write.answer_id,
                                            &code,
                                            body,
                                        );
                                    }
                                    publish(&sender, seq, FrameKind::Error, data);
                                }
                                Ok(None) => {}
                                Err(_) => {}
                            }
                        }
                    }
                }
            })
        };

        // The prompt: what the client asked, from the row rather than from the
        // request, so a claim after a restart carries the same text.
        // Cloned rather than moved: the row is needed again at the end of the
        // turn, where its device is what a finished reply is announced to.
        let prompt = job.request_text.clone().unwrap_or_default();

        // The key, resolved through the hub's own lookup so a test can inject one.
        // A key that cannot be resolved is a configuration failure and fails the
        // turn before the loop starts, exactly as the browser's does.
        // The hub's own lookup answers an `env:` reference, so a test that injects
        // one still sees its own environment. A `token:` reference goes through
        // the daemon's credential resolver, because the encrypted store lives
        // above this crate and there is exactly one place that reads it.
        let key = match self.resolve_key(&config.key_ref) {
            Ok(key) => key,
            Err(error) => {
                let _ = self
                    .fail_early(&job_id, &sender, error.kind(), &error.to_string())
                    .await;
                self.retire(&job_id);
                return;
            }
        };

        // Which provider this turn is running on, so a refusal can be remembered
        // against it.
        let provider_id = config.provider_id.clone();
        let turn_config = crate::web::chat::TurnConfig {
            base_url: config.base_url,
            key_ref: config.key_ref,
            model: config.model,
            dialect: config.dialect,
            reasoning_split: config.reasoning_split,
            direct: config.direct,
            project: config.project,
            session_header: config.session_header,
        };

        // The turn itself: the same `run_turn_with_key` the browser drives, so a
        // device turn reasons, calls tools and reports them in the same order for
        // the same reasons. It runs to completion on one dedicated thread, because
        // `stream_chat` takes `&mut dyn FnMut` and the sink is not `Send`, and the
        // writer task above still owns every row.
        //
        // A device turn that names a conversation keeps that row current as it
        // goes, exactly like the browser's turn does: the partial answer, run log
        // and round count are flushed so a re-attached phone (or a page watching
        // from the dashboard) sees progress instead of an empty streaming bubble.
        // The writer task still owns the settle; this only keeps the row current.
        // The turn's own clock. Without it the row settles with no duration, and
        // every per-chat p95 on the phone reads as "not measured" - the one number
        // the chat footer exists to show.
        let turn_started = std::time::Instant::now();
        let progress_conversation = conversation.clone();
        let progress_db = store.db().clone();
        // Work the model may hand to the next turn. The sink is built here rather
        // than inside the blocking task, so it holds the same database clone the
        // progress writer uses and no second handle to the store.
        let queue_sink = conversation.as_ref().map(|write| crate::queue::Sink {
            db: progress_db.clone(),
            conversation: write.conversation.clone(),
            device_id: job.device_id.clone().unwrap_or_default(),
            depth: job.chain_depth,
            session_id: job.session_id.clone(),
        });
        // The policy to run a queued task under: the same sandbox, gate, tools and
        // display switches this turn was given.
        let policy_for_drain = policy.clone();
        let renew_job = job_id.clone();
        // The lease heartbeat, on its own thread.
        //
        // A lease is what `deploy.sh` reads to decide whether a turn is running,
        // and it only ever renewed from the streaming sink - so a turn waiting on
        // one long tool call, which emits no stream parts at all, let its 60-second
        // lease lapse while it was still working. A deploy then read the row as
        // idle, restarted under it, and the boot sweep settled a live turn as "the
        // daemon stopped before this turn finished".
        //
        // This thread ticks every 20 seconds regardless of output. It stops when
        // the turn ends: the `Arc` is dropped at the end of this scope, and the
        // loop sees it gone on its next tick.
        let heartbeat_alive = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(true));
        {
            let alive = std::sync::Arc::clone(&heartbeat_alive);
            let heartbeat_db = progress_db.clone();
            let heartbeat_job = renew_job.clone();
            std::thread::Builder::new()
                .name(format!("lease-{heartbeat_job}"))
                .spawn(move || {
                    while alive.load(std::sync::atomic::Ordering::Acquire) {
                        // Sleep in short steps so a finished turn stops renewing
                        // within a second rather than holding a dead lease open for
                        // the full interval.
                        for _ in 0..20 {
                            if !alive.load(std::sync::atomic::Ordering::Acquire) {
                                return;
                            }
                            std::thread::sleep(std::time::Duration::from_millis(100));
                        }
                        let _ = renew_lease(&heartbeat_db, &heartbeat_job);
                    }
                })
                .ok();
        }
        // Which key this turn's question is parked under, decided before the turn
        // starts so the answer route can find it by job id. A turn that writes into
        // a conversation asks under that conversation, which is the key the
        // dashboard's own answer route knows; a turn that names none is a session
        // of its own and asks under its job id, which nothing else can collide with.
        let ask_key = conversation
            .as_ref()
            .map(|write| write.conversation.clone())
            .unwrap_or_else(|| job_id.clone());
        // The registry the turn can ask on, and no other: a service built without
        // one runs a turn that cannot ask rather than one that parks a question no
        // route in this process can reach.
        let ask = self
            .clarify()
            .map(|registry| crate::web::clarify::Ask::new(registry, ask_key.clone()));
        if ask.is_some() {
            self.note_ask(&job_id, &ask_key);
        }
        // How this turn hears a stop. `/v1` has no steering channel, but a cancel
        // is real: `POST /v1/turns/{id}/cancel` moves the job to `cancelled`, and a
        // turn that is parked on a question has to notice that instead of waiting
        // out the hour. Read from the job row rather than from a flag, because the
        // cancel arrives on a different thread with only the job id in hand.
        //
        // Throttled: `poll` is asked at every boundary in the turn loop, and a
        // synchronous read on each one would put a query between every tool call.
        // Half a second matches the slice a parked question wakes on, so a stop is
        // noticed as quickly as a question's own wait would notice it.
        let poll_store = store.clone();
        let poll_job = job_id.clone();
        let mut poll_turn = {
            let mut last = std::time::Instant::now();
            move || {
                // Cheap enough to be worth a clock read on every boundary; the
                // query behind it is not, so it is asked at most twice a second.
                if last.elapsed() < std::time::Duration::from_millis(500) {
                    return crate::web::chat::TurnSignal::Continue;
                }
                last = std::time::Instant::now();
                match poll_store.status(&poll_job) {
                    Ok(Some(status)) if status == "cancelled" => crate::web::chat::TurnSignal::Stop,
                    _ => crate::web::chat::TurnSignal::Continue,
                }
            }
        };
        // Where a produced file would land: the answer row this turn writes, so
        // the reply can carry attachments of its own. Same clone rule as above.
        let attach_target = conversation
            .as_ref()
            .map(|write| crate::web::attach::Target {
                db: store.db().clone(),
                conversation: write.conversation.clone(),
                answer: write.answer_id.clone(),
            });
        // Where a child would land, cloned before the closure for the same reason.
        let dispatch_ids = conversation
            .as_ref()
            .map(|write| (write.conversation.clone(), write.answer_id.clone()));
        // Cloned before the closure: the vision role and the files are only
        // read inside the turn's blocking task.
        let vision_job = conversation
            .as_ref()
            .map(|write| (write.files.clone(), write.vision.clone()));
        // The exchange this turn continues. Without it every phone turn arrived as
        // one user message with nothing behind it, so a model in a two-hour chat
        // answered as if it had just met the operator: the "moved to a new session
        // and went dumb" report. The browser lane has always carried this; the
        // device lane never did. Read here because the turn below runs in a closure
        // that moves what it captures.
        let carried_history = match conversation.as_ref() {
            Some(write) => match crate::web::chat::load(store.db(), &write.conversation) {
                Ok(rows) => crate::web::chat::history(&rows, &write.answer_id),
                Err(_) => Vec::new(),
            },
            None => Vec::new(),
        };
        // The objective of the conversation this turn files into, when one is set. A turn
        // that carries it is told what it is for and given a round budget sized to
        // finish it, which is what "work through to completion" needs from a single
        // turn: the loop is the round budget and the objective, not a background
        // process the operator cannot see.
        //
        // Read through `crate::goal` rather than straight out of the settings table,
        // because that is where the small-talk gate lives. A greeting carries no
        // task, so with a goal in the prompt the only instruction left is the
        // objective: "Sup" became a warehouse sweep, twice, and the gate is the fix.
        let goal = crate::goal::for_turn(
            store.db(),
            conversation
                .as_ref()
                .map(|write| write.conversation.as_str()),
            &prompt,
        );
        // The operator's soft token cap, read here for the same reason the goal is:
        // the turn below runs in a closure that takes the store, and a setting read
        // after that point would be a borrow of a value that has moved.
        let soft_cap = crate::web::store::settings_get(store.db(), crate::budget::SETTING_SOFT_CAP)
            .ok()
            .flatten();
        // The same two handles the `TurnSettings` hands the `budget` tool. Taken
        // out here, before the closure owns the store, because they are needed
        // inside it and a clone there would be a borrow of a moved value.
        let budget_db = store.db().clone();
        let budget_conversation = conversation
            .as_ref()
            .map(|write| write.conversation.clone());

        // The pool this turn offers, read once before the worker thread is
        // spawned: the hub owns it behind a lock, and a turn must not take that
        // lock on every round.
        let mcp = self.mcp();

        let turn_task = tokio::task::spawn_blocking(move || {
            let TurnPolicy {
                sandbox,
                approval_policy,
                tools,
                max_rounds,
                goal_rounds_ceiling,
                context_budget,
                show_reasoning,
                show_tool_log,
                agents_enabled,
            } = policy;
            // A child lands on the answer row this turn already owns. A turn with
            // no conversation has no such row, so it dispatches nothing.
            let dispatch_target = if agents_enabled { dispatch_ids } else { None };
            // The one place a device turn can be stopped from writing. The
            // approvals queue can be read and answered over `/v1`, but a running
            // turn does not park a call: nothing on this surface resumes a turn
            // after a decision lands, so a parked call would end as a turn that
            // silently did nothing. Under `ask` and a confined sandbox it is
            // refused with the reason and the model is told so; a full sandbox or
            // `never` runs it, because the operator already said writes are
            // allowed here.
            let unconfined = sandbox.mode() == crate::onboarding::permissions::SandboxMode::Full;
            let mut gate = |call: &core_domain::ToolCall| -> crate::web::chat::GateDecision {
                // A write, or any call into an MCP server: both are code the
                // operator installed acting on their behalf, so both wait under
                // `ask`, exactly as they do in the browser.
                let gated = call.name == "write_file"
                    || crate::mcp::protocol::split_qualified(&call.name).is_some();
                if !gated
                    || unconfined
                    || approval_policy == crate::onboarding::permissions::ApprovalPolicy::Never
                {
                    return crate::web::chat::GateDecision::Run;
                }
                crate::web::chat::GateDecision::Refuse {
                    reason: "a device turn cannot park a call for approval: the queue is \
                             readable and answerable over /v1, but a running turn does not \
                             wait for a decision, so nothing was run"
                        .to_owned(),
                }
            };
            // A long-job turn is allowed to keep working. The raise is conditional:
            // an ordinary question keeps the operator's budget, and only a message
            // that names a long job is lifted, as far as the ceiling setting allows.
            // The cap exists so a goal that will never finish cannot spend a night
            // of tokens, not to interrupt a job halfway. A greeting carries no goal
            // and asks for nothing, so it is handed neither.
            // A continuation is continued work by definition. Its prompt is the
            // machine's "Continue this job", which names no long-job marker, so
            // gating the raise on the prompt alone gave every continuation the
            // ordinary budget and the ordinary continuation ceiling. That is the
            // nudge loop: the first turn was lifted, the ones after it were not.
            let raise = crate::goal::wants_long_job_for_turn(job.chain_depth, &prompt);
            let max_rounds = crate::goal::rounds(max_rounds, raise, goal_rounds_ceiling);
            // The budget is stated before the first round. The loop's own notices
            // arrive at the last two, which is too late to plan a job that needs
            // two turns: the model used to learn the size of the budget by hitting
            // it.
            let system = match system {
                Some(system) => Some(format!(
                    "{system}\n\n{}",
                    crate::web::chat::budget_notice(max_rounds)
                )),
                None => Some(crate::web::chat::budget_notice(max_rounds)),
            };
            let system = crate::goal::with_objective(system, goal.as_deref());
            let system = crate::goal::with_long_job_note(system, &prompt);
            let index_enabled = !matches!(
                crate::web::store::settings_get(
                    &budget_db,
                    crate::tools::SETTING_TOOL_INDEX_ENABLED
                )
                .ok()
                .flatten()
                .as_deref()
                .map(str::trim),
                Some("false")
            );
            let wall_clock = crate::tools::turn_wall_clock(
                crate::web::store::settings_get(&budget_db, crate::tools::SETTING_TURN_WALL_CLOCK)
                    .ok()
                    .flatten()
                    .as_deref(),
            );
            let settings = crate::web::chat::TurnSettings {
                tools,
                max_rounds,
                wall_clock,
                // Dispatch is offered when this turn has somewhere to put a child:
                // the operator's switch is on, the sandbox is Full, and there is
                // an answer row to count the child against. The tool is offered
                // exactly when the desk exists, so a surface that cannot run a
                // child never sees the tool.
                agents: dispatch_target.is_some(),
                index: index_enabled,
                context_budget,
                // The database the turn already writes to, and the conversation it
                // is writing into: a bare `budget` call reports this chat.
                db: Some(budget_db.clone()),
                conversation: budget_conversation.clone(),
                // The ceiling the operator stored, read once here so the `budget`
                // tool reports the same number the settings page shows.
                soft_cap: soft_cap.clone(),
            };
            // What the turn has produced so far, for the conversation row. Once a
            // second, not once a token: a body write per fragment would put a
            // SQLite transaction between the model and the phone for every few
            // words, and the only thing that has to be fresh is "this moved
            // recently".
            let mut streamed = String::new();
            let mut records: Vec<crate::web::chat::ToolRecord> = Vec::new();
            let mut rounds = 0usize;
            let progress_answer = progress_conversation
                .as_ref()
                .map(|write| write.answer_id.clone());
            let mut written_at = std::time::Instant::now();
            const PROGRESS_EVERY: std::time::Duration = std::time::Duration::from_millis(900);
            let mut flush = |force: bool,
                             streamed: &str,
                             records: &[crate::web::chat::ToolRecord],
                             rounds: usize| {
                if let Some(answer) = &progress_answer
                    && (force || written_at.elapsed() >= PROGRESS_EVERY)
                {
                    written_at = std::time::Instant::now();
                    let _ =
                        crate::web::chat::progress(&progress_db, answer, streamed, records, rounds);
                }
            };
            // The lease is what `deploy.sh` reads to decide whether a turn is
            // running. Renewed here rather than only at the claim, so a ten-minute
            // turn is not fifteen rows of "idle" to a deploy that then kills it.
            //
            // Renewal ran ONLY inside this sink, which is a bug: the sink fires on
            // stream parts, and a turn waiting on one long tool call emits none.
            // A fifteen-round turn did exactly that, its 60-second lease lapsed
            // while the tool was still running, `deploy.sh` read the row as idle
            // and restarted under it, and the boot sweep settled a live turn as
            // "the daemon stopped before this turn finished". The heartbeat is now
            // owned by a thread of its own (`lease_heartbeat` below), so it ticks
            // whether or not the turn is producing output.
            let mut renewed_at = std::time::Instant::now();
            const RENEW_EVERY: std::time::Duration = std::time::Duration::from_secs(20);
            let mut sink = |part: crate::web::chat::StreamPart<'_>| {
                if renewed_at.elapsed() >= RENEW_EVERY {
                    renewed_at = std::time::Instant::now();
                    let _ = renew_lease(&progress_db, &renew_job);
                }
                match part {
                    crate::web::chat::StreamPart::Text(fragment) => {
                        if !fragment.is_empty() {
                            streamed.push_str(fragment);
                            let _ = tx.send(Signal::Delta(fragment.to_owned()));
                            flush(false, &streamed, &records, rounds);
                        }
                    }
                    crate::web::chat::StreamPart::Reasoning(fragment) => {
                        // The same switch the browser honours: off means the reasoning
                        // never leaves the daemon.
                        if show_reasoning && !fragment.is_empty() {
                            let _ = tx.send(Signal::Reasoning(fragment.to_owned()));
                        }
                    }
                    crate::web::chat::StreamPart::Round {
                        round,
                        max_rounds,
                        tools_allowed,
                    } => {
                        // The count the row stores is rounds completed.
                        rounds = round.saturating_sub(1);
                        flush(false, &streamed, &records, rounds);
                        // And the round is announced: it is the only signal that
                        // separates "the model is thinking" from "a command is
                        // running", which used to look identical on the phone.
                        let _ = tx.send(Signal::Round {
                            round,
                            max_rounds,
                            tools_allowed,
                        });
                    }
                    crate::web::chat::StreamPart::Tool {
                        name,
                        arguments,
                        output,
                        is_error,
                        asked,
                    } => {
                        records.push(crate::web::chat::ToolRecord {
                            name: name.to_owned(),
                            arguments: arguments.to_owned(),
                            output: output.to_owned(),
                            is_error,
                            asked: asked.cloned(),
                        });
                        flush(true, &streamed, &records, rounds);
                        // A settled question is written again under the same kind, now
                        // carrying the decision, so a client reading the job log gets
                        // the question and the answer from the last `asked` frame
                        // rather than from a second kind it would have to know about.
                        if let Some(settled) = asked
                            && let Some(answer) = settled.answer.clone()
                        {
                            let _ = tx.send(Signal::Answered {
                                request: settled.request.clone(),
                                answer,
                            });
                        }
                        // Behind its own switch, as in the browser: a run log that is
                        // off does not ship command output anyway.
                        if show_tool_log {
                            let _ = tx.send(Signal::Tool {
                                name: name.to_owned(),
                                arguments: arguments.to_owned(),
                                output: output.to_owned(),
                                is_error,
                            });
                        }
                    }
                    // A call that has started but not finished. Announced, because a
                    // two-minute command is otherwise a silence that reads exactly
                    // like a turn that died.
                    crate::web::chat::StreamPart::Attached {
                        id,
                        name,
                        size,
                        media_type,
                    } => {
                        let _ = tx.send(Signal::Attached {
                            id: id.to_owned(),
                            name: name.to_owned(),
                            size,
                            media_type: media_type.to_owned(),
                        });
                    }
                    crate::web::chat::StreamPart::ToolStart { name, arguments } => {
                        let _ = tx.send(Signal::ToolStart {
                            name: name.to_owned(),
                            arguments: arguments.to_owned(),
                        });
                    }
                    // The question, out before the turn blocks on it, exactly as the
                    // browser sends it. The frame is also written to the job log, so a
                    // client that reconnects reads it back rather than missing the one
                    // moment the turn was waiting on a person.
                    crate::web::chat::StreamPart::Approval {
                        approval_id,
                        tool,
                        arguments,
                        reason,
                        created_at,
                    } => {
                        let _ = tx.send(Signal::Approval {
                            approval_id: approval_id.to_owned(),
                            tool: tool.to_owned(),
                            arguments: arguments.to_owned(),
                            reason: reason.map(str::to_owned),
                            created_at: created_at.to_owned(),
                        });
                    }
                    crate::web::chat::StreamPart::Asked { request } => {
                        let _ = tx.send(Signal::Asked {
                            request: request.clone(),
                        });
                    }
                    // A result cut to fit the window. The phone reads its job status
                    // and renders no run log, so there is nowhere to annotate; the arm
                    // is here so the surface states where it goes rather than being
                    // silently wrong about a frame it never expected.
                    crate::web::chat::StreamPart::Elided { .. } => {}
                    // The chunks that build that output, as they arrive. The
                    // finished call still carries the whole of it, so a reader that
                    // reconnects reads one frame instead of a hundred.
                    crate::web::chat::StreamPart::ToolOutput { name, chunk } => {
                        let _ = tx.send(Signal::ToolOutput {
                            name: name.to_owned(),
                            chunk: chunk.to_owned(),
                        });
                    }
                }
            };
            // The picture reaches a model that can see it here, on this
            // blocking thread, and never in the request that queued the turn:
            // `describe_images` builds a runtime and calls a provider, which
            // takes seconds and cannot run on the async handler.
            let prompt = match &vision_job {
                Some((files, vision)) if !files.is_empty() => {
                    crate::web::chat::prompt_with_vision(prompt, files, vision.as_ref())
                }
                _ => prompt,
            };
            // The question row is part of the history read above, so the
            // operator's words are already in it. `prompt` is only appended when
            // it says something the row does not - a described image, or a turn
            // with no row at all.
            let mut messages = carried_history;
            let already_carried = messages
                .iter()
                .rev()
                .find(|message| message.role == core_runtime::provider::ChatRole::User)
                .is_some_and(|message| message.content.trim() == prompt.trim());
            if !already_carried {
                messages.push(core_runtime::provider::ChatMessage::text(
                    core_runtime::provider::ChatRole::User,
                    prompt,
                ));
            }
            let desk = dispatch_target.as_ref().map(|(conversation, answer)| {
                crate::subagents::Desk::new(
                    desk_db.clone(),
                    turn_config.clone(),
                    system.clone(),
                    sandbox.workspace().to_path_buf(),
                    conversation.clone(),
                    Some(answer.clone()),
                )
                .with_key(key.clone())
            });
            let search = crate::search::Access::new(desk_db.clone());
            // The fallback the phone never had.
            //
            // A phone turn ran the primary and nothing else. When the provider was
            // out of credits - or unreachable, or refusing - the turn simply
            // failed, even with a fallback pinned, because the fallback was only
            // ever consulted by the browser's turn. The operator changed the model
            // and hit the same exhausted account, because every model behind one
            // provider shares one balance.
            //
            // So the phone runs the same resilient turn the browser runs: the
            // primary, and on its failure the fallback once.
            // The key is already resolved - this path resolved it when it built
            // the turn - so the variant that takes it is the one used. The one
            // that resolves it again reads the environment, and a turn whose key
            // came from somewhere else would fail before it began.
            let fallback_key = fallback
                .as_ref()
                .and_then(|config| crate::oauth::credential::resolve_key_now(&config.key_ref).ok());
            let (outcome, resilient_note) = crate::web::chat::run_turn_resilient_with_keys(
                &turn_config,
                &key,
                fallback.as_ref(),
                fallback_key.as_ref(),
                system,
                messages,
                &sandbox,
                &mut gate,
                mcp.as_deref(),
                None, // the web-extract role
                None, // the image role
                // The dispatch desk, when this turn may hand work off. Built from
                // the same gates the browser uses: the operator's switch, the Full
                // sandbox, and an answer row to count children against.
                desk.as_ref(),
                attach_target.as_ref(),
                // The same catalog the browser carries: names and descriptions
                // are in the prompt above, and a body is read on demand.
                skills.as_ref(),
                // The phone searches the same index the browser does. The access
                // is built from the same database clone the dispatch desk uses, so
                // a device turn and a web turn answer from one transcript.
                Some(&search),
                queue_sink.as_ref(),
                settings,
                // A phone can ask now. The question parks this turn's thread, goes
                // out as an `asked` frame on the job stream and is written to the
                // job log, and `POST /v1/turns/{id}/answer` settles it. A service
                // built without a registry has no route to answer, so the tool is
                // not offered there at all rather than parking a question nobody
                // can reach.
                ask.as_ref(),
                // Nothing steers this turn. Steering belongs to the browser: `/v1`
                // has no surface for a second message into a running job. A cancel
                // is heard, though, and hearing it here is what lets a question
                // that nobody answers end with the turn instead of outlasting it.
                &mut poll_turn,
                &mut sink,
            );
            match outcome {
                Ok(outcome) => {
                    let usage =
                        serde_json::to_value(outcome.usage).unwrap_or(serde_json::Value::Null);
                    let _ = tx.send(Signal::Done {
                        text: outcome.text,
                        usage,
                        capped: outcome.capped,
                        wrapped_up: outcome.wrapped_up,
                        rounds: outcome.rounds as u64,
                        duration_ms: turn_started.elapsed().as_millis() as u64,
                        context_tokens: outcome.context_tokens,
                    });
                }
                Err((code, message)) => {
                    // A provider that answers "you have insufficient credits" is not
                    // having a bad minute.
                    //
                    // Every model behind one provider shares one balance, so every
                    // model behind it will say the same thing. Remembering it means
                    // the next turn starts somewhere else instead of burning the
                    // same refusal - and the operator changing the model and
                    // hitting the same account does not happen again.
                    if code == "rate_limit" || code == "insufficient_quota" {
                        let until = crate::auth::format_timestamp(
                            crate::auth::now() + std::time::Duration::from_secs(3600),
                        );
                        let _ = crate::onboarding::mark_provider_exhausted_db(
                            &fallback_db,
                            &provider_id,
                            &until,
                        );
                    }
                    // Say what the fallback did.
                    //
                    // A phone turn that failed after the fallback ran looks exactly
                    // like one that failed on the primary, so the operator cannot
                    // tell that the answer came from somewhere else - and cannot
                    // tell that the provider they are looking at is the one that
                    // failed.
                    match &resilient_note {
                        crate::web::chat::ResilientNote::Retried {
                            primary_model,
                            primary_code,
                            model,
                        } => {
                            let detail = format!(
                                "primary={primary_model}; primary_code={primary_code}; \
                                 fallback={model}"
                            );
                            let _ = crate::auth::AuthStore::new(fallback_db.clone()).audit(
                                "device",
                                "chat.fallback",
                                Some(&detail),
                            );
                        }
                        crate::web::chat::ResilientNote::FallbackUnusable(reason) => {
                            let detail = format!("the fallback could not be used: {reason}");
                            let _ = crate::auth::AuthStore::new(fallback_db.clone()).audit(
                                "device",
                                "chat.fallback",
                                Some(&detail),
                            );
                        }
                        crate::web::chat::ResilientNote::Primary => {}
                    }
                    let _ = tx.send(Signal::Failed { code, message });
                }
            }
        });

        let _ = turn_task.await;
        let _ = writer.await;
        // The turn is over, so nothing should renew its lease any more. Setting
        // this false stops the heartbeat on its next short sleep instead of leaving
        // a dead turn's lease live until the interval ran out - which would make a
        // finished turn look busy to a deploy.
        heartbeat_alive.store(false, std::sync::atomic::Ordering::Release);

        // Work this turn handed forward runs now, strictly after its own row is
        // settled: a queued task and the turn that queued it must never write one
        // conversation at the same time. Only a turn that finished drains. A turn
        // the operator stopped, or one that failed, leaves the queue where it is
        // for the next message to pick up.
        if let Some(write) = &conversation
            && matches!(
                store.status(&job_id).ok().flatten().as_deref(),
                Some("succeeded")
            )
        {
            let depth = job.chain_depth;
            let mut queued = crate::queue::next(store.db(), &write.conversation)
                .ok()
                .flatten();
            let finished = last_turn.lock().ok().and_then(|last| last.clone());
            // A capped turn that queued nothing gets one continuation of its own,
            // because the reason it stopped was the budget rather than the work.
            // Bounded by `MAX_AUTO`: the daemon does not decide to keep going a
            // third time on its own.
            if queued.is_none()
                && let Some((true, text)) = finished
            {
                // How far this turn may carry itself depends on what it was asked to do.
                //
                // `MAX_AUTO` exists so an ordinary turn cannot chain, and it is right for
                // one: a question answered in two rounds has nothing left to finish. A job
                // the operator asked for is the opposite case - it caps BECAUSE it is
                // unfinished - and stopping it at two continuations is the daemon
                // interrupting work the operator explicitly wanted done. A long job reads
                // the operator's own cap; every other turn keeps the old one.
                let long_job = crate::goal::wants_long_job_for_turn(
                    job.chain_depth,
                    job.request_text.as_deref().unwrap_or_default(),
                );
                let cap = crate::queue::auto_rounds(
                    crate::web::store::settings_get(store.db(), crate::queue::SETTING_AUTO_ROUNDS)
                        .ok()
                        .flatten()
                        .as_deref(),
                    long_job,
                );
                if depth < cap {
                    let prompt = crate::queue::continuation_prompt(&text);
                    if crate::queue::enqueue(
                        store.db(),
                        &write.conversation,
                        job.device_id.as_deref().unwrap_or_default(),
                        job.session_id.as_deref(),
                        &prompt,
                        depth + 1,
                    )
                    .is_ok()
                    {
                        queued = crate::queue::next(store.db(), &write.conversation)
                            .ok()
                            .flatten();
                    }
                }
            }
            if let Some(queued) = queued {
                self.start_queued(&policy_for_drain, &write.conversation, queued)
                    .await;
            }
        }
        // A turn that ended without settling its transcript row leaves the
        // conversation holding a question whose answer never arrives. The job's own
        // status says what happened, so the row is closed from it rather than left
        // streaming for the next start to guess at. A row the writer already
        // settled or failed is left exactly as it was.
        if let Some(write) = &conversation
            && matches!(
                crate::web::chat::still_streaming(store.db(), &write.answer_id),
                Ok(true)
            )
        {
            let status = store.status(&job_id).ok().flatten().unwrap_or_default();
            let (code, body) = match status.as_str() {
                "cancelled" => ("cancelled", "Stopped before it finished."),
                _ => (
                    "turn_unsettled",
                    "The turn ended before it produced an answer.",
                ),
            };
            let _ = crate::web::chat::fail(store.db(), &write.answer_id, code, body);
        }

        // Then the phone. A turn that finished is the one thing this daemon does
        // that the operator is not watching for, and a reply nobody is told
        // about is a reply he finds on the next launch. Announced only on
        // `succeeded`: a cancelled or failed turn already says so on the stream a
        // live client is reading, and a banner for it would be noise.
        self.announce_finished(&job, conversation.as_ref()).await;

        self.retire(&job_id);
    }

    /// Tell the device that asked for this turn that its reply is ready.
    ///
    /// Every failure here is a log line. The reply is already written and the
    /// phone can read it, so a push that does not land must never turn a good
    /// turn into a failed one.
    async fn announce_finished(&self, job: &JobRow, conversation: Option<&ConversationTurn>) {
        // No owning device is a fact to route around, not a reason to stop: a
        // turn that started on the web UI has none, and `all` and `targeted` are
        // perfectly able to reach a phone without one. The empty id is what
        // `origin` refuses with a logged reason, so the decision is made once, in
        // the router, rather than twice with one copy here.
        let device_id = job.device_id.clone().unwrap_or_default();
        let status = self
            .store
            .status(&job.id)
            .ok()
            .flatten()
            .unwrap_or_default();
        if !crate::device::notify::worth_announcing(&status) {
            return;
        }
        let text = match self.store.reply_text(&job.id) {
            Ok(text) => text,
            Err(error) => {
                tracing::warn!(%error, "cannot read a finished reply back for the push body");
                return;
            }
        };
        if text.trim().is_empty() {
            return;
        }
        let sender = self.apns.lock().ok().and_then(|slot| slot.clone());
        let push = self.push.lock().ok().and_then(|slot| slot.clone());
        // Three settings, read the way this call site already read one: inline,
        // through the same helper, with no extra plumbing. They are read even
        // when the master switch is off, because the decision needs to say which
        // scope it was under, not only that it was disabled.
        let read = |key: &str| {
            crate::web::store::settings_get(self.store.db(), key)
                .ok()
                .flatten()
        };
        let notify = read(crate::push::SETTING_NOTIFY_ON_REPLY);
        let enabled = crate::push::notify_on_reply_enabled(notify.as_deref());
        // Read even when the master switch is off, because the settings record
        // renders what is stored rather than what is in force, and a turn that
        // reaches nobody still has to say which scope it was under.
        let scope = crate::push::notify_scope(read(crate::push::SETTING_NOTIFY_SCOPE).as_deref());
        let devices =
            crate::push::notify_devices(read(crate::push::SETTING_NOTIFY_DEVICES).as_deref());
        let announcement = crate::device::notify::Announcement {
            device_id,
            job_id: job.id.clone(),
            text,
            conversation: conversation.map(|write| write.conversation.clone()),
            message_id: conversation.map(|write| write.answer_id.clone()),
            scope,
            devices,
        };
        // Which devices still exist, so `all` and `targeted` reach phones rather
        // than tokens. A registration outlives the device row it points at, and
        // a scope that pushes into a deleted phone's token reports a delivery
        // that nobody received. A failed read is not fatal to the turn: the
        // announcement goes out unfiltered and the reason is logged, because a
        // reply the operator was waiting for should not be silent over a lookup.
        let live: Option<Vec<String>> = match crate::web::store::devices_list(self.store.db()) {
            Ok(rows) => Some(
                rows.into_iter()
                    .filter(|device| device.paired && device.revoked_at.is_none())
                    .map(|device| device.id)
                    .collect::<Vec<String>>(),
            ),
            Err(error) => {
                tracing::warn!(
                    %error,
                    "cannot read the device list; announcing without a paired-device filter"
                );
                None
            }
        };
        let outcome = crate::device::notify::announce(
            sender,
            push.as_ref(),
            &announcement,
            enabled,
            live.as_deref(),
        )
        .await;
        match &outcome {
            crate::device::notify::Announced::Delivered(count) => {
                tracing::info!(
                    job = %job.id,
                    delivered = count,
                    "announced the finished reply on the phone that asked for it"
                );
            }
            crate::device::notify::Announced::Failed(reason) => {
                tracing::warn!(
                    job = %job.id,
                    "could not announce the finished reply: {reason}"
                );
            }
            // A device with no registration, or a host with no sender, is not an
            // error: it is a phone that has not registered yet.
            _ => {}
        }
    }

    /// Write a terminal frame for a job that never reached the provider, and
    /// publish it, so a subscriber that connected between the `202` and the
    /// failure is not left with a stream that closes without saying why.
    async fn fail_early(
        &self,
        job_id: &str,
        sender: &broadcast::Sender<TurnFrame>,
        code: &str,
        message: &str,
    ) -> Option<i64> {
        let store = self.store.clone();
        let owner = job_id.to_owned();
        let data = serde_json::json!({ "code": code, "message": message });
        let written_data = data.clone();
        let written = tokio::task::spawn_blocking(move || {
            store.finish(&owner, FrameKind::Error, &written_data)
        })
        .await;
        match written {
            Ok(Ok(Some(seq))) => {
                publish(sender, seq, FrameKind::Error, data);
                Some(seq)
            }
            _ => None,
        }
    }
}

/// The token accounting a conversation row keeps, read back from the usage the
/// terminal frame carried.
///
/// Usage that does not read back is not a reason to lose the answer: the row still
/// settles with the text it has and reports no numbers, which is what the browser
/// keeps when a provider omits them. Durations are left unset because this worker
/// times nothing: a number invented here would look measured.
fn accounting_from(
    usage: &serde_json::Value,
    capped: bool,
    wrapped_up: bool,
    rounds: u64,
    duration_ms: u64,
    context_tokens: Option<u64>,
) -> crate::web::chat::Accounting {
    serde_json::from_value::<core_domain::Usage>(usage.clone())
        .map(|usage| crate::web::chat::Accounting {
            prompt_tokens: usage.input_tokens(),
            completion_tokens: usage.output_tokens(),
            cached_tokens: usage.cache_read_tokens(),
            duration_ms: Some(duration_ms),
            rounds: Some(rounds),
            // The loop measured this on its last round trip and the value used to
            // stop at the signal, so the column was dead on this lane however
            // well the turn was measured. It crosses now.
            context_tokens,
            // Both facts cross the terminal frame, so the row records what the
            // loop decided instead of leaving "not measured" on every phone
            // turn. `wrapped_up` used to be hardcoded to `None` here because
            // `Signal::Done` did not carry it, which made the column dead on this
            // lane no matter what the loop decided.
            capped: Some(capped),
            wrapped_up: Some(wrapped_up),
        })
        .unwrap_or_default()
}

/// The receipt one finished turn carries, as the transcript sends it.
///
/// One shape for the live `done` frame and the `accounting` object on a
/// transcript row, so a client has one decoder for both and cannot draw a
/// different receipt for the same turn depending on whether it watched the
/// stream or reopened the chat.
///
/// A dollar figure is present only when the operator has declared a price for
/// this model. The daemon does not guess one, so `cost_usd: null` means "nobody
/// said what this costs", which the client renders by saying nothing.
fn receipt_for(
    db: &crate::db::Db,
    model: &str,
    usage: &serde_json::Value,
    rounds: u64,
    duration_ms: u64,
    context_tokens: Option<u64>,
    tools: &[crate::web::chat::ToolRecord],
) -> serde_json::Value {
    let parsed = serde_json::from_value::<core_domain::Usage>(usage.clone()).ok();
    let prompt = parsed.and_then(|usage| usage.input_tokens());
    let completion = parsed.and_then(|usage| usage.output_tokens());
    let cached = parsed.and_then(|usage| usage.cache_read_tokens());
    let prices = crate::web::pricing::prices_for(
        db,
        crate::web::store::settings_get(db, crate::web::pricing::SETTING_PRICES)
            .ok()
            .flatten()
            .as_deref(),
    );
    let cost = crate::web::pricing::cost_of(model, prompt, completion, cached, &prices);
    // The tool and skill counts belong on this frame too.
    //
    // They were added to the transcript read and to the browser's done frame, and
    // forgotten here - so a footer drawn from the LIVE stream showed no tools, no
    // skills and no learned line, and only gained them after the chat was reopened.
    // That is the whole feature invisible on the surface it exists for.
    let (tool_calls, skill_calls) = crate::web::chat::tool_and_skill_counts(tools);
    let tool_list = crate::web::chat::tool_usage(tools);
    let skill_list = crate::web::chat::skill_usage(tools);
    serde_json::json!({
        "model": model,
        "prompt_tokens": prompt,
        "completion_tokens": completion,
        "cached_tokens": cached,
        "duration_ms": duration_ms,
        "rounds": rounds,
        "context_tokens": context_tokens,
        "tool_calls": tool_calls,
        "skill_calls": skill_calls,
        "tool_list": tool_list,
        "skill_list": skill_list,
        "cost_usd": match cost {
            crate::web::pricing::Cost::Amount(amount) => Some(amount),
            crate::web::pricing::Cost::Unpriced => None,
        },
    })
}

/// Publish one frame to whoever is listening. A send with no receivers is not an
/// error: a client that has not connected yet reads the log instead.
fn publish(
    sender: &broadcast::Sender<TurnFrame>,
    seq: i64,
    kind: FrameKind,
    data: serde_json::Value,
) {
    let _ = sender.send(TurnFrame { seq, kind, data });
}

#[cfg(test)]
mod tests {
    use super::*;

    fn store(buffer: usize) -> (TurnStore, String) {
        let db = Db::open_in_memory().expect("in-memory database");
        // `sessions.device_id` is a real foreign key, so the device has to exist
        // before a session can point at it.
        let device = crate::auth::AuthStore::new(db.clone())
            .register_device("phone", "ios")
            .expect("device row");
        (TurnStore::new(db, buffer), device)
    }

    fn queued(store: &TurnStore, device: &str) -> (String, String) {
        let session = store.ensure_session(device).expect("session");
        let job = store
            .create_job(device, &session, None, "reply with the single word: ok")
            .expect("job");
        (job, session)
    }

    /// `source` is recorded on the row, read back by `job_source`, and a word
    /// outside the closed set lands as `phone` rather than failing the turn.
    #[test]
    fn a_job_records_the_source_it_was_created_with() {
        let (store, device) = store(8);
        let session = store.ensure_session(&device).expect("session");
        let watch = store
            .create_job_in(&device, &session, None, "hi", None, 0, "watch")
            .expect("job");
        assert_eq!(store.job_source(&watch), "watch");

        let invented = store
            .create_job_in(&device, &session, None, "hi", None, 0, "wrist")
            .expect("job");
        assert_eq!(store.job_source(&invented), "phone");
        assert_eq!(normalise_source("  WATCH "), "watch");
        assert_eq!(normalise_source(""), "phone");
    }

    /// A provider that is out of credits is not asked again.
    ///
    /// Every model behind one provider shares one balance, so every model behind it
    /// answers "you have insufficient credits" - and changing the model moved the
    /// operator from one refusal to the same refusal. The daemon remembers the
    /// exhaustion and starts the turn on the fallback instead.
    #[test]
    fn an_exhausted_provider_is_routed_around() {
        let (store, _device) = store(8);
        let db = store.db().clone();
        // Two providers: one the chat is pinned to, one the fallback names.
        let registry = serde_json::json!([
            {
                "id": "cloud",
                "name": "Cloud",
                "base_url": "https://cloud.example/v1",
                "key_ref": "env:CLOUD_KEY",
            },
            {
                "id": "local",
                "name": "Local",
                "base_url": "http://127.0.0.1:18081/v1",
                "key_ref": "env:LOCAL_KEY",
            }
        ]);
        crate::web::store::settings_put(
            &db,
            crate::providers::SETTING_REGISTRY,
            &registry.to_string(),
        )
        .expect("registry");
        crate::web::store::settings_put(&db, crate::providers::SETTING_PRIMARY, "cloud")
            .expect("primary");
        crate::web::store::settings_put(&db, crate::onboarding::SETTING_MODEL, "cloud/some-model")
            .expect("model");
        crate::web::store::settings_put(&db, &crate::aux::setting_key("fallback"), "local")
            .expect("fallback model");
        crate::web::store::settings_put(&db, &crate::aux::provider_key("fallback"), "local")
            .expect("fallback provider");

        // Not exhausted: the pinned provider stands.
        let config = store.provider_config().expect("read").expect("a config");
        assert_eq!(config.provider_id, "cloud", "the pinned provider stands");

        // Exhausted: the turn starts on the fallback instead.
        let until = crate::auth::format_timestamp(
            crate::auth::now() + std::time::Duration::from_secs(3600),
        );
        crate::onboarding::mark_provider_exhausted_db(&db, "cloud", &until).expect("mark it");
        let config = store.provider_config().expect("read").expect("a config");
        assert_eq!(
            config.provider_id, "local",
            "a provider that is out of credits is not asked again"
        );
    }

    /// The contract's "cancel is honoured at the next step boundary", stated as
    /// what the storage layer actually does: once the turn is cancelled, the next
    /// step finds nothing to append to. There is no window where a fragment
    /// written after the cancel looks like part of the turn.
    #[test]
    fn a_cancelled_turn_takes_no_further_steps() {
        let (store, device) = store(64);
        let (job, _session) = queued(&store, &device);
        assert!(store.claim(&job).expect("claim"));
        store
            .append(
                &job,
                FrameKind::Step,
                &serde_json::json!({"step_id": "one"}),
            )
            .expect("append")
            .expect("a running turn accepts a step");

        let cancelled = store
            .finish(
                &job,
                FrameKind::Cancelled,
                &serde_json::json!({"reason": "cancel"}),
            )
            .expect("cancel");
        assert!(cancelled.is_some(), "the cancel is the terminal frame");

        for kind in [FrameKind::Step, FrameKind::StepResult, FrameKind::Delta] {
            assert_eq!(
                store
                    .append(&job, kind, &serde_json::json!({"step_id": "two"}))
                    .expect("append is answered, not an error"),
                None,
                "a cancelled turn takes no further {kind:?} frames"
            );
        }
    }

    /// Every field the contract names is present, and the two the queue cannot
    /// answer for are stated as null rather than invented.
    #[test]
    fn an_approval_payload_carries_the_contract_fields() {
        let payload = super::approval_payload(
            "turn-9",
            "appr-1",
            "write_file",
            r#"{"path":"a.txt"}"#,
            Some("looks safe"),
            "2026-11-16T03:00:00Z",
        );
        assert_eq!(payload["turn_id"], "turn-9");
        assert_eq!(payload["approval_id"], "appr-1");
        assert_eq!(payload["scope"], "write_file");
        assert!(
            payload["command"]
                .as_str()
                .expect("command")
                .contains("a.txt")
        );
        assert_eq!(payload["reason"], "looks safe");
        assert!(payload["cwd"].is_null());
        assert!(payload["deadline"].is_null());
    }

    /// The contract's ask is one frame per question, with a stable id and the
    /// choices as labels. A request with two questions makes two frames, not one
    /// card the phone cannot lay out.
    #[test]
    fn a_clarify_request_becomes_one_ask_frame_per_question() {
        let request = crate::web::clarify::Request {
            title: Some("Pick".to_owned()),
            questions: vec![
                crate::web::clarify::Question {
                    question: "Which one?".to_owned(),
                    choices: vec![crate::web::clarify::Choice {
                        label: "first".to_owned(),
                        detail: None,
                    }],
                    multi: false,
                },
                crate::web::clarify::Question {
                    question: "And also?".to_owned(),
                    choices: vec![
                        crate::web::clarify::Choice {
                            label: "a".to_owned(),
                            detail: None,
                        },
                        crate::web::clarify::Choice {
                            label: "b".to_owned(),
                            detail: None,
                        },
                    ],
                    multi: true,
                },
            ],
        };
        let frames = super::ask_frames("turn-1", &request);
        assert_eq!(frames.len(), 2);
        assert_eq!(frames[0]["ask_id"], "turn-1.0");
        assert_eq!(frames[0]["question"], "Which one?");
        assert_eq!(frames[0]["choices"][0], "first");
        assert_eq!(frames[1]["ask_id"], "turn-1.1");
        assert_eq!(frames[1]["multi"], true);
        assert_eq!(frames[1]["choices"].as_array().expect("choices").len(), 2);
        let deadline = frames[0]["deadline"].as_str().expect("a stated deadline");
        assert!(
            time::OffsetDateTime::parse(deadline, &time::format_description::well_known::Rfc3339)
                .is_ok(),
            "the deadline is RFC 3339: {deadline}"
        );
    }

    /// A turn whose worker died is put back in its conversation as a task, at the
    /// next depth, and the terminal frame says so. A turn at the cap is settled
    /// without one, because the daemon does not decide to keep going forever.
    #[test]
    fn a_dead_turn_is_requeued_and_a_capped_one_is_not() {
        let (store, device) = store(64);
        let session = store.ensure_session(&device).expect("session");
        let conversation = crate::web::chat::create_conversation(store.db()).expect("conversation");

        let make = |text: &str, depth: i64| -> String {
            let job = store
                .create_job(&device, &session, None, text)
                .expect("job");
            store
                .db()
                .with_conn(|conn| {
                    conn.execute(
                        "UPDATE jobs SET conversation_id = ?2, request_text = ?3, \
                            chain_depth = ?4, status = 'running', \
                            lease_expires_at = '2000-01-01T00:00:00.000Z' WHERE id = ?1",
                        params![job, conversation, text, depth],
                    )?;
                    Ok(())
                })
                .expect("stamp");
            job
        };
        let reclaimable = make("what did I miss", 0);
        // Reclaimed work is continued work, so its cap is the continuation setting,
        // not the ordinary two-turn ceiling. A row at that cap is not requeued.
        let capped = make(
            "keep going forever",
            crate::queue::auto_rounds(None, true) + 1,
        );

        super::fail_orphaned(store.db()).expect("sweep");

        let queued = crate::queue::next(store.db(), &conversation)
            .expect("read")
            .expect("the dead turn's request is queued");
        assert_eq!(queued.prompt, "what did I miss");
        assert_eq!(queued.depth, 1, "the requeue is one depth further");

        let code = |job: &str| -> String {
            let rows = store.events_after(job, 0).expect("events");
            rows.iter()
                .find(|row| row.kind == FrameKind::Error)
                .map(|row| row.data["code"].as_str().unwrap_or_default().to_owned())
                .unwrap_or_default()
        };
        assert_eq!(code(&reclaimable), "lease_expired");
        assert_eq!(code(&capped), "lease_expired");
        // `queue::next` peeks rather than dequeues, so the count is what proves
        // the capped row asked for nothing back.
        let tasks: i64 = store
            .db()
            .with_conn(|conn| {
                conn.query_row(
                    "SELECT count(*) FROM jobs WHERE kind = 'task' AND status = 'queued' \
                      AND conversation_id = ?1",
                    params![conversation],
                    |row| row.get(0),
                )
            })
            .expect("count");
        assert_eq!(tasks, 1, "only the reclaimable turn was requeued");
    }

    /// A crash and a deploy are different deaths, and the boot sweep says which.
    #[test]
    fn the_boot_sweep_tells_a_dead_worker_from_a_restart() {
        let (store, device) = store(64);
        let (expired_job, _s1) = queued(&store, &device);
        let (restarted_job, _s2) = queued(&store, &device);
        assert!(store.claim(&expired_job).expect("claim"));
        assert!(store.claim(&restarted_job).expect("claim"));
        store
            .db()
            .with_conn(|conn| {
                conn.execute(
                    "UPDATE jobs SET lease_expires_at = '2000-01-01T00:00:00.000Z' WHERE id = ?1",
                    params![expired_job],
                )?;
                Ok(())
            })
            .expect("age the lease");

        let settled = super::fail_orphaned(store.db()).expect("sweep");
        assert_eq!(settled, 2, "both rows were open");

        let code = |job: &str| -> String {
            let rows = store.events_after(job, 0).expect("events");
            rows.iter()
                .find(|row| row.kind == FrameKind::Error)
                .map(|row| row.data["code"].as_str().unwrap_or_default().to_owned())
                .unwrap_or_default()
        };
        assert_eq!(code(&expired_job), "lease_expired");
        assert_eq!(code(&restarted_job), "interrupted");
    }

    /// The lease is the only evidence that a worker is alive, so a claimed job
    /// is visible by its expiry and disappears from the list the moment the lease
    /// is renewed past now.
    #[test]
    fn a_lease_that_stopped_beating_is_visible_and_renewal_clears_it() {
        let (store, device) = store(64);
        let (job, _session) = queued(&store, &device);
        assert!(store.lease_expired_jobs().expect("read").is_empty());
        assert!(
            store.claim(&job).expect("claim"),
            "a queued job is claimable"
        );

        // The claim stamps a lease in the future, so the job is not expired.
        assert!(store.lease_expired_jobs().expect("read").is_empty());

        // Push the lease into the past, as a dead worker would leave it.
        store
            .db()
            .with_conn(|conn| {
                conn.execute(
                    "UPDATE jobs SET lease_expires_at = '2000-01-01T00:00:00.000Z' WHERE id = ?1",
                    params![job],
                )?;
                Ok(())
            })
            .expect("age the lease");
        assert_eq!(store.lease_expired_jobs().expect("read"), vec![job.clone()]);

        // A live worker's renew puts it back out of the list.
        store.renew(&job).expect("renew");
        assert!(store.lease_expired_jobs().expect("read").is_empty());
    }

    /// A turn that emits no stream output still keeps its lease alive.
    ///
    /// The regression this pins: renewal lived inside the streaming sink, so a turn
    /// waiting on one long tool call - which produces no stream parts - let its
    /// 60-second lease lapse while it was still working. `deploy.sh` reads leases to
    /// decide whether a turn is running, so it saw the row as idle, restarted under
    /// the turn, and the boot sweep settled a live turn as interrupted. The
    /// heartbeat is now a thread of its own, independent of output.
    ///
    /// This exercises the mechanism the thread uses rather than the thread itself:
    /// renewing a lapsed lease with no stream activity puts the row back.
    #[test]
    fn a_silent_turn_still_renews_its_lease() {
        let (store, device) = store(64);
        let (job, _session) = queued(&store, &device);
        assert!(store.claim(&job).expect("claim"));

        // Age the lease as a long silent tool call would, with no sink traffic.
        store
            .db()
            .with_conn(|conn| {
                conn.execute(
                    "UPDATE jobs SET lease_expires_at = '2000-01-01T00:00:00.000Z' WHERE id = ?1",
                    params![job],
                )?;
                Ok(())
            })
            .expect("age the lease");
        assert_eq!(store.lease_expired_jobs().expect("read"), vec![job.clone()]);

        // One heartbeat tick, with no stream part involved.
        renew_lease(store.db(), &job).expect("heartbeat");
        assert!(
            store.lease_expired_jobs().expect("read").is_empty(),
            "a silent turn that beat once is not an expired lease"
        );

        // And the row is still `running`, which is what deploy.sh now trusts.
        let running: i64 = store
            .db()
            .with_conn(|conn| {
                conn.query_row(
                    "SELECT COUNT(*) FROM jobs WHERE status = 'running' AND id = ?1",
                    params![job],
                    |row| row.get(0),
                )
            })
            .expect("count");
        assert_eq!(running, 1, "a running row is busy whatever its lease says");
    }

    /// A step frame is an ordinary append: if this ever returns `None` on a
    /// running job, the emission is dead code that a green build will not catch.
    #[test]
    fn a_step_frame_is_written_to_job_events() {
        let (store, device) = store(64);
        let (job, _session) = queued(&store, &device);
        let step = serde_json::json!({
            "turn_id": job,
            "step_id": "run_command",
            "step_type": "tool_call",
            "label": "run_command",
            "started_at": "2026-11-16T03:00:00Z",
        });
        let seq = store
            .append(&job, FrameKind::Step, &step)
            .expect("append")
            .expect("a queued job accepts a step");
        assert_eq!(seq, 1);
        let rows = store.events_after(&job, 0).expect("events");
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].kind, FrameKind::Step);
        assert_eq!(rows[0].data["step_id"], "run_command");
    }

    /// The opening frame is spelled with a dot, so it cannot be confused with a
    /// stored word, and it round-trips through the journal like every other kind.
    #[test]
    fn the_opening_frame_round_trips_and_is_not_terminal() {
        assert_eq!(FrameKind::Start.as_str(), "turn.start");
        assert_eq!(FrameKind::parse("turn.start"), Some(FrameKind::Start));
        assert!(
            !FrameKind::Start.is_terminal(),
            "a turn has not ended at the start"
        );
        assert!(FrameKind::ALL.contains(&FrameKind::Start));
    }

    /// An ack is a promise, so it must prune exactly what it names and nothing
    /// past it, and another device must not be able to move it at all.
    #[test]
    fn an_ack_releases_what_the_client_saw_and_no_more() {
        let (store, device) = store(64);
        let (job, _session) = queued(&store, &device);
        for text in ["one", "two", "three", "four"] {
            store
                .append(&job, FrameKind::Delta, &serde_json::json!({ "text": text }))
                .expect("append")
                .expect("a running job accepts a delta");
        }
        assert_eq!(store.max_seq(&job).expect("max seq"), Some(4));

        let mark = store.acknowledge(&job, &device, 2).expect("ack");
        assert_eq!(mark, Some(2), "the mark is the acked sequence");
        let retained = store.events_after(&job, 0).expect("events");
        assert_eq!(retained.len(), 2, "seq 1 and 2 were released");
        assert_eq!(
            retained[0].seq, 3,
            "the first retained frame is the next one"
        );

        // A replayed older ack never rewinds the mark.
        let mark = store.acknowledge(&job, &device, 1).expect("ack");
        assert_eq!(mark, Some(2));
        assert_eq!(store.events_after(&job, 0).expect("events").len(), 2);

        // Another device cannot ack this turn.
        let other = crate::auth::AuthStore::new(store.db().clone())
            .register_device("other", "ios")
            .expect("device row");
        assert_eq!(store.acknowledge(&job, &other, 4).expect("ack"), None);
        assert_eq!(store.events_after(&job, 0).expect("events").len(), 2);
    }

    #[test]
    fn a_capped_turn_records_what_the_budget_did() {
        let usage = serde_json::to_value(core_domain::Usage::unavailable(
            core_domain::UnavailableReason::FieldsAbsent,
        ))
        .expect("usage is serialisable");
        let accounting = accounting_from(&usage, true, false, 60, 95_000, Some(96_000));
        assert_eq!(accounting.capped, Some(true));
        assert_eq!(accounting.rounds, Some(60));
        assert_eq!(accounting.duration_ms, Some(95_000));
        assert_eq!(accounting.capped, Some(true), "the budget ended this turn");
        // The context reading survives the boundary. It did not before: the
        // signal had no field for it, so every device row stored NULL and the
        // footer's context figure was blank on the phone while the browser's
        // was not.
        assert_eq!(
            accounting.context_tokens,
            Some(96_000),
            "the last round trip's prompt size reaches the row"
        );
        let clean = accounting_from(&usage, false, true, 3, 4_000, None);
        assert_eq!(clean.capped, Some(false));
        assert_eq!(clean.rounds, Some(3));
        assert_eq!(
            clean.context_tokens, None,
            "an unmeasured context stays unmeasured rather than becoming zero"
        );
        // The other fact survives the boundary. It was dead before: the signal
        // had no field for it, so every device row stored NULL.
        assert_eq!(
            clean.wrapped_up,
            Some(true),
            "a turn that wrapped up and wrote its own answer says so"
        );
        assert_eq!(
            accounting.wrapped_up,
            Some(false),
            "a capped turn did not wrap up"
        );
    }

    /// Reasoning keeps its own budget and cannot evict the answer.
    ///
    /// This is the measured failure it exists to prevent: a provider streamed
    /// 8,188 reasoning frames of ~12.8 characters against three delta frames, and
    /// because both kinds shared one retention number the reasoning spent the
    /// window before the answer began. A phone reconnecting to that turn found
    /// nothing to resume from.
    #[test]
    fn reasoning_cannot_evict_the_answer_from_the_replay_window() {
        // A window wide enough to hold everything this test writes, so the only
        // thing that can evict a reasoning frame is the reasoning budget. Making
        // the shared window the binding constraint here would prove nothing about
        // the two-tier prune.
        let (base, device) = store(128);
        let store = base.with_reasoning_buffer(4);
        let (job, _) = queued(&store, &device);

        // One round marker, then a long train of thought, then the answer.
        store
            .append(&job, FrameKind::Round, &serde_json::json!({ "round": 1 }))
            .expect("append")
            .expect("a live job accepts a round marker");
        for index in 1..=40 {
            let data = serde_json::json!({ "text": format!("thinking {index}") });
            store
                .append(&job, FrameKind::Reasoning, &data)
                .expect("append")
                .expect("a live job accepts reasoning");
        }
        for index in 1..=5 {
            let data = serde_json::json!({ "text": format!("answer {index}") });
            store
                .append(&job, FrameKind::Delta, &data)
                .expect("append")
                .expect("a live job accepts a delta");
        }

        let frames = store.events_after(&job, 0).expect("events");
        let reasoning = frames
            .iter()
            .filter(|frame| frame.kind == FrameKind::Reasoning)
            .count();
        let deltas = frames
            .iter()
            .filter(|frame| frame.kind == FrameKind::Delta)
            .count();

        assert_eq!(
            reasoning, 4,
            "reasoning is held to its own smaller budget, not the shared one"
        );
        assert_eq!(
            deltas, 5,
            "every delta survives: the answer is what a resume came back for"
        );
        assert!(
            frames.iter().any(|frame| frame.kind == FrameKind::Round),
            "the round marker survives too, so a client can show progress"
        );
    }

    /// The reasoning budget is independent of the shared one in both directions.
    #[test]
    fn the_two_budgets_do_not_stand_in_for_each_other() {
        // A generous reasoning budget still cannot exceed the shared window.
        // Braced so the local `store` binding does not shadow the helper above.
        {
            let (base, device) = store(4);
            let store = base.with_reasoning_buffer(1000);
            let (job, _) = queued(&store, &device);
            for index in 1..=20 {
                let data = serde_json::json!({ "text": format!("delta {index}") });
                store
                    .append(&job, FrameKind::Delta, &data)
                    .expect("append")
                    .expect("a live job accepts a delta");
            }
            assert_eq!(
                store.events_after(&job, 0).expect("events").len(),
                4,
                "the shared window is the outer bound whatever reasoning is set to"
            );
        }

        // A reasoning budget of one keeps exactly one.
        let (base, device) = store(64);
        let store = base.with_reasoning_buffer(1);
        let (job, _) = queued(&store, &device);
        for index in 1..=10 {
            let data = serde_json::json!({ "text": format!("thinking {index}") });
            store
                .append(&job, FrameKind::Reasoning, &data)
                .expect("append")
                .expect("a live job accepts reasoning");
        }
        let frames = store.events_after(&job, 0).expect("events");
        assert_eq!(
            frames
                .iter()
                .filter(|frame| frame.kind == FrameKind::Reasoning)
                .count(),
            1,
            "the tail is as small as the budget says"
        );
    }

    /// Pruning reasoning still leaves the sequence climbing and the counter sane.
    ///
    /// `seq` is derived from `MAX(seq)` on insert, so a prune that removed the
    /// newest row would reissue a number a client has already seen. The reasoning
    /// cutoff is a position in the sequence, not a trim of the newest rows, and
    /// this pins that down.
    #[test]
    fn reasoning_pruning_keeps_the_sequence_and_the_min_seq_honest() {
        let (base, device) = store(512);
        let store = base.with_reasoning_buffer(2);
        let (job, _) = queued(&store, &device);
        for index in 1..=6 {
            let data = serde_json::json!({ "text": format!("thinking {index}") });
            let seq = store
                .append(&job, FrameKind::Reasoning, &data)
                .expect("append")
                .expect("a live job accepts reasoning");
            assert_eq!(seq, index, "seq is monotonic from 1 despite pruning");
        }
        let kept: Vec<i64> = store
            .events_after(&job, 0)
            .expect("events")
            .iter()
            .map(|frame| frame.seq)
            .collect();
        assert_eq!(kept, vec![5, 6], "the reasoning tail is the newest rows");
        assert_eq!(
            store.min_seq(&job).expect("min seq"),
            Some(5i64),
            "min_seq reports the oldest row a resume can ask for"
        );

        // The counter survives: the next append is 7, not 3.
        let data = serde_json::json!({ "text": "next" });
        assert_eq!(
            store
                .append(&job, FrameKind::Delta, &data)
                .expect("append")
                .expect("a live job accepts a delta"),
            7
        );
    }

    /// A terminal frame is written through `finish`, which prunes. It must not be
    /// the row that a reasoning cutoff removes, or a finished job would replay
    /// with no end.
    #[test]
    fn a_terminal_frame_survives_reasoning_pruning() {
        let (base, device) = store(512);
        let store = base.with_reasoning_buffer(1);
        let (job, _) = queued(&store, &device);
        for index in 1..=5 {
            let data = serde_json::json!({ "text": format!("thinking {index}") });
            store
                .append(&job, FrameKind::Reasoning, &data)
                .expect("append")
                .expect("a live job accepts reasoning");
        }
        let done = store
            .finish(&job, FrameKind::Done, &serde_json::json!({ "text": "ok" }))
            .expect("finish");
        assert!(done.is_some(), "the terminal frame was written");

        let frames = store.events_after(&job, 0).expect("events");
        assert_eq!(
            frames.last().map(|frame| frame.kind),
            Some(FrameKind::Done),
            "the job still ends in its terminal frame"
        );
        assert_eq!(
            frames
                .iter()
                .filter(|frame| frame.kind == FrameKind::Reasoning)
                .count(),
            1,
            "reasoning is still trimmed to its own tail"
        );
    }

    #[test]
    fn the_claim_is_atomic_and_stamps_a_lease() {
        let (store, device) = store(DEFAULT_SSE_BUFFER);
        let (job, _) = queued(&store, &device);

        assert!(store.claim(&job).expect("first claim wins"));
        assert!(
            !store.claim(&job).expect("second claim must lose"),
            "a claimed job is not queued any more"
        );

        let (claimed_at, lease_expires_at, attempts): (String, String, i64) = store
            .db()
            .with_conn(|conn| {
                conn.query_row(
                    "SELECT claimed_at, lease_expires_at, attempts FROM jobs WHERE id = ?1",
                    params![job],
                    |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
                )
            })
            .expect("lease columns");

        assert_eq!(attempts, 1, "one claim is one attempt");
        let claimed = parse_timestamp(&claimed_at).expect("claimed_at parses");
        let lease = parse_timestamp(&lease_expires_at).expect("lease_expires_at parses");
        let window = lease - claimed;
        assert!(
            window.whole_seconds() >= LEASE_SECONDS - 1
                && window.whole_seconds() <= LEASE_SECONDS + 1,
            "the lease is {LEASE_SECONDS}s, got {window:?}"
        );
    }

    #[test]
    fn a_working_turn_keeps_its_lease_alive() {
        let (store, device) = store(DEFAULT_SSE_BUFFER);
        let (job, _) = queued(&store, &device);
        assert!(store.claim(&job).expect("claimed"));
        // The claim stamps sixty seconds. A turn that runs longer used to leave
        // that stamp where it was, so every reader of the row saw a dead worker
        // while the worker was still streaming.
        store
            .db()
            .with_conn(|conn| {
                conn.execute(
                    "UPDATE jobs SET lease_expires_at = \
                     strftime('%Y-%m-%dT%H:%M:%fZ', 'now', '-120 seconds') WHERE id = ?1",
                    params![job],
                )?;
                Ok(())
            })
            .expect("backdate the lease");
        store.renew(&job).expect("renew");
        let expires: String = store
            .db()
            .with_conn(|conn| {
                conn.query_row(
                    "SELECT lease_expires_at FROM jobs WHERE id = ?1",
                    params![job],
                    |row| row.get(0),
                )
            })
            .expect("lease column");
        let expires = parse_timestamp(&expires).expect("lease parses");
        assert!(
            expires > time::OffsetDateTime::now_utc(),
            "a renewed lease belongs to the future"
        );
    }

    #[test]
    fn an_idempotency_key_cannot_produce_two_jobs() {
        let (store, device) = store(DEFAULT_SSE_BUFFER);
        let session = store.ensure_session(&device).expect("session");
        let first = store
            .create_job(&device, &session, Some("turn-1"), "ok")
            .expect("first job");
        let refused = store
            .create_job(&device, &session, Some("turn-1"), "ok")
            .expect_err("the partial unique index must refuse a duplicate");
        assert!(matches!(refused, DbError::Sqlite(_)), "{refused:?}");
        assert_eq!(
            store.find_idempotent(&device, "turn-1").expect("lookup"),
            Some(first),
            "the original job is the one the key names"
        );
        // A second device may use the same key: the index is per device.
        let other = crate::auth::AuthStore::new(store.db().clone())
            .register_device("tablet", "ios")
            .expect("second device");
        let other_session = store.ensure_session(&other).expect("session");
        store
            .create_job(&other, &other_session, Some("turn-1"), "ok")
            .expect("another device's key space is separate");
        // And two jobs with no key do not collide.
        store
            .create_job(&device, &session, None, "ok")
            .expect("a keyless job");
        store
            .create_job(&device, &session, None, "ok")
            .expect("a second keyless job");
    }

    #[test]
    fn pruning_keeps_the_newest_rows_and_the_sequence_keeps_climbing() {
        let (store, device) = store(2);
        let (job, _) = queued(&store, &device);
        for index in 1..=5 {
            let data = serde_json::json!({ "text": format!("f{index}") });
            let seq = store
                .append(&job, FrameKind::Delta, &data)
                .expect("append")
                .expect("a model that is not terminal accepts a delta");
            assert_eq!(seq, index, "seq is monotonic from 1");
        }
        let retained = store.events_after(&job, 0).expect("events");
        assert_eq!(retained.len(), 2, "retention keeps only the newest rows");
        assert_eq!(
            retained.iter().map(|frame| frame.seq).collect::<Vec<_>>(),
            vec![4, 5]
        );
        assert_eq!(store.min_seq(&job).expect("min seq"), Some(4));

        // The counter survives pruning: the next event is 6, not 3.
        let data = serde_json::json!({ "text": "f6" });
        assert_eq!(
            store.append(&job, FrameKind::Delta, &data).expect("append"),
            Some(6)
        );
    }

    #[test]
    fn the_frame_vocabulary_carries_the_progress_frames_and_round_trips() {
        // `ALL` is what `/v1/version` advertises, so every kind has to survive the
        // round trip through its own spelling or a client learns a word it cannot
        // parse back.
        for kind in FrameKind::ALL {
            assert_eq!(FrameKind::parse(kind.as_str()), Some(kind));
        }
        assert!(FrameKind::parse("not_a_frame").is_none());
        // The device stream now carries the browser's per-chunk output frame. It
        // deliberately did not while the phone drew no run log: a frame with no
        // reader is a listener with nothing to say. The phone shows what a
        // command is printing, so the chunks have a reader.
        assert_eq!(
            FrameKind::parse("tool_output"),
            Some(FrameKind::ToolOutput),
            "the device stream carries the live output of a running command"
        );
        // Progress frames are progress, not endings: only the three settlement
        // kinds can move a job to a terminal status. The three observed kinds
        // below are exactly the ones a surface needs to tell thinking from working
        // from finished.
        for kind in [
            FrameKind::Delta,
            FrameKind::Reasoning,
            FrameKind::Tool,
            FrameKind::Asked,
            FrameKind::Round,
            FrameKind::ToolStart,
            FrameKind::ToolOutput,
        ] {
            assert!(!kind.is_terminal(), "{} must not end a turn", kind.as_str());
        }
        assert!(FrameKind::Done.is_terminal());
        assert!(FrameKind::Error.is_terminal());
        assert!(FrameKind::Cancelled.is_terminal());
        // And a progress frame is stored and read back without ending the job.
        let (store, device) = store(DEFAULT_SSE_BUFFER);
        let (job, _) = queued(&store, &device);
        assert!(store.claim(&job).expect("claim"));
        let tool = serde_json::json!({
            "name": "list_dir",
            "arguments": "{}",
            "output": "[]",
            "is_error": false,
        });
        assert_eq!(
            store.append(&job, FrameKind::Tool, &tool).expect("append"),
            Some(1)
        );
        let reasoning = serde_json::json!({ "text": "thinking" });
        assert_eq!(
            store
                .append(&job, FrameKind::Reasoning, &reasoning)
                .expect("append"),
            Some(2)
        );
        let frames = store.events_after(&job, 0).expect("events");
        assert_eq!(
            frames.iter().map(|frame| frame.kind).collect::<Vec<_>>(),
            vec![FrameKind::Tool, FrameKind::Reasoning]
        );
        assert_eq!(
            store.status(&job).expect("status").as_deref(),
            Some("running"),
            "progress frames do not settle the job"
        );
    }

    /// A conversation recorded before a turn could name its provider holds a bare
    /// id, and a bare id resolved to the primary is how a MiniMax model ends up
    /// asked for at a gateway that never served one. The catalogue decides.
    #[test]
    fn a_bare_recorded_model_is_qualified_by_the_provider_that_publishes_it() {
        let (store, _) = store(DEFAULT_SSE_BUFFER);
        let registry = vec![
            crate::providers::Provider {
                id: "cmc".to_owned(),
                name: "Command Code".to_owned(),
                base_url: "https://cmc.example/v1".to_owned(),
                key_ref: "env:CMC_KEY".to_owned(),
                dialect: None,
                reasoning_split: None,
                direct: None,
                project: None,
                session_header: None,
            },
            crate::providers::Provider {
                id: "mm".to_owned(),
                name: "MiniMax".to_owned(),
                base_url: "https://mm.example/v1".to_owned(),
                key_ref: "env:MM_KEY".to_owned(),
                dialect: None,
                reasoning_split: None,
                direct: None,
                project: None,
                session_header: None,
            },
            // The provider whose name collides with a publisher's. This is the
            // whole point of the case below: `deepseek` is an endpoint here and a
            // publisher inside CommandCode's own model ids.
            crate::providers::Provider {
                id: "deepseek".to_owned(),
                name: "DeepSeek".to_owned(),
                base_url: "https://api.deepseek.com/".to_owned(),
                key_ref: "env:DEEPSEEK_API_KEY".to_owned(),
                dialect: None,
                reasoning_split: None,
                direct: None,
                project: None,
                session_header: None,
            },
        ];
        for (provider, models) in [
            ("cmc", vec!["deepseek/deepseek-v4.1-flash"]),
            ("mm", vec!["MiniMax-M3.1-Flash"]),
            ("deepseek", vec!["deepseek-flash", "deepseek-v4-pro"]),
        ] {
            store
                .db()
                .with_conn(|conn| {
                    conn.execute(
                        "INSERT OR REPLACE INTO settings (key, value) VALUES (?1, ?2)",
                        params![
                            crate::onboarding::SetupEngine::provider_catalog_key(provider),
                            serde_json::to_string(&models).expect("json")
                        ],
                    )?;
                    Ok(())
                })
                .expect("catalogue row");
        }

        assert_eq!(
            store.qualify_model("MiniMax-M3.1-Flash", &registry, "cmc"),
            "mm/MiniMax-M3.1-Flash",
            "the one provider that publishes it is the one to ask"
        );
        assert_eq!(
            store.qualify_model("MiniMax-M3.1-Flash", &registry, "cmc"),
            "mm/MiniMax-M3.1-Flash",
            "a model the primary does not publish is the one that does"
        );
        // The CommandCode shape: the model id itself carries a slash, and its
        // publisher shares a name with a provider on this daemon. Splitting it
        // without the catalogue sends it to api.deepseek.com, which answers 400.
        assert_eq!(
            store.qualify_model("deepseek/deepseek-v4.1-flash", &registry, "cmc"),
            "cmc/deepseek/deepseek-v4.1-flash",
            "a publisher-qualified id is one model on the provider that serves it"
        );
        assert_eq!(
            store.qualify_model("mm/MiniMax-M3.1-Flash", &registry, "cmc"),
            "mm/MiniMax-M3.1-Flash",
            "a value that already names a provider is left alone"
        );
        assert_eq!(
            store.qualify_model("nobody-publishes-this", &registry, "cmc"),
            "nobody-publishes-this",
            "nothing known leaves the existing fallback to decide"
        );
    }

    #[test]
    fn a_terminal_frame_is_never_followed_by_a_delta() {
        let (store, device) = store(DEFAULT_SSE_BUFFER);
        let (job, _) = queued(&store, &device);
        assert!(store.claim(&job).expect("claim"));

        let delta = serde_json::json!({ "text": "ok" });
        assert!(
            store
                .append(&job, FrameKind::Delta, &delta)
                .expect("append")
                .is_some()
        );

        let done = serde_json::json!({ "text": "ok", "usage": {} });
        let seq = store
            .finish(&job, FrameKind::Done, &done)
            .expect("finish")
            .expect("the first terminal write wins");
        assert_eq!(seq, 2);

        // A provider fragment that arrives after the terminal frame is dropped,
        // which is how a cancellation that lands between two deltas stays final.
        assert_eq!(
            store
                .append(&job, FrameKind::Delta, &delta)
                .expect("append"),
            None,
            "nothing may follow a terminal frame"
        );
        assert_eq!(
            store
                .finish(&job, FrameKind::Done, &done)
                .expect("second finish"),
            None
        );
        assert_eq!(
            store.status(&job).expect("status").as_deref(),
            Some("succeeded")
        );
        let frames = store.events_after(&job, 0).expect("events");
        assert_eq!(frames.last().map(|frame| frame.kind), Some(FrameKind::Done));
    }

    #[test]
    fn only_one_cancel_wins() {
        let (store, device) = store(DEFAULT_SSE_BUFFER);
        let (job, _) = queued(&store, &device);
        assert!(store.claim(&job).expect("claim"));
        let data = serde_json::json!({ "reason": "cancel" });
        assert!(
            store
                .finish(&job, FrameKind::Cancelled, &data)
                .expect("cancel")
                .is_some()
        );
        assert_eq!(
            store
                .finish(&job, FrameKind::Cancelled, &data)
                .expect("second cancel"),
            None
        );
        assert_eq!(
            store.status(&job).expect("status").as_deref(),
            Some("cancelled")
        );
    }

    #[test]
    fn a_job_without_provider_settings_reports_no_config() {
        let (store, _device) = store(DEFAULT_SSE_BUFFER);
        assert!(
            store.provider_config().expect("read settings").is_none(),
            "a fresh database has no provider"
        );
        let db = store.db().clone();
        db.with_conn(|conn| {
            conn.execute(
                "INSERT INTO settings (key, value) VALUES (?1, ?2)",
                params![SETTING_PROVIDER_BASE_URL, "http://127.0.0.1:20128/v1"],
            )?;
            conn.execute(
                "INSERT INTO settings (key, value) VALUES (?1, ?2)",
                params![SETTING_PROVIDER_KEY_REF, "env:NINEROUTER_API_KEY"],
            )?;
            conn.execute(
                "INSERT INTO settings (key, value) VALUES (?1, ?2)",
                params![SETTING_MODEL, "ds/deepseek-v4-flash"],
            )?;
            Ok(())
        })
        .expect("settings rows");
        let config = store.provider_config().expect("read").expect("a config");
        assert_eq!(config.base_url, "http://127.0.0.1:20128/v1");
        assert_eq!(config.model, "ds/deepseek-v4-flash");
    }

    #[test]
    fn the_boot_sweep_settles_interrupted_turns_with_a_terminal_frame() {
        let (store, device) = store(DEFAULT_SSE_BUFFER);
        let (queued_job, _) = queued(&store, &device);
        let (running_job, _) = queued(&store, &device);
        assert!(store.claim(&running_job).expect("claim"));

        // A turn that was settled before the process stopped is not this
        // process's business and must keep its own ending.
        let (finished_job, _) = queued(&store, &device);
        let done = serde_json::json!({ "text": "ok", "usage": {} });
        assert!(
            store
                .finish(&finished_job, FrameKind::Done, &done)
                .expect("finish")
                .is_some()
        );

        assert_eq!(fail_orphaned(store.db()).expect("swept"), 2);

        for job in [&queued_job, &running_job] {
            assert_eq!(
                store.status(job).expect("status").as_deref(),
                Some("failed"),
                "the interrupted job is settled"
            );
            let events = store.events_after(job, 0).expect("events");
            let last = events.last().expect("a terminal frame");
            assert_eq!(last.kind, FrameKind::Error);
            assert!(last.is_terminal(), "a replay ends on this frame");
            assert_eq!(last.data["code"], "interrupted");
            let finished_at: Option<String> = store
                .db()
                .with_conn(|conn| {
                    conn.query_row(
                        "SELECT finished_at FROM jobs WHERE id = ?1",
                        params![job],
                        |row| row.get(0),
                    )
                })
                .expect("finished_at");
            assert!(finished_at.is_some(), "a settled job records when");
        }

        assert_eq!(
            store.status(&finished_job).expect("status").as_deref(),
            Some("succeeded"),
            "a terminal job is not clobbered"
        );
        assert_eq!(
            store.events_after(&finished_job, 0).expect("events").len(),
            1,
            "no second terminal frame is appended to a settled job"
        );
    }

    #[test]
    fn the_boot_sweep_reports_nothing_when_every_turn_settled() {
        let (store, device) = store(DEFAULT_SSE_BUFFER);
        let (job, _) = queued(&store, &device);
        let done = serde_json::json!({ "text": "ok", "usage": {} });
        store.finish(&job, FrameKind::Done, &done).expect("finish");
        assert_eq!(fail_orphaned(store.db()).expect("swept"), 0);
    }

    /// The device lane reads the curated block from the directory it derives from
    /// the database path, and writes through the access built from
    /// `engine.paths().state_dir`. Those have to be one directory: two lanes that
    /// disagree means a note written on the phone is invisible in the browser.
    #[test]
    fn the_device_lane_reads_and_writes_one_state_directory() {
        let root = tempfile::tempdir().expect("temp dir");
        let paths = crate::config::Paths::for_root(root.path());
        let db = Db::open(&paths.db_file).expect("database");
        let engine = crate::onboarding::SetupEngine::new(db.clone(), paths.clone());
        let policy = TurnPolicy::from_engine(&engine);

        assert!(
            policy.sandbox.memory().is_some(),
            "the device lane offers the memory tool and must carry the files"
        );
        assert_eq!(
            db.path().and_then(std::path::Path::parent),
            Some(paths.state_dir.as_path()),
            "the prompt block and the write path disagree on the state directory"
        );
    }
}
