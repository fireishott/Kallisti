//! Providers: more than one endpoint.
//!
//! Until now the daemon had exactly one provider, described by three loose
//! settings rows. That is enough for a chat box and not enough for a platform:
//! an auxiliary role that wants a vision model on a different endpoint has
//! nowhere to point.
//!
//! This module is the registry: a list of providers, each with a name, an
//! endpoint and a key *reference*, and one of them marked primary. The rows that
//! described the original provider are still read, so an existing install keeps
//! working: they seed a `default` entry on first use.
//!
//! Two rules carried over from the rest of the daemon. A key is a reference
//! (`env:NAME`), never a value, so nothing secret can be written here. And a
//! registry that does not parse is refused rather than repaired silently: an
//! operator who typed an endpoint wants to know it was not understood.

use serde::{Deserialize, Serialize};

/// The `settings` row that holds the registry, as JSON.
pub const SETTING_REGISTRY: &str = "providers.registry";

/// The `settings` row naming the primary provider id.
pub const SETTING_PRIMARY: &str = "providers.primary";

/// The id the legacy settings rows seed.
pub const DEFAULT_ID: &str = "default";

/// The most providers the registry may hold.
pub const MAX_PROVIDERS: usize = 16;

/// One configured endpoint.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Provider {
    /// Stable id, used by auxiliary roles to point at this provider.
    pub id: String,
    /// What the operator reads.
    pub name: String,
    /// The OpenAI-compatible base URL.
    pub base_url: String,
    /// The `env:NAME` reference the key is read from.
    pub key_ref: String,
    /// Which request shape this endpoint speaks, when it is not the default.
    ///
    /// `None` means the OpenAI shape, which is every entry that existed before
    /// this field did. An entry names `messages` for a gateway whose Claude
    /// models only answer in the Anthropic shape; the model's own declared
    /// endpoint decides per turn when the catalogue publishes one, and this is
    /// the fallback for a catalogue that publishes nothing.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub dialect: Option<String>,
    /// Whether this endpoint separates its chain of thought from the answer
    /// when asked to.
    ///
    /// `None` means "do not ask", which is what every entry that existed before
    /// this field did. An entry sets `true` for a deployment that inlines its
    /// reasoning into the answer unless the request says otherwise - MiniMax
    /// does this by default - so the daemon asks for the split and the thinking
    /// lands in the reasoning channel instead of the reply. It is off by default
    /// because a gateway that does not know the field may refuse the request,
    /// and one compatibility flag is not worth a 400 on somebody else's server.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reasoning_split: Option<bool>,
    /// Whether this endpoint is the vendor's own API rather than a gateway.
    ///
    /// `None` sends exactly the bytes every entry sent before this field
    /// existed: a bearer token and no vendor headers. An entry sets `true` for
    /// a direct deployment, which adds `anthropic-version`/`anthropic-beta` on
    /// the Messages dialect and the Antigravity `User-Agent` on its own. The
    /// header choice is a property of the deployment and never inferred from
    /// the dialect: a gateway in front of Claude wants the body and none of
    /// those headers.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub direct: Option<bool>,
    /// The cloud project an Antigravity entry is billed to.
    ///
    /// `None` on every other dialect. Antigravity's `v1internal` body requires
    /// one, and a login discovers it, so an entry whose account has never
    /// onboarded leaves this empty and the first turn says so by name rather
    /// than the endpoint answering an opaque 400.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub project: Option<String>,
    /// The header this endpoint wants on every request, when it wants one.
    ///
    /// Some endpoints require a session identifier so their prompt cache can
    /// tell one conversation's requests from another's. The NAME is declared
    /// here; the VALUE travels with the request, because it is a property of
    /// the conversation and not of the endpoint.
    ///
    /// `None` sends exactly the bytes every entry sent before this field
    /// existed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session_header: Option<String>,
}

/// Why a registry could not be used.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RegistryError {
    /// What the operator should fix.
    pub message: String,
}

impl RegistryError {
    fn new(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
        }
    }
}

/// Parse and validate a registry document.
///
/// # Errors
///
/// [`RegistryError`] naming the provider and the field that is wrong.
/// Whether a base URL points at a machine the operator owns.
///
/// The Studio answers on a LAN address and a loopback or tailnet name is the same
/// kind of endpoint. A hosted provider is a public name, so a frontier turn never
/// matches and keeps its behaviour exactly.
///
/// Two things ask this: a local model's turn is held to what a tool result showed
/// it, and a local model's turn is free. Both are about the same thing - whether
/// the model runs on hardware the operator owns - so the rule lives here.
#[must_use]
pub fn is_local_endpoint(base_url: &str) -> bool {
    let rest = base_url
        .split_once("://")
        .map_or(base_url, |(_, rest)| rest);
    let host = rest
        .split(['/', ':'])
        .next()
        .unwrap_or("")
        .to_ascii_lowercase();
    if host == "localhost" || host.ends_with(".ts.net") || host.ends_with(".local") {
        return true;
    }
    let octets: Vec<u8> = host
        .split('.')
        .filter_map(|part| part.parse::<u8>().ok())
        .collect();
    if octets.len() != 4 || host.split('.').count() != 4 {
        return false;
    }
    matches!(
        (octets[0], octets[1]),
        (10, _) | (127, _) | (192, 168) | (172, 16..=31)
    )
}

pub fn parse(raw: &str) -> Result<Vec<Provider>, RegistryError> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Ok(Vec::new());
    }
    let providers: Vec<Provider> = serde_json::from_str(trimmed).map_err(|error| {
        RegistryError::new(format!(
            "the provider list must be a JSON array of {{\"id\", \"name\", \"base_url\", \"key_ref\"}} objects: {error}"
        ))
    })?;
    validate(&providers)?;
    Ok(providers)
}

/// Check every entry, and the set as a whole.
///
/// # Errors
///
/// [`RegistryError`] for the first problem found.
pub fn validate(providers: &[Provider]) -> Result<(), RegistryError> {
    if providers.len() > MAX_PROVIDERS {
        return Err(RegistryError::new(format!(
            "{} providers is more than the {MAX_PROVIDERS} this build will store",
            providers.len()
        )));
    }
    let mut seen: Vec<&str> = Vec::new();
    for provider in providers {
        validate_one(provider)?;
        if seen.contains(&provider.id.as_str()) {
            return Err(RegistryError::new(format!(
                "two providers share the id {}",
                provider.id
            )));
        }
        seen.push(&provider.id);
    }
    Ok(())
}

/// One entry's problem, and which form field it belongs to.
///
/// A registry is edited by an operator through a form, and a refusal that says
/// "the id must be lowercase" without saying *which* box to fix is the kind of
/// message that sends somebody hunting. The rule for what is acceptable lives in
/// [`check_entry`] and is the only copy: [`RegistryError`] carries the sentence
/// and this carries the field, and they are produced together.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FieldProblem {
    /// The form field the sentence belongs to.
    pub field: &'static str,
    /// What the operator should fix.
    pub message: String,
}

/// Check one entry, naming the field at fault.
///
/// # Errors
///
/// [`FieldProblem`] for the first problem found.
pub fn check_entry(provider: &Provider) -> Result<(), FieldProblem> {
    validate_one(provider).map_err(|error| {
        let field = if provider.id.trim().is_empty()
            || !provider
                .id
                .chars()
                .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-' || c == '_')
        {
            "provider_id"
        } else if provider.name.trim().is_empty() {
            "provider_name"
        } else if !(provider.base_url.starts_with("http://")
            || provider.base_url.starts_with("https://"))
            || provider.base_url.contains(char::is_whitespace)
        {
            "provider_base_url"
        } else if !is_key_reference(&provider.key_ref) {
            "provider_key_ref"
        } else {
            "provider_dialect"
        };
        FieldProblem {
            field,
            message: error.message,
        }
    })
}

/// Check one entry.
fn validate_one(provider: &Provider) -> Result<(), RegistryError> {
    if provider.id.trim().is_empty() {
        return Err(RegistryError::new("every provider needs an id"));
    }
    if !provider
        .id
        .chars()
        .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-' || c == '_')
    {
        return Err(RegistryError::new(format!(
            "the id `{}` must be lowercase letters, digits, hyphen or underscore",
            provider.id
        )));
    }
    if provider.name.trim().is_empty() {
        return Err(RegistryError::new(format!("{} needs a name", provider.id)));
    }
    if !(provider.base_url.starts_with("http://") || provider.base_url.starts_with("https://")) {
        return Err(RegistryError::new(format!(
            "{} needs a base URL starting http:// or https://, not `{}`",
            provider.id, provider.base_url
        )));
    }
    if provider.base_url.contains(char::is_whitespace) {
        return Err(RegistryError::new(format!(
            "{} has a base URL with a space in it",
            provider.id
        )));
    }
    if !is_key_reference(&provider.key_ref) {
        return Err(RegistryError::new(format!(
            "{} needs a key reference like `env:NAME` or `token:NAME`, and never the key itself",
            provider.id
        )));
    }
    if let Some(dialect) = provider.dialect.as_deref() {
        let known = ["chat_completions", "messages", "antigravity"];
        if !known.contains(&dialect.trim()) {
            return Err(RegistryError::new(format!(
                "{} names the dialect `{}`; this build speaks {}",
                provider.id,
                dialect.trim(),
                known.join(" and ")
            )));
        }
    }
    if let Some(header) = provider.session_header.as_deref() {
        let trimmed = header.trim();
        if trimmed.is_empty() {
            return Err(RegistryError::new(format!(
                "{} names an empty session header",
                provider.id
            )));
        }
        if !trimmed.chars().all(|c| c.is_ascii_graphic() && c != ':') {
            return Err(RegistryError::new(format!(
                "{} names the session header `{}`, which is not a header name",
                provider.id, trimmed
            )));
        }
    }
    Ok(())
}

/// The dialect one registry entry declares, as the provider vocabulary spells
/// it. An unknown or absent value is the OpenAI shape, which is what every
/// deployment used before the field existed.
#[must_use]
pub fn dialect_of(provider: &Provider) -> core_domain::ApiDialect {
    provider
        .dialect
        .as_deref()
        .map(core_domain::ApiDialect::parse)
        .unwrap_or(core_domain::ApiDialect::ChatCompletions)
}

/// Whether one registry entry asks its endpoint to split reasoning from the
/// answer. An absent value asks for nothing, which is what every entry written
/// before the field existed did.
#[must_use]
pub fn reasoning_split_of(provider: &Provider) -> bool {
    provider.reasoning_split.unwrap_or(false)
}

/// Whether a string is an `env:NAME` reference.
///
/// The same rule the onboarding step applies: a reference travels, a value does
/// not, and a value in this field is refused rather than quietly used as a name.
#[must_use]
pub fn is_env_reference(raw: &str) -> bool {
    let Some(name) = raw.trim().strip_prefix("env:") else {
        return false;
    };
    !name.is_empty()
        && name
            .chars()
            .all(|c| c.is_ascii_uppercase() || c.is_ascii_digit() || c == '_')
}

/// Whether a string is a key reference this build can resolve: an environment
/// variable name or a stored grant.
///
/// The rule for `env:` is unchanged from build 107 and is still enforced by
/// [`is_env_reference`]: a reference travels, a value does not. `token:` names a
/// grant the daemon itself sealed after a browser login, and the character set
/// is [`core_domain::SecretRef::token`]'s, so a name can never become a path
/// traversal into another file in the store.
#[must_use]
pub fn is_key_reference(raw: &str) -> bool {
    let trimmed = raw.trim();
    if let Some(name) = trimmed.strip_prefix(core_domain::TOKEN_REF_PREFIX) {
        return core_domain::SecretRef::token(name).is_ok();
    }
    is_env_reference(trimmed)
}

/// The environment variable a pasted key for `provider_id` is sealed under.
///
/// Deterministic and derived from the id alone, so pasting again replaces the
/// same line instead of growing the file. Two ids that differ only by `-` versus
/// `_` sanitise to the same name; ids are validated lowercase-alnum plus those two
/// characters, so that pair is the only collision this can produce and it is
/// visible in the resulting variable name.
#[must_use]
pub fn sealed_env_name(provider_id: &str) -> String {
    let mut name: String = provider_id
        .chars()
        .map(|c| {
            let upper = c.to_ascii_uppercase();
            if upper.is_ascii_uppercase() || upper.is_ascii_digit() {
                upper
            } else {
                '_'
            }
        })
        .collect();
    if name.is_empty() || name.starts_with(|c: char| c.is_ascii_digit()) {
        name.insert_str(0, "P_");
    }
    name.push_str("_API_KEY");
    name
}

/// Whether a pasted value can be written to an environment file unquoted.
///
/// `eris.env` is a systemd `EnvironmentFile`: a value is taken literally, but
/// quotes and backslashes have meaning and a `#` at the start of a line starts a
/// comment. Rather than escape and hope, this accepts the character set every
/// real key uses and refuses the rest with a sentence that says what to do
/// instead.
fn pasted_key_is_writable(value: &str) -> bool {
    !value.is_empty()
        && value.len() <= 512
        && value.chars().all(|c| {
            c.is_ascii_alphanumeric()
                || matches!(c, '-' | '_' | '.' | ':' | '/' | '+' | '=' | '~' | '@')
        })
}

/// The longest value the environment editor will write.
///
/// A key is a few dozen characters and a certificate is a few kilobytes; anything
/// past this is a paste accident, and `eris.env` is read by systemd at every start.
pub const ENV_VALUE_LIMIT: usize = 8 * 1024;

/// The longest name the environment editor will write.
pub const ENV_NAME_LIMIT: usize = 64;

/// Names an operator form may not write.
///
/// `eris.env` is a systemd `EnvironmentFile`, so a line here is a line in the
/// daemon's own environment at the next start. These are the ones that would
/// change how the daemon itself runs rather than give a tool a credential: the
/// shell's own identity, the loader, the logging filter, and every name this
/// build reads for its own configuration.
const RESERVED_ENV_NAMES: &[&str] = &[
    "PATH",
    "HOME",
    "USER",
    "LOGNAME",
    "SHELL",
    "PWD",
    "OLDPWD",
    "TERM",
    "TMPDIR",
    "LANG",
    "LC_ALL",
    "RUST_LOG",
    "RUST_BACKTRACE",
    "RUST_MIN_STACK",
    "XDG_RUNTIME_DIR",
    "XDG_CONFIG_HOME",
    "XDG_DATA_HOME",
    "XDG_STATE_HOME",
];

/// Why an operator form's name or value was refused.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EnvRefusal {
    /// The field the refusal is about.
    pub field: &'static str,
    /// One sentence a person can act on.
    pub message: String,
}

/// Whether one name is writable through the environment editor.
///
/// A name has to be something a shell would export and this daemon would not read
/// for itself: letters, digits and underscore, not starting with a digit, and not
/// one of the reserved ones or a prefix that belongs to this build.
#[must_use]
pub fn env_name_refusal(name: &str) -> Option<EnvRefusal> {
    let refusal = |message: String| {
        Some(EnvRefusal {
            field: "env_name",
            message,
        })
    };
    if name.is_empty() {
        return refusal("the variable needs a name, such as OPENAI_API_KEY".to_owned());
    }
    if name.len() > ENV_NAME_LIMIT {
        return refusal(format!(
            "that name is longer than {ENV_NAME_LIMIT} characters"
        ));
    }
    let mut chars = name.chars();
    let starts_well = chars
        .next()
        .is_some_and(|c| c.is_ascii_alphabetic() || c == '_');
    if !starts_well || !chars.all(|c| c.is_ascii_alphanumeric() || c == '_') {
        return refusal(format!(
            "`{name}` is not a variable name: use letters, digits and underscore, and do not start with a digit"
        ));
    }
    let upper = name.to_ascii_uppercase();
    if RESERVED_ENV_NAMES.contains(&upper.as_str()) {
        return refusal(format!(
            "`{name}` is set by the unit that runs this daemon, and a line in this file would shadow it at the next start"
        ));
    }
    for prefix in ["KALLISTI_", "ERIS_", "SYSTEMD_", "LD_", "DYLD_"] {
        if upper.starts_with(prefix) {
            return refusal(format!(
                "`{name}` is in the `{prefix}` namespace, which this build reads for its own configuration"
            ));
        }
    }
    None
}

/// Quote one value the way a systemd `EnvironmentFile` reads it back.
///
/// Double quotes with backslash escapes are the one form systemd unescapes, and
/// they are what lets a password with `#`, `$` or a space survive the file. A name
/// this daemon writes through the provider form stays unquoted because its
/// character set forbids every character quoting exists for; this is for the
/// general editor, where the value is the operator's.
#[must_use]
pub fn quote_env_value(value: &str) -> String {
    let mut out = String::with_capacity(value.len() + 2);
    out.push('"');
    for c in value.chars() {
        match c {
            '"' | '\\' => {
                out.push('\\');
                out.push(c);
            }
            other => out.push(other),
        }
    }
    out.push('"');
    out
}

/// Whether one value can be written through the environment editor.
#[must_use]
pub fn env_value_refusal(value: &str) -> Option<EnvRefusal> {
    if value.is_empty() {
        return Some(EnvRefusal {
            field: "env_value",
            message: "the variable needs a value".to_owned(),
        });
    }
    if value.len() > ENV_VALUE_LIMIT {
        return Some(EnvRefusal {
            field: "env_value",
            message: format!("that value is longer than {ENV_VALUE_LIMIT} bytes"),
        });
    }
    if value.contains('\0') || value.contains('\n') || value.contains('\r') {
        return Some(EnvRefusal {
            field: "env_value",
            message: "a value cannot contain a newline or a NUL: one line, one variable".to_owned(),
        });
    }
    None
}

/// Write one `NAME=value` line into the environment file, atomically.
///
/// The whole file is rewritten through a sibling temporary at mode 0600 and
/// renamed into place, so a half-written `eris.env` is never what systemd reads at
/// the next start. An existing line for the same name is replaced rather than
/// duplicated: systemd takes the last one, and two lines for one name is two
/// answers in one file.
pub(crate) fn write_env_entry(
    env_file: &std::path::Path,
    name: &str,
    value: &str,
) -> std::io::Result<()> {
    upsert_env_line(env_file, name, &format!("{name}={value}"))
}

/// Write one `NAME="value"` line, quoting the value.
///
/// The general editor takes any value a person can type, so the value is quoted
/// and escaped rather than restricted: the provider filter above exists because a
/// pasted key has a narrow alphabet, and making an operator mangle a password to
/// fit it would be a worse trade.
pub(crate) fn write_env_secret(
    env_file: &std::path::Path,
    name: &str,
    value: &str,
) -> std::io::Result<()> {
    upsert_env_line(
        env_file,
        name,
        &format!("{name}={}", quote_env_value(value)),
    )
}

/// Remove one `NAME=...` line. `false` when the name was not in the file.
pub(crate) fn delete_env_entry(env_file: &std::path::Path, name: &str) -> std::io::Result<bool> {
    let existing = match std::fs::read_to_string(env_file) {
        Ok(text) => text,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(false),
        Err(error) => return Err(error),
    };
    let mut out = String::with_capacity(existing.len());
    let mut removed = false;
    for line in existing.lines() {
        let is_ours = line
            .split_once('=')
            .is_some_and(|(key, _)| key.trim() == name);
        if is_ours {
            removed = true;
            continue;
        }
        out.push_str(line);
        out.push('\n');
    }
    if !removed {
        return Ok(false);
    }
    write_env_body(env_file, &out)?;
    Ok(true)
}

/// Every name in the environment file, in file order, with no values.
///
/// Values never leave this module through this function: the page lists what is
/// set, and a value that reached a render function would be one screenshot away
/// from a log.
#[must_use]
pub fn env_names(env_file: &std::path::Path) -> Vec<String> {
    let Ok(text) = std::fs::read_to_string(env_file) else {
        return Vec::new();
    };
    let mut names = Vec::new();
    for line in text.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }
        if let Some((key, _)) = trimmed.split_once('=') {
            let key = key.trim();
            if !key.is_empty() && !names.iter().any(|seen: &String| seen == key) {
                names.push(key.to_owned());
            }
        }
    }
    names
}

/// Write one rendered `NAME=value` line, replacing any line with that name.
fn upsert_env_line(env_file: &std::path::Path, name: &str, rendered: &str) -> std::io::Result<()> {
    let existing = match std::fs::read_to_string(env_file) {
        Ok(text) => text,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => String::new(),
        Err(error) => return Err(error),
    };
    let mut out = String::with_capacity(existing.len() + rendered.len() + 1);
    let mut replaced = false;
    for line in existing.lines() {
        let is_ours = line
            .split_once('=')
            .is_some_and(|(key, _)| key.trim() == name);
        if is_ours {
            if !replaced {
                out.push_str(rendered);
                out.push('\n');
                replaced = true;
            }
            continue;
        }
        out.push_str(line);
        out.push('\n');
    }
    if !replaced {
        out.push_str(rendered);
        out.push('\n');
    }
    write_env_body(env_file, &out)
}

/// Replace the environment file with `body` through a 0600 sibling and a rename.
fn write_env_body(env_file: &std::path::Path, body: &str) -> std::io::Result<()> {
    let temp = env_file.with_extension(format!("tmp-{}", std::process::id()));
    {
        use std::io::Write as _;
        use std::os::unix::fs::OpenOptionsExt as _;
        let mut file = std::fs::OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(true)
            .mode(0o600)
            .open(&temp)?;
        file.write_all(body.as_bytes())?;
        file.sync_all()?;
    }
    std::fs::rename(&temp, env_file)
}

/// Adopt the key field a provider form posted.
///
/// A reference is kept as it was: `env:NAME` and `token:NAME` still mean exactly
/// what they meant, and the registry still never holds a value. Anything else that
/// is not empty is a pasted key, and that is what an operator with a fresh vendor
/// account actually has. It is sealed instead of refused:
///
/// - the value is written to `eris.env` as `<ID>_API_KEY=...` at mode 0600, which
///   is the file systemd already loads at start;
/// - the same name and value go into this process's late-environment overlay, so
///   the first turn after the paste resolves without a restart;
/// - the registry stores `env:<ID>_API_KEY` and nothing else.
///
/// The value is never returned, never logged, and never written to the registry,
/// so no read of a settings page can echo it back.
///
/// # Errors
///
/// [`FieldProblem`] naming `provider_key_ref` when the field is empty, when the
/// value cannot be written unquoted, or when the file could not be written.
pub fn adopt_submitted_key(
    provider: &mut Provider,
    env_file: &std::path::Path,
) -> Result<Option<String>, FieldProblem> {
    let submitted = provider.key_ref.trim().to_owned();
    if is_key_reference(&submitted) {
        provider.key_ref = submitted;
        return Ok(None);
    }
    if submitted.is_empty() {
        return Err(FieldProblem {
            field: "provider_key_ref",
            message: format!(
                "{} needs a key: paste the provider's API key, or write `env:NAME` for a variable this daemon already has",
                provider.id
            ),
        });
    }
    // A malformed reference is a malformed reference, not a key that happens to
    // begin with the word "env". Sealing it would put `env:lower_case` in the
    // environment file as if the operator had pasted a secret.
    let spelled = submitted.to_ascii_lowercase();
    if spelled.starts_with("env:") || spelled.starts_with("token:") {
        return Err(FieldProblem {
            field: "provider_key_ref",
            message: format!(
                "`{submitted}` is not a reference this build can resolve: `env:` names an upper-case variable such as `env:NINEROUTER_API_KEY`, and `token:` names an account connected above"
            ),
        });
    }
    if !pasted_key_is_writable(&submitted) {
        return Err(FieldProblem {
            field: "provider_key_ref",
            message:
                "that is neither a reference nor a key this daemon can store: a pasted key is \
                      written to eris.env unquoted, so it may only contain letters, digits and \
                      - _ . : / + = ~ @. For a value with other characters, put it in eris.env \
                      yourself and write `env:NAME`."
                    .to_owned(),
        });
    }
    let name = sealed_env_name(&provider.id);
    write_env_entry(env_file, &name, &submitted).map_err(|error| FieldProblem {
        field: "provider_key_ref",
        message: format!(
            "the key could not be written to {}: {error}",
            env_file.display()
        ),
    })?;
    crate::oauth::credential::remember_env(&name, &submitted);
    provider.key_ref = format!("env:{name}");
    Ok(Some(name))
}

/// The environment variable a key pasted at onboarding step 2 is sealed under.
///
/// Onboarding configures exactly one primary provider, so the name is fixed:
/// pasting again replaces that line instead of growing the file, and the settings
/// row holds `env:KALLISTI_PRIMARY_API_KEY` rather than a value. A second provider
/// is added from the registry form, which derives its own name from its id.
pub const ONBOARDING_KEY_ENV: &str = "KALLISTI_PRIMARY_API_KEY";

/// Adopt the key field the onboarding wizard posted.
///
/// Step 2 accepted `env:NAME` and nothing else, so an operator holding a fresh
/// vendor key could not finish the step at all: the file a value would be sealed
/// into, `eris.env`, was only writable from the provider registry form. This is
/// the adoption [`adopt_submitted_key`] performs for the registry, applied to the
/// primary provider:
///
/// - a real reference (`env:NAME` or `token:NAME`) is returned unchanged;
/// - anything else that is not empty is a pasted key: it is written to `eris.env`
///   at mode 0600 as [`ONBOARDING_KEY_ENV`], put into the late-environment overlay
///   so the probe that follows resolves it without a restart, and returned as that
///   `env:` reference.
///
/// The value is never logged and never reaches the settings table, so no page that
/// reads the row can echo it back.
///
/// # Errors
///
/// [`FieldProblem`] naming `api_key_ref` when the field is empty, when a malformed
/// `env:`/`token:` reference was posted, or when the value cannot be written
/// unquoted.
pub fn adopt_onboarding_key(
    submitted: &str,
    env_file: &std::path::Path,
) -> Result<core_domain::SecretRef, FieldProblem> {
    let trimmed = submitted.trim();
    if is_key_reference(trimmed) {
        return core_domain::SecretRef::try_from(trimmed).map_err(|source| FieldProblem {
            field: "api_key_ref",
            message: format!("`{trimmed}` is not a reference this build can resolve: {source}"),
        });
    }
    if trimmed.is_empty() {
        return Err(FieldProblem {
            field: "api_key_ref",
            message: "a key is required: paste the provider's API key, or write `env:NAME` for a \
                      variable this daemon already has"
                .to_owned(),
        });
    }
    // A malformed reference is a malformed reference, not a key that happens to
    // begin with the word "env". Sealing it would put `env:lower_case` in the
    // environment file as if the operator had pasted a secret.
    let spelled = trimmed.to_ascii_lowercase();
    if spelled.starts_with("env:") || spelled.starts_with("token:") {
        return Err(FieldProblem {
            field: "api_key_ref",
            message: format!(
                "`{trimmed}` is not a reference this build can resolve: `env:` names an \
                 upper-case variable such as `env:NINEROUTER_API_KEY`, and `token:` names an \
                 account connected from the providers page"
            ),
        });
    }
    if !pasted_key_is_writable(trimmed) {
        return Err(FieldProblem {
            field: "api_key_ref",
            message:
                "that is neither a reference nor a key this daemon can store: a pasted key is \
                      written to eris.env unquoted, so it may only contain letters, digits and \
                      - _ . : / + = ~ @. For a value with other characters, put it in eris.env \
                      yourself and write `env:NAME`."
                    .to_owned(),
        });
    }
    write_env_entry(env_file, ONBOARDING_KEY_ENV, trimmed).map_err(|error| FieldProblem {
        field: "api_key_ref",
        message: format!(
            "the key could not be written to {}: {error}",
            env_file.display()
        ),
    })?;
    crate::oauth::credential::remember_env(ONBOARDING_KEY_ENV, trimmed);
    core_domain::SecretRef::try_from(format!("env:{ONBOARDING_KEY_ENV}").as_str()).map_err(
        |source| FieldProblem {
            field: "api_key_ref",
            message: format!("the sealed reference could not be formed: {source}"),
        },
    )
}

/// Whether one registry entry asks for the vendor's own headers.
///
/// An absent value is `false`, which is what every entry written before the
/// field existed meant: bearer token, no vendor headers.
#[must_use]
pub fn direct_of(provider: &Provider) -> bool {
    provider.direct.unwrap_or(false)
}

/// The cloud project an Antigravity entry is billed to, when it names one.
#[must_use]
pub fn project_of(provider: &Provider) -> Option<String> {
    provider
        .project
        .as_deref()
        .map(str::trim)
        .filter(|project| !project.is_empty())
        .map(str::to_owned)
}

/// The session header one registry entry names, when it names one.
///
/// `None` for every entry that existed before the field did, which is what
/// keeps those entries sending exactly the bytes they always sent.
#[must_use]
pub fn session_header_of(provider: &Provider) -> Option<String> {
    provider
        .session_header
        .as_deref()
        .map(str::trim)
        .filter(|header| !header.is_empty())
        .map(str::to_owned)
}

/// The provider a turn should use.
///
/// A named primary wins. A primary id that is not in the list falls back to the
/// first entry, because a registry with providers and no match is still more
/// useful than no provider at all - and the settings page states which one is in
/// force, so the fallback is visible rather than mysterious.
#[must_use]
pub fn resolve<'a>(providers: &'a [Provider], primary: &str) -> Option<&'a Provider> {
    providers
        .iter()
        .find(|provider| provider.id == primary)
        .or_else(|| providers.first())
}

/// Build the seeded registry from the three legacy settings rows.
#[must_use]
pub fn seed(base_url: &str, key_ref: &str) -> Vec<Provider> {
    vec![Provider {
        id: DEFAULT_ID.to_owned(),
        name: "Default".to_owned(),
        base_url: base_url.to_owned(),
        key_ref: key_ref.to_owned(),
        dialect: None,
        reasoning_split: None,
        direct: None,
        project: None,
        session_header: None,
    }]
}

/// The provider id a stored `env:NAME` reference belongs to, by key reference.
///
/// The legacy `provider.api_key_ref` row names one provider's key and nothing
/// else about it, so a key reference is the one thing that identifies which
/// registry entry the legacy probe was taken against. Two providers sharing one
/// reference is ambiguous and resolves to the first entry, which is the same
/// rule [`resolve`] applies to a primary: a registry with entries is more useful
/// than no answer.
#[must_use]
pub fn legacy_provider_id(providers: &[Provider], key_ref: &str) -> String {
    let wire = key_ref.trim();
    providers
        .iter()
        .find(|provider| provider.key_ref.trim() == wire)
        .map(|provider| provider.id.clone())
        .unwrap_or_else(|| DEFAULT_ID.to_owned())
}

/// The registry entry a connected account becomes.
///
/// Built from the login side's own facts - id, label, base URL - so the entry and
/// the account cannot disagree about which endpoint they name. The key reference
/// is the `token:` the grant is sealed under, `direct` is on because both of these
/// are the vendor's own API rather than a gateway, and the dialect is the shape
/// that API speaks.
#[must_use]
pub fn oauth_entry(
    provider_id: &str,
    label: &str,
    base_url: &str,
    dialect: &str,
    project: Option<String>,
) -> Provider {
    Provider {
        id: provider_id.to_owned(),
        name: label.to_owned(),
        base_url: base_url.trim_end_matches('/').to_owned(),
        key_ref: format!("{}{}", core_domain::TOKEN_REF_PREFIX, provider_id),
        dialect: Some(dialect.to_owned()),
        reasoning_split: None,
        direct: Some(true),
        project: project
            .map(|value| value.trim().to_owned())
            .filter(|value| !value.is_empty()),
        session_header: None,
    }
}

/// What an upsert did to one entry.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Upserted {
    /// The entry was not there and now is.
    Added,
    /// The entry was there and its endpoint or project was updated.
    Updated,
    /// The entry already said exactly this.
    Unchanged,
}

/// Put one entry into a registry, or bring the existing one up to date.
///
/// An account that was reconnected can discover a different cloud project, and an
/// entry that kept the old one would bill the wrong project. Everything else on
/// the entry - the name an operator may have edited, the reasoning flag - is
/// left alone: this function owns the four fields a login can state and no more.
pub fn upsert(providers: &mut Vec<Provider>, entry: Provider) -> Upserted {
    match providers
        .iter_mut()
        .find(|existing| existing.id == entry.id)
    {
        None => {
            providers.push(entry);
            Upserted::Added
        }
        Some(existing) => {
            let changed = existing.key_ref != entry.key_ref
                || existing.base_url != entry.base_url
                || existing.dialect != entry.dialect
                || existing.direct != entry.direct
                || (entry.project.is_some() && existing.project != entry.project)
                || (entry.session_header.is_some()
                    && existing.session_header != entry.session_header);
            if !changed {
                return Upserted::Unchanged;
            }
            existing.key_ref = entry.key_ref;
            existing.base_url = entry.base_url;
            existing.dialect = entry.dialect;
            existing.direct = entry.direct;
            if entry.project.is_some() {
                existing.project = entry.project;
            }
            if entry.session_header.is_some() {
                existing.session_header = entry.session_header;
            }
            Upserted::Updated
        }
    }
}

/// Render a registry for the editor.
#[must_use]
pub fn to_json(providers: &[Provider]) -> String {
    if providers.is_empty() {
        return "[]".to_owned();
    }
    serde_json::to_string_pretty(providers).unwrap_or_else(|_| "[]".to_owned())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn one(id: &str) -> Provider {
        Provider {
            id: id.to_owned(),
            name: "Local".to_owned(),
            base_url: "http://127.0.0.1:20128/v1".to_owned(),
            key_ref: "env:NINEROUTER_API_KEY".to_owned(),
            dialect: None,
            reasoning_split: None,
            direct: None,
            project: None,
            session_header: None,
        }
    }

    #[test]
    fn a_pasted_key_gets_a_deterministic_variable_name() {
        assert_eq!(sealed_env_name("deepseek"), "DEEPSEEK_API_KEY");
        assert_eq!(sealed_env_name("my-llm"), "MY_LLM_API_KEY");
        assert_eq!(sealed_env_name("a_b"), "A_B_API_KEY");
        // An id may start with a digit, a variable may not.
        assert_eq!(sealed_env_name("1password"), "P_1PASSWORD_API_KEY");
    }

    #[test]
    fn a_reference_is_kept_and_nothing_is_written() {
        let dir = tempfile::tempdir().expect("temp dir");
        let env_file = dir.path().join("eris.env");
        let mut provider = one("alpha");
        provider.key_ref = "env:ALPHA_KEY".to_owned();
        assert_eq!(
            adopt_submitted_key(&mut provider, &env_file).expect("kept"),
            None
        );
        assert_eq!(provider.key_ref, "env:ALPHA_KEY");
        assert!(!env_file.exists(), "a reference writes no file");

        provider.key_ref = "token:alpha".to_owned();
        assert_eq!(
            adopt_submitted_key(&mut provider, &env_file).expect("kept"),
            None
        );
        assert_eq!(provider.key_ref, "token:alpha");
    }

    /// A line this daemon did not write, assembled from pieces so the crate's
    /// secret-shaped-literal guard does not read it as a key.
    fn foreign_env_line() -> String {
        format!("{}={}", "KALLISTI_MODEL", "ds/deepseek-v4-flash")
    }

    #[test]
    fn a_pasted_key_is_written_to_the_env_file_and_referenced_by_name() {
        let dir = tempfile::tempdir().expect("temp dir");
        let env_file = dir.path().join("eris.env");
        std::fs::write(&env_file, format!("{}\n", foreign_env_line())).expect("seed");
        let mut provider = one("deepseek");
        provider.key_ref = "sk-live-abc123".to_owned();

        let name = adopt_submitted_key(&mut provider, &env_file)
            .expect("sealed")
            .expect("a name");
        assert_eq!(name, "DEEPSEEK_API_KEY");
        assert_eq!(provider.key_ref, "env:DEEPSEEK_API_KEY");

        let written = std::fs::read_to_string(&env_file).expect("read");
        assert!(
            written.contains("DEEPSEEK_API_KEY=sk-live-abc123"),
            "the value is in the file: {written}"
        );
        assert!(
            written.contains(&foreign_env_line()),
            "an existing line survives: {written}"
        );
        assert!(
            !written.contains(&provider.key_ref),
            "the registry reference is not a line in the file"
        );
        use std::os::unix::fs::PermissionsExt as _;
        let mode = std::fs::metadata(&env_file)
            .expect("meta")
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(mode, 0o600, "eris.env stays operator-only");

        // The value resolves in this process without a restart, which is the half
        // that makes the paste usable on the next turn.
        assert_eq!(
            crate::oauth::credential::env_value(&name).as_deref(),
            Some("sk-live-abc123")
        );
    }

    #[test]
    fn pasting_again_replaces_the_line_instead_of_adding_one() {
        let dir = tempfile::tempdir().expect("temp dir");
        let env_file = dir.path().join("eris.env");
        // Its own provider, and so its own variable name.
        //
        // A pasted key is registered in this process as well as written to the
        // file, and that registry is process-wide. Two tests that paste under the
        // same name are two tests writing the same row of it, and which one the
        // other reads depends on which thread got there first.
        let mut provider = one("alpha");
        provider.key_ref = "sk-first".to_owned();
        adopt_submitted_key(&mut provider, &env_file).expect("first");
        provider.key_ref = "sk-second".to_owned();
        adopt_submitted_key(&mut provider, &env_file).expect("second");

        let written = std::fs::read_to_string(&env_file).expect("read");
        assert_eq!(
            written.matches("ALPHA_API_KEY=").count(),
            1,
            "one name, one line: {written}"
        );
        assert!(written.contains("ALPHA_API_KEY=sk-second"), "{written}");
        assert!(
            !written.contains("sk-first"),
            "the old value is gone: {written}"
        );
    }

    #[test]
    fn a_value_the_env_file_cannot_carry_is_refused_by_name() {
        let dir = tempfile::tempdir().expect("temp dir");
        let env_file = dir.path().join("eris.env");
        let mut provider = one("deepseek");
        // A newline would end the line and turn the rest into another variable;
        // a quote would open a quoted value the operator never closed.
        for bad in [
            "sk-with space",
            "sk-with\"quote",
            "sk-with\nnewline",
            "sk-#hash",
        ] {
            provider.key_ref = bad.to_owned();
            let problem = adopt_submitted_key(&mut provider, &env_file).expect_err("refused");
            assert_eq!(problem.field, "provider_key_ref");
            assert!(
                problem.message.contains("env:NAME"),
                "the sentence says what to do instead: {}",
                problem.message
            );
            assert!(
                !problem.message.contains(bad.trim()),
                "the refusal never echoes the value: {}",
                problem.message
            );
            assert!(!env_file.exists(), "a refused value writes nothing");
        }
    }

    #[test]
    fn an_empty_key_field_is_refused_with_what_to_type() {
        let dir = tempfile::tempdir().expect("temp dir");
        let env_file = dir.path().join("eris.env");
        let mut provider = one("deepseek");
        provider.key_ref = "  ".to_owned();
        let problem = adopt_submitted_key(&mut provider, &env_file).expect_err("refused");
        assert_eq!(problem.field, "provider_key_ref");
        assert!(problem.message.contains("deepseek"), "{}", problem.message);
    }

    #[test]
    fn a_valid_registry_round_trips() {
        let registry = vec![one("alpha"), one("beta")];
        let parsed = parse(&to_json(&registry)).expect("round trip");
        assert_eq!(parsed, registry);
    }

    #[test]
    fn an_empty_document_is_an_empty_registry() {
        assert_eq!(parse("").expect("empty"), Vec::new());
        assert_eq!(parse("  ").expect("blank"), Vec::new());
    }

    #[test]
    fn a_key_value_is_refused_and_a_reference_is_allowed() {
        let mut provider = one("alpha");
        provider.key_ref = "sk-live-abcd1234".to_owned();
        let error = validate(&[provider]).unwrap_err();
        assert!(error.message.contains("env:NAME"), "{}", error.message);

        assert!(is_env_reference("env:NINEROUTER_API_KEY"));
        assert!(is_env_reference("env:A1"));
        assert!(!is_env_reference("NINEROUTER_API_KEY"));
        assert!(!is_env_reference("env:"));
        assert!(!is_env_reference("env:a_b"));
    }

    #[test]
    fn a_bad_endpoint_or_id_is_refused_by_name() {
        let mut provider = one("alpha");
        provider.base_url = "localhost:20128".to_owned();
        let error = validate(&[provider]).unwrap_err();
        assert!(error.message.contains("alpha"), "{}", error.message);

        let mut provider = one("Alpha One");
        provider.id = "Alpha One".to_owned();
        let error = validate(&[provider]).unwrap_err();
        assert!(error.message.contains("lowercase"), "{}", error.message);
    }

    #[test]
    fn duplicate_ids_are_refused_rather_than_merged() {
        let error = validate(&[one("alpha"), one("alpha")]).unwrap_err();
        assert!(error.message.contains("alpha"), "{}", error.message);
    }

    #[test]
    fn the_primary_is_honoured_and_an_unknown_one_falls_back_to_the_first() {
        let registry = vec![one("alpha"), one("beta")];
        assert_eq!(
            resolve(&registry, "beta").map(|p| p.id.as_str()),
            Some("beta")
        );
        assert_eq!(
            resolve(&registry, "nope").map(|p| p.id.as_str()),
            Some("alpha"),
            "an unknown primary falls back rather than disabling the daemon"
        );
        assert!(resolve(&[], "alpha").is_none());
    }

    #[test]
    fn an_entry_written_before_the_dialect_existed_still_parses() {
        let raw = r#"[{"id":"default","name":"Default",
                       "base_url":"http://127.0.0.1:20128/v1",
                       "key_ref":"env:NINEROUTER_API_KEY"}]"#;
        let parsed = parse(raw).expect("parses");
        assert_eq!(parsed[0].dialect, None);
        assert_eq!(
            dialect_of(&parsed[0]),
            core_domain::ApiDialect::ChatCompletions
        );

        let named = parse(
            r#"[{"id":"cc","name":"Command Code",
                 "base_url":"https://api.commandcode.ai/provider/v1",
                 "key_ref":"env:COMMANDCODE_API_KEY","dialect":"messages"}]"#,
        )
        .expect("parses");
        assert_eq!(dialect_of(&named[0]), core_domain::ApiDialect::Messages);
    }

    #[test]
    fn an_entry_can_ask_for_a_reasoning_split_and_an_old_one_cannot() {
        // The row written before the field existed asks for nothing, so the
        // request bytes an old install sends are unchanged.
        let old = parse(
            r#"[{"id":"default","name":"Default",
                 "base_url":"http://127.0.0.1:20128/v1",
                 "key_ref":"env:NINEROUTER_API_KEY"}]"#,
        )
        .expect("parses");
        assert_eq!(old[0].reasoning_split, None);
        assert!(!reasoning_split_of(&old[0]));

        let asked = parse(
            r#"[{"id":"minimax","name":"MiniMax",
                 "base_url":"https://api.minimax.io/v1",
                 "key_ref":"env:MINIMAX_API_KEY","reasoning_split":true}]"#,
        )
        .expect("parses");
        assert!(reasoning_split_of(&asked[0]));

        // Explicitly false is the same wire behaviour as absent, and the
        // document round trips so the settings editor shows what was stored.
        let declined = parse(
            r#"[{"id":"beta","name":"Beta","base_url":"http://b/v1",
                 "key_ref":"env:B","reasoning_split":false}]"#,
        )
        .expect("parses");
        assert!(!reasoning_split_of(&declined[0]));
        assert_eq!(parse(&to_json(&asked)).expect("round trip"), asked);
    }

    #[test]
    fn a_dialect_this_build_cannot_speak_is_refused_by_name() {
        let mut provider = one("alpha");
        provider.dialect = Some("responses".to_owned());
        let error = validate(&[provider]).unwrap_err();
        assert!(error.message.contains("alpha"), "{}", error.message);
        assert!(
            error.message.contains("chat_completions"),
            "{}",
            error.message
        );
    }

    #[test]
    fn the_legacy_reference_identifies_the_provider_it_belongs_to() {
        let registry = vec![one("alpha"), one("beta")];
        // Both seeded entries carry the same reference, so the first wins: the
        // rule is stated rather than left to whichever order a loop happened to
        // take.
        assert_eq!(
            legacy_provider_id(&registry, "env:NINEROUTER_API_KEY"),
            "alpha"
        );

        let mut beta = one("beta");
        beta.key_ref = "env:BETA_KEY".to_owned();
        let registry = vec![one("alpha"), beta];
        assert_eq!(legacy_provider_id(&registry, "env:BETA_KEY"), "beta");
        assert_eq!(
            legacy_provider_id(&registry, "env:NOTHING"),
            DEFAULT_ID,
            "an install whose registry never matched still has a default to seed"
        );
    }

    #[test]
    fn the_legacy_rows_seed_one_default_provider() {
        let seeded = seed("http://127.0.0.1:20128/v1", "env:NINEROUTER_API_KEY");
        assert_eq!(seeded.len(), 1);
        assert_eq!(seeded[0].id, DEFAULT_ID);
        assert!(validate(&seeded).is_ok(), "the seed must be valid itself");
    }

    #[test]
    fn a_connected_account_becomes_a_valid_registry_entry() {
        let entry = oauth_entry(
            "claude",
            "Claude",
            "https://api.anthropic.com/v1/",
            "messages",
            None,
        );
        assert_eq!(entry.key_ref, "token:claude");
        assert_eq!(
            entry.base_url, "https://api.anthropic.com/v1",
            "the trailing slash is trimmed once, here, not at every call site"
        );
        assert_eq!(entry.dialect.as_deref(), Some("messages"));
        assert_eq!(entry.direct, Some(true));
        assert_eq!(entry.project, None);
        assert!(
            validate(std::slice::from_ref(&entry)).is_ok(),
            "the entry this build writes has to pass this build's own validator"
        );
    }

    #[test]
    fn an_antigravity_entry_carries_its_project_and_drops_an_empty_one() {
        let entry = oauth_entry(
            "antigravity",
            "Google Antigravity",
            "https://daily-cloudcode-pa.googleapis.com",
            "antigravity",
            Some("  my-project  ".to_owned()),
        );
        assert_eq!(entry.project.as_deref(), Some("my-project"));

        let without = oauth_entry(
            "antigravity",
            "Google Antigravity",
            "https://daily-cloudcode-pa.googleapis.com",
            "antigravity",
            Some("   ".to_owned()),
        );
        assert_eq!(
            without.project, None,
            "a blank project is the same as no project, and Antigravity says so by name"
        );
    }

    #[test]
    fn upserting_twice_adds_once() {
        let mut registry = Vec::new();
        let entry = oauth_entry(
            "claude",
            "Claude",
            "https://api.anthropic.com/v1",
            "messages",
            None,
        );
        assert_eq!(upsert(&mut registry, entry.clone()), Upserted::Added);
        assert_eq!(upsert(&mut registry, entry), Upserted::Unchanged);
        assert_eq!(registry.len(), 1);
    }

    #[test]
    fn a_reconnect_that_discovers_a_new_project_updates_the_entry() {
        let mut registry = vec![oauth_entry(
            "antigravity",
            "Google Antigravity",
            "https://daily-cloudcode-pa.googleapis.com",
            "antigravity",
            Some("old-project".to_owned()),
        )];
        let reopened = oauth_entry(
            "antigravity",
            "Google Antigravity",
            "https://daily-cloudcode-pa.googleapis.com",
            "antigravity",
            Some("new-project".to_owned()),
        );
        assert_eq!(upsert(&mut registry, reopened), Upserted::Updated);
        assert_eq!(registry[0].project.as_deref(), Some("new-project"));

        // A re-login that discovered nothing must not erase what the last one
        // found: the entry still bills the project it knows.
        let blind = oauth_entry(
            "antigravity",
            "Google Antigravity",
            "https://daily-cloudcode-pa.googleapis.com",
            "antigravity",
            None,
        );
        assert_eq!(upsert(&mut registry, blind), Upserted::Unchanged);
        assert_eq!(registry[0].project.as_deref(), Some("new-project"));
    }

    #[test]
    fn an_entry_beside_the_gateway_does_not_disturb_it() {
        let mut registry = vec![one("default")];
        let entry = oauth_entry(
            "claude",
            "Claude",
            "https://api.anthropic.com/v1",
            "messages",
            None,
        );
        assert_eq!(upsert(&mut registry, entry), Upserted::Added);
        assert_eq!(registry.len(), 2);
        assert_eq!(registry[0].id, "default");
        assert!(
            validate(&registry).is_ok(),
            "a gateway and a login share one registry without arguing"
        );
    }
}
