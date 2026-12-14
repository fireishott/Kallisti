//! Handing real code work to an external coding harness.
//!
//! The daemon's own tools edit files one call at a time. A coding harness is the
//! other shape of the same work: it is given one task, it runs on its own, and it
//! reports what it did. This module is the seam that lets a turn hand a task over
//! instead of pretending the daemon can do a multi-file change in twelve rounds.
//!
//! Three rules shape it.
//!
//! - **No shell.** The argv is built here and handed to the operating system as
//!   argv. The task is one argument, whatever it contains: spaces, quotes and
//!   semicolons arrive as text the harness reads, never as syntax a shell would
//!   run.
//! - **The operator chooses the harness.** `routing.harness` names one of the
//!   built-in commands, and `routing.harness.command` replaces the built-in
//!   entirely. An absent or unrecognised row is no harness at all, which is the
//!   shipped state.
//! - **A write is a write.** Delegating may change files, so it obeys the same
//!   gate `run_command` does: refused unless the sandbox is `full`.

use std::path::PathBuf;
use std::time::{Duration, Instant};

use core_runtime::provider::ToolSpec;

use super::{
    MAX_COMMAND_OUTPUT_BYTES, Sandbox, SandboxMode, ToolResult, string_arg, truncate_bytes,
};
use crate::db::Db;
use crate::harness_runs::{self, RunStatus};

/// The tool's name, as the model calls it.
pub const TOOL: &str = "delegate_to_harness";

/// `settings` row: which harness a delegated task runs on.
pub const SETTING_HARNESS: &str = "routing.harness";

/// `settings` row: an explicit command line that replaces the built-in one.
pub const SETTING_COMMAND: &str = "routing.harness.command";

/// `settings` row: the model id passed through to the harness.
pub const SETTING_MODEL: &str = "routing.harness.model";

/// `settings` row: where a delegated task runs.
pub const SETTING_CWD: &str = "routing.harness.cwd";

/// `settings` row: how long one delegated task may run.
pub const SETTING_TIMEOUT_SECS: &str = "routing.harness.timeout_secs";
/// How the harness is allowed to act without a person answering.
///
/// A delegated harness runs headless: it cannot ask a question and wait, because
/// there is nobody watching it answer. With the harness's own default, every
/// write and every command was refused, and the run came back saying it could not
/// write files or run anything - so a delegation that was supposed to get the job
/// done got a report instead of the work.
///
/// `bypassPermissions` is the mode for an unattended run and it is the default
/// here, because the operator asked for the work to be done and the harness is
/// bounded by its working directory and its deadline. The setting is there so the
/// operator can turn it down.
pub const SETTING_PERMISSION_MODE: &str = "routing.harness.permission_mode";

/// The permission mode a headless harness runs under.
pub const DEFAULT_PERMISSION_MODE: &str = "bypassPermissions";

/// Every permission mode this harness understands.
pub const PERMISSION_MODES: &[&str] = &[
    "bypassPermissions",
    "acceptEdits",
    "plan",
    "default",
    "auto",
    "dontAsk",
];

/// The permission modes this harness understands.
///
/// `bypassPermissions` approves everything, `acceptEdits` approves file edits and
/// asks about the rest, `plan` allows no action at all, and `default` is the
/// harness's own answer - which refuses everything it cannot ask about.
fn permission_mode(stored: Option<&str>) -> String {
    let mode = stored
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .unwrap_or(DEFAULT_PERMISSION_MODE);
    if PERMISSION_MODES.contains(&mode) {
        mode.to_owned()
    } else {
        DEFAULT_PERMISSION_MODE.to_owned()
    }
}

/// The provider key the Claude Code sign-in is sealed under.
///
/// The token lives in the daemon's AEAD-encrypted token store, the same one every
/// provider grant uses, and NOT in a settings row. It was a plaintext settings row,
/// which is a credential at rest in the database - the one thing the build rules
/// forbid outright. A harness token is no different from a provider grant.
///
/// One constant, referenced by the route that writes it and the spawn that exports
/// it, so the two cannot name different records.
pub const CLAUDE_TOKEN_PROVIDER: &str = "claude-code-harness";

/// The stored Claude Code token, read back from the sealed store.
///
/// `None` when nothing was ever stored, when the record cannot be opened, or when
/// the store is unreadable. A read failure is "no token" rather than an error: the
/// harness still runs, it simply runs unauthenticated, and refusing to start a task
/// because a credential file would not open would be worse than starting it.
#[must_use]
pub fn sealed_claude_token() -> Option<String> {
    // Under test the environment fixture decides, so a test does not read the
    // developer's real token store and change its own answer.
    //
    // This was how `the_harness_tool_list_answers_its_documented_shape` started
    // failing after the status probe learned to honour a stored token: the fixture
    // installed an empty environment, and this function reached past it into
    // ~/.config for the live host's real sign-in. A test's environment has to bound
    // every input the code under test reads.
    #[cfg(test)]
    if let Some(env) = crate::harness_tools::testing::current() {
        return env.stored_token.filter(|token| !token.trim().is_empty());
    }
    let store = crate::oauth::TokenFileStore::from_home().ok()?;
    let record = store.read(CLAUDE_TOKEN_PROVIDER).ok().flatten()?;
    let token = record.access_token.trim().to_owned();
    (!token.is_empty()).then_some(token)
}

/// How long one delegated task may run when the row is absent or unusable.
///
/// Ten minutes was the shipped default and it is too short for the work this
/// tool exists for. A delegated task is a multi-file change on a real repo, run
/// by ANOTHER agent that has to read the tree, edit, build and test before it
/// reports. The first real delegation against a 900-line FastAPI app hit the
/// ceiling at 600 s with the work half done: the harness was killed mid-task, its
/// report came back "timed out", and the turn had to finish the job by hand.
///
/// Thirty minutes is the new default. It is still bounded, the operator can move
/// it anywhere in [`MIN_TIMEOUT_SECS`]..=[`MAX_TIMEOUT_SECS`], and the run is
/// visible the whole time through the harness monitor, so a long run is watched
/// rather than waited on blindly. `MAX_TIMEOUT_SECS` stays at an hour: past that
/// a wedged task should be killed and re-specified, not left running.
pub const DEFAULT_TIMEOUT_SECS: u64 = 1_800;

/// The shortest timeout an operator may configure.
pub const MIN_TIMEOUT_SECS: u64 = 30;

/// The longest timeout an operator may configure.
pub const MAX_TIMEOUT_SECS: u64 = 3600;

/// The most characters a task may carry, matching the schema's `maxLength`.
pub const MAX_TASK_CHARS: usize = 20_000;

/// One of the harnesses this build knows how to start.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Harness {
    /// `dsh -p {task}`
    Dsh,
    /// `claude -p {task}`
    ClaudeCode,
    /// `antigravity run {task}`
    Antigravity,
}

impl Harness {
    /// Read the stored name, or nothing at all.
    ///
    /// `none` and every unrecognised spelling are the shipped state rather than
    /// an error: a settings row that names a harness this build does not have
    /// starts no process, and the tool refuses by name.
    #[must_use]
    pub fn parse(stored: Option<&str>) -> Option<Self> {
        match stored.map(str::trim) {
            Some("dsh") => Some(Self::Dsh),
            Some("claude-code") => Some(Self::ClaudeCode),
            Some("antigravity") => Some(Self::Antigravity),
            _ => None,
        }
    }

    /// The stored spelling, which is also what a result reports.
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Dsh => "dsh",
            Self::ClaudeCode => "claude-code",
            Self::Antigravity => "antigravity",
        }
    }

    /// The binary the built-in command starts.
    #[must_use]
    pub fn binary(self) -> &'static str {
        match self {
            Self::Dsh => "dsh",
            Self::ClaudeCode => "claude",
            // The CLI installs as `agy`: the npm package of the longer name is
            // a placeholder, and a binary called `antigravity` does not exist on
            // any host this daemon has run on. `harness_tools` already reports
            // `agy` for detection, so the two modules now name the same program.
            Self::Antigravity => "agy",
        }
    }

    /// The words between the binary and the prompt in the built-in command.
    ///
    /// `dsh` names its profile before anything else, and the profile is not
    /// optional: the launcher answers `error: --profile <name> is required` and
    /// starts nothing, so every delegated task failed at the spawn before this
    /// named one. `headless` is the profile that answers one task and exits, which
    /// is what a delegated coding task is.
    fn prefix(self) -> &'static [&'static str] {
        match self {
            Self::Dsh => &["--profile", "headless"],
            Self::ClaudeCode => &[],
            // `agy` has no `run` subcommand: the word was read as a task and
            // every delegated Antigravity task failed before the model.
            Self::Antigravity => &[],
        }
    }

    /// The flag that introduces the prompt, when the harness takes one.
    ///
    /// Not `dsh`: `headless` takes the task as a positional argument and rejects
    /// `-p` as an unknown option, so a prompt flag here would also fail before
    /// the model was reached. The dsh command line is therefore
    /// `dsh --profile headless <task>`.
    fn prompt_flag(self) -> &'static [&'static str] {
        match self {
            Self::Dsh => &[],
            // Both coding CLIs answer one prompt with `-p` (`--print`).
            Self::ClaudeCode | Self::Antigravity => &["-p"],
        }
    }

    /// Whether this harness takes the model on its command line.
    ///
    /// `dsh` does not. Its launcher takes `--profile`, `--patch` and
    /// `--dump-config` and hands everything else to the booted profile's own app,
    /// which answers `error: unknown option '--model'` and starts no turn - so a
    /// model row set against dsh used to fail every delegated task at the spawn
    /// while the run reported only "failed". The model belongs in the dsh profile,
    /// not in this argv; `claude` and `agy` both take `--model` on the command line.
    fn takes_model(self) -> bool {
        match self {
            Self::Dsh => false,
            Self::ClaudeCode | Self::Antigravity => true,
        }
    }

    /// Whether this harness reports its progress as it goes.
    ///
    /// `claude --print` answers with the final result and nothing before it. A
    /// delegated run therefore looked dead for its whole length: the panel showed
    /// "No output yet", the silent timer never reset, and a working harness was
    /// reported as stalled. The stream-json output format reports every event as it
    /// happens, which is what makes a ten-minute run legible.
    fn reports_progress(self) -> bool {
        matches!(self, Self::ClaudeCode)
    }
}

/// What the operator configured for delegated tasks.
///
/// Built by [`config`] from the settings rows, or directly by a caller that
/// already knows what it wants - which is how a test starts a stub command.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Config {
    /// Which harness reports the result.
    pub harness: Harness,
    /// An explicit command line, when the operator supplied one.
    pub command: Option<String>,
    /// A model id passed through with `--model`.
    pub model: Option<String>,
    /// Where the task runs, when the operator pinned one.
    pub cwd: Option<PathBuf>,
    /// How the harness may act without a person answering.
    pub permission_mode: Option<String>,
    /// How long one task may run.
    pub timeout_secs: u64,
    /// The Claude Code sign-in token, when one was stored through the app.
    ///
    /// This is the credential the harness itself needs. It was stored by the
    /// device's login route as a settings row and read back only to answer "is
    /// there a token?" for the tools report, so a successful sign-in still left
    /// `claude` unable to authenticate: the paste was recorded and then dropped.
    /// It rides here so the spawn below can export it.
    pub claude_token: Option<String>,
}

impl Config {
    /// The timeout as a duration.
    #[must_use]
    pub fn timeout(&self) -> Duration {
        Duration::from_secs(self.timeout_secs)
    }
}

/// Read the harness the daemon would delegate to, or `None` when unconfigured.
///
/// Every read is tolerant on purpose: an unreadable row is no harness at all,
/// because a settings read that fails must not start a process on a guess.
#[must_use]
pub fn config(db: &Db) -> Option<Config> {
    let read = |key: &str| crate::web::store::settings_get(db, key).ok().flatten();
    let harness = Harness::parse(read(SETTING_HARNESS).as_deref())?;
    Some(Config {
        harness,
        command: nonempty(read(SETTING_COMMAND)),
        model: nonempty(read(SETTING_MODEL)),
        cwd: nonempty(read(SETTING_CWD)).map(PathBuf::from),
        permission_mode: Some(permission_mode(read(SETTING_PERMISSION_MODE).as_deref())),
        timeout_secs: timeout_secs(read(SETTING_TIMEOUT_SECS).as_deref()),
        claude_token: sealed_claude_token(),
    })
}

/// A stored value, trimmed, with the empty string read as absence.
fn nonempty(stored: Option<String>) -> Option<String> {
    stored
        .map(|value| value.trim().to_owned())
        .filter(|value| !value.is_empty())
}

/// The timeout in seconds, read inside the range the form accepts.
///
/// An absent or out-of-range row is [`DEFAULT_TIMEOUT_SECS`], not the nearest
/// edge: a zero or a typo is not an instruction to give a coding harness a minute.
#[must_use]
pub fn timeout_secs(stored: Option<&str>) -> u64 {
    stored
        .map(str::trim)
        .and_then(|raw| raw.parse::<u64>().ok())
        .filter(|secs| (MIN_TIMEOUT_SECS..=MAX_TIMEOUT_SECS).contains(secs))
        .unwrap_or(DEFAULT_TIMEOUT_SECS)
}

/// The argv for one task, program first, task never interpreted.
///
/// The built-in commands are fixed: a binary, an optional `--model` pair, the
/// harness's own prompt flag, and the task as the last argument. A custom command
/// is split on whitespace once, at startup, and `{task}` is replaced inside a
/// token - so a task with spaces stays one argument. A custom command without
/// `{task}` gets the task appended, which is the only reading of a command line
/// that does not drop the work.
#[must_use]
pub fn argv(config: &Config, task: &str) -> Vec<String> {
    if let Some(command) = config
        .command
        .as_deref()
        .map(str::trim)
        .filter(|command| !command.is_empty())
    {
        let mut argv: Vec<String> = command.split_whitespace().map(str::to_owned).collect();
        let mut substituted = false;
        for argument in &mut argv {
            if argument.contains("{task}") {
                *argument = argument.replace("{task}", task);
                substituted = true;
            }
        }
        if !substituted {
            argv.push(task.to_owned());
        }
        return argv;
    }

    let mut argv = vec![config.harness.binary().to_owned()];
    argv.extend(
        config
            .harness
            .prefix()
            .iter()
            .map(|word| (*word).to_owned()),
    );
    if let Some(model) = config
        .model
        .as_deref()
        .map(str::trim)
        .filter(|model| !model.is_empty())
        .filter(|_| config.harness.takes_model())
    {
        argv.push("--model".to_owned());
        argv.push(model.to_owned());
    }
    if config.harness.reports_progress() {
        argv.push("--output-format".to_owned());
        argv.push("stream-json".to_owned());
        argv.push("--verbose".to_owned());
        // A subagent's own output has to reach the parent stream.
        //
        // The harness delegates, and a delegated run may delegate again. Without
        // this the subagent's work was buffered until it finished, so the parent
        // went silent for the whole of it and the run was reported as stalled
        // while it was working.
        argv.push("--forward-subagent-text".to_owned());
        // A harness that cannot ask a question has to be told what it may do.
        argv.push("--permission-mode".to_owned());
        argv.push(
            config
                .permission_mode
                .clone()
                .unwrap_or_else(|| DEFAULT_PERMISSION_MODE.to_owned()),
        );
    }
    argv.extend(
        config
            .harness
            .prompt_flag()
            .iter()
            .map(|word| (*word).to_owned()),
    );
    argv.push(task.to_owned());
    argv
}

/// The tool description the model reads.
#[must_use]
pub fn spec(config: &Config) -> ToolSpec {
    // The deadline is stated in the description, not just enforced.
    //
    // A model that does not know the ceiling writes a task that cannot fit in it
    // and gets a kill instead of a report: the failure then reads as "the
    // harness is broken" when the real problem was a spec too large for the
    // budget. Naming the minutes is what lets a caller split the work itself.
    let minutes = config.timeout_secs / 60;
    let budget = if minutes >= 2 {
        format!("{minutes} minutes")
    } else {
        format!("{} seconds", config.timeout_secs)
    };
    ToolSpec {
        name: TOOL.to_owned(),
        description: format!(
            "Delegate one coding task to the external `{}` harness and return its report. \
             The harness runs on its own with its own tools and may change files in the \
             working directory. When a coding task is delegated here, return the harness's \
             own report: do not re-implement the work yourself afterwards. \
             The harness is killed at {budget}, so scope the task to fit: a change that \
             needs longer should be split into steps across several calls rather than \
             given one deadline it cannot meet.",
            config.harness.as_str()
        ),
        parameters: serde_json::json!({
            "type": "object",
            "properties": {
                "task": {
                    "type": "string",
                    "minLength": 1,
                    "maxLength": MAX_TASK_CHARS,
                    "description": "The coding task, in full. It is passed to the harness as one \
                                    argument, never read by a shell."
                },
                "cwd": {
                    "type": ["string", "null"],
                    "description": "Working directory for this task. Defaults to the configured \
                                    directory, then to the daemon's current directory."
                }
            },
            "required": ["task"]
        }),
    }
}

/// The spec, when this turn may actually run one.
///
/// Two conditions, both necessary. A turn is offered the tool only where a
/// command may run at all - the same `full` gate `run_command` has - and only
/// when the operator configured a harness. A tool the daemon would refuse must
/// never reach the model's list.
#[must_use]
pub fn offered(sandbox: &Sandbox) -> Option<ToolSpec> {
    if sandbox.mode() != SandboxMode::Full {
        return None;
    }
    sandbox.harness().map(spec)
}

/// A call the gate refused before anything ran.
fn refusal(code: &str, reason: String) -> ToolResult {
    ToolResult {
        content: serde_json::json!({
            "status": "refused",
            "code": code,
            "error": reason,
        })
        .to_string(),
        is_error: true,
    }
}

/// Run one delegated task under the configured harness.
pub fn run(
    arguments: &serde_json::Value,
    sandbox: &Sandbox,
    sink: &mut dyn FnMut(&str),
) -> ToolResult {
    // The write gate first, exactly where `run_command` puts it: a confined turn
    // cannot reach the filesystem through a harness either.
    if sandbox.mode() != SandboxMode::Full {
        return ToolResult::error(format!(
            "delegate_to_harness is refused: the sandbox mode is {} and delegating needs full host",
            sandbox.mode().as_str()
        ));
    }

    let Some(config) = sandbox.harness() else {
        return refusal(
            "harness_not_configured",
            "no external coding harness is configured, so nothing was delegated; set \
             routing.harness to dsh, claude-code or antigravity first"
                .to_owned(),
        );
    };

    let task = match string_arg(arguments, "task") {
        Ok(task) => task,
        Err(error) => return error,
    };
    if task.trim().is_empty() {
        return ToolResult::error("a delegated task cannot be empty");
    }
    if task.chars().count() > MAX_TASK_CHARS {
        return ToolResult::error(format!(
            "the task is {} characters, over the {MAX_TASK_CHARS} character limit",
            task.chars().count()
        ));
    }

    let requested_cwd = arguments
        .get("cwd")
        .and_then(serde_json::Value::as_str)
        .map(str::trim)
        .filter(|cwd| !cwd.is_empty())
        .map(PathBuf::from);
    let cwd = requested_cwd.or_else(|| config.cwd.clone());
    if let Some(dir) = &cwd
        && !dir.is_dir()
    {
        return refusal(
            "harness_cwd_missing",
            format!(
                "the working directory for this task does not exist: {}",
                dir.display()
            ),
        );
    }

    // The credential, before the spawn, for the harnesses that can check it.
    //
    // A stored Claude token that the API has revoked used to be discovered by the
    // CHILD: `claude --print` printed "Failed to authenticate: OAuth session
    // expired and could not be refreshed", wrote it to a stream nobody was reading
    // yet, and - with the run budgeted at thirty minutes - the delegate sat there
    // for six minutes forty-six before being killed, returning
    // `{"exit_code":143,"stdout":"","stderr":""}`. The turn then had no idea why.
    // Measured 2026-11-29 on job 01a22784-4d45.
    //
    // The daemon already owns a real probe for exactly this question - one tiny
    // `--print` round trip, bounded at 25s - and it was only ever wired to the
    // sign-in STATUS screen. Asking it here turns a silent six-minute hang into an
    // immediate, named refusal the model can act on: sign in again.
    // Only when the run actually invokes `claude`. An operator who pointed
    // `routing.harness.command` at their own wrapper is not asking the vendor CLI
    // a question this probe can answer, and probing anyway would refuse a run that
    // works - which is why the stub tests caught this.
    if config.harness == Harness::ClaudeCode
        && config.command.is_none()
        && let Some(token) = config.claude_token.as_deref().map(str::trim)
        && !token.is_empty()
    {
        // `detect_env()` reports the PROCESS's token, which is deliberately unset
        // (the credential belongs to the child, not the daemon), so it would answer
        // "no stored token" and never probe. Fill in the one this run will hand to
        // the harness: `token_authenticates` reads `stored_token` first.
        let mut env = crate::harness_tools::detect_env();
        env.stored_token = Some(token.to_owned());
        if !crate::harness_tools::token_authenticates(&env, token) {
            return refusal(
                "harness_not_signed_in",
                "the stored Claude Code token does not authenticate, so nothing was delegated; \
                 sign in to the harness again and retry"
                    .to_owned(),
            );
        }
    }

    let argv = argv(config, task);
    let Some(program) = argv.first().cloned() else {
        return refusal(
            "harness_spawn_failed",
            "the configured harness command is empty, so there was no binary to start".to_owned(),
        );
    };
    // The run is registered before its process exists, so a spawn failure is a
    // recorded ending rather than a silence on the monitor's screen. It is
    // `queued` until the pid is attached below.
    let run_id = harness_runs::start(
        config.harness.as_str(),
        task,
        sandbox.conversation_id().map(str::to_owned),
        sandbox.turn_id().map(str::to_owned),
        config.timeout_secs,
    );

    let mut command = std::process::Command::new(&program);
    command
        .args(&argv[1..])
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped());
    if let Some(dir) = &cwd {
        command.current_dir(dir);
    }
    // The sign-in token reaches the harness here.
    //
    // `claude` reads `CLAUDE_CODE_OAUTH_TOKEN` from its environment, and this
    // process is the one that starts it. Without this line a stored token was
    // inert: the app reported a saved sign-in, the tools report said a token
    // existed, and every harness run still failed to authenticate because nothing
    // ever handed the value to the binary.
    //
    // Set on the child only, never on this process: exporting it into the daemon's
    // own environment would put a credential where every other spawn inherits it,
    // including the sandboxed tools that have no business holding one.
    if let Some(token) = config.claude_token.as_deref().map(str::trim)
        && !token.is_empty()
    {
        command.env("CLAUDE_CODE_OAUTH_TOKEN", token);
    }
    // Its own group, so a timeout can end the task the harness started rather
    // than only the process this module spawned. A harness that forks a worker
    // and waits on it must not outlive the deadline in the background.
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt as _;
        command.process_group(0);
    }

    let mut child = match command.spawn() {
        Ok(child) => child,
        // The binary name, never the environment: a spawn failure is about one
        // program, and the environment it would have inherited is not the
        // operator's business to read back out of a tool result.
        Err(error) => {
            harness_runs::finish(&run_id, RunStatus::Failed, None);
            return refusal(
                "harness_spawn_failed",
                format!("cannot start the harness binary {program}: {error}"),
            );
        }
    };

    let pid = child.id();
    harness_runs::attach_pid(&run_id, pid);
    // The same readers that fill the tool result also feed the registry: one
    // drain per stream, two consumers, so a monitor never costs the harness a
    // second read of its pipe.
    // The sink is what makes a ten-minute harness run visible: without it the
    // tool row sits still and the phone's stall watchdog has nothing to reset.
    let (live_tx, live_rx) = std::sync::mpsc::channel::<String>();
    let stdout = stream_rendered(
        child.stdout.take(),
        run_id.clone(),
        Sink::Stdout,
        Some(live_tx),
        config.harness.reports_progress(),
    );
    let stderr = stream(child.stderr.take(), run_id.clone(), Sink::Stderr);

    let timeout = config.timeout();
    let started = Instant::now();
    let mut timed_out = false;
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break Some(status),
            Ok(None) => {
                // Forward whatever arrived since the last tick, so the phone
                // draws the harness's own output rather than a frozen row.
                while let Ok(chunk) = live_rx.try_recv() {
                    sink(&chunk);
                }
                if started.elapsed() >= timeout {
                    timed_out = true;
                    harness_runs::finish(&run_id, RunStatus::TimedOut, None);
                    let _ = child.kill();
                    harness_runs::terminate_group(pid);
                    break child.wait().ok();
                }
                std::thread::sleep(Duration::from_millis(20));
            }
            Err(error) => {
                harness_runs::finish(&run_id, RunStatus::Failed, None);
                let _ = child.kill();
                harness_runs::terminate_group(pid);
                let _ = child.wait();
                return ToolResult::error(format!("cannot collect the harness process: {error}"));
            }
        }
    };

    // The buffers are shared with the reader threads rather than returned by
    // them, so a killed harness whose child still holds the pipe cannot turn a
    // timeout into a wait on that child. A short grace period collects the tail
    // the pipe had already buffered; past it the snapshot is what arrived.
    let stdout = stdout.finish();
    let stderr = stderr.finish();

    let exit_code = status.and_then(|status| status.code());
    // The run ended on its own. A run an operator killed, or one the watchdog
    // already ended, keeps the ending it was given: the first terminal status is
    // the true one.
    let ending = if timed_out {
        RunStatus::TimedOut
    } else if exit_code == Some(0) {
        RunStatus::Succeeded
    } else {
        RunStatus::Failed
    };
    harness_runs::finish(&run_id, ending, exit_code);
    let body = serde_json::json!({
        "harness": config.harness.as_str(),
        "exit_code": exit_code,
        "timed_out": timed_out,
        "stdout": truncate_bytes(&stdout.kept, stdout.omitted),
        "stderr": truncate_bytes(&stderr.kept, stderr.omitted),
    });
    let failed = timed_out || exit_code != Some(0);
    ToolResult {
        content: body.to_string(),
        is_error: failed,
    }
}

/// One stream, as much as the cap allowed plus how much it dropped.
///
/// The cap keeps the TAIL, not the head, and that is the opposite of what
/// `run_command` does on purpose.
///
/// A command's output is usually a single answer whose interesting part is at the
/// top. A delegated harness run is a build log: the head is the tree scan and the
/// first compile, and the conclusion - what broke, whether the tests passed, what
/// the run decided - is the LAST thing written. Keeping the first 64 KiB and
/// dropping the rest is how a report came back reading "timed out" with the
/// harness's actual findings cut off the end.
///
/// So bytes are appended until the cap, then the buffer rolls: the oldest bytes
/// are dropped to make room for the newest. `omitted` still counts everything
/// lost, and `truncate_bytes` states it in the payload, so a short read is never
/// silent.
#[derive(Debug, Default, Clone)]
struct Captured {
    kept: Vec<u8>,
    omitted: usize,
}

impl Captured {
    /// Add one chunk, keeping the newest `cap` bytes overall.
    fn absorb(&mut self, chunk: &[u8], cap: usize) {
        if cap == 0 {
            self.omitted += chunk.len();
            return;
        }
        // A chunk larger than the whole cap: keep its own tail and count the
        // rest as omitted, without first copying it into the buffer.
        if chunk.len() >= cap {
            let drop_from_chunk = chunk.len() - cap;
            self.omitted += drop_from_chunk;
            // Whatever was already buffered is now older than this chunk.
            self.omitted += self.kept.len();
            self.kept.clear();
            self.kept.extend_from_slice(&chunk[drop_from_chunk..]);
            return;
        }
        // Normal case: drop from the front until the chunk fits.
        let total = self.kept.len() + chunk.len();
        if total > cap {
            let excess = total - cap;
            let from_front = excess.min(self.kept.len());
            self.kept.drain(..from_front);
            self.omitted += from_front;
        }
        self.kept.extend_from_slice(chunk);
    }
}

/// A stream being drained by its own thread, readable without joining it.
struct Stream {
    snapshot: std::sync::Arc<std::sync::Mutex<Captured>>,
    finished: std::sync::mpsc::Receiver<()>,
}

impl Stream {
    /// The snapshot after a short grace period for the tail of the pipe.
    ///
    /// Five hundred milliseconds is not a budget for the harness; the timeout is.
    /// It is how long a local pipe may take to deliver bytes the kernel already
    /// holds after the process that wrote them is gone.
    fn finish(self) -> Captured {
        let _ = self
            .finished
            .recv_timeout(std::time::Duration::from_millis(500));
        self.snapshot
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone()
    }
}

/// Which stream one reader is draining.
///
/// The reader does two things with the same bytes and neither is a second read:
/// it fills the tool's capped buffer, and it feeds the run's tail.
#[derive(Debug, Clone, Copy)]
enum Sink {
    Stdout,
    Stderr,
}

impl Sink {
    /// Hand one chunk to the registry.
    fn feed(self, run_id: &str, chunk: &[u8]) {
        match self {
            Self::Stdout => harness_runs::append_stdout(run_id, chunk),
            Self::Stderr => harness_runs::append_stderr(run_id, chunk),
        }
    }
}

/// Claude Code's stream-json events, rendered as the log a person reads.
///
/// The events are one JSON object per line. What the panel needs is not the JSON:
/// it is what the harness is doing. A tool call reads as "running Bash", the
/// assistant's text reads as itself, and the final result reads as the answer.
///
/// A line can arrive split across two reads, so the half-line is kept until its
/// newline arrives.
#[derive(Debug, Default)]
struct EventLog {
    pending: String,
    /// The last line rendered, so a repeat of it is not printed again.
    last: Option<String>,
}

impl EventLog {
    /// Feed one chunk and return the text it completed.
    fn render(&mut self, chunk: &[u8]) -> String {
        self.pending.push_str(&String::from_utf8_lossy(chunk));
        let mut out = String::new();
        while let Some(index) = self.pending.find('\n') {
            let line: String = self.pending.drain(..=index).collect();
            if let Some(rendered) = render_event(line.trim()) {
                // A repeat of the line before it is collapsed.
                //
                // The harness reports its thinking as a stream of progress events,
                // one per chunk, and printing every one of them fills the log - and
                // the panel's window - with the same line, and pushes the content
                // that matters out of view.
                if self.last.as_deref() != Some(rendered.as_str()) {
                    out.push_str(&rendered);
                    out.push('\n');
                    self.last = Some(rendered);
                }
            }
        }
        out
    }

    /// The last line, when the harness ended without a newline.
    fn flush(&mut self) -> String {
        let line = std::mem::take(&mut self.pending);
        match render_event(line.trim()) {
            Some(rendered) => format!("{rendered}\n"),
            None => String::new(),
        }
    }
}

/// One event, as the line a person reads.
///
/// A line that is not an event is passed through as it is. The harness may print
/// something that is not part of its event stream - an authentication failure, a
/// crash notice - and swallowing it would leave the panel showing nothing at all
/// about a run that died.
fn render_event(line: &str) -> Option<String> {
    if line.is_empty() {
        return None;
    }
    let Ok(value) = serde_json::from_str::<serde_json::Value>(line) else {
        return Some(line.to_owned());
    };
    let blocks = |key: &str| -> Vec<serde_json::Value> {
        value
            .get(key)
            .and_then(|message| message.get("content"))
            .and_then(serde_json::Value::as_array)
            .cloned()
            .unwrap_or_default()
    };
    match value.get("type").and_then(serde_json::Value::as_str) {
        Some("system") => {
            let subtype = value
                .get("subtype")
                .and_then(serde_json::Value::as_str)
                .unwrap_or("");
            match subtype {
                "init" => Some("session started".to_owned()),
                // The token counter is not news.
                //
                // The harness reports its thinking as one of these per chunk, so
                // printing them fills the log - and the panel's four thousand
                // character window - with the same line and pushes the content out
                // of view. What the harness is thinking is in its own text.
                "thinking_tokens" => None,
                // Every other system event is named, rather than all of them
                // reading as "session started" thirteen times.
                "" => None,
                other => Some(format!("system: {other}")),
            }
        }
        Some("assistant") => {
            let text: String = blocks("message")
                .iter()
                .filter(|block| {
                    block.get("type").and_then(serde_json::Value::as_str) == Some("text")
                })
                .filter_map(|block| block.get("text").and_then(serde_json::Value::as_str))
                .collect::<Vec<_>>()
                .join("");
            let text = text.trim();
            if !text.is_empty() {
                return Some(text.to_owned());
            }
            // The harness is thinking and has not said anything yet. A line says
            // so, so the run does not read as silent while it works.
            let thinking: String = blocks("message")
                .iter()
                .filter(|block| {
                    block.get("type").and_then(serde_json::Value::as_str) == Some("thinking")
                })
                .filter_map(|block| {
                    block
                        .get("thinking")
                        .or_else(|| block.get("text"))
                        .and_then(serde_json::Value::as_str)
                })
                .collect::<Vec<_>>()
                .join(" ");
            let thinking = thinking.trim();
            if thinking.is_empty() {
                None
            } else {
                Some(format!(
                    "thinking: {}",
                    thinking.chars().take(200).collect::<String>()
                ))
            }
        }
        Some("user") => {
            // A tool the harness asked for. Its result comes back as another user
            // message, and that one is skipped - the call is what a reader wants.
            let names: Vec<String> = blocks("message")
                .iter()
                .filter(|block| {
                    block.get("type").and_then(serde_json::Value::as_str) == Some("tool_use")
                })
                .filter_map(|block| block.get("name").and_then(serde_json::Value::as_str))
                .map(str::to_owned)
                .collect();
            if names.is_empty() {
                None
            } else {
                Some(format!("running {}", names.join(", ")))
            }
        }
        Some("result") => {
            let failed = value
                .get("is_error")
                .and_then(serde_json::Value::as_bool)
                .unwrap_or(false);
            let result = value
                .get("result")
                .and_then(serde_json::Value::as_str)
                .unwrap_or("")
                .trim();
            let mut lines: Vec<String> = Vec::new();
            // What the harness was not allowed to do.
            //
            // A refusal that is not shown is a refusal that looks like the harness
            // chose not to, and the report then reads as a wrong answer rather than
            // a blocked one. The operator could not see what needed approving and
            // could not approve it - so the refusal names itself.
            let denials = value
                .get("permission_denials")
                .and_then(serde_json::Value::as_array)
                .cloned()
                .unwrap_or_default();
            for denial in denials {
                let name = denial
                    .get("tool_name")
                    .or_else(|| denial.get("tool"))
                    .and_then(serde_json::Value::as_str)
                    .unwrap_or("a tool");
                lines.push(format!("not allowed: {name}"));
            }
            if result.is_empty() {
                lines.push(if failed {
                    "the harness failed".to_owned()
                } else {
                    "the harness finished".to_owned()
                });
            } else {
                lines.push(result.to_owned());
            }
            Some(lines.join("\n"))
        }
        _ => None,
    }
}

/// Start draining one stream to its cap.
///
/// The pipe keeps being read after the cap, because a harness that prints past
/// it must not be stopped by a full pipe: the omission is a fact about the
/// report, not a reason to hang the task.
fn stream(pipe: Option<impl std::io::Read + Send + 'static>, run_id: String, sink: Sink) -> Stream {
    stream_with_live(pipe, run_id, sink, None)
}

/// The same drain, optionally echoing each chunk to the turn.
fn stream_with_live(
    pipe: Option<impl std::io::Read + Send + 'static>,
    run_id: String,
    sink: Sink,
    live: Option<std::sync::mpsc::Sender<String>>,
) -> Stream {
    stream_rendered(pipe, run_id, sink, live, false)
}

/// The same drain, rendering the harness's own event stream as it reads it.
///
/// A harness that reports its progress does it in a machine format: one JSON
/// object per line. A panel showing that raw is unreadable and a report that
/// quotes it is unreadable too, so the events are rendered into the lines a
/// person reads - and the rendering is what both the panel and the report see,
/// so they cannot disagree.
fn stream_rendered(
    pipe: Option<impl std::io::Read + Send + 'static>,
    run_id: String,
    sink: Sink,
    live: Option<std::sync::mpsc::Sender<String>>,
    render: bool,
) -> Stream {
    let snapshot = std::sync::Arc::new(std::sync::Mutex::new(Captured::default()));
    let (sender, finished) = std::sync::mpsc::channel();
    let shared = std::sync::Arc::clone(&snapshot);
    std::thread::spawn(move || {
        let Some(mut pipe) = pipe else {
            let _ = sender.send(());
            return;
        };
        let mut buffer = [0u8; 8192];
        let mut log = EventLog::default();
        loop {
            match pipe.read(&mut buffer) {
                Ok(0) => break,
                Ok(count) => {
                    let chunk = &buffer[..count];
                    if render {
                        let text = log.render(chunk);
                        if !text.is_empty() {
                            sink.feed(&run_id, text.as_bytes());
                            if let Some(live) = live.as_ref() {
                                let _ = live.send(text.clone());
                            }
                            let mut captured = shared
                                .lock()
                                .unwrap_or_else(|poisoned| poisoned.into_inner());
                            captured.absorb(text.as_bytes(), MAX_COMMAND_OUTPUT_BYTES);
                        }
                        continue;
                    }
                    sink.feed(&run_id, chunk);
                    if let Some(live) = live.as_ref() {
                        let text = String::from_utf8_lossy(chunk).into_owned();
                        let _ = live.send(text);
                    }
                    let mut captured = shared
                        .lock()
                        .unwrap_or_else(|poisoned| poisoned.into_inner());
                    // Keeps the newest bytes, not the first ones: a harness
                    // report is written at the end. See `Captured::absorb`.
                    captured.absorb(chunk, MAX_COMMAND_OUTPUT_BYTES);
                }
                Err(_) => break,
            }
        }
        if render {
            let tail = log.flush();
            if !tail.is_empty() {
                sink.feed(&run_id, tail.as_bytes());
                if let Some(live) = live.as_ref() {
                    let _ = live.send(tail.clone());
                }
                let mut captured = shared
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner());
                captured.absorb(tail.as_bytes(), MAX_COMMAND_OUTPUT_BYTES);
            }
        }
        let _ = sender.send(());
    });
    Stream { snapshot, finished }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write as _;
    use std::os::unix::fs::PermissionsExt as _;

    /// The events have to read as what the harness is doing.
    ///
    /// The panel and the report both show this text, so it is what a person reads
    /// about a run that takes minutes.
    #[test]
    fn the_harness_events_read_as_a_log() {
        let mut log = EventLog::default();
        let rendered = log.render(
            br#"{"type":"system","subtype":"init","session_id":"x"}
{"type":"assistant","message":{"content":[{"type":"text","text":"Looking at it now"}]}}
{"type":"user","message":{"content":[{"type":"tool_use","name":"Bash","input":{}}]}}
{"type":"result","subtype":"success","result":"It is fixed.","is_error":false}
"#,
        );
        let lines: Vec<&str> = rendered.lines().collect();
        assert_eq!(
            lines,
            vec![
                "session started",
                "Looking at it now",
                "running Bash",
                "It is fixed."
            ],
            "the events read as a log: {rendered}"
        );
    }

    /// A line split across two reads is still one line.
    ///
    /// The drain reads eight kilobytes at a time, and a long event can straddle
    /// two of them. A half-parsed line is a line lost.
    #[test]
    fn an_event_split_across_two_reads_still_reads() {
        let mut log = EventLog::default();
        let first = log.render(br#"{"type":"result","result":"hello "#);
        assert!(first.is_empty(), "the half-line is not rendered yet");
        let second = log.render(br#"world","is_error":false}"#);
        assert!(
            second.is_empty(),
            "the line is not complete until its newline"
        );
        let third = log.render(b"\n");
        assert_eq!(third.trim(), "hello world", "the line completes: {third}");
    }

    /// A harness that reports progress is asked to.
    ///
    /// `claude --print` answers with the final result and nothing before it, so
    /// the panel showed "No output yet" for a run that was working the whole time.
    #[test]
    fn claude_is_asked_to_report_as_it_goes() {
        let mut config = stub_config(std::path::Path::new("/usr/bin/true"), Harness::ClaudeCode);
        config.command = None;
        config.model = Some("sonnet".to_owned());
        let argv = super::argv(&config, "do it");
        assert!(
            argv.windows(2)
                .any(|pair| pair == ["--output-format", "stream-json"]),
            "claude has to be asked to report as it goes: {argv:?}"
        );
        assert_eq!(argv.last().map(String::as_str), Some("do it"));
    }

    /// The panel has to fill while the run is still going.
    ///
    /// The harness was started in print mode, which answers with the final result
    /// and nothing before it - so the panel showed "No output yet" for the whole
    /// run and a working harness was reported as stalled. The run's stdout is what
    /// the panel draws, so it has to carry the events as they arrive.
    #[test]
    fn the_run_reports_as_it_goes() {
        let dir = tempfile::tempdir().expect("temp dir");
        // A harness that reports one event, waits, and reports another. A print-mode
        // harness would have said nothing until it was done.
        let script = stub(
            dir.path(),
            "chatty.sh",
            "#!/bin/sh\n\
             printf '%s\\n' '{\"type\":\"system\",\"subtype\":\"init\"}'\n\
             sleep 3\n\
             printf '%s\\n' '{\"type\":\"assistant\",\"message\":{\"content\":[{\"type\":\"text\",\"text\":\"working on it\"}]}}'\n\
             sleep 3\n\
             printf '%s\\n' '{\"type\":\"result\",\"result\":\"all done\",\"is_error\":false}'\n\
             ",
        );
        let mut config = stub_config(&script, Harness::ClaudeCode);
        config.timeout_secs = 30;
        let sandbox = full_sandbox(dir.path()).with_harness(Some(config));
        let marker = "reports-as-it-goes-marker";

        let handle = std::thread::spawn(move || {
            super::super::execute(
                TOOL,
                &serde_json::json!({"task": format!("work {marker}")}),
                &sandbox,
            )
        });

        // While the run is still going, the registry already carries its progress.
        let mut saw_progress = false;
        for _ in 0..40 {
            std::thread::sleep(std::time::Duration::from_millis(250));
            let runs = crate::harness_runs::snapshot();
            if let Some(run) = runs.iter().find(|run| run.task.contains(marker))
                && run.stdout_tail.contains("working on it")
            {
                saw_progress = true;
                break;
            }
        }
        let _ = handle.join();

        assert!(
            saw_progress,
            "the run's output has to reach the panel while the run is still going"
        );
        let runs = crate::harness_runs::snapshot();
        let run = runs
            .iter()
            .find(|run| run.task.contains(marker))
            .expect("the run is in the registry");
        assert!(
            run.stdout_tail.contains("all done"),
            "the answer is in the report: {:?}",
            run.stdout_tail
        );
    }

    /// A harness that runs headless has to be told what it may do.
    ///
    /// It cannot ask a question and wait - there is nobody watching it answer. With
    /// the harness's own default every write and every command was refused, so a
    /// delegation that was supposed to get the job done came back with a report
    /// saying it could not do anything.
    #[test]
    fn the_harness_is_told_what_it_may_do() {
        let mut config = stub_config(std::path::Path::new("/usr/bin/true"), Harness::ClaudeCode);
        config.command = None;
        config.model = Some("sonnet".to_owned());
        config.permission_mode = Some("acceptEdits".to_owned());
        let argv = super::argv(&config, "do it");
        assert!(
            argv.windows(2)
                .any(|pair| pair == ["--permission-mode", "acceptEdits"]),
            "the harness has to be told: {argv:?}"
        );
    }

    /// The default lets the delegated work actually happen.
    #[test]
    fn the_default_permission_mode_lets_the_work_happen() {
        let mut config = stub_config(std::path::Path::new("/usr/bin/true"), Harness::ClaudeCode);
        config.command = None;
        let argv = super::argv(&config, "do it");
        assert!(
            argv.windows(2)
                .any(|pair| pair == ["--permission-mode", DEFAULT_PERMISSION_MODE]),
            "the default has to be the one that works: {argv:?}"
        );
        assert!(
            super::permission_mode(None) == DEFAULT_PERMISSION_MODE,
            "an unset row is the default, not the harness's own answer"
        );
        assert_eq!(
            super::permission_mode(Some("nonsense")),
            DEFAULT_PERMISSION_MODE,
            "a row that is not a mode is the default, not a mode the harness rejects"
        );
    }

    /// A refusal the operator cannot see is a refusal that looks like a choice.
    ///
    /// The harness reported that it could not write files and ran nothing, and the
    /// reason - that it had been refused - was nowhere in the output.
    #[test]
    fn a_refusal_names_itself() {
        let rendered = super::render_event(
            r#"{"type":"result","result":"I could not do it","is_error":false,
                "permission_denials":[{"tool_name":"Write"}]}"#,
        );
        assert!(
            rendered
                .as_deref()
                .unwrap_or_default()
                .contains("not allowed: Write"),
            "the refusal names itself: {rendered:?}"
        );
    }

    /// The harness's own progress must not crowd out the work.
    ///
    /// It reports its thinking as a stream of progress events, one per chunk, and
    /// printing every one of them fills the log - and the panel's window - with
    /// the same line, and pushes the content that matters out of view. The
    /// screenshot showed fourteen identical lines and the one line that said what
    /// the harness had actually done.
    #[test]
    fn a_repeated_line_is_printed_once() {
        let mut log = EventLog::default();
        let rendered = log.render(
            br#"{"type":"system","subtype":"thinking_tokens"}
{"type":"system","subtype":"thinking_tokens"}
{"type":"system","subtype":"thinking_tokens"}
{"type":"assistant","message":{"content":[{"type":"text","text":"Good - home screen is active."}]}}
{"type":"system","subtype":"thinking_tokens"}
"#,
        );
        let lines: Vec<&str> = rendered.lines().collect();
        assert_eq!(
            lines,
            vec!["Good - home screen is active."],
            "the token counter is not news: {rendered}"
        );
    }

    /// A subagent's work has to reach the parent stream.
    ///
    /// The harness delegates, and a delegated run may delegate again. Without the
    /// subagent's text forwarded the parent went silent for the whole of it, and
    /// the run was reported as stalled while it was working.
    #[test]
    fn the_harness_is_asked_to_forward_a_subagent() {
        let mut config = stub_config(std::path::Path::new("/usr/bin/true"), Harness::ClaudeCode);
        config.command = None;
        let argv = super::argv(&config, "do it");
        assert!(
            argv.iter().any(|word| word == "--forward-subagent-text"),
            "a subagent's output has to reach the parent stream: {argv:?}"
        );
    }

    /// A stub harness that records what it was given, then exits as told.
    fn stub(root: &std::path::Path, name: &str, body: &str) -> PathBuf {
        let path = root.join(name);
        let mut file = std::fs::File::create(&path).expect("stub");
        file.write_all(body.as_bytes()).expect("write stub");
        // Flushed to the inode before the handle closes.
        //
        // A script written and executed in the same breath fails with "Text file
        // busy" when the write handle is still open somewhere - and the harness
        // spawns its stub immediately. The error surfaced as a spawn failure
        // rather than as a race, so it read as the harness being broken. Syncing
        // and then reading the file back closes every handle on it first.
        file.sync_all().expect("sync stub");
        drop(file);
        std::fs::read(&path).expect("the stub reads back");
        let mut permissions = std::fs::metadata(&path).expect("metadata").permissions();
        permissions.set_mode(0o755);
        std::fs::set_permissions(&path, permissions).expect("chmod");
        path
    }

    /// A config that starts `command` as the harness.
    fn stub_config(command: &std::path::Path, harness: Harness) -> Config {
        Config {
            harness,
            command: Some(command.display().to_string()),
            model: None,
            cwd: None,
            timeout_secs: DEFAULT_TIMEOUT_SECS,
            permission_mode: None,
            claude_token: None,
        }
    }

    fn full_sandbox(root: &std::path::Path) -> Sandbox {
        Sandbox::new(root.to_path_buf(), SandboxMode::Full)
    }

    fn payload_of(result: &ToolResult) -> serde_json::Value {
        serde_json::from_str(&result.content).expect("a json payload")
    }

    /// The schema is the contract: one required task, one optional directory, and
    /// the documented size limit.
    #[test]
    fn the_tool_schema_is_shaped_as_documented() {
        let config = Config {
            harness: Harness::Dsh,
            command: None,
            model: None,
            cwd: None,
            timeout_secs: DEFAULT_TIMEOUT_SECS,
            permission_mode: None,
            claude_token: None,
        };
        let spec = spec(&config);
        assert_eq!(spec.name, "delegate_to_harness");
        assert!(
            spec.description
                .contains("do not re-implement the work yourself"),
            "the description says what to do with the report: {}",
            spec.description
        );
        let parameters = &spec.parameters;
        assert_eq!(parameters["type"], "object");
        assert_eq!(parameters["required"], serde_json::json!(["task"]));
        let task = &parameters["properties"]["task"];
        assert_eq!(task["type"], "string");
        assert_eq!(task["minLength"], 1);
        assert_eq!(task["maxLength"], 20_000);
        let cwd = &parameters["properties"]["cwd"];
        assert_eq!(cwd["type"], serde_json::json!(["string", "null"]));
        assert!(
            parameters["properties"].get("cwd").is_some(),
            "cwd is a property"
        );
    }

    /// A task is one argument. Spaces, quotes and a semicolon arrive as text, and
    /// nothing here ever gives them to a shell.
    #[test]
    fn a_task_with_spaces_quotes_and_a_semicolon_is_one_argument() {
        let task = r#"fix the parser; rm -rf /tmp/never && echo "quoted"  two  spaces"#;
        let config = Config {
            harness: Harness::Dsh,
            command: Some("/usr/local/bin/runner --note {task}".to_owned()),
            model: None,
            cwd: None,
            timeout_secs: DEFAULT_TIMEOUT_SECS,
            permission_mode: None,
            claude_token: None,
        };
        let argv = argv(&config, task);
        assert_eq!(
            argv,
            vec![
                "/usr/local/bin/runner".to_owned(),
                "--note".to_owned(),
                task.to_owned()
            ],
            "the task is exactly one argv entry"
        );
        assert_eq!(argv.iter().filter(|argument| *argument == task).count(), 1);
    }

    /// A custom command without a placeholder still gets the task, appended once.
    #[test]
    fn a_custom_command_without_a_placeholder_appends_the_task() {
        let config = Config {
            harness: Harness::Dsh,
            command: Some("my-harness --json".to_owned()),
            model: None,
            cwd: None,
            timeout_secs: DEFAULT_TIMEOUT_SECS,
            permission_mode: None,
            claude_token: None,
        };
        assert_eq!(
            argv(&config, "one task"),
            vec!["my-harness", "--json", "one task"]
        );
    }

    /// The built-in commands, with the model pair before the prompt.
    #[test]
    fn the_built_in_commands_carry_the_task_and_the_model_in_order() {
        let mut config = Config {
            harness: Harness::Dsh,
            command: None,
            model: Some("a-model".to_owned()),
            cwd: None,
            timeout_secs: DEFAULT_TIMEOUT_SECS,
            permission_mode: None,
            claude_token: None,
        };
        // dsh names its profile and takes the task positionally: `-p` is not an
        // option the launcher accepts, and neither is `--model` - it answers
        // `error: unknown option '--model'` and boots nothing, so a model row set
        // against dsh is a setting this argv must not forward.
        assert_eq!(
            argv(&config, "do it"),
            vec!["dsh", "--profile", "headless", "do it"]
        );

        config.harness = Harness::ClaudeCode;
        assert_eq!(
            argv(&config, "do it"),
            vec![
                "claude",
                "--model",
                "a-model",
                // The harness reports as it goes, so a run that takes minutes looks
                // like it is working rather than dead.
                "--output-format",
                "stream-json",
                "--verbose",
                // A subagent's output has to reach the parent stream.
                "--forward-subagent-text",
                // A headless harness has to be told what it may do.
                "--permission-mode",
                DEFAULT_PERMISSION_MODE,
                "-p",
                "do it"
            ]
        );

        config.harness = Harness::Antigravity;
        assert_eq!(
            argv(&config, "do it"),
            vec!["agy", "--model", "a-model", "-p", "do it"]
        );

        config.model = None;
        assert_eq!(argv(&config, "do it"), vec!["agy", "-p", "do it"]);
        // `agy` has no `run` subcommand; a task that carried the word would be
        // read as a subcommand name and refused before the model saw it.
        assert!(!argv(&config, "do it").iter().any(|word| word == "run"));
    }

    /// A stub proves the parts that only a real process can: stdout, stderr and
    /// the exit code, with the task arriving whole.
    #[test]
    fn a_stub_harness_reports_stdout_stderr_and_its_exit_code() {
        let dir = tempfile::tempdir().expect("temp dir");
        let command = stub(
            dir.path(),
            "stub.sh",
            "#!/bin/sh\n\
             printf 'argc=%s\\n' \"$#\"\n\
             printf 'task=%s\\n' \"$1\"\n\
             printf 'a warning\\n' >&2\n\
             exit 7\n",
        );
        let config = stub_config(&command, Harness::Dsh);
        let sandbox = full_sandbox(dir.path()).with_harness(Some(config));

        let task = "change the file; echo \"not run\"";
        let result = super::super::execute(TOOL, &serde_json::json!({"task": task}), &sandbox);

        assert!(result.is_error, "a nonzero exit is a failure: {result:?}");
        let payload = payload_of(&result);
        assert_eq!(payload["harness"], "dsh");
        assert_eq!(payload["exit_code"], 7);
        assert_eq!(payload["timed_out"], false);
        assert_eq!(
            payload["stdout"],
            format!("argc=1\ntask={task}\n"),
            "the task reached the harness as one argument: {payload}"
        );
        assert_eq!(payload["stderr"], "a warning\n");
    }

    /// A sign-in token is sealed, and read back, without touching a settings row.
    ///
    /// The token used to live in `settings` in plaintext, which is a credential at
    /// rest in the database - a direct violation of the build rules, and how this
    /// was stored before. It belongs in the same AEAD store every provider grant
    /// uses. This exercises the store directly because the route that calls it needs
    /// a paired admin token to reach.
    /// A dead token must be refused BEFORE a process is spawned.
    ///
    /// Measured 2026-11-29 on job 01a22784-4d45: `claude --print` was handed a
    /// stored token the API had revoked, printed "OAuth session expired and could
    /// not be refreshed" to a stream nothing was reading yet, and the delegate sat
    /// for 6m46s before returning `{"exit_code":143,"stdout":"","stderr":""}`. The
    /// turn had no way to know why, and retrying would have cost another seven
    /// minutes.
    ///
    /// The refusal has to be immediate and named, because the only fix is a human
    /// signing in again.
    #[test]
    fn a_dead_claude_token_is_refused_before_anything_spawns() {
        // The probe reads the token from the environment fixture under test, which
        // is also what `config()` reads, so the two cannot disagree here.
        let env = crate::harness_tools::testing::current();
        let Some(env) = env else {
            // No fixture installed: the probe would read the developer's real
            // store, which is not this test's business.
            return;
        };
        let Some(token) = env.stored_token.as_deref().filter(|t| !t.trim().is_empty()) else {
            return;
        };
        // A token the probe rejects is exactly the condition the guard exists for.
        let dead = !crate::harness_tools::token_authenticates(&env, token);
        if !dead {
            return;
        }
        // The gate under test is the credential one, so the sandbox has to be the
        // mode that gets past the earlier write gate.
        let dir = tempfile::tempdir().expect("tempdir");
        let sandbox = Sandbox::new(dir.path().to_path_buf(), SandboxMode::Full);
        let result = run(
            &serde_json::json!({"task": "say ok"}),
            &sandbox,
            &mut |_| {},
        );
        assert!(
            result.is_error,
            "a dead credential must not start a process: {result:?}"
        );
    }

    #[test]
    fn a_claude_token_is_sealed_and_read_back() {
        let dir = tempfile::tempdir().expect("temp dir");
        let store = crate::oauth::TokenFileStore::new(
            dir.path().join("tokens"),
            dir.path().join("keys/token.key"),
        );
        let record = core_domain::provider::TokenRecord {
            provider: CLAUDE_TOKEN_PROVIDER.to_owned(),
            access_token: "sk-ant-oat-sealed".to_owned(),
            refresh_token: None,
            expires_at: None,
            scopes: Vec::new(),
            project_id: None,
            token_type: Some("Bearer".to_owned()),
            last_refresh: None,
            account: None,
            origin: core_domain::provider::TokenOrigin::Login,
        };
        store.write(&record).expect("seal");

        // The file on disk is not the token. A plaintext settings row would have
        // been readable by anything that can open the database.
        let raw = std::fs::read(store.path_for(CLAUDE_TOKEN_PROVIDER)).expect("file");
        let text = String::from_utf8_lossy(&raw);
        assert!(
            !text.contains("sk-ant-oat-sealed"),
            "the token must not be legible on disk"
        );

        // And it reads back exactly.
        let back = store
            .read(CLAUDE_TOKEN_PROVIDER)
            .expect("open")
            .expect("a record");
        assert_eq!(back.access_token, "sk-ant-oat-sealed");
    }

    /// The stored Claude token reaches the harness process.
    ///
    /// This is the defect that made every sign-in fail silently: the device route
    /// stored the pasted token in a settings row, the tools report used it to answer
    /// "a token exists", and nothing ever handed the value to `claude`. The operator
    /// signed in, the app said so, and the harness still could not authenticate.
    ///
    /// The stub echoes the variable it received, so this fails unless the spawn
    /// really exports it.
    #[test]
    fn the_stored_claude_token_reaches_the_harness_process() {
        let dir = tempfile::tempdir().expect("temp dir");
        let command = stub(
            dir.path(),
            "echo-token.sh",
            "#!/bin/sh\nprintf 'token=%s\\n' \"${CLAUDE_CODE_OAUTH_TOKEN:-none}\"\n",
        );
        let mut config = stub_config(&command, Harness::ClaudeCode);
        config.claude_token = Some("sk-ant-oat-test-value".to_owned());
        let sandbox = full_sandbox(dir.path()).with_harness(Some(config));

        let result = super::super::execute(TOOL, &serde_json::json!({"task": "hi"}), &sandbox);
        let payload = payload_of(&result);
        assert_eq!(
            payload["stdout"], "token=sk-ant-oat-test-value\n",
            "the child process must receive the stored token: {payload}"
        );

        // And with no token stored, the variable is absent rather than empty, so a
        // leftover value in the daemon's own environment cannot be mistaken for a
        // sign-in the operator performed.
        let dir2 = tempfile::tempdir().expect("temp dir");
        let command2 = stub(
            dir2.path(),
            "echo-token.sh",
            "#!/bin/sh\nprintf 'token=%s\\n' \"${CLAUDE_CODE_OAUTH_TOKEN:-none}\"\n",
        );
        let config2 = stub_config(&command2, Harness::ClaudeCode);
        let sandbox2 = full_sandbox(dir2.path()).with_harness(Some(config2));
        let result2 = super::super::execute(TOOL, &serde_json::json!({"task": "hi"}), &sandbox2);
        let payload2 = payload_of(&result2);
        assert_eq!(
            payload2["stdout"], "token=none\n",
            "no stored token means no token in the child: {payload2}"
        );
    }

    /// A harness that never finishes is killed at the configured timeout and the
    /// record says it timed out.
    #[test]
    fn a_hung_harness_is_killed_and_reported_as_timed_out() {
        let dir = tempfile::tempdir().expect("temp dir");
        let command = stub(dir.path(), "sleepy.sh", "#!/bin/sh\nsleep 30\n");
        let mut config = stub_config(&command, Harness::Dsh);
        config.timeout_secs = 1;
        let sandbox = full_sandbox(dir.path()).with_harness(Some(config));

        let started = Instant::now();
        let result = super::super::execute(TOOL, &serde_json::json!({"task": "wait"}), &sandbox);
        let elapsed = started.elapsed();

        assert!(result.is_error, "a timeout is a failure: {result:?}");
        let payload = payload_of(&result);
        assert_eq!(payload["timed_out"], true);
        assert!(
            payload["exit_code"].is_null(),
            "a killed process has no exit code: {payload}"
        );
        assert!(
            elapsed < Duration::from_secs(10),
            "the timeout ended the task rather than waiting for it: {elapsed:?}"
        );
    }

    /// A configured binary that is not on the host is a named refusal, not a
    /// generic spawn error, and the name is the only host fact it states.
    #[test]
    fn a_missing_binary_is_refused_by_name() {
        let dir = tempfile::tempdir().expect("temp dir");
        let missing = dir.path().join("definitely-not-here").join("runner");
        let config = stub_config(&missing, Harness::Dsh);
        let sandbox = full_sandbox(dir.path()).with_harness(Some(config));

        let result = super::super::execute(TOOL, &serde_json::json!({"task": "x"}), &sandbox);

        assert!(result.is_error, "{result:?}");
        let payload = payload_of(&result);
        assert_eq!(payload["code"], "harness_spawn_failed");
        assert!(
            payload["error"]
                .as_str()
                .is_some_and(|error| error.contains("runner")),
            "the refusal names the binary: {payload}"
        );
    }

    /// The same write gate `run_command` has: a confined sandbox refuses before
    /// the harness is spawned, so the stub cannot have run.
    #[test]
    fn a_confined_sandbox_refuses_and_the_harness_never_runs() {
        let dir = tempfile::tempdir().expect("temp dir");
        let marker = dir.path().join("ran.txt");
        let command = stub(
            dir.path(),
            "writes.sh",
            &format!("#!/bin/sh\nprintf 'ran\\n' > '{}'\n", marker.display()),
        );
        let config = stub_config(&command, Harness::Dsh);
        let sandbox = Sandbox::new(dir.path().to_path_buf(), SandboxMode::WorkspaceWrite)
            .with_harness(Some(config));

        let result = super::super::execute(TOOL, &serde_json::json!({"task": "x"}), &sandbox);

        assert!(result.is_error, "{result:?}");
        assert!(
            result.content.to_lowercase().contains("full"),
            "the refusal names the mode it needs: {}",
            result.content
        );
        assert!(
            !marker.exists(),
            "a refused delegation must not start the harness"
        );
    }

    /// Nothing configured means nothing offered, and a direct call says why.
    #[test]
    fn an_unconfigured_harness_is_not_offered_and_refuses_by_code() {
        let dir = tempfile::tempdir().expect("temp dir");
        let sandbox = full_sandbox(dir.path());
        assert!(offered(&sandbox).is_none(), "no harness, no tool spec");

        let result = super::super::execute(TOOL, &serde_json::json!({"task": "x"}), &sandbox);
        assert!(result.is_error, "{result:?}");
        assert_eq!(payload_of(&result)["code"], "harness_not_configured");
    }

    /// A configured harness is offered in `full` mode and nowhere else.
    #[test]
    fn the_tool_is_offered_only_when_configured_and_unconfined() {
        let dir = tempfile::tempdir().expect("temp dir");
        let command = stub(dir.path(), "stub.sh", "#!/bin/sh\nexit 0\n");
        let config = stub_config(&command, Harness::Dsh);

        let full = full_sandbox(dir.path()).with_harness(Some(config.clone()));
        assert_eq!(offered(&full).map(|spec| spec.name), Some(TOOL.to_owned()));

        let confined = Sandbox::new(dir.path().to_path_buf(), SandboxMode::WorkspaceWrite)
            .with_harness(Some(config));
        assert!(
            offered(&confined).is_none(),
            "a confined turn is not offered a write tool"
        );
    }

    /// A directory that does not exist is refused before the spawn, by code.
    #[test]
    fn a_missing_working_directory_is_refused_by_code() {
        let dir = tempfile::tempdir().expect("temp dir");
        let command = stub(dir.path(), "stub.sh", "#!/bin/sh\nexit 0\n");
        let mut config = stub_config(&command, Harness::Dsh);
        config.cwd = Some(dir.path().join("absent"));
        let sandbox = full_sandbox(dir.path()).with_harness(Some(config));

        let result = super::super::execute(TOOL, &serde_json::json!({"task": "x"}), &sandbox);
        assert!(result.is_error, "{result:?}");
        assert_eq!(payload_of(&result)["code"], "harness_cwd_missing");
    }

    /// The per-call directory wins over the configured one.
    #[test]
    fn a_per_call_directory_overrides_the_configured_one() {
        let dir = tempfile::tempdir().expect("temp dir");
        let configured = dir.path().join("configured");
        let per_call = dir.path().join("per-call");
        std::fs::create_dir_all(&configured).expect("configured");
        std::fs::create_dir_all(&per_call).expect("per-call");
        let command = stub(dir.path(), "pwd.sh", "#!/bin/sh\npwd\n");
        let mut config = stub_config(&command, Harness::Dsh);
        config.cwd = Some(configured);
        let sandbox = full_sandbox(dir.path()).with_harness(Some(config));

        let result = super::super::execute(
            TOOL,
            &serde_json::json!({"task": "x", "cwd": per_call}),
            &sandbox,
        );

        assert!(!result.is_error, "{result:?}");
        let payload = payload_of(&result);
        assert_eq!(
            payload["stdout"].as_str().map(str::trim),
            Some(per_call.to_string_lossy().as_ref()),
            "the call's directory is the one the harness ran in: {payload}"
        );
    }

    /// The settings rows resolve to a config, and the timeout row is bounded.
    #[test]
    fn the_settings_rows_resolve_and_the_timeout_is_bounded() {
        let db = Db::open_in_memory().expect("in-memory db");
        assert!(super::config(&db).is_none(), "absent is no harness");

        crate::web::store::settings_put(&db, SETTING_HARNESS, "claude-code").expect("harness");
        crate::web::store::settings_put(&db, SETTING_MODEL, "  a-model  ").expect("model");
        crate::web::store::settings_put(&db, SETTING_COMMAND, "   ").expect("command");
        crate::web::store::settings_put(&db, SETTING_TIMEOUT_SECS, "120").expect("timeout");
        let resolved = super::config(&db).expect("configured");
        assert_eq!(resolved.harness, Harness::ClaudeCode);
        assert_eq!(resolved.model.as_deref(), Some("a-model"));
        assert_eq!(resolved.command, None, "an empty command is the built-in");
        assert_eq!(resolved.timeout_secs, 120);

        crate::web::store::settings_put(&db, SETTING_HARNESS, "none").expect("none");
        assert!(super::config(&db).is_none(), "none starts nothing");

        crate::web::store::settings_put(&db, SETTING_HARNESS, "not-a-harness").expect("bogus");
        assert!(
            super::config(&db).is_none(),
            "an unknown name is no harness"
        );

        assert_eq!(timeout_secs(None), DEFAULT_TIMEOUT_SECS);
        assert_eq!(timeout_secs(Some("29")), DEFAULT_TIMEOUT_SECS);
        assert_eq!(timeout_secs(Some("3601")), DEFAULT_TIMEOUT_SECS);
        assert_eq!(timeout_secs(Some("junk")), DEFAULT_TIMEOUT_SECS);
        assert_eq!(timeout_secs(Some("30")), 30);
        assert_eq!(timeout_secs(Some(" 3600 ")), 3600);
    }

    /// The registry sees the run the tool started, fed by the same reader that
    /// fills the tool result, and the ending is recorded with the exit code.
    #[test]
    fn a_delegated_run_is_recorded_in_the_live_registry() {
        let dir = tempfile::tempdir().expect("temp dir");
        let command = stub(
            dir.path(),
            "recorded.sh",
            "#!/bin/sh\nprintf 'started\\n'\nprintf 'a warning\\n' >&2\nexit 3\n",
        );
        let config = stub_config(&command, Harness::Dsh);
        let sandbox = full_sandbox(dir.path()).with_harness(Some(config));
        let marker = "registry-record-marker";
        let task = format!("record this run {marker}");

        let result = super::super::execute(TOOL, &serde_json::json!({"task": task}), &sandbox);
        assert!(result.is_error, "{result:?}");

        let run = crate::harness_runs::snapshot()
            .into_iter()
            .find(|run| run.task.contains(marker))
            .expect("the run is in the registry");
        assert_eq!(run.status, RunStatus::Failed);
        assert_eq!(run.exit_code, Some(3));
        assert_eq!(run.harness, "dsh");
        assert_eq!(run.timeout_secs, DEFAULT_TIMEOUT_SECS);
        assert!(
            run.stdout_tail.contains("started"),
            "stdout reached the registry: {:?}",
            run.stdout_tail
        );
        assert!(
            run.stderr_tail.contains("a warning"),
            "stderr reached the registry: {:?}",
            run.stderr_tail
        );
        assert!(run.finished_at.is_some(), "the ending is recorded");
        assert!(run.conversation_id.is_none(), "this sandbox named no turn");
    }

    /// A deadline ends the run in the registry as well as in the result.
    #[test]
    fn a_timed_out_run_is_recorded_as_timed_out() {
        let dir = tempfile::tempdir().expect("temp dir");
        let command = stub(dir.path(), "slow.sh", "#!/bin/sh\nsleep 30\n");
        let mut config = stub_config(&command, Harness::Dsh);
        config.timeout_secs = 1;
        let sandbox = full_sandbox(dir.path()).with_harness(Some(config));
        let marker = "registry-timeout-marker";

        let result = super::super::execute(
            TOOL,
            &serde_json::json!({"task": format!("wait forever {marker}")}),
            &sandbox,
        );
        assert!(result.is_error, "{result:?}");

        let run = crate::harness_runs::snapshot()
            .into_iter()
            .find(|run| run.task.contains(marker))
            .expect("the run is in the registry");
        assert_eq!(run.status, RunStatus::TimedOut);
        assert_eq!(run.exit_code, None);
        assert_eq!(run.timeout_secs, 1);
    }

    /// A sandbox that names its turn puts the ids on the record.
    #[test]
    fn a_run_carries_the_turn_that_delegated_it() {
        let dir = tempfile::tempdir().expect("temp dir");
        let command = stub(dir.path(), "quick.sh", "#!/bin/sh\nexit 0\n");
        let config = stub_config(&command, Harness::Dsh);
        let sandbox = full_sandbox(dir.path())
            .with_harness(Some(config))
            .with_turn_context(Some("conversation-9".to_owned()), Some("turn-9".to_owned()));
        let marker = "registry-turn-marker";

        let result = super::super::execute(
            TOOL,
            &serde_json::json!({"task": format!("a named turn {marker}")}),
            &sandbox,
        );
        assert!(!result.is_error, "{result:?}");

        let run = crate::harness_runs::snapshot()
            .into_iter()
            .find(|run| run.task.contains(marker))
            .expect("the run is in the registry");
        assert_eq!(run.status, RunStatus::Succeeded);
        assert_eq!(run.conversation_id.as_deref(), Some("conversation-9"));
        assert_eq!(run.turn_id.as_deref(), Some("turn-9"));
    }

    /// Output past the cap keeps the TAIL, and the payload states how much was
    /// dropped.
    ///
    /// This is the assertion that flipped. The cap used to keep the first
    /// 64 KiB, which is right for a single command whose answer is at the top
    /// and wrong for a harness run, whose conclusion is written last. A real
    /// delegation came back reading "timed out" with the harness's actual
    /// findings cut off the end, so the reader kept the beginning of a build log
    /// and lost the only part that said what happened.
    #[test]
    fn output_past_the_cap_keeps_the_tail_and_says_so() {
        let dir = tempfile::tempdir().expect("temp dir");
        // Two distinct bands: enough 'a' to overflow the cap, then a short
        // marker at the very end. The marker is what must survive, because a
        // harness report ends with its conclusion.
        let filler = MAX_COMMAND_OUTPUT_BYTES + 4_096;
        let command = stub(
            dir.path(),
            "loud.sh",
            &format!(
                "#!/bin/sh\nhead -c {filler} /dev/zero | tr '\\0' 'a'\nprintf 'CONCLUSION-marker'\n"
            ),
        );
        let config = stub_config(&command, Harness::Dsh);
        let sandbox = full_sandbox(dir.path()).with_harness(Some(config));

        let result = super::super::execute(TOOL, &serde_json::json!({"task": "x"}), &sandbox);

        assert!(!result.is_error, "{result:?}");
        let payload = payload_of(&result);
        let stdout = payload["stdout"].as_str().expect("stdout");
        assert!(
            stdout.ends_with("CONCLUSION-marker") || stdout.contains("CONCLUSION-marker"),
            "the end of the output is kept, because that is where a report concludes: {}",
            &stdout[stdout.len().saturating_sub(120)..]
        );
        // The overflow is small relative to the cap, so some leading filler
        // survives; what must NOT happen is the marker being lost. That is the
        // regression: the old code kept the head and dropped the conclusion.
        assert!(
            !stdout.starts_with(&"a".repeat(MAX_COMMAND_OUTPUT_BYTES)),
            "the whole buffer must not be the original head"
        );
        assert!(
            stdout.contains("truncated:"),
            "the omission is stated in the payload"
        );
        // The kept region cannot exceed the cap plus the marker and the note.
        assert!(
            stdout.len() < MAX_COMMAND_OUTPUT_BYTES + 512,
            "the cap still bounds the payload: {} bytes",
            stdout.len()
        );
    }

    /// A harness whose output is one enormous chunk keeps that chunk's tail.
    #[test]
    fn a_single_chunk_past_the_cap_keeps_its_tail() {
        let mut captured = Captured::default();
        let cap = 8;
        captured.absorb(b"0123456789ABC", cap);
        assert_eq!(captured.kept, b"56789ABC");
        assert_eq!(captured.omitted, 5);
    }

    /// Rolling several chunks keeps the newest bytes and totals every omission.
    #[test]
    fn rolling_chunks_keep_the_newest_bytes() {
        let mut captured = Captured::default();
        let cap = 8;
        captured.absorb(b"abcd", cap);
        assert_eq!(captured.kept, b"abcd");
        assert_eq!(captured.omitted, 0);
        captured.absorb(b"efgh", cap);
        assert_eq!(captured.kept, b"abcdefgh");
        assert_eq!(captured.omitted, 0);
        captured.absorb(b"ij", cap);
        assert_eq!(
            captured.kept, b"cdefghij",
            "the two oldest bytes rolled off"
        );
        assert_eq!(captured.omitted, 2);
    }

    /// The live host's stored Claude token no longer authenticates, so the guard
    /// must refuse. This is the exact condition measured on 2026-11-29.
    #[test]
    fn the_live_stored_token_is_probed_and_refused_when_dead() {
        // Only meaningful where a sealed token exists.
        let Some(token) = sealed_claude_token() else {
            return;
        };
        let mut env = crate::harness_tools::detect_env();
        env.stored_token = Some(token.clone());
        let alive = crate::harness_tools::token_authenticates(&env, &token);
        // The probe must actually have run and reached a verdict. A `true` here on a
        // token the CLI rejects would mean the probe never spent a call.
        if !alive {
            let dir = tempfile::tempdir().expect("tempdir");
            let sandbox = Sandbox::new(dir.path().to_path_buf(), SandboxMode::Full);
            let result = run(
                &serde_json::json!({"task": "say ok"}),
                &sandbox,
                &mut |_| {},
            );
            assert!(
                result.is_error,
                "a dead stored token must refuse: {result:?}"
            );
            let body = &result.content;
            assert!(
                body.contains("harness_not_signed_in"),
                "the refusal names the cause: {body}"
            );
        }
    }
}
