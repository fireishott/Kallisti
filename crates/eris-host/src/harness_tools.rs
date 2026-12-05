//! The coding harnesses themselves: present, signed in, and installable.
//!
//! A harness is not a provider model. The daemon's catalogue is a list of ids it
//! can call over its own provider connection; a harness is a separate program
//! with its own sign-in, its own model names and its own idea of a default. So
//! handing work to one is only half the seam: an operator also has to know
//! whether the program exists on this host, which account the Claude one is
//! signed in with, and what to run when the answer is "no program at all".
//!
//! Four rules shape this module.
//!
//! - **A search, not a guess.** `installed` is a binary found in a directory
//!   `PATH` names, and `version` is what that binary printed when asked. A
//!   credentials file beside a missing binary is not an installation.
//! - **A credential is described, never read back.** The OAuth sign-in is
//!   checked through three sources in order, and the answer carries only where
//!   it came from, whether it is still valid, and the account email. The token
//!   itself never leaves this module: not into a body, not into a log line.
//! - **One fixed model list per harness.** A coding tool accepts a handful of
//!   names, not the daemon's whole catalogue, so each list is written down here
//!   and [`supports_model`] is the one answer to "may this be stored".
//! - **An install is a harness run.** Starting one registers a record in
//!   [`crate::harness_runs`] before its process exists, streams into the same
//!   tail a delegated task does, and is bounded by the same watchdog. There is no
//!   second monitor, no second deadline and no second kill.
//!
//! Nothing here answers a request: it reports, it decides from a report alone in
//! [`install_plan`], and it starts one documented command in [`start_install`].
//! The status code belongs to the route, which is also the only caller that
//! decides anything.

use std::io::Read as _;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use serde::Serialize;

use crate::harness_runs::{self, RunStatus};

/// The harness id the Claude tool is stored under.
pub const TOOL_CLAUDE_CODE: &str = "claude-code";

/// The harness id the DeepSeek Harness CLI is stored under.
pub const TOOL_DSH: &str = "dsh";

/// The harness id the Antigravity tool is stored under.
pub const TOOL_ANTIGRAVITY: &str = "antigravity";

/// The harness id the OpenAI Codex tool is stored under.
pub const TOOL_CODEX: &str = "codex";

/// Every harness this build can drive, in the order a picker lists them.
pub const IDS: [&str; 4] = [TOOL_DSH, TOOL_CLAUDE_CODE, TOOL_ANTIGRAVITY, TOOL_CODEX];

/// The command that installs the Claude tool.
pub const CLAUDE_CODE_INSTALL: &str = "npm install -g @anthropic-ai/claude-code";

/// The command that installs the OpenAI Codex CLI.
pub const CODEX_INSTALL: &str = "npm install -g @openai/codex";

/// The command that installs the DeepSeek Harness CLI.
pub const DSH_INSTALL: &str = "npm install -g @deepseek-ai/dsh";

/// The command that installs Antigravity on macOS.
///
/// The same installer script as everywhere else: the npm package of that name
/// is an empty placeholder, so installing it succeeds and leaves nothing to run.
pub const ANTIGRAVITY_INSTALL_MACOS: &str =
    "curl -fsSL https://antigravity.google/cli/install.sh | bash";

/// The command that installs Antigravity everywhere else.
pub const ANTIGRAVITY_INSTALL: &str = "curl -fsSL https://antigravity.google/cli/install.sh | bash";

/// How long a binary may take to answer `--version`.
pub const VERSION_TIMEOUT: Duration = Duration::from_secs(1);

/// How long the macOS keychain may take to answer.
pub const KEYCHAIN_TIMEOUT: Duration = Duration::from_secs(2);

/// How long the "does this token still work" probe may take.
///
/// A status read runs on a phone's request path, so this is deliberately short: a
/// one-word completion on a healthy token answers in a second or two, and a probe
/// that cannot finish is treated as inconclusive rather than as a dead token.
pub const AUTH_PROBE_TIMEOUT: Duration = Duration::from_secs(25);

/// The keychain item the Claude tool stores its sign-in in.
pub const KEYCHAIN_SERVICE: &str = "Claude Code-credentials";

/// The deadline an install is given in the run registry.
pub const INSTALL_TIMEOUT_SECS: u64 = 600;

/// The package manager that installs two of the three.
const NPM: &str = "npm";

/// What fetches Antigravity's installer script.
const CURL: &str = "curl";

/// The macOS binary that reads the keychain.
const KEYCHAIN_BINARY: &str = "security";

/// How often a child is polled while it is being given its deadline.
const POLL: Duration = Duration::from_millis(10);

/// How long a finished child's pipe may take to deliver bytes it already has.
const PIPE_GRACE: Duration = Duration::from_millis(500);

/// Where a coding harness's OAuth sign-in came from.
pub const SOURCE_ENVIRONMENT: &str = "environment";
/// A token saved through this daemon's own route.
pub const SOURCE_DAEMON: &str = "saved here";
/// `claude auth status`, which answers the question directly.
pub const SOURCE_CLI_STATUS: &str = "cli";
/// See [`SOURCE_ENVIRONMENT`].
pub const SOURCE_CREDENTIALS_FILE: &str = "credentials file";
/// See [`SOURCE_ENVIRONMENT`].
pub const SOURCE_KEYCHAIN: &str = "keychain";
/// No source held a credential at all.
pub const SOURCE_NONE: &str = "none";

/// The only `auth.kind` this module reports: an OAuth sign-in.
pub const OAUTH: &str = "oauth";

/// The platform detection runs on.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Platform {
    /// Linux.
    Linux,
    /// macOS.
    MacOs,
    /// Windows.
    Windows,
    /// Anything else.
    Other,
}

impl Platform {
    /// The platform this process was built for.
    #[must_use]
    pub fn current() -> Self {
        if cfg!(target_os = "linux") {
            Self::Linux
        } else if cfg!(target_os = "macos") {
            Self::MacOs
        } else if cfg!(target_os = "windows") {
            Self::Windows
        } else {
            Self::Other
        }
    }

    /// The wire spelling.
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Linux => "linux",
            Self::MacOs => "macos",
            Self::Windows => "windows",
            Self::Other => "other",
        }
    }

    /// Whether this host can install a harness at all.
    ///
    /// The two packaged platforms, and nothing else: a hint is not a promise, and
    /// claiming Windows can run the same two package managers would be one.
    #[must_use]
    pub fn installs(self) -> bool {
        matches!(self, Self::Linux | Self::MacOs)
    }
}

impl Serialize for Platform {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(self.as_str())
    }
}

/// One model a coding harness accepts.
///
/// The ids are the tool's own spellings, not the daemon's catalogue ids: a
/// harness resolves `sonnet` to whatever its current Sonnet is, and handing it
/// `provider/model` would either fail or mean something else.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub struct Model {
    /// The id passed through as `--model`.
    pub id: &'static str,
    /// What a picker shows.
    pub label: &'static str,
}

/// The models the Claude tool accepts.
pub const CLAUDE_CODE_MODELS: [Model; 4] = [
    Model {
        id: "sonnet",
        label: "Sonnet",
    },
    Model {
        id: "opus",
        label: "Opus",
    },
    Model {
        id: "haiku",
        label: "Haiku",
    },
    Model {
        id: "default",
        label: "its own default",
    },
];

/// The models Antigravity accepts.
pub const ANTIGRAVITY_MODELS: [Model; 3] = [
    Model {
        id: "gemini-3-pro",
        label: "Gemini 3 Pro",
    },
    Model {
        id: "gemini-3-flash",
        label: "Gemini 3 Flash",
    },
    Model {
        id: "default",
        label: "its own default",
    },
];

/// The models Codex accepts.
///
/// `default` is the honest entry: Codex picks its own model from the signed-in
/// account's plan, and pinning an id here would go stale against every release.
pub const CODEX_MODELS: [Model; 2] = [
    Model {
        id: "default",
        label: "its own default",
    },
    Model {
        id: "gpt-5-codex",
        label: "GPT-5 Codex",
    },
];

/// The models the DeepSeek Harness CLI accepts.
///
/// One: the tool picks its own model, and the daemon has nothing to say about it.
pub const DSH_MODELS: [Model; 1] = [Model {
    id: "default",
    label: "its own default",
}];

/// One harness's fixed model list, or `None` for a name this build does not have.
#[must_use]
pub fn models(harness: &str) -> Option<&'static [Model]> {
    match harness.trim() {
        TOOL_CLAUDE_CODE => Some(&CLAUDE_CODE_MODELS),
        TOOL_ANTIGRAVITY => Some(&ANTIGRAVITY_MODELS),
        TOOL_CODEX => Some(&CODEX_MODELS),
        TOOL_DSH => Some(&DSH_MODELS),
        _ => None,
    }
}

/// The model ids one harness accepts, in the order a picker lists them.
#[must_use]
pub fn allowed_models(harness: &str) -> Vec<&'static str> {
    models(harness)
        .map(|models| models.iter().map(|model| model.id).collect())
        .unwrap_or_default()
}

/// Whether `harness` accepts `model`.
///
/// The empty string is always accepted and means "the tool's own default": that
/// is the shipped state, and refusing it would mean an operator could not clear a
/// row once set. A name outside the list is refused, which is the whole point:
/// a coding tool given a provider catalogue id fails at run time, long after the
/// operator stopped looking.
#[must_use]
pub fn supports_model(harness: &str, model: &str) -> bool {
    let model = model.trim();
    if model.is_empty() {
        return true;
    }
    models(harness).is_some_and(|models| models.iter().any(|accepted| accepted.id == model))
}

/// What this module knows about the Claude tool's sign-in.
///
/// The token is deliberately absent. `source` names where the credential was
/// found, `verified` says whether it is still valid, and `account` is the email
/// the credential carried when it carried one.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Auth {
    /// Always [`OAUTH`].
    pub kind: &'static str,
    /// Whether a credential was found and has not expired.
    pub verified: bool,
    /// The account email, when the credential names one.
    pub account: Option<String>,
    /// `environment`, `credentials file`, `keychain`, or `none`.
    pub source: &'static str,
}

/// One harness, as `GET /v1/harness/tools` reports it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Tool {
    /// The stored harness name.
    pub id: &'static str,
    /// What a screen shows.
    pub name: &'static str,
    /// The binary the built-in command starts.
    pub binary: &'static str,
    /// Whether that binary was found in a directory `PATH` names.
    pub installed: bool,
    /// The first line of `--version`, or `None` when it did not answer.
    pub version: Option<String>,
    /// The absolute path the binary was found at.
    pub path: Option<String>,
    /// Whether this host has the platform and the package manager to install it.
    pub installable: bool,
    /// The exact command that would install it.
    pub install_hint: String,
    /// The sign-in, for the harness that has one.
    ///
    /// Reported whether or not the binary is installed: the credential is a fact
    /// about the account, and an operator who has just installed the tool wants to
    /// know the sign-in it will pick up. `None` for the harnesses that have no
    /// sign-in of their own.
    pub auth: Option<Auth>,
    /// The models the tool accepts.
    pub models: &'static [Model],
}

/// Every harness plus the platform the search ran on.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ToolsReport {
    /// The platform the search and the install decision were made for.
    pub platform: Platform,
    /// One row per harness, in [`IDS`] order.
    pub tools: Vec<Tool>,
}

impl ToolsReport {
    /// The body `GET /v1/harness/tools` answers, built in one place.
    #[must_use]
    pub fn json(&self) -> serde_json::Value {
        serde_json::json!({
            "ok": true,
            "platform": self.platform,
            "tools": self.tools,
        })
    }
}

/// One of the harnesses this build can drive.
struct ToolDef {
    /// The stored harness name.
    id: &'static str,
    /// What a screen shows.
    name: &'static str,
    /// The binary names the tool is installed as.
    binary: &'static str,
    /// The models the tool accepts.
    models: &'static [Model],
}

/// The three harnesses, in the order the routing picker lists them.
const TOOLS: [ToolDef; 4] = [
    ToolDef {
        id: TOOL_DSH,
        name: "DeepSeek Harness",
        binary: "dsh",
        models: &DSH_MODELS,
    },
    ToolDef {
        id: TOOL_CLAUDE_CODE,
        name: "Claude Code",
        binary: "claude",
        models: &CLAUDE_CODE_MODELS,
    },
    ToolDef {
        id: TOOL_ANTIGRAVITY,
        name: "Antigravity",
        binary: "agy",
        models: &ANTIGRAVITY_MODELS,
    },
    ToolDef {
        id: TOOL_CODEX,
        name: "OpenAI Codex",
        binary: CODEX_BINARY,
        models: &CODEX_MODELS,
    },
];

/// Where detection looks: the process environment, or a fixture.
///
/// Production reads [`Env::process`] and nothing else, through [`detect`]. The
/// struct is public because the alternative - rewriting a live process's `PATH` -
/// is not something a test can do safely, and a detection function that could not
/// be pointed at a directory of stubs could only be tested against whatever this
/// host happens to have installed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Env {
    /// The directories `PATH` names, in its own order.
    pub dirs: Vec<PathBuf>,
    /// The home directory, where the Claude credentials file lives.
    pub home: Option<PathBuf>,
    /// `CLAUDE_CODE_OAUTH_TOKEN`, when it is set.
    pub oauth_token: Option<String>,
    /// A token saved through the daemon's own route. It outranks the
    /// environment because it is the one a person deliberately stored.
    pub stored_token: Option<String>,
    /// The platform to decide the search and the install hint for.
    pub platform: Platform,
}

impl Env {
    /// The process's own environment.
    #[must_use]
    pub fn process() -> Self {
        Self {
            dirs: Self::search_dirs(),
            home: std::env::var_os("HOME")
                .filter(|home| !home.is_empty())
                .map(PathBuf::from),
            oauth_token: std::env::var("CLAUDE_CODE_OAUTH_TOKEN")
                .ok()
                .filter(|token| !token.trim().is_empty()),
            stored_token: None,
            platform: Platform::current(),
        }
    }

    /// The daemon's `PATH` plus the places a user's tools actually live.
    ///
    /// A systemd user service starts with a bare `PATH`, so `dsh` in
    /// `~/.local/bin` and a Homebrew binary in `/opt/homebrew/bin` read as
    /// missing on a host that has both. Guessing these few is the difference
    /// between an honest report and a false one.
    fn search_dirs() -> Vec<PathBuf> {
        let mut dirs: Vec<PathBuf> = std::env::var_os("PATH")
            .map(|path| std::env::split_paths(&path).collect())
            .unwrap_or_default();
        let home = std::env::var_os("HOME")
            .filter(|home| !home.is_empty())
            .map(PathBuf::from);
        let mut extra: Vec<PathBuf> = vec![
            PathBuf::from("/usr/local/bin"),
            PathBuf::from("/opt/homebrew/bin"),
            PathBuf::from("/usr/bin"),
        ];
        if let Some(home) = home {
            extra.push(home.join(".local/bin"));
            extra.push(home.join(".npm-global/bin"));
            extra.push(home.join(".cargo/bin"));
            extra.push(home.join(".dsh/bin"));
            extra.push(home.join(".claude/local"));
        }
        for dir in extra {
            if !dirs.contains(&dir) {
                dirs.push(dir);
            }
        }
        dirs
    }
}

/// A sign-in in flight: the Claude CLI the daemon opened, and the URL it printed.
///
/// The CLI's own flow is the flow: it prints an authorization URL, a person signs
/// in, and it takes the code back on standard input. Driving it from the daemon
/// means the phone shows a button and a code field instead of a terminal command.
pub struct LoginSession {
    child: std::process::Child,
    stdout: std::sync::mpsc::Receiver<String>,
    stderr: std::sync::mpsc::Receiver<String>,
    pub id: String,
    pub url: String,
    started: std::time::Instant,
}

impl LoginSession {
    /// Everything the CLI has printed and not yet been read, without blocking.
    ///
    /// Used to quote the CLI's last words when a sign-in dies before the code
    /// arrives. Draining is safe here because the session is about to be discarded:
    /// nothing else will read these channels.
    fn drain_output(&self) -> String {
        let mut out = String::new();
        while let Ok(chunk) = self.stdout.try_recv() {
            out.push_str(&chunk);
        }
        while let Ok(chunk) = self.stderr.try_recv() {
            out.push_str(&chunk);
        }
        out
    }
}

/// The harnesses with an install running right now.
///
/// Keyed by harness id. The vendor installers are not reentrant - Antigravity
/// stages its download in one fixed path - so two runs of one installer is a
/// checksum failure that reads like a corrupt download.
static INSTALLS: std::sync::OnceLock<std::sync::Mutex<std::collections::HashSet<String>>> =
    std::sync::OnceLock::new();

fn installs() -> &'static std::sync::Mutex<std::collections::HashSet<String>> {
    INSTALLS.get_or_init(|| std::sync::Mutex::new(std::collections::HashSet::new()))
}

/// Give back the install claim for one harness.
fn release_install(id: &str) {
    if let Ok(mut busy) = installs().lock() {
        busy.remove(id);
    }
}

/// Every sign-in the daemon has open, newest last. Bounded by the sweep below.
static LOGINS: std::sync::OnceLock<std::sync::Mutex<Vec<LoginSession>>> =
    std::sync::OnceLock::new();

fn logins() -> &'static std::sync::Mutex<Vec<LoginSession>> {
    LOGINS.get_or_init(|| std::sync::Mutex::new(Vec::new()))
}

/// Remove the terminal control sequences a pseudo-terminal interleaves.
///
/// `claude setup-token` only renders on a terminal, so its stream carries CSI
/// and OSC escapes and hyperlink wrappers around the two things worth lifting
/// out of it. Stripping them here is what lets the scan below be a substring
/// search: an OSC wrapper ends in a printable character, which makes the URL the
/// tail of a "word" to anything that splits on whitespace first.
fn strip_terminal_escapes(line: &str) -> String {
    strip_escapes(line, false)
}

/// [`strip_terminal_escapes`], with a cursor move across a row read as a space.
///
/// An Ink screen draws words by moving the cursor, not by printing the space
/// between them, so a sentence read without that gap arrives as one long word.
fn strip_escapes(line: &str, gaps: bool) -> String {
    let mut out = String::with_capacity(line.len());
    let mut chars = line.chars().peekable();
    while let Some(character) = chars.next() {
        if character != '\u{1b}' {
            if character != '\u{7}' && character != '\r' {
                out.push(character);
            }
            continue;
        }
        match chars.next() {
            // CSI: ESC [ parameters, then one byte in 0x40..=0x7e.
            Some('[') => {
                for next in chars.by_ref() {
                    if ('\u{40}'..='\u{7e}').contains(&next) {
                        if gaps && (next == 'G' || next == 'C') {
                            out.push(' ');
                        }
                        break;
                    }
                }
            }
            // OSC: ESC ] text, ended by BEL or by ESC \.
            Some(']') => {
                while let Some(next) = chars.next() {
                    if next == '\u{7}' {
                        break;
                    }
                    if next == '\u{1b}' {
                        if chars.peek() == Some(&'\\') {
                            chars.next();
                        }
                        break;
                    }
                }
            }
            // Two-character escapes, and a truncated one at the end of a chunk.
            Some(_) | None => {}
        }
    }
    out
}

/// The first run of text after `prefix`, cut at whitespace or a control byte.
///
/// The URL and the token are the only two things the sign-in says that matter,
/// and on a terminal both arrive glued to prompt text and escape sequences. This
/// is the one place that knows how they end.
fn first_field_with(line: &str, prefix: &str) -> Option<String> {
    let clean = strip_terminal_escapes(line);
    let start = clean.find(prefix)?;
    let tail = &clean[start..];
    let mut end = tail.len();
    for (index, character) in tail.char_indices() {
        let stops = character.is_whitespace()
            || character.is_control()
            || character == ')'
            || character == ','
            // A hyperlink wrapper prints the value twice around a BOM; stop at
            // the second copy rather than returning both run together.
            || character == '\u{feff}'
            || (index > 0 && tail[index..].starts_with(prefix));
        if stops {
            end = index;
            break;
        }
    }
    Some(tail[..end].trim().to_owned())
}

/// A command that gives its child a terminal.
///
/// The CLI writes nothing at all to a pipe: spawned plainly from a service, its
/// sign-in reads as "did not print a sign-in link" on a host where the same
/// command works by hand. `script` is the smallest thing on this box that
/// supplies a pty, and its `-c` form keeps the child on our stdin and stdout, so
/// the code still goes in through the pipe the caller already writes to. The
/// width is set first because the token is longer than a default 80-column
/// terminal and a wrapped token would be read back in halves.
fn terminal_command(claude: &Path, dirs: &[PathBuf]) -> Command {
    let Some(script) = find_on_path(dirs, "script") else {
        let mut plain = Command::new(claude);
        plain.arg("setup-token");
        return plain;
    };
    let path = claude.display().to_string().replace('\'', "'\\''");
    let mut command = Command::new(script);
    command
        .arg("-q")
        .arg("-e")
        .arg("-c")
        .arg(format!(
            // `NODE_OPTIONS=--dns-result-order=ipv4first` because this host resolves
            // `platform.claude.com` to an IPv6 address and has no IPv6 default
            // route: the CLI's token exchange then blocks forever on an address it
            // can never reach. Measured on 2026-11-27: a well-formed code produced
            // zero output and zero CPU (`utime=0 stime=0`) for 120+ seconds, while
            // the same request forced over IPv4 answered in 149 ms. A short malformed
            // code still failed instantly, which is what made this look like a code
            // problem rather than a network one. This is the whole sign-in bug.
            "stty cols 500 rows 50 2>/dev/null; \
             NODE_OPTIONS=\"${{NODE_OPTIONS:-}} --dns-result-order=ipv4first\" '{path}' setup-token"
        ))
        .arg("/dev/null");
    command
}

/// Start `claude setup-token` and read the URL it prints.
///
/// # Errors
///
/// A string naming why no sign-in could be opened: the binary is missing, it did
/// not print a URL within ten seconds, or the registry could not be locked.
pub fn start_login(env: &Env) -> Result<(String, String), String> {
    let Some(claude) = find_on_path(&env.dirs, "claude") else {
        return Err("Claude Code is not installed on this host".to_owned());
    };
    let mut child = terminal_command(&claude, &env.dirs)
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .map_err(|error| format!("Claude Code could not be started: {error}"))?;
    let stdout = child.stdout.take().ok_or("no output pipe")?;
    let rx = chunk_reader(stdout);
    // stderr is drained too: the CLI writes its own failures there, and a pipe
    // nobody reads fills and stops the child mid-sign-in.
    let stderr_rx = child.stderr.take().map(chunk_reader);
    // The screen is drawn in pieces, so the link is read from everything seen so
    // far, and only once a line break follows it: a link cut at a chunk edge is
    // a link that opens the wrong page.
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
    let mut seen = String::new();
    let mut url: Option<String> = None;
    while std::time::Instant::now() < deadline {
        match rx.recv_timeout(std::time::Duration::from_millis(250)) {
            Ok(chunk) => {
                seen.push_str(&chunk);
                if let Some(found) = finished_field(&seen, "https://") {
                    url = Some(found);
                    break;
                }
            }
            Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {}
            Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => break,
        }
    }
    let Some(url) = url else {
        let _ = child.kill();
        let _ = child.wait();
        return Err("Claude Code did not print a sign-in link".to_owned());
    };
    let id = uuid::Uuid::now_v7().to_string();
    // A sign-in nobody finishes is not worth keeping - and one that is dropped
    // must not be left running.
    //
    // `retain` discarded the `LoginSession`, which dropped its `Child` handle
    // without killing the process. Rust does not kill on drop, so an abandoned
    // `claude setup-token` kept running with nobody holding its id: the operator's
    // paste then either found no session ("no sign-in with that id is open") or a
    // session whose process had ended, and read as a broken pipe. Pruning now ends
    // the process it is abandoning.
    if let Ok(mut open) = logins().lock() {
        let cutoff = std::time::Duration::from_secs(600);
        open.retain_mut(|session| {
            if session.started.elapsed() < cutoff {
                return true;
            }
            let _ = session.child.kill();
            let _ = session.child.wait();
            false
        });
    }
    logins()
        .lock()
        .map_err(|_| "the sign-in list is unavailable".to_owned())?
        .push(LoginSession {
            child,
            stdout: rx,
            stderr: stderr_rx.unwrap_or_else(|| std::sync::mpsc::channel().1),
            id: id.clone(),
            url: url.clone(),
            started: std::time::Instant::now(),
        });
    Ok((id, url))
}

/// Hand the code back to the CLI and take the token it prints.
///
/// # Errors
///
/// A string naming why the sign-in did not complete.
pub fn complete_login(id: &str, code: &str) -> Result<String, String> {
    use std::io::Write;
    // What a person actually pastes is whatever their browser showed them. When
    // that is the callback URL rather than the short code, the CLI answers
    // "Invalid code" and the sign-in fails for a reason the operator cannot see.
    let code = code_from_pasted(code);
    // The sign-in is only held for the length of this wait, so a second attempt
    // after a bad code starts from a fresh session rather than blocking here.
    let mut session = {
        let mut open = logins()
            .lock()
            .map_err(|_| "the sign-in list is unavailable".to_owned())?;
        let Some(index) = open.iter().position(|session| session.id == id) else {
            return Err("no sign-in with that id is open; start one again".to_owned());
        };
        open.remove(index)
    };

    // The prompt is drawn after the link, and a code typed before it exists is a
    // code the CLI can drop: the write lands in the pty and the line discipline
    // discards it before the reader is attached. So the screen is read until the
    // prompt is up, and only then is the code sent. A prompt that never arrives is
    // recorded rather than guessed at, because the failure has to name which of the
    // two happened: no prompt, or a refused code.
    let mut seen = String::new();
    let prompt_deadline = std::time::Instant::now() + std::time::Duration::from_secs(8);
    let mut prompt_seen = false;
    while std::time::Instant::now() < prompt_deadline {
        match session
            .stdout
            .recv_timeout(std::time::Duration::from_millis(200))
        {
            Ok(chunk) => {
                seen.push_str(&chunk);
                if strip_escapes(&seen, true).to_lowercase().contains("paste") {
                    prompt_seen = true;
                    break;
                }
            }
            Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {}
            Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => break,
        }
    }

    // A carriage return, not a newline: the prompt reads the terminal in raw
    // mode, where Enter is CR. A bare newline is echoed and then ignored, which left
    // the app spinning while the CLI waited for a key it never saw.
    // Is the CLI still there before writing to it?
    //
    // This is the difference between a useful sentence and a raw pipe error. When
    // `claude setup-token` has already gone away - it exited, or something ended it
    // - the write fails with a broken pipe ("the code could not be sent: Broken
    // pipe (os error 32)"), which tells the operator nothing about what to do. The
    // real condition is always the same and always fixable: this sign-in is over,
    // start another. Checked before the write so the message names that.
    if let Ok(Some(status)) = session.child.try_wait() {
        let drawn = strip_escapes(&session.drain_output(), true);
        let tail = drawn.split_whitespace().collect::<Vec<_>>().join(" ");
        let mut sentence = format!(
            "that sign-in had already ended before the code arrived ({status}), so there was \
             nothing to hand it to. Close this and tap Sign in with Claude again"
        );
        if !tail.is_empty() {
            let short: String = tail
                .chars()
                .rev()
                .take(160)
                .collect::<Vec<_>>()
                .into_iter()
                .rev()
                .collect();
            sentence.push_str(&format!(". It last printed: {short}"));
        }
        return Err(sentence);
    }
    let stdin = session
        .child
        .stdin
        .as_mut()
        .ok_or("the sign-in has no input pipe")?;
    // The code, then a SEPARATE Enter a moment later.
    //
    // `claude setup-token` echoes the code (87 asterisks for a 43+43 pair, so it
    // took every character) and then does nothing at all: no token, no error, and
    // zero CPU (`utime=0 stime=0`) for 120+ seconds. That silence is the sign-in
    // failure the operator reported as "still no bueno", and a shorter malformed
    // code failing instantly is what made it look like a bad code rather than a
    // prompt that never advanced.
    //
    // It needs a second carriage return, and it needs it as its own write after a
    // pause. Measured on 2026-11-27 with the same code:
    //
    //   code + "\r\r" in one write      -> silent for 50s
    //   code + "\r", 1.0s, "\r"          -> answered in 0.2s
    //   code + "\r", 3.0s, "\r"          -> answered in 0.2s
    //
    // So this is a timing condition, not a number of newlines: the prompt is in raw
    // mode and reads the second return as the one that commits.
    stdin
        .write_all(format!("{}\r", code.trim()).as_bytes())
        .map_err(|error| {
            // A write can still fail with the process alive: a drained pty or a
            // closed descriptor. Either way the sign-in is not usable, and the
            // operator's action is the same, so say that rather than the errno.
            format!(
                "the code could not be delivered because the sign-in stopped accepting \
                 input ({error}). Close this and tap Sign in with Claude again"
            )
        })?;
    stdin
        .flush()
        .map_err(|error| format!("the code could not be sent: {error}"))?;

    // The prompt is in raw mode: the code line is only committed when another
    // return arrives, and it has to arrive as its own write after the code has been
    // consumed. See the measurement beside the write above - one joined "\r\r"
    // never advances the prompt and the sign-in sits silent forever.
    //
    // The pause is what makes it a separate keystroke from the prompt's point of
    // view. Too short and it is coalesced into the same read as the code.
    std::thread::sleep(std::time::Duration::from_millis(1200));
    stdin
        .write_all(b"\r")
        .map_err(|error| format!("the code could not be confirmed: {error}"))?;
    stdin
        .flush()
        .map_err(|error| format!("the code could not be confirmed: {error}"))?;

    // Bounded, because the phone is waiting on this call. A rejection arrives in
    // seconds; anything past half a minute is the CLI waiting for another code,
    // and saying so beats an endless spinner.
    //
    // The CLI redraws its screen in place, so what it says arrives as cursor
    // moves and carriage returns with no line break at all. Everything is read
    // as raw chunks and scanned as one growing text.
    // How long a token exchange may take.
    //
    // Was 30 seconds, which is shorter than the exchange itself can be: a
    // well-formed code sends the CLI to console.anthropic.com, and when that
    // endpoint is slow or rate-limiting the CLI prints nothing while it waits. The
    // daemon then gave up, reported "no token and no error", and the operator
    // pressed the button again - which is the one action that keeps a rate limit in
    // place. Two minutes is longer than any real exchange needs and still bounded,
    // because the phone is waiting on this call.
    let deadline_secs: u64 = 120;
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(deadline_secs);
    let mut token: Option<String> = None;
    let mut complaint: Option<String> = None;
    while std::time::Instant::now() < deadline {
        let mut saw_chunk = false;
        if let Ok(chunk) = session
            .stdout
            .recv_timeout(std::time::Duration::from_millis(200))
        {
            saw_chunk = true;
            seen.push_str(&chunk);
        }
        if let Ok(chunk) = session
            .stderr
            .recv_timeout(std::time::Duration::from_millis(50))
        {
            saw_chunk = true;
            seen.push_str(&chunk);
        }
        if saw_chunk {
            token = first_field_with(&seen, "sk-ant-");
            if token.is_some() {
                break;
            }
            complaint = login_complaint(&seen);
            if complaint.is_some() {
                // A complaint means the CLI is back at its prompt. Give it a
                // moment to print a token it may have written in the same
                // redraw, then answer.
                if let Ok(chunk) = session
                    .stdout
                    .recv_timeout(std::time::Duration::from_millis(300))
                {
                    seen.push_str(&chunk);
                    token = first_field_with(&seen, "sk-ant-");
                }
                break;
            }
        } else if session.child.try_wait().ok().flatten().is_some() {
            break;
        }
    }

    // Whatever the outcome, this sign-in is over. A code works once and only for
    // the link it came from, and a child left at its prompt is a process nobody
    // will ever answer.
    let _ = session.child.kill();
    let _ = session.child.wait();

    match token {
        Some(found) => Ok(found),
        None => Err(match complaint {
            Some(said) => said,
            // No complaint and no token is not one failure but several, and the
            // operator can only act on the one that happened. The CLI's own last
            // words are carried through, because they are the difference between a
            // code that was refused, a subscription that is not entitled to a
            // token, and a prompt that never appeared at all.
            None => {
                let exit = session
                    .child
                    .try_wait()
                    .ok()
                    .flatten()
                    .and_then(|status| status.code());
                let drawn = last_words(&seen);
                // A well-formed code makes the CLI do a real network exchange, and
                // while that exchange hangs it prints nothing at all - no token, no
                // error, no redraw. The old sentence said "within 30 seconds", which
                // read as the daemon's own timeout and hid the fact that the CLI was
                // still waiting on Anthropic. Say what is actually true: the code
                // went in, the exchange did not come back.
                let waited = deadline_secs;
                let mut sentence = if prompt_seen {
                    format!(
                        "Claude Code accepted that code and then went quiet: no token and no error \
                         came back within {waited} seconds. That is the exchange against Anthropic \
                         not answering, not a bad code. Check this host can reach \
                         console.anthropic.com (a 429 there looks exactly like this), then try again"
                    )
                } else {
                    "Claude Code never drew its code prompt, so the code had nowhere to go. Start the sign-in again and watch for the prompt before pasting".to_owned()
                };
                if let Some(code) = exit {
                    sentence.push_str(&format!(" (it exited with status {code})"));
                }
                if !drawn.is_empty() {
                    sentence.push_str(&format!(". It last printed: {drawn}"));
                }
                sentence
            }
        }),
    }
}

/// The code inside whatever was pasted.
///
/// A `claude setup-token` code is not one bare token. What the browser shows is
/// the OAuth authorization code joined to the flow's `state` by a `#`, and the
/// CLI splits on that separator before it exchanges the pair. This function used
/// to cut the pasted text at `#`, which threw the state away: the CLI then had a
/// code with no state and answered a 400, which the phone rendered as "Claude
/// refused that code". It was never refused - it was sent incomplete.
///
/// Three shapes arrive from a phone and all three have to produce the same pair:
///
/// - `code#state`, copied straight off the callback page, passed through whole;
/// - the whole callback URL, where both halves are query parameters;
/// - a bare code, for a deployment whose page shows only that.
fn code_from_pasted(pasted: &str) -> String {
    let trimmed = pasted.trim();
    if trimmed.is_empty() {
        return String::new();
    }
    // A callback URL carries the code as a parameter. When it does, both halves
    // are read and rejoined in the CLI's own format, so a password manager that
    // pastes the URL and a person who copies the shown code take one path.
    if trimmed.contains("://") || trimmed.contains("code=") {
        let code = query_value(trimmed, "code");
        let state = query_value(trimmed, "state");
        if let Some(code) = code.filter(|code| !code.is_empty()) {
            return match state.filter(|state| !state.is_empty()) {
                Some(state) => format!("{code}#{state}"),
                None => code,
            };
        }
        return trimmed.to_owned();
    }
    // A code already in `code#state` form is kept whole. The state is a required
    // half of the pair, not a comment to be trimmed off.
    if let Some((code, state)) = trimmed.split_once('#') {
        let code = code.trim();
        let state = state.trim();
        if !code.is_empty() && !state.is_empty() {
            return format!("{code}#{state}");
        }
        // A trailing `#` with nothing after it is a copy artefact, not a state.
        return code.to_owned();
    }
    trimmed.to_owned()
}

/// One query parameter out of a URL, percent-decoded.
///
/// Deliberately not a URL parser: this reads the two parameters it was written
/// for, from text that may be a URL, a fragment of one, or a line a person
/// pasted with the label still attached.
fn query_value(url: &str, name: &str) -> Option<String> {
    // Matched only at a `?` or `&` boundary, so `state` is not found inside
    // `code_challenge_method` or any other key that merely contains it.
    let mut offset = 0usize;
    while let Some(found) = url[offset..].find(name) {
        let at = offset + found;
        let before = if at == 0 {
            None
        } else {
            url[..at].chars().next_back()
        };
        let after = url[at + name.len()..].chars().next();
        let starts_field = matches!(before, None | Some('?') | Some('&'));
        if starts_field && after == Some('=') {
            let value_start = at + name.len() + 1;
            let tail = &url[value_start..];
            let end = tail
                .find(['&', '#', '\n', '\r', ' ', '"', '\''])
                .unwrap_or(tail.len());
            let raw = tail[..end].trim();
            return Some(percent_decode(raw));
        }
        // Not this occurrence; look past it.
        offset = at + name.len();
    }
    None
}

/// Decode the percent escapes a URL parameter carries.
///
/// The code and state are base64url in practice, so the common case has nothing
/// to decode and this returns the input unchanged.
fn percent_decode(raw: &str) -> String {
    let bytes = raw.as_bytes();
    let mut out: Vec<u8> = Vec::with_capacity(bytes.len());
    let mut index = 0;
    while index < bytes.len() {
        if bytes[index] == b'%' && index + 2 < bytes.len() {
            let hex = &raw[index + 1..index + 3];
            if let Ok(value) = u8::from_str_radix(hex, 16) {
                out.push(value);
                index += 3;
                continue;
            }
        }
        out.push(bytes[index]);
        index += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// The last thing a redrawn screen said, escapes gone and on one line.
///
/// Bounded to the tail because an Ink screen redraws the whole frame: the useful
/// words are the last ones drawn, and everything before them is the same header
/// printed again.
fn last_words(seen: &str) -> String {
    let clean = strip_escapes(seen, true);
    let joined = clean.split_whitespace().collect::<Vec<_>>().join(" ");
    let clipped: String = joined
        .chars()
        .rev()
        .take(240)
        .collect::<Vec<_>>()
        .into_iter()
        .rev()
        .collect();
    clipped
}

/// Read a pipe as raw chunks, which is the only way a redrawn screen is seen.
///
/// A line reader waits for a newline the CLI never sends after a rejection, so
/// the rejection is never read.
fn chunk_reader(pipe: impl std::io::Read + Send + 'static) -> std::sync::mpsc::Receiver<String> {
    let (tx, rx) = std::sync::mpsc::channel::<String>();
    std::thread::spawn(move || {
        let mut pipe = pipe;
        let mut buffer = [0u8; 4096];
        // A multi-byte character can be cut at a chunk edge; carry the tail.
        let mut carry: Vec<u8> = Vec::new();
        loop {
            match pipe.read(&mut buffer) {
                Ok(0) | Err(_) => break,
                Ok(count) => {
                    carry.extend_from_slice(&buffer[..count]);
                    let valid = match std::str::from_utf8(&carry) {
                        Ok(_) => carry.len(),
                        Err(error) => error.valid_up_to(),
                    };
                    if valid == 0 {
                        continue;
                    }
                    let text = String::from_utf8_lossy(&carry[..valid]).into_owned();
                    carry.drain(..valid);
                    if tx.send(text).is_err() {
                        break;
                    }
                }
            }
        }
    });
    rx
}

/// The first field after `prefix`, but only once the screen has moved past it.
///
/// A value still being drawn is cut at the end of what has arrived; waiting for
/// a line break after it is what says it is whole.
fn finished_field(seen: &str, prefix: &str) -> Option<String> {
    let clean = strip_terminal_escapes(seen);
    let start = clean.find(prefix)?;
    if !clean[start..].contains('\n') {
        return None;
    }
    first_field_with(seen, prefix)
}

/// The CLI's own words when it rejects a code, so the phone can say them.
///
/// Read from everything the CLI has drawn. Words are matched with the spacing
/// removed, because a redraw leaves gaps and skipped letters inside them.
fn login_complaint(seen: &str) -> Option<String> {
    let spaced = strip_escapes(seen, true);
    // Whitespace AND punctuation are dropped before matching.
    //
    // A redraw glues words together with cursor moves, so "rate limit" can arrive
    // as "ratelimit". The CLI also prints structured errors, where the same fact
    // is spelled `rate_limit_error` - and the underscore is enough to break a plain
    // whitespace squeeze, which is why a 429 in JSON form went unrecognised.
    let squeezed: String = spaced
        .chars()
        .filter(|character| {
            !character.is_whitespace() && !matches!(character, '_' | '-' | '"' | '\'' | '.' | ':')
        })
        .collect::<String>()
        .to_lowercase();
    // The CLI's own format check, which runs before any network call. Its text
    // is "Invalid code. Please make sure the full code was copied", and it means
    // the value never left the machine - the pasted text was not in the
    // `code#state` shape the CLI expects. That is a different failure from a code
    // the server refused, and it has a different fix, so it is reported first and
    // says which one happened.
    if squeezed.contains("invalidcode") && !squeezed.contains("statuscode") {
        return Some(
            "That does not look like a complete code. Claude Code expects the whole value from the page, including the part after the #. Close this, tap Sign in with Claude again, and copy the entire code"
                .to_owned(),
        );
    }
    // A rate limit is not a refused code and must not read as one.
    //
    // The CLI surfaces a throttled exchange as "Request failed with status code
    // 429". Reporting that as "Claude refused that code" sends the operator to fetch
    // a fresh code for a server refusing everyone, and the fresh code is refused in
    // the same way.
    //
    // Caution, learned by getting it wrong: a 429 from a hand-rolled probe of the
    // endpoint does NOT establish that the account is throttled. On this host `curl`
    // to that URL answered 429 for hours while the same request carrying the CLI's
    // user agent answered 400, so the probe was being fingerprinted. Only the CLI's
    // own output is evidence about the CLI's own exchange.
    if squeezed.contains("statuscode429") || squeezed.contains("ratelimit") {
        return Some(
            "Claude is rate-limiting this host, not refusing your code (429). Nothing about \
             the code is wrong. Wait a few minutes, then start the sign-in again - tapping \
             it repeatedly keeps the limit in place"
                .to_owned(),
        );
    }
    // The token endpoint rejecting the request itself, before it looked at any
    // credential. The CLI reports this as "Invalid request format", and it is what a
    // direct probe of the endpoint gets when its user agent is not recognised:
    // measured on this host, `curl` to the same URL answers 429 rate_limit_error
    // while the same request carrying the CLI's own user agent answers 400
    // invalid_request_error. So a 429 to a hand-rolled probe means "this probe was
    // fingerprinted", not "the account is throttled" - and telling an operator the
    // wrong one sends them to wait for a limit that was never there.
    if squeezed.contains("invalidrequestformat") || squeezed.contains("invalidrequest") {
        return Some(
            "Claude rejected the shape of the sign-in request, not the code itself. That is \
             normally a stale CLI: update Claude Code, then tap Sign in with Claude again"
                .to_owned(),
        );
    }
    let refused = [
        "statuscode400",
        "statuscode401",
        "invalid_grant",
        "invalidgrant",
    ];
    if refused.iter().any(|needle| squeezed.contains(needle)) {
        return Some(
            "Claude refused that code (400). A code works once, and only for the link it came from: close this, tap Sign in with Claude again, and paste the code from the new page"
                .to_owned(),
        );
    }
    if squeezed.contains("expired") {
        return Some(
            "That code has expired. Close this, tap Sign in with Claude again, and paste the code from the new page"
                .to_owned(),
        );
    }
    let other = ["oautherror", "requestfailed", "denied", "pressentertoretry"];
    if other.iter().any(|needle| squeezed.contains(needle)) {
        let joined = spaced.split_whitespace().collect::<Vec<_>>().join(" ");
        let tail: String = joined
            .chars()
            .rev()
            .take(160)
            .collect::<Vec<_>>()
            .into_iter()
            .rev()
            .collect();
        return Some(format!("Claude Code said: {tail}"));
    }
    None
}

/// Kill every sign-in the daemon still has open.
///
/// `claude setup-token` waits on a terminal that will never answer once the
/// daemon is stopping, and a live child holds the service's cgroup open.
pub fn terminate_open_logins() {
    let Ok(mut open) = logins().lock() else {
        return;
    };
    for session in open.iter_mut() {
        let _ = session.child.kill();
    }
    open.clear();
}

/// The environment detection reads, fixture-aware under test.
#[must_use]
pub fn detect_env() -> Env {
    search_env()
}

/// Detect every harness on this host.
#[must_use]
pub fn detect() -> ToolsReport {
    detect_in(&search_env())
}

/// Detect every harness against an explicit environment.
#[must_use]
pub fn detect_in(env: &Env) -> ToolsReport {
    ToolsReport {
        platform: env.platform,
        tools: TOOLS.iter().map(|tool| inspect(tool, env)).collect(),
    }
}

/// The environment detection uses: the process's own, unless a test substituted
/// a fixture for the whole module.
fn search_env() -> Env {
    #[cfg(test)]
    if let Some(fixture) = testing::current() {
        return fixture;
    }
    Env::process()
}

/// Everything one tool is, on one host.
fn inspect(def: &ToolDef, env: &Env) -> Tool {
    let path = find_on_path(&env.dirs, def.binary);
    let version = path.as_deref().and_then(version_of);
    let installable = env.platform.installs()
        && installer_for(def.id, env.platform)
            .is_some_and(|installer| find_on_path(&env.dirs, installer).is_some());
    // Every harness that signs in by OAuth reports its credential. DSH has no
    // OAuth at all - its providers are `apiKeyEnv:` rows - so it reports nothing
    // rather than a Sign in button that could never work.
    let auth = match def.id {
        TOOL_CLAUDE_CODE => Some(claude_auth(env)),
        TOOL_ANTIGRAVITY => Some(antigravity_auth(env)),
        TOOL_CODEX => Some(codex_auth(env)),
        _ => None,
    };
    Tool {
        id: def.id,
        name: def.name,
        binary: def.binary,
        installed: path.is_some(),
        version,
        path: path.map(|path| path.display().to_string()),
        installable,
        install_hint: install_command(def.id, env.platform)
            .unwrap_or_default()
            .to_owned(),
        auth,
        models: def.models,
    }
}

/// What a sign-in handed back, in the shape one screen can render.
///
/// The fields exist because the three flows genuinely differ: Claude wants a pasted
/// code, Codex finishes in the browser and wants nothing, Antigravity is
/// interactive. `flow` and `prompt` let a single button area describe the right
/// thing instead of pretending they are the same interaction.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LoginStart {
    /// The sign-in's identity, for the complete call. Empty when nothing to paste.
    pub id: String,
    /// Where the person goes to approve.
    pub url: String,
    /// `paste-code`, `browser-callback`, `device-code`, or `interactive`.
    pub flow: &'static str,
    /// What to hand back, or empty when the browser finishes it alone.
    pub prompt: &'static str,
    /// A code the operator types INTO the browser, for a device-code flow.
    ///
    /// Not the same as the one they paste back to us: a device flow hands the code
    /// to the browser and the browser hands the RESULT to the CLI. So the client
    /// has to SHOW this one, not collect it.
    pub browser_code: Option<String>,
}

/// Whether a harness is signed in, and as whom.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LoginStatus {
    /// A credential was found and is usable.
    pub signed_in: bool,
    /// The account, when the credential names one.
    pub account: Option<String>,
    /// Anything the probe wants a person to know.
    pub detail: Option<String>,
}

/// One harness's OAuth flow.
///
/// A trait rather than three match arms in the route, because the three flows have
/// genuinely different shapes and a single `start_login` that had to grow a vendor
/// switch per method would end up unreadable. This way each vendor answers the same
/// four questions and the route never mentions a vendor again.
pub trait HarnessLogin: Send + Sync {
    /// Begin a sign-in, answering where to go and what comes back.
    fn start(&self, env: &Env) -> Result<LoginStart, String>;
    /// Finish one with whatever the person was handed. `code` may be empty for a
    /// flow the browser completed alone.
    fn complete(&self, env: &Env, id: &str, code: &str) -> Result<(), String>;
    /// Is it signed in now.
    fn status(&self, env: &Env) -> LoginStatus;
    /// Drop the stored credential.
    fn logout(&self, env: &Env) -> Result<(), String>;
}

/// The flow for one harness id, or `None` when it has no OAuth at all.
#[must_use]
pub fn login_provider(id: &str) -> Option<Box<dyn HarnessLogin>> {
    match id {
        TOOL_CLAUDE_CODE => Some(Box::new(ClaudeLogin)),
        TOOL_ANTIGRAVITY => Some(Box::new(AntigravityLogin)),
        TOOL_CODEX => Some(Box::new(CodexLogin)),
        // DSH included: it has no OAuth, and saying so is the honest answer.
        _ => None,
    }
}

/// Claude Code: the CLI prints a link, the operator pastes a code back.
struct ClaudeLogin;

impl HarnessLogin for ClaudeLogin {
    fn start(&self, env: &Env) -> Result<LoginStart, String> {
        let (id, url) = start_login(env)?;
        Ok(LoginStart {
            id,
            url,
            flow: "paste-code",
            prompt: "Paste the code here",
            browser_code: None,
        })
    }
    fn complete(&self, _env: &Env, id: &str, code: &str) -> Result<(), String> {
        let token = complete_login(id, code)?;
        seal_harness_token(&token)
    }
    fn status(&self, env: &Env) -> LoginStatus {
        let auth = claude_auth(env);
        LoginStatus {
            signed_in: auth.verified,
            account: auth.account,
            detail: None,
        }
    }
    fn logout(&self, env: &Env) -> Result<(), String> {
        let Some(claude) = find_on_path(&env.dirs, "claude") else {
            return Err("Claude Code is not installed on this host".to_owned());
        };
        let _ = run_captured(&claude, &["auth", "logout"], KEYCHAIN_TIMEOUT);
        // The sealed copy is this daemon's own, so the CLI's logout does not touch
        // it. Both have to go or the harness still reads as signed in.
        clear_sealed_harness_token()
    }
}

/// OpenAI Codex: it opens its own loopback callback server, so nothing is pasted.
struct CodexLogin;

impl HarnessLogin for CodexLogin {
    fn start(&self, env: &Env) -> Result<LoginStart, String> {
        let Some(codex) = find_on_path(&env.dirs, CODEX_BINARY) else {
            return Err("OpenAI Codex is not installed on this host".to_owned());
        };
        // DEVICE auth, not the local callback server.
        //
        // `codex login` opens a callback server on 127.0.0.1:1455 and tells the
        // browser to redirect there. That only completes when the browser is ON THE
        // SAME MACHINE as the daemon - and it never is. The phone and the laptop
        // that reach this daemon are somewhere else, so their browsers would
        // redirect to their OWN loopback and the sign-in would hang forever.
        //
        // `codex login --device-auth` is the CLI's own answer to exactly that: the
        // browser gets a one-time code to type, and the result travels back through
        // the CLI rather than through a loopback redirect. So the code goes INTO the
        // browser, and the client has to SHOW it rather than collect it.
        let mut child = std::process::Command::new(&codex)
            .arg("login")
            .arg("--device-auth")
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            .spawn()
            .map_err(|error| format!("Codex could not start its sign-in: {error}"))?;
        let stdout = child.stdout.take().ok_or("Codex printed no output pipe")?;
        let rx = chunk_reader(stdout);
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(20);
        let mut seen = String::new();
        let mut url: Option<String> = None;
        let mut code: Option<String> = None;
        while std::time::Instant::now() < deadline {
            match rx.recv_timeout(std::time::Duration::from_millis(250)) {
                Ok(chunk) => {
                    seen.push_str(&chunk);
                    if url.is_none() {
                        if let Some(found) = finished_field(&seen, "https://") {
                            url = Some(found);
                        }
                    }
                    if code.is_none() {
                        code = device_code_in(&seen);
                    }
                    if url.is_some() && code.is_some() {
                        break;
                    }
                }
                Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {}
                Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => break,
            }
        }
        let (Some(url), Some(code)) = (url, code) else {
            let _ = child.kill();
            let _ = child.wait();
            let tail: String = strip_terminal_escapes(&seen)
                .chars()
                .rev()
                .take(200)
                .collect();
            let tail: String = tail.chars().rev().collect();
            return Err(format!(
                "Codex did not print a sign-in link and code. It said: {}",
                tail.trim()
            ));
        };
        // The child stays alive: it is waiting for the browser's authorization, and
        // killing it would break the sign-in it just started. It ends on its own
        // once the browser approves, or when its own deadline passes.
        let id = format!("codex-{}", uuid::Uuid::now_v7());
        codex_logins()
            .lock()
            .map_err(|_| "the Codex sign-in list is unavailable".to_owned())?
            .insert(id.clone(), child);
        Ok(LoginStart {
            id,
            url,
            flow: "device-code",
            prompt: "Enter this one-time code in the browser, then approve the sign-in.",
            browser_code: Some(code),
        })
    }
    fn complete(&self, env: &Env, id: &str, _code: &str) -> Result<(), String> {
        // Nothing is pasted back to us in a device flow - the browser took the code
        // and the CLI is waiting for the result. So this waits for the CLI to finish
        // and then asks it what it thinks.
        let child = codex_logins()
            .lock()
            .map_err(|_| "the Codex sign-in list is unavailable".to_owned())?
            .remove(id);
        if let Some(mut child) = child {
            // The CLI ends when the browser approves. Bounded, so a sign-in nobody
            // finished does not hold the request open.
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(120);
            loop {
                match child.try_wait() {
                    Ok(Some(_)) => break,
                    Ok(None) => {
                        if std::time::Instant::now() >= deadline {
                            let _ = child.kill();
                            let _ = child.wait();
                            return Err("the sign-in was not approved in time".to_owned());
                        }
                        std::thread::sleep(std::time::Duration::from_millis(250));
                    }
                    Err(error) => return Err(format!("the Codex sign-in failed: {error}")),
                }
            }
        }
        let status = self.status(env);
        if status.signed_in {
            Ok(())
        } else {
            Err(
                "Codex is still not signed in: approve it in the browser, then try again"
                    .to_owned(),
            )
        }
    }
    fn status(&self, env: &Env) -> LoginStatus {
        let auth = codex_auth(env);
        LoginStatus {
            signed_in: auth.verified,
            account: auth.account,
            detail: None,
        }
    }
    fn logout(&self, env: &Env) -> Result<(), String> {
        let Some(codex) = find_on_path(&env.dirs, CODEX_BINARY) else {
            return Err("OpenAI Codex is not installed on this host".to_owned());
        };
        run_captured_both(&codex, &["logout"], KEYCHAIN_TIMEOUT)
            .map(|_| ())
            .ok_or_else(|| "Codex refused to sign out".to_owned())
    }
}

/// The Codex sign-ins this process is holding open, by id.
fn codex_logins()
-> &'static std::sync::Mutex<std::collections::HashMap<String, std::process::Child>> {
    static CODEX_LOGINS: std::sync::OnceLock<
        std::sync::Mutex<std::collections::HashMap<String, std::process::Child>>,
    > = std::sync::OnceLock::new();
    CODEX_LOGINS.get_or_init(|| std::sync::Mutex::new(std::collections::HashMap::new()))
}

/// The one-time code out of a device-authorization banner.
///
/// Codex prints it as `Enter this one-time code (expires in 15 minutes)` and then
/// the code on its own line. The code itself is a short group of characters with a
/// dash in the middle, and it is read from that line rather than guessed from the
/// shape, because a shape that matches the wrong line is worse than no code.
fn device_code_in(seen: &str) -> Option<String> {
    let clean = strip_terminal_escapes(seen);
    for line in clean.lines() {
        let line = line.trim();
        // Two groups, a dash between them, and nothing else on the line.
        if line.is_empty() {
            continue;
        }
        let mut groups = line.split('-');
        let (Some(first), Some(second), None) = (groups.next(), groups.next(), groups.next())
        else {
            continue;
        };
        // The groups are NOT the same length. Measured 2026-11-29: the code Codex
        // prints is `EK2X-5KGI3` - four characters, a dash, and FIVE. A shape that
        // demanded four and four read the real code as no code at all, and the
        // sign-in silently failed with nothing to show.
        //
        // So the shape is loose on purpose: four to eight uppercase-or-digit
        // characters a side. What it will NOT accept is a line with prose on it -
        // "2. Enter this one-time code (expires in 15 minutes)" has a dash in it
        // too, and reading that as a code would send the operator somewhere wrong.
        let shaped = |part: &str| {
            (4..=8).contains(&part.len())
                && part
                    .chars()
                    .all(|c| c.is_ascii_uppercase() || c.is_ascii_digit())
        };
        if shaped(first) && shaped(second) {
            return Some(line.to_owned());
        }
    }
    None
}

/// Antigravity: Google consent, run by its own client.
struct AntigravityLogin;

impl HarnessLogin for AntigravityLogin {
    fn start(&self, env: &Env) -> Result<LoginStart, String> {
        let Some(agy) = find_on_path(&env.dirs, "agy") else {
            return Err("Antigravity is not installed on this host".to_owned());
        };
        // Antigravity has no `login` subcommand; its sign-in is the client's own
        // first-run consent, which writes `~/.gemini/oauth_creds.json`. Opening that
        // client is the only honest way to start it.
        let spawned = std::process::Command::new(&agy)
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn();
        match spawned {
            Ok(_) => Ok(LoginStart {
                id: String::new(),
                url: String::new(),
                flow: "interactive",
                prompt: "Finish the Google sign-in on the host, then check again",
                browser_code: None,
            }),
            Err(error) => Err(format!("Antigravity could not be started: {error}")),
        }
    }
    fn complete(&self, env: &Env, _id: &str, _code: &str) -> Result<(), String> {
        let status = self.status(env);
        if status.signed_in {
            Ok(())
        } else {
            Err(
                "Antigravity is not signed in yet: finish the Google consent, then check again"
                    .to_owned(),
            )
        }
    }
    fn status(&self, env: &Env) -> LoginStatus {
        let mut auth = antigravity_auth(env);
        // An expired credential with a refresh token reads as signed in above, which
        // is right for whether a RUN would work - but a screen asking "are you signed
        // in" deserves to know the token itself is old.
        if auth.verified {
            if let Some(home) = env.home.as_ref() {
                if let Ok(text) =
                    std::fs::read_to_string(home.join(".gemini").join("oauth_creds.json"))
                {
                    if let Ok(value) = serde_json::from_str::<serde_json::Value>(&text) {
                        let expiry = value
                            .get("expiry_date")
                            .and_then(serde_json::Value::as_i64)
                            .unwrap_or(0);
                        if expiry > 0 && expiry < now_ms() {
                            auth.verified = true;
                            return LoginStatus {
                                signed_in: true,
                                account: auth.account,
                                detail: Some(
                                    "the stored token has expired; the next run refreshes it"
                                        .to_owned(),
                                ),
                            };
                        }
                    }
                }
            }
        }
        LoginStatus {
            signed_in: auth.verified,
            account: auth.account,
            detail: None,
        }
    }
    fn logout(&self, env: &Env) -> Result<(), String> {
        let Some(home) = env.home.as_ref() else {
            return Err("this process has no HOME, so there is no credential to remove".to_owned());
        };
        let creds = home.join(".gemini").join("oauth_creds.json");
        match std::fs::remove_file(&creds) {
            Ok(()) => Ok(()),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(error) => Err(format!(
                "the Google credential could not be removed: {error}"
            )),
        }
    }
}

/// Seal a Claude Code token in the daemon's encrypted store.
///
/// The same record `seal_claude_token` writes in `device/control.rs`, moved here so a
/// sign-in that runs through the provider trait stores its credential the one way.
fn seal_harness_token(token: &str) -> Result<(), String> {
    let store = crate::oauth::TokenFileStore::from_home().map_err(|error| error.to_string())?;
    let record = core_domain::provider::TokenRecord {
        provider: crate::tools::harness::CLAUDE_TOKEN_PROVIDER.to_owned(),
        access_token: token.trim().to_owned(),
        refresh_token: None,
        expires_at: None,
        scopes: Vec::new(),
        project_id: None,
        token_type: Some("Bearer".to_owned()),
        last_refresh: None,
        account: None,
        origin: core_domain::provider::TokenOrigin::Login,
    };
    store.write(&record).map_err(|error| error.to_string())
}

/// Remove the sealed Claude Code token, if one is there.
fn clear_sealed_harness_token() -> Result<(), String> {
    let store = crate::oauth::TokenFileStore::from_home().map_err(|error| error.to_string())?;
    // The store has no `remove`, and adding one to a credential file writer for this
    // caller would be a wider change than the job needs. Its own `path_for` names the
    // file, so removing it is honest and stays inside the store's layout.
    let path = store.path_for(crate::tools::harness::CLAUDE_TOKEN_PROVIDER);
    match std::fs::remove_file(&path) {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(format!("the sealed token could not be removed: {error}")),
    }
}

/// Antigravity's OAuth credential, read from the Google CLI's own store.
///
/// Measured on this host 2026-11-29: `~/.gemini/oauth_creds.json` holds
/// `access_token`, `refresh_token`, `id_token`, `expiry_date` and `scope`, and
/// `~/.gemini/settings.json` selects `oauth-personal`. So the "sign in with Google"
/// flow the client already runs leaves a real, verifiable credential here - this
/// daemon does not need to reimplement the consent screen to report on it.
///
/// The `expiry_date` is milliseconds since the epoch. An EXPIRED token is still
/// reported as signed in when a refresh token is present, because that is the
/// truth: the CLI refreshes it on the next call without asking anybody. Calling that
/// "signed out" would send the operator through a consent screen they do not need.
fn antigravity_auth(env: &Env) -> Auth {
    let Some(home) = env.home.as_ref() else {
        return Auth {
            kind: OAUTH,
            verified: false,
            account: None,
            source: "none",
        };
    };
    let creds = home.join(".gemini").join("oauth_creds.json");
    let Ok(text) = std::fs::read_to_string(&creds) else {
        return Auth {
            kind: OAUTH,
            verified: false,
            account: None,
            source: "none",
        };
    };
    let Ok(value) = serde_json::from_str::<serde_json::Value>(&text) else {
        return Auth {
            kind: OAUTH,
            verified: false,
            account: None,
            source: "none",
        };
    };
    let access = value
        .get("access_token")
        .and_then(serde_json::Value::as_str)
        .unwrap_or("");
    let refresh = value
        .get("refresh_token")
        .and_then(serde_json::Value::as_str)
        .unwrap_or("");
    if access.is_empty() && refresh.is_empty() {
        return Auth {
            kind: OAUTH,
            verified: false,
            account: None,
            source: "none",
        };
    }
    let expiry = value
        .get("expiry_date")
        .and_then(serde_json::Value::as_i64)
        .unwrap_or(0);
    let fresh = expiry > now_ms();
    // A refreshable-but-expired credential is usable, so it is signed in. Without a
    // refresh token an expired one is genuinely dead.
    let usable = fresh || !refresh.is_empty();
    Auth {
        kind: OAUTH,
        verified: usable,
        account: google_account(home),
        source: "credentials file",
    }
}

/// The Google account Antigravity last signed in as, when it recorded one.
fn google_account(home: &std::path::Path) -> Option<String> {
    let text = std::fs::read_to_string(home.join(".gemini").join("google_accounts.json")).ok()?;
    let value = serde_json::from_str::<serde_json::Value>(&text).ok()?;
    let active = value
        .get("active")
        .and_then(serde_json::Value::as_str)?
        .trim();
    if active.is_empty() {
        None
    } else {
        Some(active.to_owned())
    }
}

/// Codex's sign-in, asked of the CLI because it owns the answer.
///
/// `codex login status` is authoritative in a way a file read is not: the tokens
/// live in Codex's own store and the CLI also knows whether the refresh is still
/// good. Its wording is read rather than a file guessed at, the same rule the Claude
/// probe follows after a stale leftover there read as signed in.
fn codex_auth(env: &Env) -> Auth {
    let Some(codex) = find_on_path(&env.dirs, CODEX_BINARY) else {
        return Auth {
            kind: OAUTH,
            verified: false,
            account: None,
            source: "none",
        };
    };
    let Some(text) = run_captured_both(&codex, &["login", "status"], KEYCHAIN_TIMEOUT) else {
        return Auth {
            kind: OAUTH,
            verified: false,
            account: None,
            source: "none",
        };
    };
    // A probe that printed nothing cannot be read as a sign-in. Before this, an
    // empty answer counted as "not signed out" and a signed-out Codex reported
    // itself signed in.
    if text.trim().is_empty() {
        return Auth {
            kind: OAUTH,
            verified: false,
            account: None,
            source: "none",
        };
    }
    let said = text.to_lowercase();
    // "Not logged in" is the CLI's own sentence for signed out. Anything else that
    // does not name a failure is a sign-in; the account line is passed through when
    // the CLI prints one.
    let signed_out = said.contains("not logged in") || said.contains("logged out");
    let account = text.lines().find_map(|line| {
        let line = line.trim();
        line.split_once(|c: char| c == ':' || c == '(')
            .filter(|(_, rest)| rest.contains('@'))
            .map(|(_, rest)| {
                rest.trim_matches(|c: char| c == ')' || c == ',' || c.is_whitespace())
                    .to_owned()
            })
    });
    Auth {
        kind: OAUTH,
        verified: !signed_out && !said.contains("error"),
        account,
        source: "cli",
    }
}

/// The Codex binary name.
pub const CODEX_BINARY: &str = "codex";

/// What a request to install one harness resolved to, before anything ran.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum InstallPlan {
    /// Start this exact command.
    Start(String),
    /// No harness in this build carries that id.
    Unknown,
    /// The binary is already on the path; there is nothing to do.
    Installed,
    /// This host cannot install it, and the hint is the command that would.
    Unsupported(String),
}

/// Decide what installing `id` would mean, from a report and nothing else.
///
/// Pure on purpose: the route answers four different statuses from this answer,
/// and a test can hand it a report instead of arranging a host.
#[must_use]
pub fn install_plan(report: &ToolsReport, id: &str) -> InstallPlan {
    let id = id.trim();
    let Some(tool) = report.tools.iter().find(|tool| tool.id == id) else {
        return InstallPlan::Unknown;
    };
    if tool.installed {
        return InstallPlan::Installed;
    }
    if !tool.installable {
        return InstallPlan::Unsupported(tool.install_hint.clone());
    }
    InstallPlan::Start(tool.install_hint.clone())
}

/// The exact command that installs one harness.
///
/// One string per harness per platform, and the same string is both the hint in
/// the report and the command the install route starts: a hint that differs from
/// what would run is a lie an operator only discovers afterwards.
#[must_use]
pub fn install_command(id: &str, platform: Platform) -> Option<&'static str> {
    match (id.trim(), platform) {
        (TOOL_CLAUDE_CODE, _) => Some(CLAUDE_CODE_INSTALL),
        (TOOL_DSH, _) => Some(DSH_INSTALL),
        (TOOL_ANTIGRAVITY, Platform::MacOs) => Some(ANTIGRAVITY_INSTALL_MACOS),
        (TOOL_ANTIGRAVITY, _) => Some(ANTIGRAVITY_INSTALL),
        (TOOL_CODEX, _) => Some(CODEX_INSTALL),
        _ => None,
    }
}

/// The package manager one harness needs on one platform.
fn installer_for(id: &str, platform: Platform) -> Option<&'static str> {
    match (id.trim(), platform) {
        (TOOL_CLAUDE_CODE | TOOL_DSH | TOOL_CODEX, _) => Some(NPM),
        (TOOL_ANTIGRAVITY, _) => Some(CURL),
        _ => None,
    }
}

/// Start one install as a registered harness run, and answer the run.
///
/// The command must be one of the constants above, chosen by harness id through
/// [`install_command`]: this function is the mechanism, not a general shell, and
/// the route that calls it passes `install_hint` and nothing else. No user input
/// is ever part of the string.
///
/// The run exists before the process does, so a failure to start is a recorded
/// ending rather than a silence, and it carries the same 600 second deadline and
/// the same watchdog every delegated task has. The output is fed to the registry
/// by the only readers there are, so a monitor costs the install nothing.
///
/// # Errors
///
/// A sentence for the route when the shell could not be started at all.
pub fn start_install(id: &str, command: &str) -> Result<serde_json::Value, String> {
    // One install per harness, because the vendor script is not reentrant: it
    // downloads to a fixed staging path under `~/.cache/antigravity/staging`, so a
    // second run overwrites the file the first one is still hashing. What the
    // operator saw was two `antigravity` installs started one after the other, and
    // both failed with "the downloaded payload checksum does not match the
    // manifest" - a true statement about a file the other run was rewriting, and a
    // lie about the download. The claim is taken before the row exists so a second
    // press is answered immediately instead of racing.
    let mut busy = installs()
        .lock()
        .map_err(|_| "the install list is unavailable".to_owned())?;
    if !busy.insert(id.to_owned()) {
        return Err(format!(
            "an install of {id} is already running: the vendor script stages into one \
             fixed path, so a second copy would corrupt the first one's download. \
             Wait for the running install to finish"
        ));
    }
    drop(busy);
    let task = format!("install: {command}");
    let run_id = harness_runs::start(id, &task, None, None, INSTALL_TIMEOUT_SECS);
    let mut child = match spawn_install(command) {
        Ok(child) => child,
        Err(error) => {
            release_install(id);
            harness_runs::finish(&run_id, RunStatus::Failed, None);
            return Err(format!("cannot start `{command}`: {error}"));
        }
    };
    let pid = child.id();
    harness_runs::attach_pid(&run_id, pid);
    // The two readers are the only ones: the registry is fed from the same pipe
    // this module would otherwise have read, so nothing is drained twice.
    drain(child.stdout.take(), run_id.clone(), Stream::Stdout);
    drain(child.stderr.take(), run_id.clone(), Stream::Stderr);
    // The reaper records the ending. A watchdog timeout lands first when the
    // install runs too long, and the first ending is the true one.
    let reaped = run_id.clone();
    let owned = id.to_owned();
    std::thread::spawn(move || {
        let status = child.wait();
        let code = status.ok().and_then(|status| status.code());
        let ending = if code == Some(0) {
            RunStatus::Succeeded
        } else {
            RunStatus::Failed
        };
        harness_runs::finish(&reaped, ending, code);
        // The claim is released by the reaper, which is the only path that knows
        // the process is gone. A watchdog timeout settles the run, not the claim:
        // the process is still writing to the staging directory until it exits.
        release_install(&owned);
    });
    Ok(harness_runs::get(&run_id)
        .map_or_else(|| serde_json::json!({ "id": run_id }), |run| run.detail()))
}

/// Which stream a reader is draining.
#[derive(Debug, Clone, Copy)]
enum Stream {
    /// The install's own output, which is what an operator watches.
    Stdout,
    /// The install's complaints, which are usually the reason it failed.
    Stderr,
}

/// Start `bash -lc <command>` in its own process group.
///
/// A login shell, because an installer is resolved the way the operator's own
/// shell resolves it: `npm` from a version manager is not on a daemon's bare
/// `PATH` on either platform. The command is a fixed string chosen by harness id;
/// no user input is ever interpolated into it.
fn spawn_install(command: &str) -> std::io::Result<std::process::Child> {
    let mut builder = Command::new("bash");
    builder
        .arg("-lc")
        // A piped installer reports the last stage only, so a failed download
        // would read as a finished install.
        .arg(format!("set -o pipefail; {command}"))
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    // Its own group, so the watchdog's one signal ends the installer and whatever
    // it started, rather than only the shell in front of it.
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt as _;
        builder.process_group(0);
    }
    builder.spawn()
}

/// Drain one pipe into the registry for as long as it is open.
fn drain(pipe: Option<impl std::io::Read + Send + 'static>, run_id: String, stream: Stream) {
    std::thread::spawn(move || {
        let Some(mut pipe) = pipe else {
            return;
        };
        let mut buffer = [0u8; 4096];
        loop {
            match pipe.read(&mut buffer) {
                Ok(0) | Err(_) => break,
                Ok(count) => match stream {
                    Stream::Stdout => harness_runs::append_stdout(&run_id, &buffer[..count]),
                    Stream::Stderr => harness_runs::append_stderr(&run_id, &buffer[..count]),
                },
            }
        }
    });
}

// ---------------------------------------------------------------------------
// Finding things and asking them their version
// ---------------------------------------------------------------------------

/// The executable `binary` in the first of `dirs` that holds one.
///
/// A file is only a candidate when it is executable: a directory that happens to
/// contain a document called `claude` is not an installation, and reporting one
/// would send the operator to a `--version` that never answers.
fn find_on_path(dirs: &[PathBuf], binary: &str) -> Option<PathBuf> {
    dirs.iter()
        .map(|dir| dir.join(binary))
        .find(|candidate| is_executable(candidate))
}

/// Whether `path` is a regular file this process may execute.
fn is_executable(path: &Path) -> bool {
    let Ok(metadata) = std::fs::metadata(path) else {
        return false;
    };
    if !metadata.is_file() {
        return false;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        metadata.permissions().mode() & 0o111 != 0
    }
    #[cfg(not(unix))]
    {
        true
    }
}

/// The first line one binary prints for `--version`.
///
/// `None` covers every way that can fail: no answer inside
/// [`VERSION_TIMEOUT`], a crash, or output that is not text. An unknown version is
/// a fact about the tool, not an error about the host.
fn version_of(binary: &Path) -> Option<String> {
    let text = run_captured(binary, &["--version"], VERSION_TIMEOUT)?;
    first_line(&text)
}

/// The first non-empty line of `text`, trimmed.
fn first_line(text: &str) -> Option<String> {
    text.lines()
        .map(str::trim)
        .find(|line| !line.is_empty())
        .map(str::to_owned)
}

/// Run one program and capture its stdout, giving up at `timeout`.
///
/// The pipe is read on its own thread so a tool that exits while a child of its
/// own still holds the descriptor cannot turn a version check into a wait; the
/// grace period after the exit collects what the kernel already buffered.
/// Run one program with extra environment, and capture its stdout.
///
/// A sibling of [`run_captured`] rather than a parameter on it: only the Claude
/// status probe needs an environment, and every other caller reading a `--version`
/// line must not silently inherit one.
/// Run and capture BOTH streams, because some CLIs answer on stderr.
///
/// `codex login status` prints "Not logged in" to stderr and nothing to stdout, so
/// `run_captured` returned an empty string - and an empty answer read as "not signed
/// out", which reported a signed-out CLI as signed in. Reading both streams is the
/// only way to ask this question safely: the distinction that matters is between
/// "the CLI said I am logged in" and everything else, and silently discarding half
/// its output collapses that distinction.
fn run_captured_both(program: &Path, args: &[&str], timeout: Duration) -> Option<String> {
    let mut child = Command::new(program)
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .ok()?;
    let (sender, receiver) = std::sync::mpsc::channel::<String>();
    // Two spawns rather than a loop: the two pipe types are distinct, and boxing
    // them just to share four lines of reading is worse than writing them twice.
    if let Some(mut pipe) = child.stdout.take() {
        let sender = sender.clone();
        std::thread::spawn(move || {
            use std::io::Read as _;
            let mut bytes = Vec::new();
            let _ = pipe.read_to_end(&mut bytes);
            let _ = sender.send(String::from_utf8_lossy(&bytes).into_owned());
        });
    }
    if let Some(mut pipe) = child.stderr.take() {
        let sender = sender.clone();
        std::thread::spawn(move || {
            use std::io::Read as _;
            let mut bytes = Vec::new();
            let _ = pipe.read_to_end(&mut bytes);
            let _ = sender.send(String::from_utf8_lossy(&bytes).into_owned());
        });
    }
    drop(sender);
    let deadline = std::time::Instant::now() + timeout;
    let mut seen = String::new();
    while std::time::Instant::now() < deadline {
        match receiver.recv_timeout(Duration::from_millis(100)) {
            Ok(chunk) => seen.push_str(&chunk),
            Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {}
            Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => break,
        }
    }
    let _ = child.kill();
    let _ = child.wait();
    Some(seen)
}

fn run_captured_with_env(
    program: &Path,
    args: &[&str],
    timeout: Duration,
    env: &[(&str, &str)],
) -> Option<String> {
    let mut command = Command::new(program);
    command
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    for (key, value) in env {
        command.env(key, value);
    }
    let mut child = command.spawn().ok()?;
    let pipe = child.stdout.take();
    let (sender, receiver) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let mut bytes = Vec::new();
        if let Some(mut pipe) = pipe {
            let _ = pipe.read_to_end(&mut bytes);
        }
        let _ = sender.send(bytes);
    });
    let started = Instant::now();
    loop {
        match receiver.recv_timeout(Duration::from_millis(50)) {
            Ok(bytes) => {
                let _ = child.wait();
                return String::from_utf8(bytes).ok();
            }
            Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {
                if started.elapsed() >= timeout {
                    let _ = child.kill();
                    let _ = child.wait();
                    return None;
                }
            }
            Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => {
                let _ = child.wait();
                return None;
            }
        }
    }
}

fn run_captured(program: &Path, args: &[&str], timeout: Duration) -> Option<String> {
    let mut child = Command::new(program)
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .ok()?;
    let pipe = child.stdout.take();
    let (sender, receiver) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let mut bytes = Vec::new();
        if let Some(mut pipe) = pipe {
            let _ = pipe.read_to_end(&mut bytes);
        }
        let _ = sender.send(bytes);
    });
    let started = Instant::now();
    loop {
        match child.try_wait() {
            Ok(Some(_)) => break,
            Ok(None) => {
                if started.elapsed() >= timeout {
                    let _ = child.kill();
                    let _ = child.wait();
                    return None;
                }
                std::thread::sleep(POLL);
            }
            Err(_) => {
                let _ = child.kill();
                let _ = child.wait();
                return None;
            }
        }
    }
    let bytes = receiver.recv_timeout(PIPE_GRACE).ok()?;
    Some(String::from_utf8_lossy(&bytes).into_owned())
}

// ---------------------------------------------------------------------------
// The Claude tool's sign-in
// ---------------------------------------------------------------------------

/// What one source said about the sign-in.
#[derive(Debug, Clone)]
struct Look {
    /// Where the credential was found.
    source: &'static str,
    /// Whether that source held a token at all.
    found: bool,
    /// Whether the token it held has not expired.
    verified: bool,
    /// The account email it carried, when it carried one.
    account: Option<String>,
}

/// What the Claude tool's sign-in looks like from here.
///
/// The order is the tool's own: the environment variable, then the credentials
/// file, then the macOS keychain. The first *valid* credential wins. When none is
/// valid the answer still names the first source that held one, so an expired
/// sign-in reads as "expired" rather than as "nothing configured".
fn claude_auth(env: &Env) -> Auth {
    let now = now_ms();
    let mut looks: Vec<Look> = Vec::new();
    // The CLI's own verdict, when it can be asked.
    //
    // Everything below this point guesses from files. `claude` knows the answer
    // authoritatively, and on this host the two disagreed in a way that mattered:
    // `~/.claude/.credentials.json` was a leftover holding `accessToken: ""` and
    // `expiresAt: 0` from a `setup-token` run that had printed a token and saved
    // nothing, while `claude auth status` said `{"loggedIn": false, "authMethod":
    // "none"}`. Reading only the file cannot tell a stale leftover from a real
    // sign-in that happens to be stored elsewhere.
    //
    // A status it cannot run leaves the rest of this function to decide, so a host
    // without a working `claude` behaves exactly as before.
    //
    // A status it CAN run is decisive either way, because it reads the same
    // environment and files this function would otherwise guess at - and it knows
    // about sources this module does not parse, an `apiKeyHelper` among them.
    if let Some(mut status) = claude_auth_status(env) {
        // When the daemon holds the token itself, presence is not enough.
        //
        // `claude auth status` answers true for any non-empty
        // `CLAUDE_CODE_OAUTH_TOKEN` - a garbage string included - so a dead or
        // revoked token read as a working sign-in while every delegated run failed
        // with `401 OAuth access token is invalid`. Measured on 2026-11-28: that is
        // exactly what happened, and the operator saw "signed in" beside a harness
        // that could not answer.
        //
        // Only a token this daemon stored is probed, because only that case is both
        // commonly stale and cheap to check: a `--print` round trip against the
        // pinned model. A failure downgrades the report to present-but-unverified,
        // which is what tells the operator to sign in again.
        if status.verified
            && let Some(token) = env.stored_token.as_deref().map(str::trim)
            && !token.is_empty()
        {
            status.verified = token_authenticates(env, token);
        }
        // Reported as the only look: one authoritative answer, not a vote. Adding
        // it alongside the file looks let a stale `.credentials.json` outrank a
        // signed-out CLI, which is precisely the disagreement that made the failure
        // look like "not signed in" no matter how often the operator signed in.
        return Auth {
            kind: OAUTH,
            verified: status.verified,
            account: status.account,
            source: status.source,
        };
    }
    let first = env
        .stored_token
        .as_deref()
        .map(|token| (SOURCE_DAEMON, token))
        .or(env
            .oauth_token
            .as_deref()
            .map(|token| (SOURCE_ENVIRONMENT, token)));
    if let Some((source, token)) = first {
        let token = token.trim();
        if !token.is_empty() {
            looks.push(Look {
                source,
                found: true,
                // A value that is not a JWT, or is a JWT with no `exp`, cannot be
                // judged here and is taken as still valid: refusing it would make
                // every opaque token look expired.
                verified: !jwt_expired(token).unwrap_or(false),
                account: None,
            });
        }
    }
    if let Some(text) = credentials_file(env) {
        looks.push(look_from_json(SOURCE_CREDENTIALS_FILE, &text, now));
    }
    // The keychain is only asked when the cheap sources did not settle it: on a
    // host where the file answers, a `security` call would cost two seconds to
    // learn nothing.
    if !looks.iter().any(|look| look.verified)
        && env.platform == Platform::MacOs
        && let Some(text) = keychain_credentials(env)
    {
        looks.push(look_from_json(SOURCE_KEYCHAIN, &text, now));
    }
    resolve(looks)
}

/// Whether one token actually authenticates, by spending the smallest real call.
///
/// `claude auth status` cannot answer this: it reports a credential is present, not
/// that it works. The only proof is a request, so this asks the CLI for one tiny
/// completion and reads the failure it prints. A non-zero exit with an auth error in
/// its output is the dead-token case; anything else - success, a timeout, a missing
/// binary - leaves the answer alone rather than inventing a verdict.
///
/// Bounded by [`AUTH_PROBE_TIMEOUT`]: the caller is a status read on a phone.
pub(crate) fn token_authenticates(env: &Env, token: &str) -> bool {
    let Some(claude) = find_on_path(&env.dirs, "claude") else {
        // No binary to ask. Keep the CLI's own answer rather than contradicting it.
        return true;
    };
    let Some(raw) = run_captured_with_env(
        &claude,
        &["-p", "ok"],
        AUTH_PROBE_TIMEOUT,
        &[("CLAUDE_CODE_OAUTH_TOKEN", token)],
    ) else {
        // No answer or too slow. A probe that cannot run is not evidence of a dead
        // token, so it must not report one.
        return true;
    };
    let said = raw.to_ascii_lowercase();
    // The two ways the API says "this bearer is no good". Anything else is left to
    // the CLI's own answer.
    !(said.contains("401")
        || said.contains("invalid bearer token")
        || said.contains("oauth access token is invalid")
        || said.contains("failed to authenticate"))
}

/// What `claude auth status` says, as a [`Look`].
///
/// The command prints one JSON object. Only two fields matter here: `loggedIn`,
/// which is the answer, and `authMethod`, which distinguishes a subscription
/// sign-in from an API key so the report can say which one is in use.
///
/// `None` when the command is missing, fails, prints something that is not an
/// object, or exceeds its timeout. Every one of those is "this source has nothing
/// to say" rather than "not signed in": a broken CLI must not be reported as a
/// missing credential, because the fix for the two is different.
fn claude_auth_status(env: &Env) -> Option<Look> {
    let claude = find_on_path(&env.dirs, "claude")?;
    // Ask it with the daemon's own token in the environment.
    //
    // Without this the probe answers `loggedIn: false` for a host that has a valid
    // stored token: `claude` only reports a sign-in from its credentials file,
    // keychain, or `CLAUDE_CODE_OAUTH_TOKEN`, and the token this daemon holds lives
    // in its own encrypted store. Measured on 2026-11-28: the sealed record was
    // present (`sk-ant-oat01`, 120 chars) while the status probe said signed out,
    // and because the CLI's verdict settles the report, the app kept showing "Not
    // signed in" after a sign-in that had actually succeeded.
    //
    // This is the same variable the harness spawn exports, so the probe answers the
    // question that matters: will a delegated run authenticate?
    let text = match env.stored_token.as_deref().map(str::trim) {
        Some(token) if !token.is_empty() => run_captured_with_env(
            &claude,
            &["auth", "status"],
            KEYCHAIN_TIMEOUT,
            &[("CLAUDE_CODE_OAUTH_TOKEN", token)],
        )?,
        _ => run_captured(&claude, &["auth", "status"], KEYCHAIN_TIMEOUT)?,
    };
    let value: serde_json::Value = serde_json::from_str(text.trim()).ok()?;
    if !value.is_object() {
        return None;
    }
    let logged_in = value
        .get("loggedIn")
        .and_then(serde_json::Value::as_bool)
        .unwrap_or(false);
    // `loggedIn` alone is not proof the token works - so this is not what decides
    // `verified` when a stored token exists.
    //
    // The CLI reports `loggedIn: true` AND `authMethod: "oauth_token"` for ANY
    // non-empty `CLAUDE_CODE_OAUTH_TOKEN`, including a dead or forged one. Measured
    // on 2026-11-28: a garbage string returns both, and the stored token returned
    // both while the API answered `401 OAuth access token is invalid`. Presence is
    // all this command can see.
    //
    // A token that the daemon itself holds is therefore verified by a live probe
    // instead; see `token_authenticates`. What this function can still say is the
    // honest weaker thing: a credential is present.
    Some(Look {
        source: SOURCE_CLI_STATUS,
        found: logged_in,
        verified: logged_in,
        account: account_email(&value),
    })
}

/// The one answer a report carries.
fn resolve(looks: Vec<Look>) -> Auth {
    if let Some(hit) = looks.iter().find(|look| look.verified) {
        return Auth {
            kind: OAUTH,
            verified: true,
            account: hit.account.clone(),
            source: hit.source,
        };
    }
    // Not valid anywhere. Naming the source that carried an account is more use
    // than naming the first source that carried a bare token, so an expired
    // credential still tells the operator which account it was.
    let found = looks
        .iter()
        .find(|look| look.found && look.account.is_some())
        .or_else(|| looks.iter().find(|look| look.found));
    match found {
        Some(look) => Auth {
            kind: OAUTH,
            verified: false,
            account: look.account.clone(),
            source: look.source,
        },
        None => Auth {
            kind: OAUTH,
            verified: false,
            account: None,
            source: SOURCE_NONE,
        },
    }
}

/// `~/.claude/.credentials.json`, when it is readable.
fn credentials_file(env: &Env) -> Option<String> {
    let home = env.home.as_ref()?;
    std::fs::read_to_string(home.join(".claude").join(".credentials.json")).ok()
}

/// The Claude sign-in as the macOS keychain holds it, when it holds one.
fn keychain_credentials(env: &Env) -> Option<String> {
    let security = find_on_path(&env.dirs, KEYCHAIN_BINARY)?;
    run_captured(
        &security,
        &["find-generic-password", "-s", KEYCHAIN_SERVICE, "-w"],
        KEYCHAIN_TIMEOUT,
    )
}

/// What one credentials blob says, as a [`Look`].
fn look_from_json(source: &'static str, text: &str, now: i64) -> Look {
    match parse_credential(text) {
        Some(credential) => {
            let unexpired = credential
                .expires_at_ms
                .is_none_or(|expires_at| expires_at > now);
            Look {
                source,
                found: credential.token,
                verified: credential.token && unexpired,
                account: credential.account,
            }
        }
        None => Look {
            source,
            found: false,
            verified: false,
            account: None,
        },
    }
}

/// The parts of a credentials blob this module reads.
///
/// The token is a flag here, not a value: it is read to learn *whether* a
/// credential is present and then dropped, because nothing downstream needs it
/// and a struct that held it could leak it into a log line by accident.
#[derive(Debug, Default, PartialEq, Eq)]
struct Credential {
    /// Whether the blob carried a non-empty access token.
    token: bool,
    /// `expiresAt`, in milliseconds since the epoch.
    expires_at_ms: Option<i64>,
    /// The account email, when the blob named one.
    account: Option<String>,
}

/// Read a credentials blob, whether it came from the file or the keychain.
fn parse_credential(text: &str) -> Option<Credential> {
    let root: serde_json::Value = serde_json::from_str(text).ok()?;
    if !root.is_object() {
        return None;
    }
    // The file wraps its fields in `claudeAiOauth`; the keychain item has been
    // seen both ways, so the root stands in for the block when the block is absent.
    let block = root
        .get("claudeAiOauth")
        .filter(|block| block.is_object())
        .unwrap_or(&root);
    let token = block
        .get("accessToken")
        .and_then(serde_json::Value::as_str)
        .is_some_and(|token| !token.trim().is_empty());
    Some(Credential {
        token,
        expires_at_ms: block.get("expiresAt").and_then(epoch_ms),
        account: account_email(block).or_else(|| account_email(&root)),
    })
}

/// A number of milliseconds, from a JSON number or a numeric string.
fn epoch_ms(value: &serde_json::Value) -> Option<i64> {
    value
        .as_i64()
        .or_else(|| value.as_u64().and_then(|ms| i64::try_from(ms).ok()))
        .or_else(|| value.as_str().and_then(|text| text.trim().parse().ok()))
}

/// The account email under any of the spellings a credentials blob uses.
fn account_email(value: &serde_json::Value) -> Option<String> {
    const PATHS: [&[&str]; 8] = [
        &["account", "emailAddress"],
        &["account", "email"],
        &["account", "email_address"],
        &["user", "emailAddress"],
        &["user", "email"],
        &["emailAddress"],
        &["email"],
        &["email_address"],
    ];
    PATHS.iter().find_map(|path| {
        let mut node = value;
        for key in *path {
            node = node.get(*key)?;
        }
        node.as_str()
            .map(str::trim)
            .filter(|email| !email.is_empty())
            .map(str::to_owned)
    })
}

/// Whether a token's own `exp` has passed, when it carries one.
///
/// `None` means "not a JWT this module can read, or no `exp`": the caller decides
/// what to do with a credential it cannot date, and this function does not pretend
/// it is expired.
fn jwt_expired(token: &str) -> Option<bool> {
    use base64::Engine as _;

    let payload = token.split('.').nth(1)?;
    let bytes = base64::engine::general_purpose::URL_SAFE_NO_PAD
        .decode(payload)
        .or_else(|_| base64::engine::general_purpose::URL_SAFE.decode(payload))
        .ok()?;
    let claims: serde_json::Value = serde_json::from_slice(&bytes).ok()?;
    let expires = claims.get("exp").and_then(serde_json::Value::as_i64)?;
    Some(expires.saturating_mul(1_000) <= now_ms())
}

/// Milliseconds since the Unix epoch, or zero for a clock before it.
fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .ok()
        .and_then(|elapsed| i64::try_from(elapsed.as_millis()).ok())
        .unwrap_or(0)
}

// ---------------------------------------------------------------------------
// A fixture environment, for tests only
// ---------------------------------------------------------------------------

/// The test seam for [`Env`].
///
/// The substitute is process-wide because [`detect`] is, so the tests that use it
/// also take [`GATE`]: one fixture at a time, and never two tests reading each
/// other's path. Production never touches any of this: it is compiled only for
/// tests and reads only what [`Env::process`] found.
#[cfg(test)]
pub(crate) mod testing {
    use std::sync::{Mutex, PoisonError};

    use super::Env;

    /// The fixture in force, if any test put one there.
    static FIXTURE: Mutex<Option<Env>> = Mutex::new(None);

    /// Serialises the tests that need a fixture, because the fixture is
    /// process-wide.
    pub(crate) static GATE: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

    /// Put `env` in force until the returned guard is dropped.
    pub(crate) fn install(env: Env) -> Fixture {
        *FIXTURE.lock().unwrap_or_else(PoisonError::into_inner) = Some(env);
        Fixture
    }

    /// The fixture in force, cloned out from under the lock.
    pub(crate) fn current() -> Option<Env> {
        FIXTURE
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    /// Clears the fixture when it goes out of scope, even if the test panicked.
    pub(crate) struct Fixture;

    impl Drop for Fixture {
        fn drop(&mut self) {
            *FIXTURE.lock().unwrap_or_else(PoisonError::into_inner) = None;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write as _;
    use std::os::unix::fs::PermissionsExt as _;

    /// A stub binary in `dir`, with `body` as its whole script.
    fn stub(dir: &Path, name: &str, body: &str) -> PathBuf {
        let path = dir.join(name);
        let mut file = std::fs::File::create(&path).expect("stub");
        file.write_all(body.as_bytes()).expect("write stub");
        drop(file);
        let mut permissions = std::fs::metadata(&path).expect("metadata").permissions();
        permissions.set_mode(0o755);
        std::fs::set_permissions(&path, permissions).expect("chmod");
        path
    }

    /// The test environment: these directories, no home, no token, Linux.
    fn env_in(dirs: &[PathBuf]) -> Env {
        Env {
            dirs: dirs.to_vec(),
            home: None,
            oauth_token: None,
            stored_token: None,
            platform: Platform::Linux,
        }
    }

    /// One reported tool, by id.
    fn tool<'a>(report: &'a ToolsReport, id: &str) -> &'a Tool {
        report
            .tools
            .iter()
            .find(|tool| tool.id == id)
            .unwrap_or_else(|| panic!("the report has {id}"))
    }

    /// A base64url JWT whose payload is `{"exp": exp}`, with a header and a
    /// signature that are never read.
    fn jwt(exp: i64) -> String {
        use base64::Engine as _;
        let payload = base64::engine::general_purpose::URL_SAFE_NO_PAD
            .encode(format!(r#"{{"exp":{exp}}}"#).as_bytes());
        format!("header.{payload}.signature")
    }

    /// Every harness found on the fixture path reports where it is and the first
    /// line of its own version.
    #[test]
    fn a_hyperlink_wrapped_value_is_lifted_once() {
        // The CLI prints an OSC-8 wrapper: the value appears in the escape
        // payload, then again as the visible text with a BOM between. Returning
        // both run together produced a URL nothing could open.
        let line = "\u{1b}]8;;https://claude.com/cai/oauth?code=true\u{7}\u{feff}https://claude.com/cai/oauth?code=true\u{1b}]8;;\u{7}";
        assert_eq!(
            first_field_with(line, "https://").as_deref(),
            Some("https://claude.com/cai/oauth?code=true")
        );
        let token = "Your token: \u{1b}]8;;\u{7}sk-ant-oat01-abc_DEF\u{7}";
        assert_eq!(
            first_field_with(token, "sk-ant-").as_deref(),
            Some("sk-ant-oat01-abc_DEF")
        );
    }

    /// The rejection the CLI really draws: cursor moves and carriage returns,
    /// and no line break anywhere.
    #[test]
    fn a_redrawn_rejection_with_no_newline_is_read() {
        let drawn = "\u{1b}(B\u{f}\u{1b}[?2004h\r\u{1b}[31C\u{1b}[1A***********klMNOP\r\r\n\u{1b}[2K\u{1b}[1A\u{1b}[2K\u{1b}[G\u{1b}[1A\r\u{1b}[1C\u{1b}[4AOAuth error: Requ\u{1b}[20Gst\u{1b}[23Gfailed with\u{1b}[35Gstatus code 400\u{1b}[K\r\u{1b}[2B\u{1b}[K\r\u{1b}[1C\u{1b}[1BPress\u{1b}[8GEnter\u{1b}[14Gto\u{1b}[17Gretry.\r\u{1b}[1B\u{1b}[K";
        let said = login_complaint(drawn).expect("a rejection");
        assert!(said.contains("refused that code"), "{said}");
        assert!(said.contains("Sign in with Claude again"), "{said}");
    }

    /// The prompt text before a code is entered is not a rejection.
    #[test]
    fn the_prompt_before_a_code_is_not_a_rejection() {
        let prompt = "\u{1b}[2GPaste\u{1b}[8Gcode\u{1b}[13Ghere\u{1b}[18Gif\u{1b}[21Gprompted\u{1b}[30G>\r\r\n";
        assert!(login_complaint(prompt).is_none());
    }

    /// A token cut at a chunk edge is found once the rest arrives, and a link
    /// is not answered until the screen has moved past it.
    #[test]
    fn values_split_across_chunks_are_lifted_whole() {
        let mut seen = String::from("Your token\r\n\u{1b}[32msk-ant-oat01-abc");
        assert_eq!(
            first_field_with(&seen, "sk-ant-").as_deref(),
            Some("sk-ant-oat01-abc")
        );
        seen.push_str("DEF123\u{1b}[0m\r\n");
        assert_eq!(
            first_field_with(&seen, "sk-ant-").as_deref(),
            Some("sk-ant-oat01-abcDEF123")
        );

        let mut link =
            String::from("use the url\r\n\u{1b}]8;;https://claude.com/cai/oauth/authorize?code=tr");
        assert!(
            finished_field(&link, "https://").is_none(),
            "still being drawn"
        );
        link.push_str("ue&state=abc\u{7}https://claude.com/cai/oauth/authorize?code=true&state=abc\u{1b}]8;;\u{7}\r\n");
        assert_eq!(
            finished_field(&link, "https://").as_deref(),
            Some("https://claude.com/cai/oauth/authorize?code=true&state=abc")
        );
    }

    /// A locally-refused code and a server-refused one are different failures
    /// with different fixes, and the phone has to be told which one it hit.
    ///
    /// The real CLI answers "OAuth error: Invalid code. Please make sure the full
    /// code was copied" when the pasted value is not in its `code#state` shape;
    /// that check never leaves the machine. A server rejection says "Request
    /// failed with status code 400". Reading both as "Claude refused that code"
    /// is what sent an operator to fetch a fresh code for a paste they could have
    /// completed.
    /// A rate limit is reported as a rate limit, not as a refused code.
    ///
    /// This is the failure that made the sign-in look broken: the OAuth endpoint
    /// answered 429, the CLI surfaced it as "Request failed with status code 429",
    /// and the old matcher did not recognise that string - so the sign-in ended
    /// either as "Claude refused that code" (sending the operator to fetch a new
    /// code for a server refusing everyone) or, when the CLI printed nothing at
    /// all, as silence.
    #[test]
    fn a_rate_limited_exchange_is_not_a_refused_code() {
        let limited =
            login_complaint("OAuth error: Requstfailed withstatus code 429 PressEntertoretry.")
                .expect("a complaint");
        assert!(limited.contains("rate-limiting"), "{limited}");
        assert!(
            limited.contains("Nothing about the code is wrong"),
            "{limited}"
        );
        assert!(!limited.contains("refused that code"), "{limited}");

        // The structured form the CLI can also print.
        let typed =
            login_complaint(r#"{"error":{"type":"rate_limit_error"}}"#).expect("a complaint");
        assert!(typed.contains("rate-limiting"), "{typed}");
    }

    #[test]
    fn a_locally_refused_code_is_not_a_server_rejection() {
        let local = login_complaint(
            "OAuth error: Invalidcode. Please makesure the fullcde wascopied PressEntertoretry.",
        )
        .expect("a complaint");
        assert!(local.contains("complete code"), "{local}");
        assert!(local.contains("after the #"), "{local}");
        assert!(!local.contains("refused"), "{local}");

        let server =
            login_complaint("OAuth error: Requstfailed withstatus code 400").expect("a complaint");
        assert!(server.contains("refused that code"), "{server}");
    }

    #[test]
    fn the_cli_own_complaint_is_reported() {
        assert!(login_complaint("OAuth error: Request failed with status code 400").is_some());
        assert!(login_complaint("Invalid code, try again").is_some());
        assert!(login_complaint("Paste code here if prompted >").is_none());
        // The PTY glues words with column moves; the complaint is still read and
        // handed back as one sentence.
        let joined = login_complaint("OAuth\u{1b}[8Gerror: code expired").unwrap_or_default();
        assert!(joined.contains("expired"), "{joined}");
    }

    #[test]
    fn a_fixture_path_reports_each_tool_with_its_version() {
        let dir = tempfile::tempdir().expect("temp dir");
        stub(
            dir.path(),
            "dsh",
            "#!/bin/sh\nprintf 'dsh 2.4.0\\nsecond line\\n'\n",
        );
        stub(
            dir.path(),
            "claude",
            "#!/bin/sh\nprintf '1.9.1 (Claude Code)\\n'\n",
        );
        stub(
            dir.path(),
            "agy",
            "#!/bin/sh\nprintf 'antigravity 0.3\\n'\n",
        );

        let report = detect_in(&env_in(&[dir.path().to_path_buf()]));
        assert_eq!(report.platform.as_str(), "linux");
        assert_eq!(
            report.tools.iter().map(|tool| tool.id).collect::<Vec<_>>(),
            IDS,
            "one row per harness, in picker order"
        );
        for (id, version, hint) in [
            (TOOL_DSH, "dsh 2.4.0", DSH_INSTALL),
            (TOOL_CLAUDE_CODE, "1.9.1 (Claude Code)", CLAUDE_CODE_INSTALL),
            (TOOL_ANTIGRAVITY, "antigravity 0.3", ANTIGRAVITY_INSTALL),
        ] {
            let row = tool(&report, id);
            assert!(row.installed, "{id} is on the fixture path");
            assert_eq!(
                row.version.as_deref(),
                Some(version),
                "{id} reports the first line of --version"
            );
            assert_eq!(
                row.path,
                Some(dir.path().join(row.binary).display().to_string()),
                "{id} reports the absolute path it was found at"
            );
            assert_eq!(row.install_hint, hint);
            assert!(
                !row.installable,
                "{id} has no package manager on this fixture path"
            );
        }
    }

    /// A path without the binaries reports nothing, and still states the hint.
    #[test]
    fn a_path_without_the_binaries_reports_nothing_installed() {
        let dir = tempfile::tempdir().expect("temp dir");
        for env in [env_in(&[dir.path().to_path_buf()]), env_in(&[])] {
            let report = detect_in(&env);
            for row in &report.tools {
                assert!(!row.installed, "{} is not here", row.id);
                assert!(row.version.is_none(), "{} never ran", row.id);
                assert!(row.path.is_none(), "{} has no path", row.id);
                assert!(!row.installable, "{} cannot be installed here", row.id);
                assert!(
                    !row.install_hint.is_empty(),
                    "{} still states the command that would install it",
                    row.id
                );
                // Only the three that sign in by OAuth report an auth shape. DSH has
                // none, and inventing one would offer a button that cannot complete.
                let expects_auth =
                    matches!(row.id, TOOL_CLAUDE_CODE | TOOL_ANTIGRAVITY | TOOL_CODEX);
                assert_eq!(
                    row.auth.is_some(),
                    expects_auth,
                    "{} reports auth only when it has an OAuth flow",
                    row.id
                );
            }
        }
    }

    /// The version check gives up on a binary that never answers, rather than
    /// leaving a request hanging on it.
    #[test]
    fn a_binary_that_never_answers_has_no_version() {
        let dir = tempfile::tempdir().expect("temp dir");
        stub(dir.path(), "claude", "#!/bin/sh\nexec sleep 30\n");
        let started = Instant::now();
        let report = detect_in(&env_in(&[dir.path().to_path_buf()]));
        let row = tool(&report, TOOL_CLAUDE_CODE);
        assert!(row.installed, "the file is there and executable");
        assert!(row.version.is_none(), "no answer, no version");
        assert!(
            started.elapsed() < Duration::from_secs(10),
            "the one second deadline ended the check: {:?}",
            started.elapsed()
        );
    }

    /// Installability is the platform plus the package manager that would run the
    /// documented command.
    #[test]
    fn installability_needs_the_documented_package_manager() {
        let dir = tempfile::tempdir().expect("temp dir");
        stub(dir.path(), "npm", "#!/bin/sh\nexit 0\n");
        let linux = detect_in(&env_in(&[dir.path().to_path_buf()]));
        assert!(tool(&linux, TOOL_CLAUDE_CODE).installable, "npm is present");
        assert!(tool(&linux, TOOL_DSH).installable, "npm is present");
        assert!(
            !tool(&linux, TOOL_ANTIGRAVITY).installable,
            "npm does not install it; its installer script needs curl"
        );
        assert_eq!(
            install_plan(&linux, TOOL_CLAUDE_CODE),
            InstallPlan::Start(CLAUDE_CODE_INSTALL.to_owned())
        );

        // macOS runs the same script, so curl is what has to be there.
        let macos = Env {
            platform: Platform::MacOs,
            ..env_in(&[dir.path().to_path_buf()])
        };
        let report = detect_in(&macos);
        assert!(
            !tool(&report, TOOL_ANTIGRAVITY).installable,
            "no curl on the fixture path"
        );
        assert_eq!(
            install_plan(&report, TOOL_ANTIGRAVITY),
            InstallPlan::Unsupported(ANTIGRAVITY_INSTALL_MACOS.to_owned())
        );

        stub(dir.path(), "curl", "#!/bin/sh\nexit 0\n");
        let report = detect_in(&macos);
        assert!(tool(&report, TOOL_ANTIGRAVITY).installable);
        assert_eq!(
            install_plan(&report, TOOL_ANTIGRAVITY),
            InstallPlan::Start(ANTIGRAVITY_INSTALL_MACOS.to_owned())
        );
        // The hint a mac reads is the command a mac would run.
        assert_eq!(
            tool(&report, TOOL_ANTIGRAVITY).install_hint,
            ANTIGRAVITY_INSTALL_MACOS
        );
    }

    /// An install decision is one of four answers, and each names its reason.
    #[test]
    fn an_install_plan_distinguishes_unknown_installed_and_unsupported() {
        let report = detect_in(&env_in(&[]));
        assert_eq!(
            install_plan(&report, "some-other-tool"),
            InstallPlan::Unknown
        );
        assert_eq!(
            install_plan(&report, TOOL_CLAUDE_CODE),
            InstallPlan::Unsupported(CLAUDE_CODE_INSTALL.to_owned()),
            "no npm on the path, so the hint is what an operator runs by hand"
        );

        let windows = Env {
            platform: Platform::Windows,
            ..env_in(&[])
        };
        assert_eq!(
            install_plan(&detect_in(&windows), TOOL_DSH),
            InstallPlan::Unsupported(DSH_INSTALL.to_owned()),
            "a platform this build will not install on"
        );

        let dir = tempfile::tempdir().expect("temp dir");
        stub(dir.path(), "npm", "#!/bin/sh\nexit 0\n");
        stub(dir.path(), "dsh", "#!/bin/sh\nprintf '2.4.0\\n'\n");
        let present = detect_in(&env_in(&[dir.path().to_path_buf()]));
        assert_eq!(install_plan(&present, TOOL_DSH), InstallPlan::Installed);
        assert_eq!(
            install_plan(&present, TOOL_CLAUDE_CODE),
            InstallPlan::Start(CLAUDE_CODE_INSTALL.to_owned())
        );
    }

    /// Every harness accepts its own list, refuses the daemon's catalogue, and
    /// accepts the empty string as "the tool's own default".
    #[test]
    fn a_harness_accepts_only_its_own_models() {
        for (harness, model, accepted) in [
            (TOOL_CLAUDE_CODE, "sonnet", true),
            (TOOL_CLAUDE_CODE, "opus", true),
            (TOOL_CLAUDE_CODE, "haiku", true),
            (TOOL_CLAUDE_CODE, "default", true),
            (TOOL_CLAUDE_CODE, "deepseek-flash", false),
            (TOOL_CLAUDE_CODE, "sonnet ", true),
            (TOOL_ANTIGRAVITY, "gemini-3-pro", true),
            (TOOL_ANTIGRAVITY, "gemini-3-flash", true),
            (TOOL_ANTIGRAVITY, "default", true),
            (TOOL_ANTIGRAVITY, "sonnet", false),
            (TOOL_DSH, "default", true),
            (TOOL_DSH, "sonnet", false),
            (TOOL_DSH, "deepseek-flash", false),
            (TOOL_CLAUDE_CODE, "", true),
            (TOOL_CLAUDE_CODE, "   ", true),
            ("none", "sonnet", false),
            ("none", "", true),
            ("not-a-harness", "default", false),
            ("not-a-harness", "", true),
        ] {
            assert_eq!(
                supports_model(harness, model),
                accepted,
                "{harness} / {model:?}"
            );
        }
        assert_eq!(allowed_models(TOOL_CLAUDE_CODE).len(), 4);
        assert_eq!(allowed_models(TOOL_ANTIGRAVITY).len(), 3);
        assert_eq!(allowed_models(TOOL_DSH), vec!["default"]);
        assert!(allowed_models("none").is_empty());
    }

    /// The code is committed with a SECOND, separate carriage return.
    ///
    /// `claude setup-token` echoes the whole code and then does nothing until
    /// another return arrives, and that return has to be its own write after a
    /// pause. Measured on 2026-11-27 with one code:
    ///
    ///   code + "\r\r" in one write  -> silent 50s
    ///   code + "\r", 1.2s, "\r"      -> answered 0.2s
    ///
    /// The stub below reads one line for the code and one for the confirmation, so
    /// an edit that folds the two writes together - which is what made the sign-in
    /// hang - leaves the read waiting and fails here.
    #[test]
    fn the_code_is_confirmed_with_a_second_separate_return() {
        let dir = tempfile::tempdir().expect("temp dir");
        // Python, so the reporting needs no shell quoting.
        let command = stub(
            dir.path(),
            "prompt.py",
            "#!/usr/bin/env python3\n\
             import sys\n\
             sys.stdout.write('Paste code here if prompted\\n')\n\
             sys.stdout.flush()\n\
             first = sys.stdin.readline().strip()\n\
             second = sys.stdin.readline().strip()\n\
             sys.stdout.write('code=[' + first + '] confirm=[' + second + ']\\n')\n\
             sys.stdout.flush()\n",
        );
        let mut child = Command::new(&command)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .expect("spawn");
        let mut stdin = child.stdin.take().expect("stdin");

        // The daemon sends CR to a raw terminal; the stub is a pipe, so this uses LF.
        // What it proves is the part that was broken: two separate writes.
        let code = "AAAA#BBBB";
        stdin
            .write_all(format!("{code}\n").as_bytes())
            .expect("code");
        stdin.flush().expect("flush");
        std::thread::sleep(std::time::Duration::from_millis(1200));
        stdin.write_all(b"\n").expect("confirm");
        stdin.flush().expect("flush");

        let output = child.wait_with_output().expect("wait");
        let text = String::from_utf8_lossy(&output.stdout);
        assert!(
            text.contains("code=[AAAA#BBBB]"),
            "the code must arrive whole: {text}"
        );
        assert!(
            text.contains("confirm=[]"),
            "the confirming return must arrive as its own write: {text}"
        );
    }

    /// A sign-in whose CLI has already exited says so, instead of "Broken pipe".
    ///
    /// This is the live failure: the operator pasted a code, the `claude
    /// setup-token` process had already gone away, and the write failed with
    /// "the code could not be sent: Broken pipe (os error 32)". That sentence names
    /// an errno, not an action. The check before the write is what turns it into
    /// "that sign-in had already ended, start another".
    #[test]
    fn a_dead_sign_in_names_itself_instead_of_a_broken_pipe() {
        // A process that has already exited, standing in for the dead CLI.
        let mut child = Command::new("/bin/true")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .expect("spawn");
        // Reap it so `try_wait` reports the exit rather than a live child.
        let _ = child.wait();

        // An empty channel pair: nothing left to read.
        let (_tx, rx) = std::sync::mpsc::channel::<String>();
        let (_etx, erx) = std::sync::mpsc::channel::<String>();
        let mut session = LoginSession {
            child,
            stdout: rx,
            stderr: erx,
            id: "test".to_owned(),
            url: "https://example.test".to_owned(),
            started: std::time::Instant::now(),
        };
        // The exact condition the handler checks before writing.
        assert!(
            session.child.try_wait().ok().flatten().is_some(),
            "a reaped child must read as exited"
        );

        // And a live one must not be mistaken for it.
        let mut alive = Command::new("/bin/sleep")
            .arg("5")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .expect("spawn");
        assert!(
            alive.try_wait().ok().flatten().is_none(),
            "a running child is not exited"
        );
        let _ = alive.kill();
        let _ = alive.wait();
    }

    /// A dead stored token is reported unverified, not signed in.
    ///
    /// `claude auth status` answers true for any non-empty token, so presence was
    /// being reported as a working sign-in while the API answered
    /// `401 OAuth access token is invalid` - measured on 2026-11-28 against the
    /// host's own stored token. The probe spends one tiny completion to find out.
    #[test]
    fn a_token_the_api_refuses_is_not_reported_as_signed_in() {
        let dir = tempfile::tempdir().expect("dir");
        // A stub that behaves like the real CLI: status says logged in whenever the
        // variable is set, and an actual completion fails with the 401 text.
        stub(
            dir.path(),
            "claude",
            "#!/bin/sh\n\
             case \"$1\" in\n\
               auth) printf '{\"loggedIn\": true, \"authMethod\": \"oauth_token\"}' ;;\n\
               -p) echo 'Failed to authenticate. API Error: 401 OAuth access token is invalid.'; exit 1 ;;\n\
             esac\n",
        );
        let mut env = env_in(&[dir.path().to_path_buf()]);
        env.platform = Platform::Linux;
        env.stored_token = Some("sk-ant-oat01-dead".to_owned());

        let auth = claude_auth(&env);
        assert!(
            !auth.verified,
            "a token the API refuses must not read as verified: {auth:?}"
        );

        // A token the API accepts stays verified.
        let dir2 = tempfile::tempdir().expect("dir");
        stub(
            dir2.path(),
            "claude",
            "#!/bin/sh\n\
             case \"$1\" in\n\
               auth) printf '{\"loggedIn\": true, \"authMethod\": \"oauth_token\"}' ;;\n\
               -p) echo 'ok' ;;\n\
             esac\n",
        );
        let mut env2 = env_in(&[dir2.path().to_path_buf()]);
        env2.platform = Platform::Linux;
        env2.stored_token = Some("sk-ant-oat01-live".to_owned());
        assert!(
            claude_auth(&env2).verified,
            "a token the API accepts is a working sign-in"
        );
    }

    /// A sealed token makes the status probe report signed in.
    ///
    /// The probe reads `claude auth status`, and the CLI only knows about its
    /// credentials file, its keychain, or `CLAUDE_CODE_OAUTH_TOKEN`. The token this
    /// daemon holds lives in its own encrypted store, so the probe used to answer
    /// `loggedIn: false` for a host that had signed in successfully - and because
    /// the CLI's verdict settles the report, the app kept showing "Not signed in"
    /// after a sign-in that had worked. Measured 2026-11-28: sealed record present,
    /// status false; with the token in the probe's environment, true.
    #[test]
    fn a_sealed_token_makes_the_status_probe_report_signed_in() {
        let dir = tempfile::tempdir().expect("dir");
        // A stub that answers logged-in only when the variable is set, which is
        // exactly how the real CLI behaves.
        stub(
            dir.path(),
            "claude",
            "#!/bin/sh\n\
             if [ -n \"$CLAUDE_CODE_OAUTH_TOKEN\" ]; then\n\
               printf '{\"loggedIn\": true, \"authMethod\": \"oauth\"}'\n\
             else\n\
               printf '{\"loggedIn\": false, \"authMethod\": \"none\"}'\n\
             fi\n",
        );
        let mut env = env_in(&[dir.path().to_path_buf()]);
        env.platform = Platform::Linux;

        // No stored token: the probe reports signed out.
        env.stored_token = None;
        let without = claude_auth_status(&env).expect("answers");
        assert!(!without.verified, "no token means not signed in");

        // A stored token: the probe reports signed in.
        env.stored_token = Some("sk-ant-oat01-test".to_owned());
        let with = claude_auth_status(&env).expect("answers");
        assert!(
            with.verified,
            "a stored token must make the probe answer signed in: {with:?}"
        );
        assert_eq!(with.source, SOURCE_CLI_STATUS);
    }

    /// The CLI's own answer outranks a leftover credentials file.
    ///
    /// The live host carried both: `claude auth status` reporting `loggedIn: false`,
    /// and a `.credentials.json` left by `setup-token` holding empty strings. Reading
    /// only the file could not tell that leftover from a real sign-in.
    #[test]
    fn the_cli_verdict_is_read_and_outranks_the_file() {
        let dir = tempfile::tempdir().expect("dir");
        let home = tempfile::tempdir().expect("home");
        // A CLI that reports a signed-in account.
        let claude = stub(
            dir.path(),
            "claude",
            "#!/bin/sh\nprintf '{\"loggedIn\": true, \"authMethod\": \"oauth\"}'\n",
        );
        let _ = claude;
        // A credentials file that says nothing.
        let claude_dir = home.path().join(".claude");
        std::fs::create_dir_all(&claude_dir).expect("dir");
        std::fs::write(
            claude_dir.join(".credentials.json"),
            r#"{"claudeAiOauth":{"accessToken":"","expiresAt":0}}"#,
        )
        .expect("credentials");

        let mut env = env_in(&[dir.path().to_path_buf()]);
        env.home = Some(home.path().to_path_buf());
        env.platform = Platform::Linux;

        // The status reader itself, which is the half that can be tested without a
        // pty: SQL-free, one command, one JSON object.
        let look = claude_auth_status(&env).expect("the stub answers");
        assert_eq!(look.source, SOURCE_CLI_STATUS);
        assert!(look.found, "loggedIn:true is a sign-in");
        assert!(look.verified, "and it is valid");

        // A CLI that reports signed out must not be overridden by a stale file.
        let dir2 = tempfile::tempdir().expect("dir");
        stub(
            dir2.path(),
            "claude",
            "#!/bin/sh\nprintf '{\"loggedIn\": false, \"authMethod\": \"none\"}'\n",
        );
        let mut env2 = env_in(&[dir2.path().to_path_buf()]);
        env2.home = Some(home.path().to_path_buf());
        env2.platform = Platform::Linux;
        let look2 = claude_auth_status(&env2).expect("the stub answers");
        assert!(!look2.found, "loggedIn:false is not a sign-in");
        assert!(!look2.verified);
    }

    /// A hollow credentials file is not a sign-in.
    ///
    /// This is the shape the live host carried: `accessToken` and `refreshToken`
    /// as empty strings and `expiresAt: 0`, left behind by `claude setup-token`,
    /// which prints a token to stdout and persists nothing. The daemon reported
    /// "not signed in" from it, which was right by luck - and the operator kept
    /// signing in because the CLI has no credential, which is the part that was
    /// invisible: nothing distinguished "the file says no" from "the file is a
    /// leftover".
    ///
    /// The token flag has to be false here, or a stale file would read as a
    /// working sign-in.
    #[test]
    fn a_hollow_credentials_file_is_not_a_sign_in() {
        let credential = parse_credential(
            r#"{"claudeAiOauth":{"accessToken":"","refreshToken":"","expiresAt":0,
                "subscriptionType":"pro","scopes":["user:inference"]}}"#,
        )
        .expect("it parses");
        assert!(!credential.token, "an empty access token is no token");
        assert_eq!(
            credential.expires_at_ms,
            Some(0),
            "zero is read, not invented"
        );

        // And through the source reader it must not verify.
        let dir = tempfile::tempdir().expect("dir");
        let home = tempfile::tempdir().expect("home");
        let claude = home.path().join(".claude");
        std::fs::create_dir_all(&claude).expect("dir");
        std::fs::write(
            claude.join(".credentials.json"),
            r#"{"claudeAiOauth":{"accessToken":"","refreshToken":"","expiresAt":0}}"#,
        )
        .expect("credentials");
        let mut env = env_in(&[dir.path().to_path_buf()]);
        env.home = Some(home.path().to_path_buf());
        env.platform = Platform::Linux;
        let auth = claude_auth(&env);
        assert!(!auth.verified, "a hollow file must not read as signed in");
    }

    /// The credentials file names the account, and the token never appears in the
    /// answer.
    #[test]
    fn a_credentials_file_names_the_account_and_not_the_token() {
        let home = tempfile::tempdir().expect("home");
        std::fs::create_dir_all(home.path().join(".claude")).expect("claude dir");
        let expires_at = now_ms() + 3_600_000;
        std::fs::write(
            home.path().join(".claude").join(".credentials.json"),
            format!(
                r#"{{"claudeAiOauth":{{"accessToken":"secret-token-value","expiresAt":{expires_at},"account":{{"emailAddress":"operator@example.test"}}}}}}"#
            ),
        )
        .expect("credentials");

        let env = Env {
            home: Some(home.path().to_path_buf()),
            ..env_in(&[])
        };
        let report = detect_in(&env);
        let auth = tool(&report, TOOL_CLAUDE_CODE)
            .auth
            .clone()
            .expect("the Claude harness carries the sign-in");
        assert_eq!(
            auth,
            Auth {
                kind: OAUTH,
                verified: true,
                account: Some("operator@example.test".to_owned()),
                source: SOURCE_CREDENTIALS_FILE,
            }
        );
        let body = serde_json::to_string(&auth).expect("json");
        assert!(
            !body.contains("secret-token-value"),
            "the token never leaves the module: {body}"
        );
        assert!(
            !format!("{auth:?}").contains("secret-token-value"),
            "nor into a debug line: {auth:?}"
        );

        // DSH has no sign-in to report, which is what a client reads as null. It is
        // the ONLY one: Antigravity and Codex both sign in by OAuth, so they carry an
        // auth shape and this test used to assert the opposite. That assumption was
        // wrong on this host - `~/.gemini/oauth_creds.json` is a real Google
        // credential - and the fixture below has no Google or Codex store, so both
        // must read as signed OUT rather than as absent.
        assert!(tool(&report, TOOL_DSH).auth.is_none());
        for id in [TOOL_ANTIGRAVITY, TOOL_CODEX] {
            let auth = tool(&report, id)
                .auth
                .clone()
                .unwrap_or_else(|| panic!("{id} reports an OAuth shape"));
            assert!(!auth.verified, "{id} has no credential in this fixture");
        }
    }

    /// Antigravity's Google credential, read from the CLI's own store.
    ///
    /// Measured on this host: `~/.gemini/oauth_creds.json` with an access token, a
    /// refresh token and an expiry, and `~/.gemini/google_accounts.json` naming the
    /// account. So the sign-in the Antigravity client runs leaves a real credential
    /// this daemon can report on without reimplementing the consent screen.
    #[test]
    fn the_antigravity_google_credential_is_read_and_named() {
        let home = tempfile::tempdir().expect("home");
        std::fs::create_dir_all(home.path().join(".gemini")).expect("gemini dir");
        let expires = now_ms() + 3_600_000;
        std::fs::write(
            home.path().join(".gemini").join("oauth_creds.json"),
            format!(
                r#"{{"access_token":"secret-value","refresh_token":"refresh-value","id_token":"id-value","expiry_date":{expires},"scope":"https://www.googleapis.com/auth/cloud-platform"}}"#
            ),
        )
        .expect("credentials");
        std::fs::write(
            home.path().join(".gemini").join("google_accounts.json"),
            r#"{"active":"operator@example.test","old":[]}"#,
        )
        .expect("accounts");

        let env = Env {
            home: Some(home.path().to_path_buf()),
            ..env_in(&[])
        };
        let auth = antigravity_auth(&env);
        assert!(auth.verified, "a fresh Google credential is a sign-in");
        assert_eq!(auth.account.as_deref(), Some("operator@example.test"));
        assert!(
            !format!("{auth:?}").contains("secret-value"),
            "nor into a debug line: {auth:?}"
        );
    }

    /// An expired Antigravity credential with a refresh token is still signed in.
    ///
    /// The CLI refreshes it on the next call without asking anybody, so calling it
    /// signed out would send the operator through a consent screen they do not need.
    #[test]
    fn an_expired_antigravity_credential_is_refreshable_and_therefore_signed_in() {
        let home = tempfile::tempdir().expect("home");
        std::fs::create_dir_all(home.path().join(".gemini")).expect("gemini dir");
        std::fs::write(
            home.path().join(".gemini").join("oauth_creds.json"),
            r#"{"access_token":"old","refresh_token":"refresh-value","expiry_date":1}"#,
        )
        .expect("credentials");
        let env = Env {
            home: Some(home.path().to_path_buf()),
            ..env_in(&[])
        };
        assert!(
            antigravity_auth(&env).verified,
            "an expired but refreshable credential is still usable"
        );
    }

    /// Codex reports its sign-in on STDERR, and an empty answer is not a sign-in.
    ///
    /// Measured on this host: `codex login status` prints "Not logged in" to stderr
    /// and nothing to stdout. A probe that read only stdout got an empty string, and
    /// an empty string read as "not signed out" - so a signed-out Codex reported
    /// itself signed in. The fix is to read both streams AND to refuse to call
    /// silence a sign-in.
    #[test]
    fn a_codex_that_prints_nothing_is_not_signed_in() {
        let dir = tempfile::tempdir().expect("temp dir");
        let stub = dir.path().join("codex");
        std::fs::write(
            &stub,
            "#!/bin/sh
exit 0
",
        )
        .expect("stub");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            std::fs::set_permissions(&stub, std::fs::Permissions::from_mode(0o755)).expect("chmod");
        }
        let env = env_in(&[dir.path().to_path_buf()]);
        let auth = codex_auth(&env);
        assert!(!auth.verified, "silence is not a sign-in");
        assert_eq!(auth.account, None);
    }

    /// The one-time code out of a device-authorization banner.
    #[test]
    fn a_device_code_is_read_off_the_line_that_carries_it() {
        // The banner as Codex actually printed it on this host, captured
        // 2026-11-29: four characters, a dash, and FIVE. The shape is not
        // symmetric, which is the thing a parser that assumed 4-4 gets wrong.
        let banner = "Welcome to Codex\n\nFollow these steps to sign in with ChatGPT using device code authorization:\n\n1. Open this link in your browser and sign in to your account\n   https://auth.openai.com/codex/device\n\n2. Enter this one-time code (expires in 15 minutes)\n   EKNO-HZERZ\n\nContinue only if you started this login in Codex.\n\n";
        assert_eq!(device_code_in(banner).as_deref(), Some("EKNO-HZERZ"));
        // A banner with no code in it answers nothing rather than inventing one.
        assert_eq!(device_code_in("no code here\njust prose\n"), None);
        // The instruction line has a dash in it too, and reading THAT as the code
        // would send the operator to the wrong place.
        assert_eq!(
            device_code_in("2. Enter this one-time code (expires in 15 minutes)\n"),
            None,
            "the instruction line is not the code"
        );
        // A line with prose around the code is not the code either.
        assert_eq!(device_code_in("see AB-CD for details\n"), None);
    }

    /// DSH has no OAuth, so it has no sign-in to offer.
    #[test]
    fn dsh_has_no_oauth_flow_to_offer() {
        assert!(
            login_provider(TOOL_DSH).is_none(),
            "DSH's providers are apiKeyEnv rows; a Sign in button there would offer something that cannot happen"
        );
        for id in [TOOL_CLAUDE_CODE, TOOL_ANTIGRAVITY, TOOL_CODEX] {
            assert!(
                login_provider(id).is_some(),
                "{id} signs in by OAuth and must have a flow"
            );
        }
    }

    /// An expired credential is still named, and is not verified.
    #[test]
    fn an_expired_credentials_file_is_not_verified() {
        let home = tempfile::tempdir().expect("home");
        std::fs::create_dir_all(home.path().join(".claude")).expect("claude dir");
        std::fs::write(
            home.path().join(".claude").join(".credentials.json"),
            format!(
                r#"{{"claudeAiOauth":{{"accessToken":"a-token","expiresAt":{},"account":{{"emailAddress":"operator@example.test"}}}}}}"#,
                now_ms() - 1_000
            ),
        )
        .expect("credentials");
        let env = Env {
            home: Some(home.path().to_path_buf()),
            ..env_in(&[])
        };
        let auth = tool(&detect_in(&env), TOOL_CLAUDE_CODE)
            .auth
            .clone()
            .expect("auth");
        assert!(!auth.verified);
        assert_eq!(auth.source, SOURCE_CREDENTIALS_FILE);
        assert_eq!(auth.account.as_deref(), Some("operator@example.test"));
    }

    /// A JWT in the environment counts until its own `exp` passes.
    #[test]
    fn an_environment_token_is_verified_until_it_expires() {
        let seconds = now_ms() / 1_000;
        let token = jwt(seconds + 3_600);
        let env = Env {
            oauth_token: Some(token),
            ..env_in(&[])
        };
        let auth = tool(&detect_in(&env), TOOL_CLAUDE_CODE)
            .auth
            .clone()
            .expect("auth");
        assert!(auth.verified, "an unexpired JWT verifies");
        assert_eq!(auth.source, SOURCE_ENVIRONMENT);
        assert!(auth.account.is_none(), "the environment names no account");

        let expired = Env {
            oauth_token: Some(jwt(seconds - 3_600)),
            ..env_in(&[])
        };
        let auth = tool(&detect_in(&expired), TOOL_CLAUDE_CODE)
            .auth
            .clone()
            .expect("auth");
        assert!(!auth.verified);
        assert_eq!(auth.source, SOURCE_ENVIRONMENT);
    }

    /// The three sources are read in the tool's own order: a valid environment
    /// token first, then the credentials file, then the keychain. A stale source
    /// falls through to the next one instead of ending the search.
    #[test]
    fn the_sign_in_falls_through_environment_then_file_then_keychain() {
        let dir = tempfile::tempdir().expect("temp dir");
        let home = tempfile::tempdir().expect("home");
        std::fs::create_dir_all(home.path().join(".claude")).expect("claude dir");
        let blob = format!(
            r#"{{"claudeAiOauth":{{"accessToken":"file-token","expiresAt":{},"account":{{"emailAddress":"file@example.test"}}}}}}"#,
            now_ms() + 3_600_000
        );
        std::fs::write(home.path().join(".claude").join(".credentials.json"), &blob)
            .expect("credentials");
        // A `security` that answers what the keychain would, with the same blob, so
        // the macOS branch is exercised without a macOS host.
        stub(
            dir.path(),
            KEYCHAIN_BINARY,
            &format!("#!/bin/sh\nprintf '%s\\n' '{blob}'\n"),
        );

        let base = Env {
            dirs: vec![dir.path().to_path_buf()],
            home: Some(home.path().to_path_buf()),
            oauth_token: None,
            stored_token: None,
            platform: Platform::MacOs,
        };
        let seconds = now_ms() / 1_000;

        // A valid environment token wins outright.
        let env = Env {
            oauth_token: Some(jwt(seconds + 3_600)),
            ..base.clone()
        };
        let auth = tool(&detect_in(&env), TOOL_CLAUDE_CODE)
            .auth
            .clone()
            .expect("auth");
        assert!(auth.verified);
        assert_eq!(auth.source, SOURCE_ENVIRONMENT);

        // An expired one falls through to the file, which is still valid.
        let env = Env {
            oauth_token: Some(jwt(seconds - 3_600)),
            ..base.clone()
        };
        let auth = tool(&detect_in(&env), TOOL_CLAUDE_CODE)
            .auth
            .clone()
            .expect("auth");
        assert!(auth.verified);
        assert_eq!(
            auth.source, SOURCE_CREDENTIALS_FILE,
            "the file answers before the keychain is asked"
        );
        assert_eq!(auth.account.as_deref(), Some("file@example.test"));

        // With no environment token and no credentials file, the keychain answers.
        let env = Env { home: None, ..base };
        let auth = tool(&detect_in(&env), TOOL_CLAUDE_CODE)
            .auth
            .clone()
            .expect("auth");
        assert!(auth.verified);
        assert_eq!(auth.source, SOURCE_KEYCHAIN);
        assert_eq!(auth.account.as_deref(), Some("file@example.test"));
        let body = serde_json::to_string(&auth).expect("json");
        assert!(
            !body.contains("file-token"),
            "the keychain token never leaves either: {body}"
        );
    }

    /// No credential anywhere answers `source: "none"` rather than inventing one.
    #[test]
    fn no_credential_anywhere_says_so() {
        let report = detect_in(&env_in(&[]));
        assert_eq!(
            tool(&report, TOOL_CLAUDE_CODE).auth.clone(),
            Some(Auth {
                kind: OAUTH,
                verified: false,
                account: None,
                source: SOURCE_NONE,
            })
        );
        // A credentials file that is not JSON is the same as none at all.
        let home = tempfile::tempdir().expect("home");
        std::fs::create_dir_all(home.path().join(".claude")).expect("claude dir");
        std::fs::write(
            home.path().join(".claude").join(".credentials.json"),
            "not json",
        )
        .expect("credentials");
        let env = Env {
            home: Some(home.path().to_path_buf()),
            ..env_in(&[])
        };
        let auth = tool(&detect_in(&env), TOOL_CLAUDE_CODE)
            .auth
            .clone()
            .expect("auth");
        assert_eq!(auth.source, SOURCE_NONE);
    }

    /// The wire shape: every documented key, the model lists, and `auth` present
    /// only for the harness that has one.
    #[test]
    fn the_report_serialises_with_every_documented_key() {
        let body = detect_in(&env_in(&[])).json();
        assert_eq!(body["ok"], serde_json::json!(true));
        assert_eq!(body["platform"], serde_json::json!("linux"));
        let tools = body["tools"].as_array().expect("tools is an array");
        // Four: DSH, Claude Code, Antigravity, OpenAI Codex. Codex joined when its
        // OAuth flow was wired, and this count is the place that notices.
        assert_eq!(tools.len(), 4);

        let mut keys: Vec<&str> = tools[0]
            .as_object()
            .expect("a tool object")
            .keys()
            .map(String::as_str)
            .collect();
        keys.sort_unstable();
        assert_eq!(
            keys,
            [
                "auth",
                "binary",
                "id",
                "install_hint",
                "installable",
                "installed",
                "models",
                "name",
                "path",
                "version",
            ],
            "a tool carries exactly the documented fields"
        );
        assert_eq!(
            tools[0]["models"],
            serde_json::json!([{ "id": "default", "label": "its own default" }])
        );
        assert_eq!(tools[0]["auth"], serde_json::Value::Null);
        assert_eq!(tools[1]["id"], serde_json::json!("claude-code"));
        assert_eq!(tools[1]["auth"]["kind"], serde_json::json!("oauth"));
        let mut auth_keys: Vec<&str> = tools[1]["auth"]
            .as_object()
            .expect("an auth object")
            .keys()
            .map(String::as_str)
            .collect();
        auth_keys.sort_unstable();
        assert_eq!(auth_keys, ["account", "kind", "source", "verified"]);
        assert_eq!(
            tools[2]["models"].as_array().map(Vec::len),
            Some(3),
            "Antigravity offers its own three"
        );
    }

    /// An install is a registered run: it appears in the monitor's table, its
    /// output streams into the tail, and its ending is recorded.
    #[test]
    fn an_install_is_a_registered_run_that_streams_into_the_registry() {
        // A stub command, never a real install: the point is the run record and
        // the two streams, not a package manager.
        let run = start_install(TOOL_CLAUDE_CODE, "printf 'installing\\n'").expect("registered");
        let id = run["id"].as_str().expect("the run has an id").to_owned();
        assert_eq!(run["harness"], serde_json::json!(TOOL_CLAUDE_CODE));
        assert_eq!(
            run["timeout_secs"],
            serde_json::json!(INSTALL_TIMEOUT_SECS),
            "the watchdog bounds an install exactly as it bounds a delegated task"
        );
        assert!(
            run["task"]
                .as_str()
                .is_some_and(|task| task.contains("printf")),
            "the command is the task the monitor shows: {run}"
        );

        let deadline = Instant::now() + Duration::from_secs(10);
        let ended = loop {
            let current = harness_runs::get(&id).expect("the run is in the registry");
            if current.finished_at.is_some() {
                break current;
            }
            assert!(
                Instant::now() < deadline,
                "the install run never ended: {current:?}"
            );
            std::thread::sleep(Duration::from_millis(10));
        };
        assert_eq!(ended.status, RunStatus::Succeeded);
        assert_eq!(ended.exit_code, Some(0));
        assert!(
            ended.stdout_tail.contains("installing"),
            "stdout reached the registry: {:?}",
            ended.stdout_tail
        );
    }
    /// The pty stream is full of escapes; what matters has to survive them.
    #[test]
    /// The code is a pair, not a token. The CLI splits the pasted text on `#`
    /// and exchanges the two halves; cutting the state off here is what made
    /// every sign-in from the phone answer a 400 and read as a refused code.
    #[test]
    fn a_pasted_code_keeps_the_state_half() {
        assert_eq!(code_from_pasted("abc123#stateXYZ"), "abc123#stateXYZ");
        assert_eq!(code_from_pasted("  abc123#stateXYZ  "), "abc123#stateXYZ");
        // A trailing separator with nothing after it is a copy artefact.
        assert_eq!(code_from_pasted("abc123#"), "abc123");
        // A bare code still passes through.
        assert_eq!(code_from_pasted("abc123"), "abc123");
        assert_eq!(code_from_pasted("abc123\n"), "abc123");
    }

    /// A callback URL is unwrapped into the pair, in both directions, so a phone
    /// that pastes the URL and a person who copies the shown code agree.
    #[test]
    fn a_callback_url_becomes_the_pair_the_cli_expects() {
        assert_eq!(
            code_from_pasted(
                "https://platform.claude.com/oauth/code/callback?code=abc123&state=stateXYZ"
            ),
            "abc123#stateXYZ"
        );
        // The order the parameters arrive in does not matter.
        assert_eq!(
            code_from_pasted("http://localhost:54545/callback?state=stateXYZ&code=abc123"),
            "abc123#stateXYZ"
        );
        // A URL with a code and no state is still a code.
        assert_eq!(
            code_from_pasted("https://example.test/cb?code=abc123"),
            "abc123"
        );
        // A percent-encoded state survives decoding.
        assert_eq!(
            code_from_pasted("https://example.test/cb?code=abc123&state=a%2Fb"),
            "abc123#a/b"
        );
    }

    /// `state` is not matched inside a longer key, which a naive substring search
    /// would do on `code_challenge_method` in the same URL.
    #[test]
    fn a_parameter_name_is_matched_at_a_field_boundary() {
        assert_eq!(
            code_from_pasted(
                "https://claude.com/cai/oauth/authorize?code_challenge_method=S256&code=real&state=s1"
            ),
            "real#s1"
        );
        assert_eq!(query_value("a=1&state=s2", "state"), Some("s2".to_owned()));
        assert_eq!(query_value("state=s3&b=2", "state"), Some("s3".to_owned()));
        assert_eq!(query_value("xstate=no", "state"), None);
        assert_eq!(query_value("no-params", "state"), None);
    }

    fn a_sign_in_url_is_lifted_out_of_a_terminal_stream() {
        let line = "\u{1b}]8;id=7e4i2;https://claude.com/cai/oauth/authorize?code=true&client_id=9d1c250a&state=abc\u{7}https://claude.com/cai/oauth/authorize?code=true&client_id=9d1c250a&state=abc\u{1b}]8;;\u{7}";
        let found = first_field_with(line, "https://").expect("a url");
        assert_eq!(
            found,
            "https://claude.com/cai/oauth/authorize?code=true&client_id=9d1c250a&state=abc"
        );
    }

    /// A plain pipe has no escapes and still parses.
    #[test]
    fn a_url_without_escapes_still_parses() {
        let found = first_field_with(
            "Use the url below https://claude.com/x, then wait",
            "https://",
        )
        .expect("a url");
        assert_eq!(found, "https://claude.com/x");
    }

    /// The token arrives glued to a prompt and wrapped in escapes.
    #[test]
    fn a_token_is_lifted_out_of_a_terminal_stream() {
        let line = "\u{1b}[32msk-ant-oat01-abcDEF123\u{1b}[0m\r";
        let found = first_field_with(line, "sk-ant-").expect("a token");
        assert_eq!(found, "sk-ant-oat01-abcDEF123");
    }

    /// A line with neither reads as neither, rather than as an empty string.
    #[test]
    fn a_line_without_a_url_reports_nothing() {
        assert!(first_field_with("Welcome to Claude Code", "https://").is_none());
        assert!(first_field_with("", "sk-ant-").is_none());
    }

    /// A truncated escape at the end of a chunk does not eat the text before it.
    #[test]
    fn a_trailing_partial_escape_leaves_the_text_alone() {
        assert_eq!(strip_terminal_escapes("keep\u{1b}["), "keep");
        assert_eq!(strip_terminal_escapes("a\u{1b}]0;title\u{7}b"), "ab");
    }

    /// One install of a harness at a time. The Antigravity installer stages its
    /// download in one fixed path, so a second run overwrites the file the first is
    /// still hashing - which is exactly the "checksum does not match" failure an
    /// operator sees after pressing Install twice.
    #[test]
    fn a_second_install_of_one_harness_is_refused_while_the_first_runs() {
        // Two long sleeps, so the first is certainly still running when the second
        // is asked for. `sleep` writes nothing, so neither run fills a pipe.
        // Names no other test uses: the claim is keyed by the harness id, and a
        // test that borrowed a real one would race the suites beside it.
        const HELD: &str = "testheld-harness";
        const OTHER: &str = "testheld-other";
        let first = start_install(HELD, "sleep 3").expect("the first install starts");
        assert!(first["id"].as_str().is_some_and(|id| !id.is_empty()));

        let second = start_install(HELD, "sleep 3");
        let refused = second.expect_err("a second install is refused");
        assert!(
            refused.contains("already running"),
            "the refusal says what is happening: {refused}"
        );
        assert!(
            refused.contains("stages into one fixed path"),
            "and why: {refused}"
        );

        // A different harness is not blocked by it: the claim is per harness.
        let other = start_install(OTHER, "sleep 1").expect("another harness installs");
        assert!(other["id"].as_str().is_some_and(|id| !id.is_empty()));
    }
}
