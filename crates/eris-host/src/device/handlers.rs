//! The `/v1` handlers.
//!
//! Every route does the same three things in the same order: authenticate the
//! bearer, check the gate that route is subject to, then act on the state store.
//! Nothing here decides what a scope means - [`ScopeSet::require`] does - and
//! nothing here writes an event directly: the hub owns the log so a handler can
//! never interleave with the worker.
//!
//! Bodies are JSON, with a form-encoded fallback so a `curl --data-urlencode`
//! acceptance run works without a `-H 'Content-Type: application/json'`.

use std::collections::BTreeMap;
use std::convert::Infallible;
use std::pin::Pin;

use axum::body::Body;
use axum::extract::{Path, Query, State};
use axum::http::{HeaderMap, StatusCode, header};
use axum::response::sse::{Event, KeepAlive, Sse};
use axum::response::{IntoResponse, Response};
use tokio_stream::Stream;
use tokio_stream::StreamExt;
use tokio_stream::wrappers::{BroadcastStream, ReceiverStream};

use crate::approvals::{self, Decision};
use crate::auth::{
    PairingService, Scope, ScopeSet, TokenOrigin, TokenService, VerifiedToken, format_timestamp,
};
use crate::device::turns::{ConversationTurn, FrameKind, TurnFrame, TurnPolicy};
use crate::device::{
    APPROVAL_LIST_LIMIT, AUDIT_DEFAULT_LIMIT, AUDIT_MAX_LIMIT, CONVERSATION_LIST_LIMIT,
    CONVERSATION_MESSAGE_LIMIT, DEVICE_LIST_LIMIT, DeviceError, DeviceService, attachments,
};
use crate::inbox::{InboxActionRequest, InboxStore, InternalInboxCreateRequest};
use crate::notes::{
    BlobDownloadOutcome, BlobUploadOutcome, NotesStore, PatchOutcome, RecognitionOutcome,
    RunCreateOutcome,
};
use crate::onboarding::{OnboardingError, PermissionError, Permissions, SetupEngine};
use crate::push::{PushRegisterRequest, PushStore};
use crate::sensors::{Delivered, HealthLatest, HealthUpload, LocationUpload};
use crate::web::chat;
use serde::Deserialize;

/// The upload ceiling for one device body. A prompt is text, and text is not
/// unbounded.
const MAX_BODY_BYTES: usize = 64 * 1024;

/// Header carrying a client's idempotency key.
const IDEMPOTENCY_HEADER: &str = "idempotency-key";

/// Longest `client_message_id` this surface will store.
///
/// A UUID is 36 characters and a ULID is 26; 128 leaves room for another scheme
/// without leaving room for a body. Past it the id is dropped rather than cut,
/// because half an id matches nothing and pretending otherwise would be worse
/// than saying the row has no client id at all.
const MAX_CLIENT_MESSAGE_ID: usize = 128;

/// Header a reconnecting SSE client sends.
const LAST_EVENT_ID_HEADER: &str = "last-event-id";

/// How often an idle stream sends a comment, so a dead peer is noticed.
pub(crate) const KEEP_ALIVE_SECONDS: u64 = 15;

// ---------------------------------------------------------------------------
// Shared plumbing
// ---------------------------------------------------------------------------

/// The presented bearer, when the header is shaped like one.
fn bearer(headers: &HeaderMap) -> Option<&str> {
    let value = headers.get(header::AUTHORIZATION)?.to_str().ok()?;
    let token = value
        .strip_prefix("Bearer ")
        .or_else(|| value.strip_prefix("bearer "))?;
    let token = token.trim();
    if token.is_empty() { None } else { Some(token) }
}

/// Verify the bearer against the stored verifiers.
///
/// One 401 for every failure mode - missing, malformed, expired, revoked - so a
/// client cannot use the difference between them to probe whether a token it
/// guessed ever existed.
pub(crate) fn authenticate(
    service: &DeviceService,
    headers: &HeaderMap,
) -> Result<VerifiedToken, DeviceError> {
    let presented = bearer(headers).ok_or_else(|| {
        DeviceError::unauthorized(
            "token_invalid",
            "the Authorization header must carry a Bearer access token",
        )
    })?;
    let token = TokenService::new(service.engine().db().clone())
        .verify_access(presented)
        .map_err(|_| {
            DeviceError::unauthorized(
                "token_invalid",
                "the access token does not verify: it is unknown, expired, or revoked",
            )
        })?;
    // Every authenticated device request passes through here, which is the only place a
    // "last seen" can honestly come from. It used to be recorded by one legacy route the
    // app never called, so the device list said "never" for a phone in the operator's
    // hand. Best effort and throttled; see `touch_device_seen`.
    crate::web::store::touch_device_seen(service.engine().db(), token.device_id());
    Ok(token)
}

/// The scope check, as a 403 rather than a 401: the token is real, it just is not
/// allowed to do this.
pub(crate) fn require_scope(token: &VerifiedToken, scope: Scope) -> Result<(), DeviceError> {
    token.scope().require(scope).map_err(|_| {
        DeviceError::new(
            StatusCode::FORBIDDEN,
            "scope_denied",
            format!("the token does not carry the {scope} scope"),
        )
    })
}

/// The administration check, with a refusal that says what actually happened.
///
/// A device whose pairing code was minted without the administration box gets
/// this rather than a bare "forbidden": the scope is missing because nobody
/// asked for it when the code was minted, and this message is the only place
/// that is stated out loud.
pub(crate) fn require_admin(token: &VerifiedToken) -> Result<(), DeviceError> {
    token.scope().require(Scope::Admin).map_err(|_| {
        DeviceError::new(
            StatusCode::FORBIDDEN,
            "scope_denied",
            "this device was paired without administration, so its token carries no admin scope \
             and it cannot read or change the settings: mint a pairing code with the \
             administration box ticked and pair the device again",
        )
    })
}

/// The not-ready gate: a device surface on a daemon with no provider is a trap.
pub(crate) fn require_ready(service: &DeviceService) -> Result<(), DeviceError> {
    match service.engine().is_ready() {
        Ok(true) => Ok(()),
        Ok(false) => Err(DeviceError::new(
            StatusCode::CONFLICT,
            "not_ready",
            "onboarding is not finished: the device surface answers 409 until setup completes",
        )),
        Err(error) => Err(DeviceError::db_unavailable(format!(
            "cannot read the setup state: {error}"
        ))),
    }
}

/// The kill switch half of the dashboard toggle.
fn require_accepting(service: &DeviceService) -> Result<(), DeviceError> {
    if service.accepting() {
        return Ok(());
    }
    Err(DeviceError::new(
        StatusCode::CONFLICT,
        "device_listener_disabled",
        "the operator switched the device listener off: new turns resume when it is switched back on",
    ))
}

/// Read one body as a flat string map: JSON first, form-encoded otherwise.
pub(crate) async fn read_fields(
    headers: &HeaderMap,
    body: Body,
) -> Result<BTreeMap<String, String>, DeviceError> {
    let bytes = axum::body::to_bytes(body, MAX_BODY_BYTES)
        .await
        .map_err(|_| {
            DeviceError::bad_request(
                "body_too_large",
                format!("the body must be under {MAX_BODY_BYTES} bytes"),
            )
        })?;
    let text = String::from_utf8(bytes.to_vec())
        .map_err(|_| DeviceError::bad_request("body_not_utf8", "the body is not valid UTF-8"))?;
    let content_type = headers
        .get(header::CONTENT_TYPE)
        .and_then(|value| value.to_str().ok())
        .unwrap_or("")
        .to_ascii_lowercase();
    let trimmed = text.trim();
    if trimmed.is_empty() {
        return Ok(BTreeMap::new());
    }

    let looks_json = content_type.starts_with("application/json") || trimmed.starts_with('{');
    if looks_json {
        let value: serde_json::Value = serde_json::from_str(trimmed).map_err(|_| {
            DeviceError::bad_request("body_not_json", "the JSON body did not parse")
        })?;
        let object = value.as_object().ok_or_else(|| {
            DeviceError::bad_request("body_not_object", "the JSON body must be an object")
        })?;
        let mut fields = BTreeMap::new();
        for (key, value) in object {
            let text = match value {
                serde_json::Value::String(text) => text.clone(),
                serde_json::Value::Bool(flag) => flag.to_string(),
                serde_json::Value::Number(number) => number.to_string(),
                serde_json::Value::Null => String::new(),
                other => other.to_string(),
            };
            fields.insert(key.clone(), text);
        }
        return Ok(fields);
    }

    let mut fields = BTreeMap::new();
    for pair in trimmed.split('&') {
        if pair.is_empty() {
            continue;
        }
        let (name, value) = match pair.split_once('=') {
            Some((name, value)) => (name, value),
            None => (pair, ""),
        };
        fields.insert(percent_decode(name)?, percent_decode(value)?);
    }
    Ok(fields)
}

/// Percent-decode one form component, with `+` as a space.
fn percent_decode(input: &str) -> Result<String, DeviceError> {
    let bytes = input.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut index = 0usize;
    while index < bytes.len() {
        match bytes[index] {
            b'+' => {
                out.push(b' ');
                index += 1;
            }
            b'%' => {
                if index + 3 > bytes.len() {
                    return Err(DeviceError::bad_request(
                        "body_malformed",
                        "a percent escape in the body is truncated",
                    ));
                }
                let high = hex_digit(bytes[index + 1])?;
                let low = hex_digit(bytes[index + 2])?;
                out.push(high * 16 + low);
                index += 3;
            }
            byte => {
                out.push(byte);
                index += 1;
            }
        }
    }
    String::from_utf8(out).map_err(|_| {
        DeviceError::bad_request(
            "body_malformed",
            "a percent escape in the body is not valid UTF-8",
        )
    })
}

/// One hex digit.
fn hex_digit(byte: u8) -> Result<u8, DeviceError> {
    match byte {
        b'0'..=b'9' => Ok(byte - b'0'),
        b'a'..=b'f' => Ok(byte - b'a' + 10),
        b'A'..=b'F' => Ok(byte - b'A' + 10),
        _ => Err(DeviceError::bad_request(
            "body_malformed",
            "a percent escape in the body is not hexadecimal",
        )),
    }
}

/// One field, trimmed. Missing reads as empty, so validation owns the message.
pub(crate) fn field<'a>(fields: &'a BTreeMap<String, String>, name: &str) -> &'a str {
    fields.get(name).map(String::as_str).unwrap_or("").trim()
}

/// The payload of a terminal frame this handler had to synthesise.
///
/// The shapes are the ones a worker writes for the same kind, so a client that
/// decodes a stored frame decodes this one with the same code. `text` is only
/// used by `done`; it comes from the retained deltas so the ending still shows
/// what the turn had said.
fn synthetic_terminal(kind: FrameKind, text: String) -> serde_json::Value {
    match kind {
        FrameKind::Done => {
            let usage =
                core_domain::Usage::unavailable(core_domain::UnavailableReason::FieldsAbsent);
            serde_json::json!({ "text": text, "usage": usage, "status": "ok" })
        }
        FrameKind::Error => serde_json::json!({
            "code": "interrupted",
            "message": "the turn ended without recording a terminal frame",
        }),
        FrameKind::Cancelled => serde_json::json!({ "reason": "cancel" }),
        // None of these ends a turn, so none of them is ever synthesised: a job
        // with no terminal frame gets one of the three above. `asked` is here
        // because a parked question is the opposite of an ending - the turn is
        // alive and waiting on a person, and inventing a question nobody asked
        // would be worse than leaving the stream short.
        FrameKind::Start
        | FrameKind::Step
        | FrameKind::StepResult
        | FrameKind::Diff
        | FrameKind::Page
        | FrameKind::Ask
        | FrameKind::Approval
        | FrameKind::Delta
        | FrameKind::Reasoning
        | FrameKind::Tool
        | FrameKind::Attachment
        | FrameKind::Asked
        | FrameKind::Round
        | FrameKind::ToolStart
        | FrameKind::ToolOutput
        | FrameKind::SpeakClause => serde_json::Value::Null,
    }
}

/// One SSE frame: `id`, `event`, `data`, in that order.
///
/// A frame with seq 0 is live-only: it was never written to the job log, so it
/// carries no `id`. That is the honest spelling for it - a reader that reconnects
/// must resume from the last *stored* frame, and handing it the id of something
/// that cannot be replayed would make the resume skip real events.
fn frame_event(frame: &TurnFrame) -> Event {
    let event = Event::default()
        .event(frame.kind.as_str())
        .data(frame.data.to_string());
    if frame.seq == 0 {
        event
    } else {
        event.id(frame.seq.to_string())
    }
}

/// Turns an answer's text into spoken clauses while the stream carries it.
///
/// One state per `audio=1` reader: the text it has seen but not yet spoken, and
/// how many clauses it has spoken. Clauses come from [`crate::talk::split`], so
/// the boundaries are the same ones the phone and the wrist hear.
struct SpeechSplicer {
    db: crate::db::Db,
    config: Option<chat::TurnConfig>,
    turn_id: String,
    /// Text seen but not yet spoken. Holds the trailing fragment, which may still
    /// be a half-written word.
    pending: String,
    index: usize,
}

impl SpeechSplicer {
    /// Read one frame, appending any clause frames it releases to `out`.
    async fn observe(&mut self, frame: &TurnFrame, out: &mut Vec<TurnFrame>) {
        match frame.kind {
            FrameKind::Delta => {
                if let Some(text) = frame.data.get("text").and_then(serde_json::Value::as_str) {
                    self.pending.push_str(text);
                    for clause in self.take_complete() {
                        self.speak(clause, out).await;
                    }
                }
            }
            FrameKind::Done | FrameKind::Cancelled | FrameKind::Error => {
                // A replayed job whose deltas were pruned still carries the
                // answer in the terminal frame, so the last words are not lost.
                if self.pending.trim().is_empty()
                    && frame.kind == FrameKind::Done
                    && let Some(text) = frame.data.get("text").and_then(serde_json::Value::as_str)
                {
                    self.pending.push_str(text);
                }
                let rest = crate::talk::split(&self.pending);
                self.pending.clear();
                for clause in rest {
                    self.speak(clause, out).await;
                }
            }
            _ => {}
        }
    }

    /// Every clause that is finished, holding back the trailing fragment.
    fn take_complete(&mut self) -> Vec<String> {
        let clauses = crate::talk::split(&self.pending);
        if clauses.len() <= 1 {
            return Vec::new();
        }
        let last = clauses[clauses.len() - 1].clone();
        let complete = clauses[..clauses.len() - 1].to_vec();
        self.pending = last;
        complete
    }

    /// One clause, synthesized. A refusal is a silent clause rather than an end
    /// to the turn: the text is still worth showing, and the words do not speak
    /// for themselves.
    async fn speak(&mut self, clause: String, out: &mut Vec<TurnFrame>) {
        use base64::Engine as _;
        let encoded = match crate::speech::speak(&self.db, self.config.as_ref(), &clause).await {
            Ok((bytes, _voice)) => base64::engine::general_purpose::STANDARD.encode(bytes),
            Err(_) => String::new(),
        };
        let index = self.index;
        self.index += 1;
        out.push(TurnFrame {
            seq: 0,
            kind: FrameKind::SpeakClause,
            data: serde_json::json!({
                "turnID": self.turn_id,
                "index": index,
                "mime": "audio/wav",
                "b64": encoded,
                "text": clause,
            }),
        });
    }
}

// ---------------------------------------------------------------------------
// POST /v1/pair
// ---------------------------------------------------------------------------

/// Redeem a pairing code for an access and refresh pair.
///
/// The code is single use and is verified against an Argon2id PHC string; the
/// plaintext exists only in the request. A code that is unknown, expired or
/// already consumed gets the same 401 with the same code, because the three are
/// not distinguishable to a client that should not be trying to guess.
pub async fn pair(
    State(service): State<DeviceService>,
    headers: HeaderMap,
    body: Body,
) -> Response {
    let fields = match read_fields(&headers, body).await {
        Ok(fields) => fields,
        Err(error) => return error.into_response(),
    };
    let code = field(&fields, "code");
    if code.is_empty() {
        return DeviceError::unauthorized("pairing_code_invalid", "a pairing code is required")
            .into_response();
    }

    let db = service.engine().db().clone();
    let redeemed = match PairingService::new(db.clone()).redeem(code) {
        Ok(redeemed) => redeemed,
        Err(_) => {
            return DeviceError::unauthorized(
                "pairing_code_invalid",
                "the pairing code is invalid, expired, or already used",
            )
            .into_response();
        }
    };

    let tokens = TokenService::new(db);
    let device_id = match redeemed.device_id() {
        Some(device_id) => device_id.to_owned(),
        None => {
            // An unbound code (minted by `eris setup` before the phone existed):
            // the name on the request is the only name this device will have.
            let name = field(&fields, "device_name");
            let name = if name.is_empty() { "device" } else { name };
            match tokens.register_device(name, "unknown") {
                Ok(device_id) => device_id,
                Err(error) => {
                    return DeviceError::new(
                        StatusCode::INTERNAL_SERVER_ERROR,
                        "device_register_failed",
                        error.to_string(),
                    )
                    .into_response();
                }
            }
        }
    };

    // The scope set is the code's own decision, read back rather than inferred:
    // an ordinary code yields the device defaults, and a code the operator
    // minted with the administration box ticked yields those plus `admin`. A
    // code minted before this flag existed reads as an ordinary code, because
    // the column defaults to zero.
    let scopes = if redeemed.admin() {
        ScopeSet::device_default().with(Scope::Admin)
    } else {
        ScopeSet::device_default()
    };
    let origin = if redeemed.admin() {
        TokenOrigin::PairedAdmin
    } else {
        TokenOrigin::Device
    };
    let minted = match tokens.mint_pair(&device_id, scopes, origin) {
        Ok(minted) => minted,
        Err(error) => {
            let status = match error {
                crate::auth::AuthError::DeviceRevoked => StatusCode::UNAUTHORIZED,
                _ => StatusCode::INTERNAL_SERVER_ERROR,
            };
            return DeviceError::new(status, "pairing_rejected", error.to_string()).into_response();
        }
    };

    let list: Vec<&'static str> = scopes.iter().map(Scope::as_str).collect();
    (
        StatusCode::CREATED,
        axum::Json(serde_json::json!({
            "ok": true,
            "device_id": device_id,
            "access_token": minted.access.token(),
            "refresh_token": minted.refresh.token(),
            "scopes": list,
            "expires_at": format_timestamp(minted.access.expires_at()),
        })),
    )
        .into_response()
}

// ---------------------------------------------------------------------------
// POST /v1/watch/pair and GET /v1/watch/state
// ---------------------------------------------------------------------------

/// `POST /v1/watch/pair` - pair a watch from a phone that is already paired.
///
/// The wrist never types a code. A phone holding a session token asks for the
/// watch's credentials and hands them over its own transport, so the only secret
/// that crosses a person's screen is the one the phone already holds. Admin is
/// not required: pairing a second device is the same operation as pairing the
/// first, and the phone that asks is already trusted.
pub async fn watch_pair(
    State(service): State<DeviceService>,
    headers: HeaderMap,
    body: Body,
) -> Response {
    let token = match authenticate(&service, &headers) {
        Ok(token) => token,
        Err(error) => return error.into_response(),
    };
    if let Err(error) = require_scope(&token, Scope::Sessions) {
        return error.into_response();
    }
    let fields = match read_fields(&headers, body).await {
        Ok(fields) => fields,
        Err(error) => return error.into_response(),
    };
    let asked = field(&fields, "deviceName").trim();
    let bare = if asked.is_empty() { "watch" } else { asked };
    let name = if bare.starts_with(crate::device::WATCH_DEVICE_PREFIX) {
        bare.to_owned()
    } else {
        format!("{}{bare}", crate::device::WATCH_DEVICE_PREFIX)
    };

    let db = service.engine().db().clone();
    let tokens = TokenService::new(db);
    // The wrist is one wrist.
    //
    // The phone re-pairs it every time it wakes or the radio flaps, and a pairing
    // that always inserted a row left the device list with a hundred copies of
    // the same watch - and revoking them did not help, because the next ask made
    // another. An unrevoked row with this name is the same device, so its tokens
    // are re-minted instead.
    let device_id = match tokens.store().live_device(&name, "watch") {
        Ok(Some(device_id)) => device_id,
        Ok(None) => match tokens.register_device(&name, "watch") {
            Ok(device_id) => device_id,
            Err(error) => {
                return DeviceError::new(
                    StatusCode::INTERNAL_SERVER_ERROR,
                    "device_register_failed",
                    error.to_string(),
                )
                .into_response();
            }
        },
        Err(error) => {
            return DeviceError::new(
                StatusCode::INTERNAL_SERVER_ERROR,
                "device_register_failed",
                error.to_string(),
            )
            .into_response();
        }
    };
    // The wrist is one wrist: replacing its pair retires the previous rows
    // instead of accumulating a second live refresh grant on every radio flap.
    if let Err(error) = tokens.store().purge_tokens_for_device(&device_id) {
        return DeviceError::new(
            StatusCode::INTERNAL_SERVER_ERROR,
            "pairing_rejected",
            error.to_string(),
        )
        .into_response();
    }
    let scopes = ScopeSet::device_default();
    let minted = match tokens.mint_pair(&device_id, scopes, TokenOrigin::Device) {
        Ok(minted) => minted,
        Err(error) => {
            return DeviceError::new(
                StatusCode::INTERNAL_SERVER_ERROR,
                "pairing_rejected",
                error.to_string(),
            )
            .into_response();
        }
    };

    let list: Vec<&'static str> = scopes.iter().map(Scope::as_str).collect();
    (
        StatusCode::CREATED,
        axum::Json(serde_json::json!({
            "ok": true,
            "device_id": device_id,
            "access_token": minted.access.token(),
            "refresh_token": minted.refresh.token(),
            "scopes": list,
            "expires_at": format_timestamp(minted.access.expires_at()),
            "relay": service
                .engine()
                .setting(crate::device::SETTING_RELAY)
                .ok()
                .flatten()
                .unwrap_or_default(),
            "lan": watch_lan_origin(
                service
                    .engine()
                    .setting(crate::device::SETTING_LISTEN)
                    .ok()
                    .flatten(),
            ),
        })),
    )
        .into_response()
}

/// The origin a watch can dial for the direct path.
///
/// The listen row holds every address the daemon binds, loopback included. A
/// wrist cannot reach this host's loopback, so the first non-loopback entry wins
/// and the list is reported as the one origin the transport can use rather than
/// as a JSON array every client would have to re-learn.
fn watch_lan_origin(raw: Option<String>) -> String {
    let Some(raw) = raw else {
        return String::new();
    };
    let Ok(list) = serde_json::from_str::<Vec<String>>(&raw) else {
        return String::new();
    };
    list.iter()
        .find(|address| !address.starts_with("127.") && !address.starts_with("localhost"))
        .or_else(|| list.first())
        .map(|address| format!("http://{address}"))
        .unwrap_or_default()
}

/// The one question a watch face asks, in one object and no transcript.
fn read_watch_state(db: &crate::db::Db) -> Result<serde_json::Value, crate::db::DbError> {
    use rusqlite::OptionalExtension;
    let (active, unread, last) = db.with_conn(|conn| {
        let active: i64 = conn.query_row(
            "SELECT count(*) FROM jobs WHERE status IN ('queued', 'running')",
            [],
            |row| row.get(0),
        )?;
        // A settled turn is unread until the client has acknowledged its last
        // frame. `acked_seq` is the mark `POST /v1/turns/{id}/ack` moves, so this
        // is the same number the phone already tracks rather than a second idea
        // of "seen".
        let unread: i64 = conn.query_row(
            "SELECT count(*) FROM jobs
              WHERE status IN ('succeeded', 'failed', 'cancelled')
                AND acked_seq < (
                    SELECT COALESCE(MAX(seq), 0) FROM job_events e WHERE e.job_id = jobs.id
                )",
            [],
            |row| row.get(0),
        )?;
        let last: Option<String> = conn
            .query_row(
                "SELECT body FROM chat_messages WHERE role = 'assistant' \
                  ORDER BY created_at DESC, id DESC LIMIT 1",
                [],
                |row| row.get(0),
            )
            .optional()?;
        Ok((active, unread, last))
    })?;
    let last_line: String = last
        .unwrap_or_default()
        .lines()
        .find(|line| !line.trim().is_empty())
        .unwrap_or("")
        .trim()
        .chars()
        .take(WATCH_LAST_LINE_CHARS)
        .collect();
    Ok(serde_json::json!({
        // The request reached the host, so the host is online. This is the field
        // a face draws as a dot, and a failed request never produces a body.
        "hostOnline": true,
        "turnActive": active > 0,
        "unreadCount": unread,
        "lastLine": last_line,
        "generatedAt": format_timestamp(crate::auth::now()),
    }))
}

/// How much of the last answer a face can carry.
const WATCH_LAST_LINE_CHARS: usize = 120;

/// `GET /v1/watch/state` - a glance, not a transcript.
pub async fn watch_state(State(service): State<DeviceService>, headers: HeaderMap) -> Response {
    let token = match authenticate(&service, &headers) {
        Ok(token) => token,
        Err(error) => return error.into_response(),
    };
    if let Err(error) = require_scope(&token, Scope::Sessions) {
        return error.into_response();
    }
    match read_watch_state(service.engine().db()) {
        Ok(state) => axum::Json(state).into_response(),
        Err(error) => DeviceError::db_unavailable(format!("cannot read the watch state: {error}"))
            .into_response(),
    }
}

// ---------------------------------------------------------------------------
// POST /v1/token/refresh
// ---------------------------------------------------------------------------

/// Trade a refresh token for one fresh access token.
///
/// The refresh token is verified and left alone rather than rotated: the
/// documented response carries only an access token, so a rotation here would
/// retire the caller's only means of refreshing and hand the new one to nobody.
/// Rotation is a P6 primitive the pairing flow does not use yet, and inventing it
/// into this endpoint would make a second refresh fail.
pub async fn refresh(
    State(service): State<DeviceService>,
    headers: HeaderMap,
    body: Body,
) -> Response {
    let fields = match read_fields(&headers, body).await {
        Ok(fields) => fields,
        Err(error) => return error.into_response(),
    };
    let presented = field(&fields, "refresh_token");
    if presented.is_empty() {
        return DeviceError::unauthorized("token_invalid", "a refresh token is required")
            .into_response();
    }
    let tokens = TokenService::new(service.engine().db().clone());
    // Rotated, and the replacement returned. This route and the legacy spelling
    // share one store, so a refresh that retired the token without handing back the
    // new one left the other lane holding a dead token: the phone could not refresh
    // again until it was paired. The client already prefers a refresh token from the
    // response over the one it sent, and refuses to reuse a superseded token because
    // it is single-flight and reads storage at call time.
    let pair = match tokens.rotate(presented) {
        Ok(pair) => pair,
        Err(_) => {
            return DeviceError::unauthorized(
                "token_invalid",
                "the refresh token does not verify: it is unknown, expired, or revoked",
            )
            .into_response();
        }
    };
    axum::Json(serde_json::json!({
        "ok": true,
        "access_token": pair.access.token(),
        "refresh_token": pair.refresh.token(),
        "expires_at": format_timestamp(pair.access.expires_at()),
    }))
    .into_response()
}

// ---------------------------------------------------------------------------
// POST /v1/turns
// ---------------------------------------------------------------------------

/// Queue one turn and answer `202` before the provider has been called.
pub async fn create_turn(
    State(service): State<DeviceService>,
    headers: HeaderMap,
    body: Body,
) -> Response {
    let token = match authenticate(&service, &headers) {
        Ok(token) => token,
        Err(error) => return error.into_response(),
    };
    if let Err(error) = require_scope(&token, Scope::Chat) {
        return error.into_response();
    }
    if let Err(error) = require_ready(&service) {
        return error.into_response();
    }
    if let Err(error) = require_accepting(&service) {
        return error.into_response();
    }

    let fields = match read_fields(&headers, body).await {
        Ok(fields) => fields,
        Err(error) => return error.into_response(),
    };
    let idempotency_key = headers
        .get(IDEMPOTENCY_HEADER)
        .and_then(|value| value.to_str().ok())
        .map(str::trim)
        .filter(|value| !value.is_empty());
    let source = field(&fields, "source").to_owned();
    create_turn_with(&service, &token, &fields, idempotency_key, &source).await
}

// ---------------------------------------------------------------------------
// Slash commands over /v1
// ---------------------------------------------------------------------------

/// Answer a message that is a slash command.
///
/// No provider is called and no token is spent: the reply is written as the
/// `done` frame of a job that never had a worker, so the device reads it through
/// the same stream it reads any other turn through and renders it the same way.
/// The parser, the help text and the refusal copy are `crate::commands`, which is
/// the same module the browser's send handler dispatches through.
///
/// Four of the six cannot mean the same thing here as they do in the browser.
/// `/new` and `/clear` act on the conversation the browser is showing, and a
/// command is answered before this surface writes any transcript row, so there is
/// nothing for either one to act on. `/model` and `/memory` are settings writes,
/// and settings have exactly one path on this listener: `POST /v1/settings`,
/// behind the admin scope. A slash command is not a second path into them, so it
/// is refused by name whatever the token holds, rather than silently skipped or
/// emulated into something that looks like it worked.
fn run_command(
    service: &DeviceService,
    device_id: &str,
    conversation: Option<&str>,
    text: &str,
    command: &crate::commands::Command,
    idempotency_key: Option<&str>,
) -> Response {
    let reply = match crate::commands::immediate(command) {
        Some(crate::commands::Outcome::Reply(reply)) => reply,
        Some(crate::commands::Outcome::Unsupported(name)) => {
            return DeviceError::bad_request(
                "command_unsupported",
                crate::commands::unsupported(&name),
            )
            .into_response();
        }
        None => match command.name.as_str() {
            "stop" => match stop_device_turns(service, device_id) {
                Ok(reply) => reply,
                Err(error) => return error.into_response(),
            },
            // A phone can start a conversation, so it can start a new one: the
            // reply names the row the next turn files into.
            "new" => {
                let db = service.engine().db();
                match crate::web::chat::create_conversation(db) {
                    Ok(id) => {
                        // The new conversation starts on the default, not on the
                        // pin the picker left for the chat before it.
                        let _ = service
                            .engine()
                            .clear_setting(crate::device::turns::SETTING_PENDING_MODEL);
                        format!(
                            "Started a new conversation. Send into `{id}` and it files there."
                        )
                    }
                    Err(error) => {
                        return DeviceError::db_unavailable(format!(
                            "cannot start a conversation: {error}"
                        ))
                        .into_response();
                    }
                }
            }
            // The objective of THIS conversation, until it is stopped or replaced. A slash command
            // is a command to the session it was typed in, so the goal is stored on that
            // conversation's own row and no other conversation, job or surface reads it.
            "goal" => {
                let engine = service.engine();
                let argument = command.argument.trim();
                // A phone that did not name a conversation has been given a fresh one by the
                // caller; with none at all there is nowhere for a goal to live.
                let Some(conversation) = conversation else {
                    return DeviceError::conversation_not_found().into_response();
                };
                match argument {
                    "" | "status" => match crate::goal::stored(engine.db(), conversation) {
                        Some(objective) => format!(
                            "Working toward: {objective}
This conversation carries it until \
                             `/goal stop`. No other conversation does."
                        ),
                        None => {
                            "No goal is set in this conversation. `/goal <objective>` sets one."
                                .to_owned()
                        }
                    },
                    "stop" | "clear" => match crate::goal::clear(engine.db(), conversation) {
                        Ok(_) => "Goal cleared. This conversation no longer carries it.".to_owned(),
                        Err(error) => {
                            return DeviceError::db_unavailable(format!(
                                "cannot clear the goal: {error}"
                            ))
                            .into_response();
                        }
                    },
                    objective => match crate::goal::set(engine.db(), conversation, objective) {
                        Ok(true) => format!(
                            "Goal set: {objective}
Every turn in this conversation from here \
                             carries it and is told to work until it is done or it runs out of \
                             rounds, then report what is left. Other conversations are not \
                             affected. `/goal stop` clears it."
                        ),
                        Ok(false) => return DeviceError::conversation_not_found().into_response(),
                        Err(error) => {
                            return DeviceError::db_unavailable(format!(
                                "cannot store the goal: {error}"
                            ))
                            .into_response();
                        }
                    },
                }
            }
            // `/clear` needs to know which conversation, and a command is answered
            // before this surface resolves one. Naming it in the argument is the
            // honest way to ask: the id is the one the reply to `/new` gave.
            "clear" => match command.argument.trim() {
                "" => "Name the conversation to clear: `/clear <conversation id>`. `/new`                        answers with the id it started."
                    .to_owned(),
                named => {
                    let db = service.engine().db();
                    match crate::web::chat::conversation(db, named) {
                        Ok(Some(row)) => match crate::web::chat::clear(db, &row.id) {
                            Ok(_) => format!("Cleared the transcript of `{}`.", row.id),
                            Err(error) => {
                                return DeviceError::db_unavailable(format!(
                                    "cannot clear that conversation: {error}"
                                ))
                                .into_response();
                            }
                        },
                        Ok(None) => format!("No conversation `{named}` exists on this daemon."),
                        Err(error) => {
                            return DeviceError::db_unavailable(format!(
                                "cannot read that conversation: {error}"
                            ))
                            .into_response();
                        }
                    }
                }
            },
            // Reading the pin is not a settings write, so this surface can answer
            // it: the model a turn will use, named the way `GET /v1/models` names
            // it. Acting on it stays on `POST /v1/settings`, behind the admin
            // scope.
            "model" => {
                let pinned = crate::web::chat::model_value(service.engine());
                if pinned.is_empty() {
                    "No model is pinned yet; choose one in the app's model list."
                        .to_owned()
                } else {
                    format!("Turns use `{pinned}`. To change it, pick from the model list in the app.")
                }
            }
            other => {
                return DeviceError::bad_request(
                    "command_not_available",
                    format!(
                        "/{other} is handled by this daemon but not on this surface: a command \
                         is answered before a turn or a transcript write exists, and the stored \
                         model and memory backend are changed through the settings route rather \
                         than from a command here, so nothing was changed and nothing was sent \
                         to a model. /help lists what a device turn answers."
                    ),
                )
                .into_response();
            }
        },
    };

    // Recorded before the answer is written, as the browser records it: a command
    // that changed something and was not recorded did not happen as far as this
    // product is concerned. The detail is the command, never the answer, so the
    // audit log stays a log of actions rather than a second transcript.
    if let Err(error) =
        service
            .engine()
            .auth()
            .audit(device_id, "chat.command", Some(&command_detail(command)))
    {
        return DeviceError::db_unavailable(format!(
            "cannot append the chat.command audit row: {error}"
        ))
        .into_response();
    }

    let store = service.hub().store();
    let session_id = match store.ensure_session(device_id) {
        Ok(session_id) => session_id,
        Err(error) => {
            return DeviceError::db_unavailable(format!("cannot open a session: {error}"))
                .into_response();
        }
    };
    let job_id = match store.create_job(device_id, &session_id, idempotency_key, text) {
        Ok(job_id) => job_id,
        Err(error) => {
            return DeviceError::db_unavailable(format!("cannot queue the turn: {error}"))
                .into_response();
        }
    };
    // No number was reported because no model ran, so the usage is unreported
    // rather than zero: a client that sums a command's "tokens" would otherwise
    // read a confident 0 where the truth is that nothing was billed.
    let usage = core_domain::Usage::unavailable(core_domain::UnavailableReason::FieldsAbsent);
    let data = serde_json::json!({
        "text": reply,
        "usage": usage,
        "command": format!("/{}", command.name),
    });
    if let Err(error) = store.finish(&job_id, FrameKind::Done, &data) {
        return DeviceError::db_unavailable(format!("cannot record the answer: {error}"))
            .into_response();
    }
    (
        StatusCode::ACCEPTED,
        axum::Json(serde_json::json!({
            "ok": true,
            "job_id": job_id,
            "session_id": session_id,
            "state": "succeeded",
        })),
    )
        .into_response()
}

/// The audit detail for one command: its name and the argument it carried.
///
/// Bounded, because the argument is client text and an audit row is not the place
/// for a paragraph.
fn command_detail(command: &crate::commands::Command) -> String {
    let argument: String = command.argument.chars().take(120).collect();
    if argument.is_empty() {
        format!("/{}", command.name)
    } else {
        format!("/{} {}", command.name, argument)
    }
}

/// Cancel every live turn this device owns, and say what that did.
///
/// The same ownership rule every job route enforces: a turn belongs to the device
/// that queued it, so this cannot stop somebody else's work. The copy says what
/// was stopped and that nothing was sent to a model, and it carries no exclamation
/// mark and no em dash.
fn stop_device_turns(service: &DeviceService, device_id: &str) -> Result<String, DeviceError> {
    let store = service.hub().store();
    let live = store.live_jobs(device_id).map_err(|error| {
        DeviceError::db_unavailable(format!("cannot read the turn list: {error}"))
    })?;
    let mut stopped = 0usize;
    for job_id in &live {
        match service.hub().cancel(job_id) {
            Ok(Some(_)) => stopped += 1,
            Ok(None) => {}
            Err(error) => {
                return Err(DeviceError::db_unavailable(format!(
                    "cannot cancel a turn: {error}"
                )));
            }
        }
    }
    Ok(match stopped {
        0 => "Nothing was running on this device, so there was nothing to stop.".to_owned(),
        1 => "Stopped the one turn that was running on this device: its stream ends with a \
              cancelled frame, and nothing else was sent to a model."
            .to_owned(),
        count => format!(
            "Stopped the {count} turns that were running on this device: each stream ends with a \
             cancelled frame, and nothing else was sent to a model."
        ),
    })
}

// ---------------------------------------------------------------------------
// Projects
// ---------------------------------------------------------------------------

/// `GET /v1/projects` - the project list, in the order the rail shows it.
///
/// A project is conversation state, so this is the `sessions` scope, exactly as
/// `GET /v1/sessions/{id}` is. Nothing here depends on which device asked: the
/// list is the operator's filing system, and a paired device holds no admin
/// scope to change what it means.
pub async fn projects(State(service): State<DeviceService>, headers: HeaderMap) -> Response {
    let token = match authenticate(&service, &headers) {
        Ok(token) => token,
        Err(error) => return error.into_response(),
    };
    if let Err(error) = require_scope(&token, Scope::Sessions) {
        return error.into_response();
    }
    let projects = match crate::projects::list(service.engine().db()) {
        Ok(projects) => projects,
        Err(error) => {
            return DeviceError::db_unavailable(format!("cannot read the project list: {error}"))
                .into_response();
        }
    };
    let projects: Vec<serde_json::Value> = projects
        .into_iter()
        .map(|project| {
            serde_json::json!({
                "id": project.id,
                "name": project.name,
                "created_at": project.created_at,
            })
        })
        .collect();
    axum::Json(serde_json::json!({ "ok": true, "projects": projects })).into_response()
}

/// `POST /v1/projects` - name a project, `201` with the row that was created.
///
/// The name rules are `crate::projects`' own, so a blank, oversized or duplicate
/// name is refused by the same code that refuses it on the dashboard, and the
/// refusal names the field it came from.
pub async fn create_project(
    State(service): State<DeviceService>,
    headers: HeaderMap,
    body: Body,
) -> Response {
    let token = match authenticate(&service, &headers) {
        Ok(token) => token,
        Err(error) => return error.into_response(),
    };
    if let Err(error) = require_scope(&token, Scope::Sessions) {
        return error.into_response();
    }
    let fields = match read_fields(&headers, body).await {
        Ok(fields) => fields,
        Err(error) => return error.into_response(),
    };
    let name = field(&fields, "project_name").to_owned();
    let created = match crate::projects::create(service.engine().db(), &name) {
        Ok(id) => id,
        Err(crate::db::DbError::InvalidProjectName { max }) => {
            return DeviceError::bad_request(
                "project_name_invalid",
                format!("a project name is 1 to {max} characters"),
            )
            .into_response();
        }
        Err(crate::db::DbError::DuplicateProjectName { name }) => {
            return DeviceError::bad_request(
                "project_name_duplicate",
                format!("a project named `{name}` already exists"),
            )
            .into_response();
        }
        Err(error) => {
            return DeviceError::db_unavailable(format!("cannot create the project: {error}"))
                .into_response();
        }
    };
    // The actor is the device, not `loopback`: the dashboard logs a person at a
    // browser, and this row has to say which paired device changed the filing.
    if let Err(error) = service.engine().auth().audit(
        token.device_id(),
        "projects.created",
        Some(&format!("{name}; id={created}")),
    ) {
        return DeviceError::db_unavailable(format!(
            "cannot append the projects.created audit row: {error}"
        ))
        .into_response();
    }
    // The row that was just written, read back rather than assembled from the
    // request: the stamp on it is the database's, and a client that files a
    // conversation under this project should be able to show the same one.
    let created_at = match crate::projects::list(service.engine().db()) {
        Ok(projects) => projects
            .into_iter()
            .find(|project| project.id == created)
            .map(|project| project.created_at)
            .unwrap_or_default(),
        Err(error) => {
            return DeviceError::db_unavailable(format!("cannot read the project row: {error}"))
                .into_response();
        }
    };
    (
        StatusCode::CREATED,
        axum::Json(serde_json::json!({
            "ok": true,
            "project": { "id": created, "name": name.trim(), "created_at": created_at },
        })),
    )
        .into_response()
}

/// `POST /v1/projects/assign` - file one conversation under a project, or take it
/// out of one.
///
/// An empty `project` field is the select's "No project" entry, which is a clear
/// rather than a missing value. Nothing changed is not a success: a conversation
/// or project the daemon does not know is refused by code, because a client that
/// reads `ok` must be able to believe it.
pub async fn assign_project(
    State(service): State<DeviceService>,
    headers: HeaderMap,
    body: Body,
) -> Response {
    let token = match authenticate(&service, &headers) {
        Ok(token) => token,
        Err(error) => return error.into_response(),
    };
    if let Err(error) = require_scope(&token, Scope::Sessions) {
        return error.into_response();
    }
    let fields = match read_fields(&headers, body).await {
        Ok(fields) => fields,
        Err(error) => return error.into_response(),
    };
    let conversation = field(&fields, "conversation").to_owned();
    if conversation.is_empty() {
        return DeviceError::bad_request(
            "conversation_missing",
            "the body did not name a conversation",
        )
        .into_response();
    }
    let requested = field(&fields, "project").to_owned();
    let project = if requested.is_empty() {
        None
    } else {
        Some(requested.as_str())
    };
    match crate::projects::assign(service.engine().db(), &conversation, project) {
        Ok(0) => DeviceError::bad_request(
            "project_assign_refused",
            "that conversation or that project is not one this daemon knows",
        )
        .into_response(),
        Ok(_) => {
            let detail = match project {
                Some(id) => format!("{conversation}; project={id}"),
                None => format!("{conversation}; project=none"),
            };
            if let Err(error) =
                service
                    .engine()
                    .auth()
                    .audit(token.device_id(), "projects.assigned", Some(&detail))
            {
                return DeviceError::db_unavailable(format!(
                    "cannot append the projects.assigned audit row: {error}"
                ))
                .into_response();
            }
            axum::Json(serde_json::json!({
                "ok": true,
                "conversation": conversation,
                "project": project,
            }))
            .into_response()
        }
        Err(error) => DeviceError::db_unavailable(format!("cannot file the conversation: {error}"))
            .into_response(),
    }
}

// ---------------------------------------------------------------------------
// Conversations
// ---------------------------------------------------------------------------

/// The query `GET /v1/conversations` accepts: `sort`, one of the four modes.
///
/// A string rather than an enum so an unknown value is [`ConversationSort::parse`]'s
/// business: it answers `updated` for anything it does not recognize, which keeps
/// a bad query string from looking like an empty archive.
#[derive(serde::Deserialize)]
pub struct ConversationListQuery {
    sort: Option<String>,
}

/// One conversation as the device list spells it.
fn conversation_row(row: &chat::Conversation, message_count: usize) -> serde_json::Value {
    serde_json::json!({
        "id": row.id,
        "title": row.title,
        "updated_at": row.updated_at,
        "created_at": row.created_at,
        "project_id": row.project_id,
        "message_count": message_count,
    })
}

/// `GET /v1/conversations?sort=` - the conversations, in the operator's order.
///
/// A conversation is conversation state, so this is the `sessions` scope, exactly
/// as `GET /v1/sessions/{id}` is. The page is bounded and says whether it was cut:
/// a client that has more history than the page is told so rather than left to
/// believe it has read everything.
///
/// The flat `conversations` array is the same shape it always was, plus
/// `created_at`, and every mode fills it. `day` additionally fills `groups`, whose
/// headings come from the operator's own clock: `Today`, `Yesterday`, `Mar 14`.
pub async fn list_conversations(
    State(service): State<DeviceService>,
    headers: HeaderMap,
    Query(query): Query<ConversationListQuery>,
) -> Response {
    let token = match authenticate(&service, &headers) {
        Ok(token) => token,
        Err(error) => return error.into_response(),
    };
    if let Err(error) = require_scope(&token, Scope::Sessions) {
        return error.into_response();
    }
    let sort = chat::ConversationSort::parse(query.sort.as_deref());
    let db = service.engine().db();
    // One row beyond the page: "there is more" is then a fact about the store
    // rather than an assumption about the query.
    let rows = match chat::conversations_sorted(db, CONVERSATION_LIST_LIMIT + 1, sort) {
        Ok(rows) => rows,
        Err(error) => {
            return DeviceError::db_unavailable(format!(
                "cannot read the conversation list: {error}"
            ))
            .into_response();
        }
    };
    let truncated = rows.len() > CONVERSATION_LIST_LIMIT;
    let rows: Vec<chat::Conversation> = rows.into_iter().take(CONVERSATION_LIST_LIMIT).collect();
    let counts = match chat::message_counts(db) {
        Ok(counts) => counts,
        Err(error) => {
            return DeviceError::db_unavailable(format!("cannot count the messages: {error}"))
                .into_response();
        }
    };
    let counted = |row: &chat::Conversation| counts.get(&row.id).copied().unwrap_or(0);
    let conversations: Vec<serde_json::Value> = rows
        .iter()
        .map(|row| conversation_row(row, counted(row)))
        .collect();
    let mut body = serde_json::json!({
        "ok": true,
        "count": conversations.len(),
        "truncated": truncated,
        "sort": sort.as_str(),
        "conversations": conversations,
    });
    if sort == chat::ConversationSort::Day {
        // The day boundary is the operator's, and SQLite does not know their
        // zone, so the grouping happens here with the same offset every stamp on
        // the transcript uses.
        // A failed read here is a database that cannot answer, which is the
        // same fault the list above would have hit; it is reported rather than
        // turned into a silent UTC grouping.
        let stored_zone = match service.engine().setting(crate::zone::SETTING_TIMEZONE) {
            Ok(stored) => stored,
            Err(error) => return settings_unavailable(error).into_response(),
        };
        let zone = crate::zone::Zone::parse(stored_zone.as_deref());
        let offset = crate::zone::offset_minutes(db, zone);
        let days = chat::group_by_day(rows, offset, chat::today_on(offset));
        let groups: Vec<serde_json::Value> = days
            .iter()
            .map(|day| {
                serde_json::json!({
                    "key": day.key,
                    "label": day.label,
                    "conversations": day
                        .conversations
                        .iter()
                        .map(|row| conversation_row(row, counted(row)))
                        .collect::<Vec<_>>(),
                })
            })
            .collect();
        if let Some(object) = body.as_object_mut() {
            object.insert("groups".to_owned(), serde_json::Value::Array(groups));
        }
    }
    axum::Json(body).into_response()
}

/// `POST /v1/conversations` - start an empty conversation, `201` with its id.
///
/// The title is the existing placeholder constant, not a second spelling of it:
/// the first question names the conversation through the same code the browser
/// uses, so a device-created conversation is renameable by the browser and the
/// other way round.
pub async fn create_conversation(
    State(service): State<DeviceService>,
    headers: HeaderMap,
) -> Response {
    let token = match authenticate(&service, &headers) {
        Ok(token) => token,
        Err(error) => return error.into_response(),
    };
    if let Err(error) = require_scope(&token, Scope::Sessions) {
        return error.into_response();
    }
    // Housekeeping on a write, not on a timer: conversations with no messages are
    // the debris of clients that created a chat and never sent into it, and the
    // next creation is when the list is about to grow anyway.
    let _ = chat::prune_empty_conversations(service.engine().db(), 60);
    let id = match chat::create_conversation(service.engine().db()) {
        Ok(id) => id,
        Err(error) => {
            return DeviceError::db_unavailable(format!("cannot create the conversation: {error}"))
                .into_response();
        }
    };
    // The actor is the device, not `loopback`: this row says which paired client
    // started the conversation the transcript will be filed under.
    if let Err(error) = service.engine().auth().audit(
        token.device_id(),
        "conversation.created",
        Some(&format!("id={id}")),
    ) {
        return DeviceError::db_unavailable(format!(
            "cannot append the conversation.created audit row: {error}"
        ))
        .into_response();
    }
    (
        StatusCode::CREATED,
        axum::Json(serde_json::json!({
            "ok": true,
            "id": id,
            "title": chat::NEW_CONVERSATION_TITLE,
        })),
    )
        .into_response()
}

/// `GET /v1/conversations/{id}` - one conversation and its messages, oldest first.
///
/// An id the daemon does not hold is a typed 404 rather than an empty transcript:
/// a client that asked about a conversation it lost the id of has to be able to
/// tell "gone" from "nothing said yet".
/// `PATCH /v1/conversations/{id}` - rename a conversation.
///
/// The app has offered this for weeks and the daemon answered "not backed by Eris
/// yet", which is a missing feature wearing an error message. Only the title moves.
pub async fn rename_conversation(
    State(service): State<DeviceService>,
    Path(conversation_id): Path<String>,
    headers: HeaderMap,
    body: Body,
) -> Response {
    let token = match authenticate(&service, &headers) {
        Ok(token) => token,
        Err(error) => return error.into_response(),
    };
    if let Err(error) = require_scope(&token, Scope::Chat) {
        return error.into_response();
    }
    let fields = match read_fields(&headers, body).await {
        Ok(fields) => fields,
        Err(error) => return error.into_response(),
    };
    let title = field(&fields, "title");
    if title.trim().is_empty() {
        return DeviceError::bad_request(
            "invalid_request",
            "a `title` is required and cannot be blank",
        )
        .into_response();
    }
    match crate::web::chat::rename_conversation(service.engine().db(), &conversation_id, title) {
        Ok(true) => axum::Json(serde_json::json!({
            "ok": true,
            "id": conversation_id,
            "title": title.trim(),
        }))
        .into_response(),
        Ok(false) => DeviceError::conversation_not_found().into_response(),
        Err(error) => {
            DeviceError::db_unavailable(format!("cannot rename the conversation: {error}"))
                .into_response()
        }
    }
}

pub async fn conversation(
    State(service): State<DeviceService>,
    Path(conversation_id): Path<String>,
    headers: HeaderMap,
) -> Response {
    let token = match authenticate(&service, &headers) {
        Ok(token) => token,
        Err(error) => return error.into_response(),
    };
    if let Err(error) = require_scope(&token, Scope::Sessions) {
        return error.into_response();
    }
    let db = service.engine().db();
    let row = match chat::conversation(db, &conversation_id) {
        Ok(Some(row)) => row,
        Ok(None) => return DeviceError::conversation_not_found().into_response(),
        Err(error) => {
            return DeviceError::db_unavailable(format!("cannot read the conversation: {error}"))
                .into_response();
        }
    };
    // A `before` cursor walks backwards from the newest page, which is what a
    // transcript does when the operator scrolls up. Without one, the newest page
    // is still what comes back: the first page of a long chat is its beginning,
    // and a phone wants the end.
    let before = headers
        .get("x-before")
        .and_then(|value| value.to_str().ok())
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_owned);
    let (messages, truncated) = match chat::load_page(
        db,
        &conversation_id,
        before.as_deref(),
        CONVERSATION_MESSAGE_LIMIT,
    ) {
        Ok(read) => read,
        Err(error) => {
            return DeviceError::db_unavailable(format!(
                "cannot read the conversation messages: {error}"
            ))
            .into_response();
        }
    };
    // The conversation's own totals, taken over the rows this read returned.
    //
    // Over the page rather than the whole table on purpose: the page is what the
    // phone holds, so a session figure computed here and a transcript the phone
    // can scroll are the same set of rows. A page that is not the whole
    // conversation says so in `truncated`, and a client shows the figure as a
    // floor or leaves it out. Reading every row to total it would make opening a
    // long chat cost a full-table scan on the device listener.
    let totals = chat::stats_for(db, &messages);
    // What this chat has taught the skill library. Read from the learning
    // ledger, which is the only record that binds a created skill to the
    // conversation it came from.
    let learned = chat::learned_for(db, &conversation_id);
    // The count bound above is not a size bound, and this is the surface that has
    // to live with the difference: a tool-heavy conversation is megabytes of
    // stdout, and a phone that cannot finish reading it opens the chat blank.
    // Both bounds are reported, so a client can say what it is not showing
    // instead of quietly answering from a partial transcript.
    // The compaction status the client shows. Built from the same planner a real turn
    // uses, so a countdown cannot disagree with what the turn will do.
    let compaction = {
        let settings = |key: &str| crate::web::store::settings_get(db, key).ok().flatten();
        let window = totals.context_window.filter(|value| *value > 0);
        let share_pct =
            crate::web::context::share(settings(crate::web::context::SETTING_SHARE).as_deref());
        let plan = crate::web::context::plan(
            &messages,
            &conversation_id,
            window,
            share_pct,
            crate::web::context::overhead_reserve(db),
        );
        let dropping = messages.len().saturating_sub(plan.keep);
        let covered = crate::web::context::stored(db, &conversation_id)
            .ok()
            .flatten()
            .map(|summary| summary.rows);
        let health = crate::web::context::health(db, crate::auth::now());
        let status = crate::web::context::status(plan, dropping, covered, share_pct, &health);
        serde_json::json!({
            "estimate_tokens": status.estimate,
            "budget_tokens": status.budget,
            "used_pct": status.used_pct,
            "trigger_pct": status.trigger_pct,
            "keep": status.keep,
            "dropping": status.dropping,
            "covered": status.covered,
            "over": status.over,
            "held": status.held,
            "held_reason": status.held_reason,
            "will_compact": status.will_compact,
        })
    };
    let bounded = chat::bound_transcript(
        messages,
        chat::TRANSCRIPT_BYTE_BUDGET,
        chat::TOOL_OUTPUT_PREVIEW,
    );
    // Files that came with each row. One query for the conversation, not one per
    // message, and a failure to read them costs the attachments rather than the
    // transcript: a chat that cannot list its pictures still opens.
    let files_by_message = chat::attachments_by_message(db, &conversation_id).unwrap_or_default();
    // The operator's declared dollar prices, read once for the whole conversation
    // rather than per row. An empty table is the shipped state and means every
    // cost below is `null`, which is the honest answer for a daemon that has not
    // been told what a token costs.
    let prices = crate::web::pricing::prices_for(
        db,
        crate::web::store::settings_get(db, crate::web::pricing::SETTING_PRICES)
            .ok()
            .flatten()
            .as_deref(),
    );
    // Running totals for the whole conversation, accumulated in the same pass
    // that builds the rows: the messages are consumed here, so a second walk
    // would need a clone of every tool output in the transcript.
    let mut session_tool_calls = 0usize;
    let mut session_skill_calls = 0usize;
    let messages: Vec<serde_json::Value> = bounded
        .messages
        .into_iter()
        .map(|message| {
            let files = files_by_message.get(&message.id);
            let (tool_calls, skill_calls) = crate::web::chat::tool_and_skill_counts(&message.tools);
            session_tool_calls += tool_calls;
            session_skill_calls += skill_calls;
            let tool_list = crate::web::chat::tool_usage(&message.tools);
            let skill_list = crate::web::chat::skill_usage(&message.tools);
            serde_json::json!({
                "id": message.id,
                "role": message.role.as_str(),
                "body": message.body,
                "state": message.state.as_str(),
                "created_at": message.created_at,
                "reasoning": message.reasoning,
                "tools": message.tools,
                // The model that answered this row, when the daemon recorded
                // one. The footer names it, and without it a reopened chat could
                // not say which model replied no matter what else it knew.
                "model": message.model,
                // What the turn cost, as one object rather than six loose keys.
                //
                // The footer the phone draws under an answer wants the round
                // count, the wall time and the token split, and none of those
                // three were on this payload: only `tools` was, so a reopened
                // chat could say what ran and nothing about what it cost. Each
                // value is `null` when the row never recorded it, which is the
                // honest answer for a row written before the column existed -
                // a client omits a null field rather than printing a zero.
                //
                // `cost_usd` is null unless the operator declared a price for
                // this row's model. The daemon does not guess one, so a phone
                // that shows nothing here is reporting the truth rather than a
                // free turn.
                "accounting": {
                    "prompt_tokens": message.prompt_tokens,
                    "completion_tokens": message.completion_tokens,
                    "cached_tokens": message.cached_tokens,
                    "duration_ms": message.duration_ms,
                    "rounds": message.rounds,
                    "context_tokens": message.context_tokens,
                    "context_window": message.context_window,
                    // How many tools ran, and how many of those were skill
                    // reads. A skill is invoked with the `read_skill` tool, so
                    // it is already inside the tool count; the second number is
                    // the subset that came from the skill library, which the
                    // footer shows separately so a turn that consulted skills
                    // says so.
                    "tool_calls": tool_calls,
                    "skill_calls": skill_calls,
                    // The names behind those two numbers, for a footer that
                    // draws an extra line per family. Sent per row so a client
                    // never has to parse the recorded arguments itself, and
                    // shaped `{name, count}` so both lines render the same way.
                    "tool_list": tool_list,
                    "skill_list": skill_list,
                    "cost_usd": match crate::web::pricing::cost_of(
                        message.model.as_deref().unwrap_or_default(),
                        message.prompt_tokens,
                        message.completion_tokens,
                        message.cached_tokens,
                        &prices,
                    ) {
                        crate::web::pricing::Cost::Amount(amount) => Some(amount),
                        crate::web::pricing::Cost::Unpriced => None,
                    },
                },
                // The two handles a device needs to recognise its own rows. Sent
                // as explicit nulls rather than omitted, so a client can tell
                // "this row predates the column" from "the daemon forgot".
                "client_message_id": message.client_message_id,
                "job_id": message.job_id,
                // Additive: a client that does not know the key reads exactly
                // what it read before. An empty array rather than an omission,
                // so a phone can tell "no files" from "the daemon forgot".
                "attachments": files
                    .map(|files| files
                        .iter()
                        .map(|file| serde_json::json!({
                            "id": file.id,
                            "name": file.name,
                            "size": file.size,
                            "media_type": file.media_type,
                        }))
                        .collect::<Vec<_>>())
                    .unwrap_or_default(),
            })
        })
        .collect();
    axum::Json(serde_json::json!({
        "ok": true,
        "id": row.id,
        "title": row.title,
        // The model this conversation is on, provider-qualified, so a client can
        // draw the right badge for the chat it reopened instead of the daemon's
        // default or the one another chat picked. Additive: a client that does
        // not read it keeps working.
        "model": row.model,
        "messages": messages,
        // The conversation's totals, for the footer's session line and its
        // turn counter. `priced_answers` beside `answers` is what lets a client
        // tell a total that covers every reply from one that covers some of
        // them: equal means complete, fewer means the figure is a floor.
        // Additive keys: a client that does not know them reads exactly what it
        // read before.
        "totals": {
            "turns": totals.turns,
            "answers": totals.answers,
            "priced_answers": totals.priced_answers,
            "session_cost_usd": totals.session_cost_usd,
            "turn_cost_usd": totals.turn_cost_usd,
            "context_used": totals.context_used,
            "context_window": totals.context_window,
            "total_tokens": totals.total_tokens,
            "cache_hit_pct": totals.cache_hit_pct,
            // The whole conversation's tool and skill use, so a footer can say
            // what this chat has done rather than only what the last answer did.
            "tool_calls": session_tool_calls,
            "skill_calls": session_skill_calls,
            // What this conversation taught the library. A sub-footer shows
            // "3 skills learned" once a chat has produced knowledge, which is a
            // different fact from what it *used* and cannot be derived from the
            // transcript: the learning loop reviews an answer asynchronously,
            // so the creation lands after the turn that earned it.
            "skills_created": learned.created,
            "skills_appended": learned.appended,
        },
        // Where compaction stands for this conversation.
        //
        // Additive: a client that does not read it renders exactly what it did before.
        // A client that does can say how full the window is, what the trigger is, and
        // whether the next turn would summarise - which until now was only visible in
        // the audit log after the fact.
        "compaction": compaction,
        "truncated": truncated || bounded.omitted > 0,
        // Whether an older page exists, so a client can decide to ask for one
        // before it renders a top-of-list that claims to be the beginning.
        "has_more": truncated,
        // Older messages left out to fit the read, and tool outputs cut to their
        // preview. Additive keys: a client that does not know them reads exactly
        // what it read before.
        "omitted": bounded.omitted,
        "elided_outputs": bounded.elided_outputs,
    }))
    .into_response()
}

/// `POST /v1/conversations/{id}/clear` - drop that conversation's messages.
///
/// The deletion is [`chat::clear`], the same statement the dashboard's clear runs,
/// so a device clear and a browser clear cannot leave the transcript in two
/// different states. The conversation row stays: clearing a conversation is not
/// deleting it.
/// `POST /v1/conversations/{id}/compress` - summarise now, without waiting for a turn.
///
/// Compaction normally happens inside a turn, when the planner decides the window is
/// full. This lets an operator ask for it explicitly, which matters because the trigger
/// is a share of the model's window: on a 1M-token model the default 80% may never be
/// reached in a conversation someone actually types, so "compress now" is the only way
/// to trade verbatim history for a summary early.
///
/// It runs the same summary call the turn would, stores the same record, and reports
/// what it produced. A refusal is a refusal with a reason rather than a no-op: the
/// breaker, an unconfigured role, and a conversation with nothing settled all answer
/// differently so the client can say which.
pub async fn compress_conversation(
    State(service): State<DeviceService>,
    Path(conversation_id): Path<String>,
    headers: HeaderMap,
) -> Response {
    let token = match authenticate(&service, &headers) {
        Ok(token) => token,
        Err(error) => return error.into_response(),
    };
    if let Err(error) = require_scope(&token, Scope::Sessions) {
        return error.into_response();
    }
    let db = service.engine().db();
    match chat::conversation(db, &conversation_id) {
        Ok(Some(_)) => {}
        Ok(None) => return DeviceError::conversation_not_found().into_response(),
        Err(error) => {
            return DeviceError::db_unavailable(format!("cannot read the conversation: {error}"))
                .into_response();
        }
    }

    // The role has to resolve before anything is read: an unconfigured summariser is a
    // different answer from a conversation with nothing to summarise.
    let compression = match chat::aux_pinned_config(service.engine(), "compression") {
        Ok(Some(config)) => config,
        Ok(None) => {
            return axum::Json(serde_json::json!({
                "ok": false,
                "reason": "no_model",
                "message": "no summariser is configured for compression",
            }))
            .into_response();
        }
        Err(error) => {
            return DeviceError::db_unavailable(format!(
                "cannot resolve the compression role: {error}"
            ))
            .into_response();
        }
    };

    let now = crate::auth::now();
    let health = crate::web::context::health(db, now);
    if !health.allowed() {
        return axum::Json(serde_json::json!({
            "ok": false,
            "reason": "held",
            "message": health.reason(),
        }))
        .into_response();
    }

    let messages = match chat::load_page(db, &conversation_id, None, CONVERSATION_MESSAGE_LIMIT) {
        Ok((read, _)) => read,
        Err(error) => {
            return DeviceError::db_unavailable(format!("cannot read the messages: {error}"))
                .into_response();
        }
    };
    let carried = crate::web::context::stored(db, &conversation_id)
        .ok()
        .flatten();
    // Everything settled is fair game for an explicit request: the point is to
    // summarise the history the operator is worried about, not only the slice a turn
    // would have trimmed.
    //
    // The comment said that and the code did the opposite. It used the row-count
    // cut - everything past the newest twenty-four rows - so a conversation shorter
    // than that had nothing to summarise and the answer was "there is no settled
    // history to summarise yet" for a conversation with a hundred rows in it. An
    // explicit request keeps everything but the newest row.
    let dropped = chat::dropped_keeping(&messages, "", 0);
    if dropped.is_empty() {
        return axum::Json(serde_json::json!({
            "ok": false,
            "reason": "nothing",
            "message": "there is no settled history to summarise yet",
        }))
        .into_response();
    }

    // The summary call builds a runtime of its own and blocks on it, which panics on a
    // runtime worker ("cannot start a runtime from within a runtime"). Called straight
    // from this handler it killed the connection before any answer was written, and the
    // proxy in front reported it as a bare 502 - so "Compress now" never once worked.
    // `spawn_blocking` is the contract for every call that waits on a provider.
    let dropped_len = dropped.len();
    let summarised = tokio::task::spawn_blocking(move || {
        crate::web::context::compress(&compression, &dropped, carried.as_ref())
    })
    .await;
    let outcome = match summarised {
        Ok(outcome) => outcome,
        Err(error) => {
            return DeviceError::db_unavailable(format!("the summariser stopped: {error}"))
                .into_response();
        }
    };
    match outcome {
        crate::web::context::Outcome::Fresh(summary) => {
            crate::web::context::record_success(db);
            if let Err(error) = crate::web::context::store(db, &conversation_id, &summary) {
                return DeviceError::db_unavailable(format!("cannot store the summary: {error}"))
                    .into_response();
            }
            let _ = service.engine().auth().audit(
                token.device_id(),
                "chat.compression",
                Some(&format!(
                    "explicit; dropped={}; covered={}; summary_chars={}",
                    dropped_len,
                    summary.rows,
                    summary.text.len()
                )),
            );
            axum::Json(serde_json::json!({
                "ok": true,
                "covered": summary.rows,
                "summary_chars": summary.text.len(),
            }))
            .into_response()
        }
        crate::web::context::Outcome::NothingNew => axum::Json(serde_json::json!({
            "ok": false,
            "reason": "nothing_new",
            "message": "the existing summary already covers this history",
        }))
        .into_response(),
        crate::web::context::Outcome::Failed => {
            let waited = crate::web::context::record_failure(db, now);
            axum::Json(serde_json::json!({
                "ok": false,
                "reason": "failed",
                "message": format!("the summariser did not answer; cooling down {waited}s"),
            }))
            .into_response()
        }
    }
}

pub async fn clear_conversation(
    State(service): State<DeviceService>,
    Path(conversation_id): Path<String>,
    headers: HeaderMap,
) -> Response {
    let token = match authenticate(&service, &headers) {
        Ok(token) => token,
        Err(error) => return error.into_response(),
    };
    if let Err(error) = require_scope(&token, Scope::Sessions) {
        return error.into_response();
    }
    let db = service.engine().db();
    match chat::conversation(db, &conversation_id) {
        Ok(Some(_)) => {}
        Ok(None) => return DeviceError::conversation_not_found().into_response(),
        Err(error) => {
            return DeviceError::db_unavailable(format!("cannot read the conversation: {error}"))
                .into_response();
        }
    }
    let cleared = match chat::clear(db, &conversation_id) {
        Ok(cleared) => cleared,
        Err(error) => {
            return DeviceError::db_unavailable(format!("cannot clear the conversation: {error}"))
                .into_response();
        }
    };
    if let Err(error) = service.engine().auth().audit(
        token.device_id(),
        "conversation.cleared",
        Some(&format!("id={conversation_id}; {cleared} messages")),
    ) {
        return DeviceError::db_unavailable(format!(
            "cannot append the conversation.cleared audit row: {error}"
        ))
        .into_response();
    }
    axum::Json(serde_json::json!({
        "ok": true,
        "cleared": cleared,
    }))
    .into_response()
}

/// `DELETE /v1/sessions/{id}` and `DELETE /v1/conversations/{id}` - drop a
/// conversation and its transcript.
///
/// The phone calls this `deleteSession`, and it called `/v1/sessions/{id}`, a path
/// this daemon only answered with `GET` for a *device* session. The client removed
/// the row from its own list and then failed the sync, so a deleted chat came back
/// on the next refresh: "Removed locally - sync failed: deleteSession is not backed
/// by Eris yet." Both spellings answer here now, because a client cannot be fixed
/// from this side and the two names are the same object to the person pressing
/// delete.
///
/// The deletion is [`chat::delete_conversation`], the same statement the
/// dashboard's own delete runs, so a phone delete and a browser delete cannot leave
/// the transcript in two different states. Unlike clear, the conversation row goes
/// too: that is the whole difference between the two commands.
pub async fn delete_conversation(
    State(service): State<DeviceService>,
    Path(conversation_id): Path<String>,
    headers: HeaderMap,
) -> Response {
    let token = match authenticate(&service, &headers) {
        Ok(token) => token,
        Err(error) => return error.into_response(),
    };
    if let Err(error) = require_scope(&token, Scope::Sessions) {
        return error.into_response();
    }
    let db = service.engine().db();
    match chat::conversation(db, &conversation_id) {
        Ok(Some(_)) => {}
        Ok(None) => return DeviceError::conversation_not_found().into_response(),
        Err(error) => {
            return DeviceError::db_unavailable(format!("cannot read the conversation: {error}"))
                .into_response();
        }
    }
    let removed = match chat::delete_conversation(db, &conversation_id) {
        Ok(removed) => removed,
        Err(error) => {
            return DeviceError::db_unavailable(format!("cannot delete the conversation: {error}"))
                .into_response();
        }
    };
    if let Err(error) = service.engine().auth().audit(
        token.device_id(),
        "conversation.deleted",
        Some(&format!("id={conversation_id}; {removed} messages")),
    ) {
        return DeviceError::db_unavailable(format!(
            "cannot append the conversation.deleted audit row: {error}"
        ))
        .into_response();
    }
    // An explicit body rather than `204`: the client decodes an empty struct, and
    // the count is the only way an operator can tell a delete that found a
    // transcript from one that found a row already empty.
    axum::Json(serde_json::json!({
        "ok": true,
        "deleted": true,
        "removed": removed,
        "messages": removed,
    }))
    .into_response()
}

// ---------------------------------------------------------------------------
// GET /v1/turns/{id}/events
// ---------------------------------------------------------------------------

/// The SSE stream for one job: replay strictly after `Last-Event-ID`, then tail.
///
/// A resume point older than the retention window is a `409 buffer_miss` with a
/// snapshot URL, never a partial stream that looks complete: a client that has
/// lost frames has to know it lost them.
pub async fn events(
    State(service): State<DeviceService>,
    Path(job_id): Path<String>,
    Query(params): Query<std::collections::HashMap<String, String>>,
    headers: HeaderMap,
) -> Response {
    let token = match authenticate(&service, &headers) {
        Ok(token) => token,
        Err(error) => return error.into_response(),
    };
    if let Err(error) = require_scope(&token, Scope::Sessions) {
        return error.into_response();
    }

    let store = service.hub().store();
    let job = match store.job(&job_id) {
        Ok(Some(job)) if job.device_id.as_deref() == Some(token.device_id()) => job,
        Ok(_) => return DeviceError::job_not_found().into_response(),
        Err(error) => {
            return DeviceError::db_unavailable(format!("cannot read job state: {error}"))
                .into_response();
        }
    };

    // A request that names no position is not asking for a resume, it is asking to
    // watch. That distinction is the whole difference between a phone attached to
    // a turn and a phone that went quiet: with no header the old code replayed
    // from zero, and once a long turn pruned its early frames that read as
    // `409 buffer_miss` on every reconnect, forever, because a client with no
    // resume support can never name a position that is still retained. A fresh
    // connection now starts at the current tail: it misses what it missed (it
    // polls the transcript for that) and hears everything from here on.
    let resume_from = match headers.get(LAST_EVENT_ID_HEADER) {
        Some(value) => {
            let text = value.to_str().unwrap_or("").trim();
            match text.parse::<i64>() {
                Ok(seq) if seq >= 0 => Some(seq),
                _ => {
                    return DeviceError::bad_request(
                        "last_event_id_invalid",
                        "Last-Event-ID must be a non-negative event sequence number",
                    )
                    .into_response();
                }
            }
        }
        None if FrameKind::terminal_for_status(&job.status).is_some() => {
            // A finished job is a transcript, not a live turn: a fresh reader
            // wants everything it retained, so replay from the start.
            Some(0)
        }
        None => match store.max_seq(&job_id) {
            Ok(seq) => seq.or(Some(0)),
            Err(error) => {
                return DeviceError::db_unavailable(format!("cannot read the event log: {error}"))
                    .into_response();
            }
        },
    };
    let last_event_id = resume_from.unwrap_or(0);

    // Subscribe before reading, so a frame written between the read and the tail
    // is delivered by the channel rather than lost in the gap.
    let receiver = service.hub().subscribe(&job_id);
    // Ground truth for a question a screenshot cannot answer: is a phone attached
    // to this turn, and does it stay attached while the turn runs long. A stream
    // that attaches and dies is a transport problem; one that never attaches, or
    // that is refused, is the app's. Logged at info so it lands in the journal
    // without turning up the whole daemon.
    tracing::info!(
        job = %job_id,
        resume_from = last_event_id,
        "device stream attached"
    );

    let mut replay = match store.events_after(&job_id, last_event_id) {
        Ok(replay) => replay,
        Err(error) => {
            return DeviceError::db_unavailable(format!("cannot read the event log: {error}"))
                .into_response();
        }
    };
    let oldest = match store.min_seq(&job_id) {
        Ok(oldest) => oldest,
        Err(error) => {
            return DeviceError::db_unavailable(format!("cannot read the event log: {error}"))
                .into_response();
        }
    };
    if let Some(oldest) = oldest
        && headers.contains_key(LAST_EVENT_ID_HEADER)
        && oldest > last_event_id.saturating_add(1)
    {
        return DeviceError::buffer_miss(job.session_id.as_deref().unwrap_or("")).into_response();
    }

    let replay_last = replay
        .last()
        .map(|frame| frame.seq)
        .unwrap_or(last_event_id);
    let mut replay_ended = replay.last().is_some_and(TurnFrame::is_terminal);

    // A job that is already terminal will never be written to again, but its
    // log can still be missing the terminal frame: a process that died between
    // the last delta and the finish, or a sweep that has not run yet. Tailing
    // such a stream would wait for an ending nobody can publish. Synthesise the
    // frame the status promises, for this response only. The boot sweep owns
    // persistence; a read path never writes.
    if !replay_ended && let Some(kind) = FrameKind::terminal_for_status(&job.status) {
        let text = if kind == FrameKind::Done {
            store.reply_text(&job_id).unwrap_or_default()
        } else {
            String::new()
        };
        replay.push(TurnFrame {
            seq: replay_last.saturating_add(1),
            kind,
            data: synthetic_terminal(kind, text),
        });
        replay_ended = true;
    }

    // `audio=1` asks for the answer as speech, clause by clause. It is opt-in
    // because it changes what the stream carries: a reader that did not ask sees
    // exactly the frames it saw before, in the same order. The provider config is
    // resolved once here because the chat-audio engine reads its base from it.
    let speech_config = crate::web::chat::turn_config(service.engine())
        .ok()
        .flatten();
    let wants_audio = params.get("audio").is_some_and(|value| value.trim() == "1")
        && crate::speech::enabled(service.engine().db())
        && crate::speech::engine_healthy(service.engine().db(), speech_config.as_ref()).await;

    let base: Pin<Box<dyn Stream<Item = TurnFrame> + Send>> = match (replay_ended, receiver) {
        (false, Some(receiver)) => {
            let live = BroadcastStream::new(receiver).filter_map(move |item| match item {
                // A live-only frame (seq 0) has nothing to resume from, so the
                // resume boundary does not apply to it: dropping it would hide
                // the output a reconnecting reader is waiting for.
                Ok(frame) if frame.seq == 0 || frame.seq > replay_last => Some(frame),
                // A lagged subscriber missed frames in this process. The ids
                // it already has tell it what to ask for next, and a resume
                // past the retention window gets the documented 409.
                _ => None,
            });
            Box::pin(tokio_stream::iter(replay).chain(live))
        }
        // A job with no live worker (finished, or from an earlier process)
        // is answered from the log alone.
        _ => Box::pin(tokio_stream::iter(replay)),
    };

    let stream: Pin<Box<dyn Stream<Item = Result<Event, Infallible>> + Send>> = if wants_audio {
        // The stream is driven by a task because synthesis is a second await on
        // every clause, and a stream combinator that holds two awaits at once is
        // one more thing to get wrong. The channel is the seam: one reader, one
        // writer, and the client closing the connection ends both.
        let (sender, receiver) = tokio::sync::mpsc::channel::<Result<Event, Infallible>>(64);
        let mut splicer = SpeechSplicer {
            db: service.engine().db().clone(),
            config: chat::turn_config(service.engine()).ok().flatten(),
            turn_id: job_id.clone(),
            pending: String::new(),
            index: 0,
        };
        tokio::spawn(async move {
            let mut base = base;
            while let Some(frame) = base.next().await {
                let mut before: Vec<TurnFrame> = Vec::new();
                splicer.observe(&frame, &mut before).await;
                for clause in before {
                    if sender.send(Ok(frame_event(&clause))).await.is_err() {
                        return;
                    }
                }
                if sender.send(Ok(frame_event(&frame))).await.is_err() {
                    return;
                }
            }
        });
        Box::pin(ReceiverStream::new(receiver))
    } else {
        Box::pin(base.map(|frame| Ok::<_, Infallible>(frame_event(&frame))))
    };

    // Tell every layer between this process and the phone not to hold bytes.
    //
    // An event stream is only useful if each event arrives as it is written, and a
    // reverse proxy that buffers will hold the first tokens behind whichever threshold it
    // chose. `X-Accel-Buffering: no` is the nginx-family hint, and `Cache-Control: no-cache`
    // is the one a generic cache respects; neither is set by the SSE type, so a phone that
    // reaches this daemon through a proxy sees first-token latency that the daemon cannot
    // measure or explain.
    let mut response = Sse::new(stream)
        .keep_alive(
            KeepAlive::new()
                .interval(std::time::Duration::from_secs(KEEP_ALIVE_SECONDS))
                .text("keep-alive"),
        )
        .into_response();
    let headers = response.headers_mut();
    headers.insert(
        axum::http::header::CACHE_CONTROL,
        axum::http::HeaderValue::from_static("no-cache, no-transform"),
    );
    headers.insert(
        axum::http::HeaderName::from_static("x-accel-buffering"),
        axum::http::HeaderValue::from_static("no"),
    );
    response
}

// ---------------------------------------------------------------------------
// POST /v1/turns/{id}/cancel
// ---------------------------------------------------------------------------

/// Stop a running turn. Idempotent in the sense that matters: a second cancel is
/// a `409 turn_not_cancellable`, not a second `cancelled` frame.
/// `POST /v1/turns/{id}/ack` - how far the client has consumed this turn.
///
/// The body is `{"acked_seq": n}`. The answer is the mark the daemon now holds,
/// which may be higher than the one presented: an ack only ever moves forward,
/// and a phone that reconnects and replays an older one is told the truth rather
/// than silently ignored.
pub async fn ack_turn(
    State(service): State<DeviceService>,
    Path(job_id): Path<String>,
    headers: HeaderMap,
    body: Body,
) -> Response {
    let token = match authenticate(&service, &headers) {
        Ok(token) => token,
        Err(error) => return error.into_response(),
    };
    if let Err(error) = require_scope(&token, Scope::Chat) {
        return error.into_response();
    }
    let fields = match read_fields(&headers, body).await {
        Ok(fields) => fields,
        Err(error) => return error.into_response(),
    };
    let Some(raw) = fields.get("acked_seq") else {
        return DeviceError::bad_request(
            "acked_seq_missing",
            "the body named no `acked_seq`: an acknowledgement needs the sequence it covers"
                .to_owned(),
        )
        .into_response();
    };
    let acked_seq = match raw.trim().parse::<i64>() {
        Ok(seq) if seq >= 0 => seq,
        _ => {
            return DeviceError::bad_request(
                "acked_seq_invalid",
                "`acked_seq` must be a non-negative sequence number".to_owned(),
            )
            .into_response();
        }
    };
    match service
        .hub()
        .store()
        .acknowledge(&job_id, token.device_id(), acked_seq)
    {
        Ok(Some(mark)) => axum::Json(serde_json::json!({
            "ok": true,
            "acked_seq": mark,
        }))
        .into_response(),
        Ok(None) => DeviceError::job_not_found().into_response(),
        Err(error) => DeviceError::db_unavailable(format!(
            "the acknowledgement could not be recorded: {error}"
        ))
        .into_response(),
    }
}

pub async fn cancel(
    State(service): State<DeviceService>,
    Path(job_id): Path<String>,
    headers: HeaderMap,
) -> Response {
    let token = match authenticate(&service, &headers) {
        Ok(token) => token,
        Err(error) => return error.into_response(),
    };
    if let Err(error) = require_scope(&token, Scope::Chat) {
        return error.into_response();
    }
    // The body lives in one function so the RPC shim serves the same turn
    // without a second copy of the ownership rule.
    match cancel_turn_for(&service, token.device_id(), &job_id) {
        Ok(body) => axum::Json(body).into_response(),
        Err(error) => error.into_response(),
    }
}

/// Cancel a turn this device owns. The one implementation, for both the route
/// and the shim.
///
/// # Errors
///
/// `job_not_found` for a turn that is not this device's, `turn_not_cancellable`
/// for one that already ended, and `db_unavailable` when state cannot be read.
pub fn cancel_turn_for(
    service: &DeviceService,
    device_id: &str,
    job_id: &str,
) -> Result<serde_json::Value, DeviceError> {
    let store = service.hub().store();
    match store.job(job_id) {
        Ok(Some(job)) if job.device_id.as_deref() == Some(device_id) => {}
        Ok(_) => return Err(DeviceError::job_not_found()),
        Err(error) => {
            return Err(DeviceError::db_unavailable(format!(
                "cannot read job state: {error}"
            )));
        }
    }
    match service.hub().cancel(job_id) {
        Ok(Some(_)) => Ok(serde_json::json!({"ok": true, "state": "cancelled"})),
        Ok(None) => Err(DeviceError::new(
            StatusCode::CONFLICT,
            "turn_not_cancellable",
            "the turn already finished: there is nothing left to cancel",
        )),
        Err(error) => Err(DeviceError::db_unavailable(format!(
            "cannot cancel the turn: {error}"
        ))),
    }
}

// ---------------------------------------------------------------------------
// GET /v1/turns/{id}/asked and POST /v1/turns/{id}/answer
// ---------------------------------------------------------------------------

/// The job, if it is this device's. A turn belonging to another device is
/// reported as missing rather than forbidden: the id is not a secret a stranger
/// should be able to confirm by watching for the difference.
fn own_job(
    service: &DeviceService,
    job_id: &str,
    device: &str,
) -> Result<crate::device::turns::JobRow, DeviceError> {
    match service.hub().store().job(job_id) {
        Ok(Some(job)) if job.device_id.as_deref() == Some(device) => Ok(job),
        Ok(_) => Err(DeviceError::job_not_found()),
        Err(error) => Err(DeviceError::db_unavailable(format!(
            "cannot read job state: {error}"
        ))),
    }
}

/// `GET /v1/turns/{id}/asked` - the question this turn is waiting on, if any.
///
/// The question also rides the job stream as an `asked` frame. This route is for
/// the client that was not listening at that moment: a phone whose stream dropped,
/// or one that opened the job after the card had gone out. It reads the live
/// registry rather than the job log, because the interesting question is whether
/// somebody can still answer - a settled or abandoned question is not answerable,
/// and a card that says "waiting" when nothing is would be worse than no card.
pub async fn asked(
    State(service): State<DeviceService>,
    Path(job_id): Path<String>,
    headers: HeaderMap,
) -> Response {
    let token = match authenticate(&service, &headers) {
        Ok(token) => token,
        Err(error) => return error.into_response(),
    };
    if let Err(error) = require_scope(&token, Scope::Chat) {
        return error.into_response();
    }
    if let Err(error) = own_job(&service, &job_id, token.device_id()) {
        return error.into_response();
    }
    let mut body = serde_json::json!({
        "ok": true,
        "waiting": false,
        "asked": serde_json::Value::Null,
    });
    // A service with no registry cannot have a question parked, and says so as
    // "nothing waiting" rather than as an error: there is nothing wrong with the
    // request, there is just nobody asking.
    if let Some(registry) = service.clarify() {
        // The key this job's question is parked under. A turn that named no
        // conversation asks under its own job id; one that named a conversation
        // asks under that id, so the dashboard's answer route finds it too.
        let key = service
            .hub()
            .ask_key(&job_id)
            .unwrap_or_else(|| job_id.clone());
        if let Some((id, request)) = registry.waiting_for(&key) {
            body["waiting"] = serde_json::Value::Bool(true);
            body["asked"] = serde_json::json!({
                "id": id,
                "request": request,
            });
        }
    }
    axum::Json(body).into_response()
}

/// `POST /v1/turns/{id}/answer` - settle the question a turn is waiting on.
///
/// This is the resume half of `/v1/turns`. A `clarify` call parks the turn's own
/// blocking thread, so an answer landing here is what lets that thread continue
/// with the answer as the tool result. The answer lands on the same registry the
/// dashboard's `/dashboard/chat/answer` lands on, which is deliberate: a question
/// asked by a phone turn is answerable from the browser, and one asked by a browser
/// turn is answerable from the phone.
///
/// Two shapes of answer, the two the card can produce: picked labels (optionally
/// with a note), or typed words with nothing picked. Anything else is refused by
/// name, because a settle that landed nothing would leave the turn waiting out the
/// hour for an answer nobody sent.
pub async fn answer_asked(
    State(service): State<DeviceService>,
    Path(job_id): Path<String>,
    headers: HeaderMap,
    body: Body,
) -> Response {
    let token = match authenticate(&service, &headers) {
        Ok(token) => token,
        Err(error) => return error.into_response(),
    };
    if let Err(error) = require_scope(&token, Scope::Chat) {
        return error.into_response();
    }
    if let Err(error) = own_job(&service, &job_id, token.device_id()) {
        return error.into_response();
    }
    let fields = match read_fields(&headers, body).await {
        Ok(fields) => fields,
        Err(error) => return error.into_response(),
    };
    // A job that is already terminal has no turn left to wake. Saying "answered"
    // for a question whose thread is gone would report a decision nobody received.
    if let Ok(Some(status)) = service.hub().store().status(&job_id)
        && !matches!(status.as_str(), "queued" | "running")
    {
        return DeviceError::new(
            StatusCode::CONFLICT,
            "turn_finished",
            format!("the turn already finished ({status}): there is no question left to answer"),
        )
        .into_response();
    }
    let question = {
        let raw = field(&fields, "question").to_owned();
        if raw.is_empty() {
            // The card knows which question it is; a client that did not repeat it
            // still gets a usable sentence rather than an empty quote.
            "the question".to_owned()
        } else {
            raw
        }
    };
    // Labels arrive separated by the unit separator, the same wire shape the
    // dashboard's answer route takes, so one card's script serves both surfaces.
    let labels: Vec<String> = field(&fields, "labels")
        .split('\u{1f}')
        .map(str::trim)
        .filter(|label| !label.is_empty())
        .map(str::to_owned)
        .collect();
    let note = field(&fields, "note").trim().to_owned();
    let typed = field(&fields, "text").trim().to_owned();
    let answer = if !labels.is_empty() {
        crate::web::clarify::Answer::Chosen {
            question,
            labels,
            note: (!note.is_empty()).then_some(note),
        }
    } else if !typed.is_empty() {
        crate::web::clarify::Answer::Typed {
            question,
            text: typed,
        }
    } else {
        return DeviceError::bad_request(
            "answer_empty",
            "an answer needs a picked choice or some words, and this one had neither",
        )
        .into_response();
    };

    let Some(registry) = service.clarify() else {
        return DeviceError::new(
            StatusCode::CONFLICT,
            "nothing_waiting",
            "this daemon has no question registry, so no turn is waiting on an answer",
        )
        .into_response();
    };
    let key = service
        .hub()
        .ask_key(&job_id)
        .unwrap_or_else(|| job_id.clone());
    let landed = registry.answer(&key, answer.clone());
    let detail = format!(
        "job={job_id}; conversation={key}; {}",
        if landed { "settled" } else { "nothing waiting" }
    );
    if let Err(error) =
        service
            .engine()
            .auth()
            .audit(token.device_id(), "chat.answer", Some(&detail))
    {
        return DeviceError::db_unavailable(format!(
            "the answer was settled but the audit row could not be appended: {error}"
        ))
        .into_response();
    }
    if !landed {
        return DeviceError::new(
            StatusCode::CONFLICT,
            "nothing_waiting",
            "this turn is not waiting on a question: it was already answered, timed \
             out, or the turn has ended",
        )
        .into_response();
    }
    axum::Json(serde_json::json!({
        "ok": true,
        "rendered": answer.render(),
    }))
    .into_response()
}

// ---------------------------------------------------------------------------
// GET /v1/sessions/{id}
// ---------------------------------------------------------------------------

/// `session.history` - the transcript of the conversation a session is in.
///
/// The app loads a conversation from this, and the daemon did not serve it. Every
/// other way the app had of seeing a finished answer was the live stream, so a turn
/// whose stream dropped left an empty bubble that no refresh could fill - the daemon
/// had the answer written and stored, and the app had no route to it.
///
/// A session is a device's view of a conversation, so the transcript is the
/// conversation the session's turns belong to, oldest row first. A session with no
/// turns yet has no conversation and no rows, which is an empty list rather than an
/// error: a new chat is not a failure.
///
/// The shape is the one the app already decodes: `role`, `content`, `timestamp` and
/// `row_id`.
pub fn session_history(
    engine: &crate::onboarding::SetupEngine,
    session_id: &str,
) -> Result<serde_json::Value, DeviceError> {
    let db = engine.db();
    // The conversation this session's turns belong to. The most recent turn names
    // it; a session that has run several turns in one chat names the same one each
    // time.
    let found = db.with_conn(|conn| {
        let mut statement = conn.prepare(
            "SELECT conversation_id FROM jobs WHERE session_id = ?1 \
             AND conversation_id IS NOT NULL ORDER BY created_at DESC LIMIT 1",
        )?;
        let mut rows = statement.query([session_id])?;
        let value = match rows.next()? {
            Some(row) => Some(row.get::<_, String>(0)?),
            None => None,
        };
        Ok(value)
    });
    let conversation: Option<String> = match found {
        Ok(value) => value,
        Err(error) => {
            return Err(DeviceError::db_unavailable(format!(
                "cannot find the session: {error}"
            )));
        }
    };
    let Some(conversation) = conversation else {
        return Ok(serde_json::json!({ "messages": [] }));
    };
    let messages = crate::web::chat::load(db, &conversation).map_err(|error| {
        DeviceError::db_unavailable(format!("cannot read the transcript: {error}"))
    })?;
    let rows: Vec<serde_json::Value> = messages
        .iter()
        .map(|message| {
            serde_json::json!({
                "role": message.role.as_str(),
                "content": message.body,
                "timestamp": message.created_at,
                "row_id": message.id,
                "state": message.state.as_str(),
            })
        })
        .collect();
    Ok(serde_json::json!({
        "messages": rows,
        "conversation_id": conversation,
    }))
}

/// The snapshot a `buffer_miss` points at: the session and every turn in it.
pub async fn session(
    State(service): State<DeviceService>,
    Path(session_id): Path<String>,
    headers: HeaderMap,
) -> Response {
    let token = match authenticate(&service, &headers) {
        Ok(token) => token,
        Err(error) => return error.into_response(),
    };
    if let Err(error) = require_scope(&token, Scope::Sessions) {
        return error.into_response();
    }
    let store = service.hub().store();
    let row = match store.session(&session_id) {
        Ok(Some(row)) if row.device_id.as_deref() == Some(token.device_id()) => row,
        Ok(_) => return DeviceError::session_not_found().into_response(),
        Err(error) => {
            return DeviceError::db_unavailable(format!("cannot read the session: {error}"))
                .into_response();
        }
    };
    let state = if row.revoked_at.is_some() {
        "revoked"
    } else if crate::auth::parse_timestamp(&row.expires_at)
        .map(|at| crate::auth::now() >= at)
        .unwrap_or(true)
    {
        "expired"
    } else {
        "active"
    };
    let turns = match store.session_turns(&session_id) {
        Ok(turns) => turns,
        Err(error) => {
            return DeviceError::db_unavailable(format!("cannot read the session turns: {error}"))
                .into_response();
        }
    };
    let turns: Vec<serde_json::Value> = turns
        .into_iter()
        .map(|turn| {
            serde_json::json!({
                "job_id": turn.job_id,
                "state": turn.status,
                "text": turn.text,
                "created_at": turn.created_at,
                "finished_at": turn.finished_at,
            })
        })
        .collect();
    axum::Json(serde_json::json!({
        "ok": true,
        "session_id": session_id,
        "state": state,
        "turns": turns,
    }))
    .into_response()
}

// ---------------------------------------------------------------------------
// /v1/settings
// ---------------------------------------------------------------------------

/// The six groups a capability can belong to.
///
/// These are the web settings tabs and the iOS settings sections, in the order
/// both render them. **There is no seventh.** A group that is not here has no tab
/// on the web page and no section on the phone, so a field in it would be
/// unreachable on both surfaces while looking present in the record.
pub const SETTING_GROUPS: [&str; 6] = [
    "models",
    "assistant",
    "memory",
    "devices",
    "automation",
    "system",
];

/// What kind of value a setting holds.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SettingKind {
    /// Any text, within the field's own length limits.
    Text,
    /// One of a closed list.
    Enum(&'static [&'static str]),
    /// `true` or `false`.
    Bool,
    /// A whole number, inclusive of both bounds.
    ///
    /// The bounds are the range the reader itself honours, so a value accepted
    /// here is a value the record reads back unchanged. An unbounded `int` would
    /// let a write pin 100000 rounds while every read clamped it back to the
    /// default, and the record would then disagree with the row it came from.
    Int(u32, u32),
    /// A time zone: `host`, `UTC`, or an offset like `-04:00`.
    ///
    /// Its own kind rather than [`Self::Text`] because a zone that does not parse
    /// is silently the host zone, so a settings screen that accepted `Mars` and
    /// then showed `host` would be lying twice.
    Zone,
}

impl SettingKind {
    /// The `type` the record spells for this kind.
    ///
    /// A zone is a string on the wire whose shape a client can check the same
    /// way, so it is spelled `string`: the record's four types are the four a
    /// form control is chosen from, and a fifth would break both clients.
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Text | Self::Zone => "string",
            Self::Enum(_) => "enum",
            Self::Bool => "bool",
            Self::Int(_, _) => "int",
        }
    }

    /// The `options` the record spells: the closed list for an enum, `null`
    /// otherwise.
    #[must_use]
    pub fn options(self) -> Option<&'static [&'static str]> {
        match self {
            Self::Enum(values) => Some(values),
            _ => None,
        }
    }
}

/// One operator-facing setting, described once.
///
/// The record is built by iterating [`SETTING_SPECS`], and a write looks its key
/// up in the same table. One table, two uses, so the record cannot offer a field
/// the write refuses, and the write cannot accept a field the record never
/// mentions.
pub struct SettingSpec {
    /// The field name, which is also the write body's field name.
    pub key: &'static str,
    /// What the operator reads beside it.
    pub label: &'static str,
    /// One of [`SETTING_GROUPS`].
    pub group: &'static str,
    /// The value's kind.
    pub kind: SettingKind,
    /// The `settings` row this reads and writes.
    pub row: &'static str,
    /// Whether `POST /v1/settings` accepts this key today.
    pub writable: bool,
    /// The value as a string, in the spelling a write uses.
    pub read: fn(&SetupEngine) -> Result<String, DeviceError>,
    /// How a submitted value is tidied before it is stored, when the row has a
    /// shape of its own.
    ///
    /// `None` means the kind's own rule is the whole rule. A comma-separated
    /// device list is the case that needs it: trimmed, deduplicated and joined,
    /// so the row holds exactly what the record reads back, and the audit detail
    /// quotes the value that was actually written rather than the one that was
    /// typed.
    pub normalize: Option<fn(&str) -> String>,
}

/// A refusal for a value a closed list does not hold.
fn kind_refusal(spec: &SettingSpec, submitted: &str, allowed: &str) -> DeviceError {
    if allowed.is_empty() {
        return DeviceError::bad_request(
            "settings_value_invalid",
            format!("{} does not accept {}", spec.key, shown_value(submitted)),
        );
    }
    refuse_value(spec.key, "settings_value_invalid", submitted, allowed)
}

/// Check one submitted value against the spec's kind, or say what it accepts.
///
/// This is the whole validation for every setting except the four with a rule of
/// their own: a model has to be an id the endpoint publishes, the permission pair
/// is checked together, and the vault backend needs a directory that exists.
pub fn validate_setting(spec: &SettingSpec, raw: &str) -> Result<(), DeviceError> {
    let trimmed = raw.trim();
    match spec.kind {
        SettingKind::Text => Ok(()),
        SettingKind::Enum(values) => {
            if values
                .iter()
                .any(|known| known.eq_ignore_ascii_case(trimmed))
            {
                Ok(())
            } else {
                Err(kind_refusal(spec, trimmed, &values.join(", ")))
            }
        }
        SettingKind::Bool => match trimmed.to_ascii_lowercase().as_str() {
            "true" | "false" => Ok(()),
            _ => Err(kind_refusal(spec, trimmed, "true or false")),
        },
        SettingKind::Int(min, max) => {
            let allowed = format!("a whole number from {min} to {max}");
            match trimmed.parse::<u32>() {
                Ok(number) if number >= min && number <= max => Ok(()),
                _ => Err(kind_refusal(spec, trimmed, &allowed)),
            }
        }
        SettingKind::Zone => crate::zone::validate(trimmed)
            .map(|_| ())
            .map_err(|reason| DeviceError::bad_request("settings_value_invalid", reason)),
    }
}

/// The value of a `settings` row, or the empty string when it is absent.
fn row_of(engine: &SetupEngine, row: &'static str) -> Result<Option<String>, DeviceError> {
    engine.setting(row).map_err(settings_unavailable)
}

fn read_model(engine: &SetupEngine) -> Result<String, DeviceError> {
    engine
        .model()
        .map_err(settings_unavailable)
        .map(|value| value.unwrap_or_default())
}

fn read_tools_enabled(engine: &SetupEngine) -> Result<String, DeviceError> {
    Ok(
        crate::tools::enabled(row_of(engine, crate::tools::SETTING_TOOLS_ENABLED)?.as_deref())
            .to_string(),
    )
}

fn read_tool_rounds(engine: &SetupEngine) -> Result<String, DeviceError> {
    Ok(
        crate::tools::max_rounds(row_of(engine, crate::tools::SETTING_TOOL_ROUNDS)?.as_deref())
            .to_string(),
    )
}

fn read_auto_rounds(engine: &SetupEngine) -> Result<String, DeviceError> {
    Ok(crate::queue::auto_rounds(
        row_of(engine, crate::queue::SETTING_AUTO_ROUNDS)?.as_deref(),
        // The default shown for an unset row is the long-job cap, which is the number the
        // label describes.
        true,
    )
    .to_string())
}

fn read_goal_rounds_ceiling(engine: &SetupEngine) -> Result<String, DeviceError> {
    Ok(crate::tools::goal_rounds_ceiling(
        row_of(engine, crate::tools::SETTING_GOAL_ROUNDS_CEILING)?.as_deref(),
    )
    .to_string())
}

fn read_sandbox(engine: &SetupEngine) -> Result<String, DeviceError> {
    Ok(engine
        .permissions()
        .map_err(settings_unavailable)?
        .sandbox_mode
        .as_str()
        .to_owned())
}

fn read_approval(engine: &SetupEngine) -> Result<String, DeviceError> {
    Ok(engine
        .permissions()
        .map_err(settings_unavailable)?
        .approval_policy
        .as_str()
        .to_owned())
}

fn read_memory(engine: &SetupEngine) -> Result<String, DeviceError> {
    Ok(
        crate::memory::backend(row_of(engine, crate::memory::SETTING_BACKEND)?.as_deref())
            .as_str()
            .to_owned(),
    )
}

fn read_timezone(engine: &SetupEngine) -> Result<String, DeviceError> {
    Ok(
        crate::zone::Zone::parse(row_of(engine, crate::zone::SETTING_TIMEZONE)?.as_deref())
            .as_str()
            .to_owned(),
    )
}

fn read_clock_format(engine: &SetupEngine) -> Result<String, DeviceError> {
    Ok(crate::zone::ClockFormat::parse(
        row_of(engine, crate::zone::SETTING_CLOCK_FORMAT)?.as_deref(),
    )
    .as_str()
    .to_owned())
}

fn read_conversation_sort(engine: &SetupEngine) -> Result<String, DeviceError> {
    Ok(crate::web::chat::ConversationSort::parse(
        row_of(engine, crate::web::chat::SETTING_CONVERSATION_SORT)?.as_deref(),
    )
    .as_str()
    .to_owned())
}

fn read_notify_on_reply(engine: &SetupEngine) -> Result<String, DeviceError> {
    Ok(crate::push::notify_on_reply_enabled(
        row_of(engine, crate::push::SETTING_NOTIFY_ON_REPLY)?.as_deref(),
    )
    .to_string())
}

fn read_notify_scope(engine: &SetupEngine) -> Result<String, DeviceError> {
    Ok(
        crate::push::notify_scope(row_of(engine, crate::push::SETTING_NOTIFY_SCOPE)?.as_deref())
            .as_str()
            .to_owned(),
    )
}

fn read_notify_devices(engine: &SetupEngine) -> Result<String, DeviceError> {
    Ok(notify_devices_value(
        row_of(engine, crate::push::SETTING_NOTIFY_DEVICES)?
            .as_deref()
            .unwrap_or_default(),
    ))
}

/// A submitted device list, in the one spelling the row holds.
fn normalize_notify_devices(raw: &str) -> String {
    notify_devices_value(raw)
}

/// The stored spelling of a device list: trimmed, deduplicated, comma-joined.
fn notify_devices_value(raw: &str) -> String {
    crate::push::notify_devices(Some(raw)).join(",")
}

fn read_assistant_name(engine: &SetupEngine) -> Result<String, DeviceError> {
    let stored = row_of(engine, crate::persona::SETTING_ASSISTANT_NAME)?;
    Ok(crate::persona::assistant_name(stored.as_deref()).to_owned())
}

fn read_persona_enabled(engine: &SetupEngine) -> Result<String, DeviceError> {
    Ok(crate::persona::enabled_flag(
        row_of(engine, crate::persona::SETTING_PERSONA_ENABLED)?.as_deref(),
    )
    .to_string())
}

fn read_show_reasoning(engine: &SetupEngine) -> Result<String, DeviceError> {
    Ok(crate::web::chat::show_reasoning(
        row_of(engine, crate::web::chat::SETTING_SHOW_REASONING)?.as_deref(),
    )
    .to_string())
}

fn read_show_tool_log(engine: &SetupEngine) -> Result<String, DeviceError> {
    Ok(crate::web::chat::tool_log(
        row_of(engine, crate::web::chat::SETTING_SHOW_TOOL_LOG)?.as_deref(),
    )
    .as_str()
    .to_owned())
}

fn read_stream_responses(engine: &SetupEngine) -> Result<String, DeviceError> {
    Ok(crate::web::chat::streaming_enabled(
        row_of(engine, crate::web::chat::SETTING_STREAMING)?.as_deref(),
    )
    .to_string())
}

fn read_show_quota(engine: &SetupEngine) -> Result<String, DeviceError> {
    Ok(crate::web::quota::show_quota(
        row_of(engine, crate::web::quota::SETTING_SHOW_QUOTA)?.as_deref(),
    )
    .to_string())
}

fn read_reply_state(engine: &SetupEngine) -> Result<String, DeviceError> {
    Ok(crate::web::chat::reply_state(
        row_of(engine, crate::web::chat::SETTING_REPLY_STATE)?.as_deref(),
    )
    .as_str()
    .to_owned())
}

fn read_greeting_enabled(engine: &SetupEngine) -> Result<String, DeviceError> {
    Ok(crate::greeting::enabled(
        row_of(engine, crate::greeting::SETTING_GREETING_ENABLED)?.as_deref(),
    )
    .to_string())
}

fn read_greeting_refresh(engine: &SetupEngine) -> Result<String, DeviceError> {
    Ok(crate::greeting::Refresh::parse(
        row_of(engine, crate::greeting::SETTING_GREETING_REFRESH)?.as_deref(),
    )
    .as_str()
    .to_owned())
}

fn read_agents_enabled(engine: &SetupEngine) -> Result<String, DeviceError> {
    Ok(crate::subagents::enabled(
        row_of(engine, crate::subagents::SETTING_AGENTS_ENABLED)?.as_deref(),
    )
    .to_string())
}

fn read_schedules_enabled(engine: &SetupEngine) -> Result<String, DeviceError> {
    Ok(
        crate::scheduler::enabled(row_of(engine, crate::scheduler::SETTING_ENABLED)?.as_deref())
            .to_string(),
    )
}

fn read_skills_enabled(engine: &SetupEngine) -> Result<String, DeviceError> {
    Ok(
        crate::skills::enabled(row_of(engine, crate::skills::SETTING_ENABLED)?.as_deref())
            .to_string(),
    )
}

/// The workspace a turn may write in. Read-only here: it is set by the wizard and
/// moving it from a phone is a different decision with a different card.
fn read_standing_orders(engine: &SetupEngine) -> Result<String, DeviceError> {
    Ok(crate::standing::enabled(engine.db()).to_string())
}

fn read_schedule_delivery_default(engine: &SetupEngine) -> Result<String, DeviceError> {
    Ok(crate::delivery::default_channel(engine.db()))
}

fn read_schedule_email_enabled(engine: &SetupEngine) -> Result<String, DeviceError> {
    Ok(crate::delivery::email_enabled(engine.db()).to_string())
}

fn read_tts_enabled(engine: &SetupEngine) -> Result<String, DeviceError> {
    Ok(crate::speech::enabled(engine.db()).to_string())
}

fn read_tts_voice(engine: &SetupEngine) -> Result<String, DeviceError> {
    Ok(crate::speech::voice(engine.db()))
}

fn read_workboard_default_project(engine: &SetupEngine) -> Result<String, DeviceError> {
    Ok(crate::workboard::default_project(engine.db()).unwrap_or_default())
}

fn read_tool_index(engine: &SetupEngine) -> Result<String, DeviceError> {
    Ok(tool_index_enabled(engine).to_string())
}

fn tool_index_enabled(engine: &SetupEngine) -> bool {
    !matches!(
        engine
            .setting(crate::tools::SETTING_TOOL_INDEX_ENABLED)
            .ok()
            .flatten()
            .as_deref()
            .map(str::trim),
        Some("false")
    )
}

fn read_consolidate_nightly(engine: &SetupEngine) -> Result<String, DeviceError> {
    Ok(crate::memconsolidate::nightly(engine.db()).to_string())
}

fn read_metrics_window_hours(engine: &SetupEngine) -> Result<String, DeviceError> {
    Ok(crate::metrics::window_hours(engine.db()).to_string())
}

fn read_steward_enabled(engine: &SetupEngine) -> Result<String, DeviceError> {
    Ok(crate::steward::enabled(engine.db()).to_string())
}

fn read_steward_watch_seconds(engine: &SetupEngine) -> Result<String, DeviceError> {
    Ok(crate::steward::watch_seconds(engine.db()).to_string())
}

fn read_steward_max_rounds(engine: &SetupEngine) -> Result<String, DeviceError> {
    Ok(crate::steward::max_rounds(engine.db()).to_string())
}

fn read_steward_note_window(engine: &SetupEngine) -> Result<String, DeviceError> {
    Ok(crate::steward::note_window(engine.db()).to_string())
}

fn read_steward_field_note_days(engine: &SetupEngine) -> Result<String, DeviceError> {
    Ok(crate::steward::field_note_days(engine.db()).to_string())
}

fn read_steward_delivery_default(engine: &SetupEngine) -> Result<String, DeviceError> {
    Ok(crate::steward::delivery_default(engine.db()))
}

fn read_steward_mail_recipients(engine: &SetupEngine) -> Result<String, DeviceError> {
    Ok(crate::steward::mail_recipients(engine.db()).join(", "))
}

fn read_steward_call_urgency_default(engine: &SetupEngine) -> Result<String, DeviceError> {
    Ok(crate::steward::call_urgency_default(engine.db()))
}

fn read_steward_charter(engine: &SetupEngine) -> Result<String, DeviceError> {
    Ok(crate::steward::charter(engine.db()))
}

fn read_steward_board_columns(engine: &SetupEngine) -> Result<String, DeviceError> {
    Ok(crate::steward::board_columns(engine.db()))
}

fn read_memory_cap_chars(engine: &SetupEngine) -> Result<String, DeviceError> {
    let stored = engine
        .setting(crate::selfmemory::SETTING_CAP_CHARS)
        .ok()
        .flatten();
    Ok(crate::selfmemory::Target::Memory
        .cap_for(stored.as_deref())
        .to_string())
}

fn read_jobs_notify_on_complete(engine: &SetupEngine) -> Result<String, DeviceError> {
    Ok(crate::process::notify_on_complete(engine.db()).to_string())
}

fn read_jobs_receipt_days(engine: &SetupEngine) -> Result<String, DeviceError> {
    Ok(crate::process::receipt_days(engine.db()).to_string())
}

fn read_curator_unused_days(engine: &SetupEngine) -> Result<String, DeviceError> {
    Ok(crate::learning::unused_days(engine.db()).to_string())
}

fn read_curator_stale_days(engine: &SetupEngine) -> Result<String, DeviceError> {
    Ok(crate::learning::stale_days(engine.db()).to_string())
}

fn read_curator_idle_archive_days(engine: &SetupEngine) -> Result<String, DeviceError> {
    Ok(crate::learning::archive_days(engine.db()).to_string())
}

fn read_learning_repair(engine: &SetupEngine) -> Result<String, DeviceError> {
    Ok(crate::learning::review_repair(engine.db()).to_string())
}

fn read_search_limit(engine: &SetupEngine) -> Result<String, DeviceError> {
    Ok(crate::search::stored_limit(engine.db()).to_string())
}

fn read_search_scope_default(engine: &SetupEngine) -> Result<String, DeviceError> {
    Ok(crate::search::stored_scope(engine.db()))
}

fn read_workspace(engine: &SetupEngine) -> Result<String, DeviceError> {
    Ok(row_of(engine, crate::onboarding::SETTING_WORKSPACE)?
        .unwrap_or_default()
        .trim()
        .to_owned())
}

/// The values `sandbox` accepts, from [`crate::onboarding::SandboxMode`] itself.
const SANDBOX_VALUES: &[&str] = &["read-only", "workspace-write", "full"];
/// The values `approval` accepts.
const APPROVAL_VALUES: &[&str] = &["ask", "never"];
/// The values `memory` accepts.
const MEMORY_VALUES: &[&str] = &["gbrain", "vault", "openviking", "off"];
/// The values `show_tool_log` accepts.
const TOOL_LOG_VALUES: &[&str] = &["full", "summary", "off"];
/// The values `reply_state` accepts.
const REPLY_STATE_VALUES: &[&str] = &["expanded", "collapsed", "minimized"];
/// The values `greeting.refresh` accepts.
const GREETING_REFRESH_VALUES: &[&str] = &["hour", "day", "week"];
/// The values `push.notify_scope` accepts.
const NOTIFY_SCOPE_VALUES: &[&str] = &["origin", "all", "targeted"];
/// The values `display.clock_format` accepts.
const CLOCK_FORMAT_VALUES: &[&str] = &["12h", "24h"];
/// The values `display.conversation_sort` accepts.
const CONVERSATION_SORT_VALUES: &[&str] = &["updated", "created", "title", "day"];
/// The values `search.scope_default` accepts, from [`crate::search`] itself.
const SEARCH_SCOPE_VALUES: &[&str] = crate::search::SCOPE_VALUES;
/// The values `schedule.delivery_default` accepts.
const DELIVERY_VALUES: &[&str] = crate::delivery::DEFAULT_VALUES;

const STEWARD_CALL_URGENCY_VALUES: &[&str] = &["normal", "high"];

const STEWARD_BOARD_COLUMN_VALUES: &[&str] = &["compact", "full"];

/// Every operator-facing setting the daemon serves, described once.
///
/// The order is the order the record lists them, grouped by [`SETTING_GROUPS`].
/// A key here with `writable: true` is accepted by `POST /v1/settings`; one with
/// `writable: false` is refused by name. Nothing else is accepted, and nothing
/// here is absent from the record.
pub const SETTING_SPECS: &[SettingSpec] = &[
    SettingSpec {
        key: "model",
        label: "Model",
        group: "models",
        kind: SettingKind::Text,
        row: crate::onboarding::SETTING_MODEL,
        writable: true,
        read: read_model,
        normalize: None,
    },
    SettingSpec {
        key: "tools_enabled",
        label: "Tools",
        group: "models",
        kind: SettingKind::Bool,
        row: crate::tools::SETTING_TOOLS_ENABLED,
        writable: true,
        read: read_tools_enabled,
        normalize: None,
    },
    SettingSpec {
        key: "tool_rounds",
        label: "Tool turns",
        group: "models",
        // The bounds are the reader's own: one round is the fewest a turn can
        // take, and the ceiling is what `tools::max_rounds` refuses to read past.
        kind: SettingKind::Int(1, crate::tools::MAX_TOOL_ROUNDS_CEILING),
        row: crate::tools::SETTING_TOOL_ROUNDS,
        writable: true,
        read: read_tool_rounds,
        normalize: None,
    },
    SettingSpec {
        key: "goal_rounds_ceiling",
        label: "Long job ceiling",
        group: "models",
        // Bounds are `tools::goal_rounds_ceiling`'s own: it reads 1 to this
        // ceiling and falls back to the default outside it, so the form and the
        // reader refuse the same numbers.
        kind: SettingKind::Int(1, crate::tools::MAX_GOAL_ROUNDS_CEILING),
        row: crate::tools::SETTING_GOAL_ROUNDS_CEILING,
        writable: true,
        read: read_goal_rounds_ceiling,
        normalize: None,
    },
    SettingSpec {
        key: "auto_rounds",
        label: "Long job continuations",
        group: "models",
        // How many turns a long job may carry itself through after one caps. Bounded by
        // `queue::auto_rounds`' own reader, so the form and the daemon refuse the same
        // numbers.
        kind: SettingKind::Int(1, crate::queue::MAX_AUTO_ROUNDS_U32),
        row: crate::queue::SETTING_AUTO_ROUNDS,
        writable: true,
        read: read_auto_rounds,
        normalize: None,
    },
    SettingSpec {
        key: "agents_enabled",
        label: "Subagents",
        group: "models",
        kind: SettingKind::Bool,
        row: crate::subagents::SETTING_AGENTS_ENABLED,
        writable: true,
        read: read_agents_enabled,
        normalize: None,
    },
    SettingSpec {
        key: "tool_index_enabled",
        label: "Tool index",
        group: "models",
        kind: SettingKind::Bool,
        row: crate::tools::SETTING_TOOL_INDEX_ENABLED,
        writable: true,
        read: read_tool_index,
        normalize: None,
    },
    SettingSpec {
        key: "assistant_name",
        label: "Assistant name",
        group: "assistant",
        kind: SettingKind::Text,
        row: crate::persona::SETTING_ASSISTANT_NAME,
        writable: true,
        read: read_assistant_name,
        normalize: None,
    },
    SettingSpec {
        key: "assistant_persona_enabled",
        label: "Persona",
        group: "assistant",
        kind: SettingKind::Bool,
        row: crate::persona::SETTING_PERSONA_ENABLED,
        writable: true,
        read: read_persona_enabled,
        normalize: None,
    },
    SettingSpec {
        key: "show_reasoning",
        label: "Thinking bubble",
        group: "assistant",
        kind: SettingKind::Bool,
        row: crate::web::chat::SETTING_SHOW_REASONING,
        writable: true,
        read: read_show_reasoning,
        normalize: None,
    },
    SettingSpec {
        key: "show_tool_log",
        label: "Run log",
        group: "assistant",
        kind: SettingKind::Enum(TOOL_LOG_VALUES),
        row: crate::web::chat::SETTING_SHOW_TOOL_LOG,
        writable: true,
        read: read_show_tool_log,
        normalize: None,
    },
    SettingSpec {
        key: "stream_responses",
        label: "Stream answers",
        group: "assistant",
        kind: SettingKind::Bool,
        row: crate::web::chat::SETTING_STREAMING,
        writable: true,
        read: read_stream_responses,
        normalize: None,
    },
    SettingSpec {
        key: "show_quota",
        label: "Quota line",
        group: "assistant",
        kind: SettingKind::Bool,
        row: crate::web::quota::SETTING_SHOW_QUOTA,
        writable: true,
        read: read_show_quota,
        normalize: None,
    },
    SettingSpec {
        key: "reply_state",
        label: "Reply bubble",
        group: "assistant",
        kind: SettingKind::Enum(REPLY_STATE_VALUES),
        row: crate::web::chat::SETTING_REPLY_STATE,
        writable: true,
        read: read_reply_state,
        normalize: None,
    },
    SettingSpec {
        key: "greeting_enabled",
        label: "Greeting",
        group: "assistant",
        kind: SettingKind::Bool,
        row: crate::greeting::SETTING_GREETING_ENABLED,
        writable: true,
        read: read_greeting_enabled,
        normalize: None,
    },
    SettingSpec {
        key: "greeting_refresh",
        label: "Greeting refresh",
        group: "assistant",
        kind: SettingKind::Enum(GREETING_REFRESH_VALUES),
        row: crate::greeting::SETTING_GREETING_REFRESH,
        writable: true,
        read: read_greeting_refresh,
        normalize: None,
    },
    SettingSpec {
        key: "workboard_default_project",
        label: "Default project",
        group: "assistant",
        kind: SettingKind::Text,
        row: crate::workboard::SETTING_DEFAULT_PROJECT,
        writable: true,
        read: read_workboard_default_project,
        normalize: None,
    },
    SettingSpec {
        key: "search_limit",
        label: "Search results",
        group: "assistant",
        // The bounds are `search::search`'s own ceiling and the fewest lines a
        // result list is worth drawing.
        kind: SettingKind::Int(
            crate::search::MIN_SETTING_LIMIT,
            crate::search::MAX_SETTING_LIMIT,
        ),
        row: crate::search::SETTING_SEARCH_LIMIT,
        writable: true,
        read: read_search_limit,
        normalize: None,
    },
    SettingSpec {
        key: "search_scope_default",
        label: "Search scope",
        group: "assistant",
        kind: SettingKind::Enum(SEARCH_SCOPE_VALUES),
        row: crate::search::SETTING_SEARCH_SCOPE_DEFAULT,
        writable: true,
        read: read_search_scope_default,
        normalize: None,
    },
    SettingSpec {
        key: "steward_call_urgency_default",
        label: "Steward call urgency",
        group: "assistant",
        kind: SettingKind::Enum(STEWARD_CALL_URGENCY_VALUES),
        row: crate::steward::SETTING_CALL_URGENCY_DEFAULT,
        writable: true,
        read: read_steward_call_urgency_default,
        normalize: None,
    },
    SettingSpec {
        key: "steward_charter",
        label: "Steward charter",
        group: "assistant",
        kind: SettingKind::Text,
        row: crate::steward::SETTING_CHARTER,
        writable: true,
        read: read_steward_charter,
        normalize: None,
    },
    SettingSpec {
        key: "steward_board_columns",
        label: "Steward board",
        group: "assistant",
        kind: SettingKind::Enum(STEWARD_BOARD_COLUMN_VALUES),
        row: crate::steward::SETTING_BOARD_COLUMNS,
        writable: true,
        read: read_steward_board_columns,
        normalize: None,
    },
    SettingSpec {
        key: "memory",
        label: "Memory",
        group: "memory",
        kind: SettingKind::Enum(MEMORY_VALUES),
        row: crate::memory::SETTING_BACKEND,
        writable: true,
        read: read_memory,
        normalize: None,
    },
    SettingSpec {
        key: "consolidate_nightly",
        label: "Nightly merge",
        group: "memory",
        kind: SettingKind::Bool,
        row: crate::memconsolidate::SETTING_NIGHTLY,
        writable: true,
        read: read_consolidate_nightly,
        normalize: None,
    },
    SettingSpec {
        key: "memory_cap_chars",
        label: "Memory cap",
        group: "memory",
        kind: SettingKind::Int(
            crate::selfmemory::MIN_CAP_CHARS,
            crate::selfmemory::MAX_CAP_CHARS,
        ),
        row: crate::selfmemory::SETTING_CAP_CHARS,
        writable: true,
        read: read_memory_cap_chars,
        normalize: None,
    },
    SettingSpec {
        key: "steward_note_window",
        label: "Steward note window",
        group: "memory",
        kind: SettingKind::Int(
            crate::steward::MIN_NOTE_WINDOW,
            crate::steward::MAX_NOTE_WINDOW,
        ),
        row: crate::steward::SETTING_NOTE_WINDOW,
        writable: true,
        read: read_steward_note_window,
        normalize: None,
    },
    SettingSpec {
        key: "steward_field_note_days",
        label: "Steward field notes",
        group: "memory",
        kind: SettingKind::Int(
            crate::steward::MIN_FIELD_NOTE_DAYS,
            crate::steward::MAX_FIELD_NOTE_DAYS,
        ),
        row: crate::steward::SETTING_FIELD_NOTE_DAYS,
        writable: true,
        read: read_steward_field_note_days,
        normalize: None,
    },
    SettingSpec {
        key: "tts_enabled",
        label: "Speak answers",
        group: "devices",
        kind: SettingKind::Bool,
        row: crate::speech::SETTING_ENABLED,
        writable: true,
        read: read_tts_enabled,
        normalize: None,
    },
    SettingSpec {
        key: "tts_voice",
        label: "Voice",
        group: "devices",
        kind: SettingKind::Text,
        row: crate::speech::SETTING_VOICE,
        writable: true,
        read: read_tts_voice,
        normalize: None,
    },
    SettingSpec {
        key: "push_notify_on_reply",
        label: "Reply notifications",
        group: "devices",
        kind: SettingKind::Bool,
        row: crate::push::SETTING_NOTIFY_ON_REPLY,
        writable: true,
        read: read_notify_on_reply,
        normalize: None,
    },
    SettingSpec {
        key: "push_notify_scope",
        label: "Notify scope",
        group: "devices",
        kind: SettingKind::Enum(NOTIFY_SCOPE_VALUES),
        row: crate::push::SETTING_NOTIFY_SCOPE,
        writable: true,
        read: read_notify_scope,
        normalize: None,
    },
    SettingSpec {
        key: "push_notify_devices",
        label: "Notify devices",
        group: "devices",
        kind: SettingKind::Text,
        row: crate::push::SETTING_NOTIFY_DEVICES,
        writable: true,
        read: read_notify_devices,
        normalize: Some(normalize_notify_devices),
    },
    SettingSpec {
        key: "schedules_enabled",
        label: "Schedules",
        group: "automation",
        kind: SettingKind::Bool,
        row: crate::scheduler::SETTING_ENABLED,
        writable: true,
        read: read_schedules_enabled,
        normalize: None,
    },
    SettingSpec {
        key: "curator_archive_days",
        label: "Skill prune window",
        group: "automation",
        // The bounds are `learning::unused_days`'s own clamp, so the form and the
        // curator refuse the same numbers.
        kind: SettingKind::Int(
            crate::learning::MIN_UNUSED_DAYS,
            crate::learning::MAX_UNUSED_DAYS,
        ),
        row: crate::learning::SETTING_UNUSED_DAYS,
        writable: true,
        read: read_curator_unused_days,
        normalize: None,
    },
    SettingSpec {
        key: "curator_stale_days",
        label: "Skill stale window",
        group: "automation",
        kind: SettingKind::Int(
            crate::learning::MIN_STALE_DAYS,
            crate::learning::MAX_STALE_DAYS,
        ),
        row: crate::learning::SETTING_STALE_DAYS,
        writable: true,
        read: read_curator_stale_days,
        normalize: None,
    },
    SettingSpec {
        key: "curator_idle_archive_days",
        label: "Skill archive window",
        group: "automation",
        kind: SettingKind::Int(
            crate::learning::MIN_ARCHIVE_DAYS,
            crate::learning::MAX_ARCHIVE_DAYS,
        ),
        row: crate::learning::SETTING_ARCHIVE_DAYS,
        writable: true,
        read: read_curator_idle_archive_days,
        normalize: None,
    },
    SettingSpec {
        key: "learning_repair_enabled",
        label: "Repair reviews",
        group: "automation",
        kind: SettingKind::Bool,
        // The row the worker already reads, so the record and the loop cannot
        // disagree about whether a bad review is repaired.
        row: crate::learning::SETTING_REVIEW_REPAIR,
        writable: true,
        read: read_learning_repair,
        normalize: None,
    },
    SettingSpec {
        key: "standing_orders_enabled",
        label: "Standing orders",
        group: "automation",
        kind: SettingKind::Bool,
        row: crate::standing::SETTING_ENABLED,
        writable: true,
        read: read_standing_orders,
        normalize: None,
    },
    SettingSpec {
        key: "schedule_delivery_default",
        label: "Delivery",
        group: "automation",
        kind: SettingKind::Enum(DELIVERY_VALUES),
        row: crate::delivery::SETTING_DELIVERY_DEFAULT,
        writable: true,
        read: read_schedule_delivery_default,
        normalize: None,
    },
    SettingSpec {
        key: "schedule_email_enabled",
        label: "Mail delivery",
        group: "automation",
        kind: SettingKind::Bool,
        row: crate::delivery::SETTING_EMAIL_ENABLED,
        writable: true,
        read: read_schedule_email_enabled,
        normalize: None,
    },
    SettingSpec {
        key: "jobs_notify_on_complete",
        label: "Job finish notice",
        group: "automation",
        kind: SettingKind::Bool,
        row: crate::process::SETTING_NOTIFY_ON_COMPLETE,
        writable: true,
        read: read_jobs_notify_on_complete,
        normalize: None,
    },
    SettingSpec {
        key: "jobs_receipt_days",
        label: "Job receipts",
        group: "automation",
        kind: SettingKind::Int(
            crate::process::MIN_RECEIPT_DAYS,
            crate::process::MAX_RECEIPT_DAYS,
        ),
        row: crate::process::SETTING_RECEIPT_DAYS,
        writable: true,
        read: read_jobs_receipt_days,
        normalize: None,
    },
    SettingSpec {
        key: "skills_enabled",
        label: "Skills",
        group: "automation",
        kind: SettingKind::Bool,
        row: crate::skills::SETTING_ENABLED,
        writable: true,
        read: read_skills_enabled,
        normalize: None,
    },
    SettingSpec {
        key: "steward_enabled",
        label: "Steward",
        group: "automation",
        kind: SettingKind::Bool,
        row: crate::steward::SETTING_ENABLED,
        writable: true,
        read: read_steward_enabled,
        normalize: None,
    },
    SettingSpec {
        key: "steward_watch_seconds",
        label: "Steward watch interval",
        group: "automation",
        kind: SettingKind::Int(
            crate::steward::MIN_WATCH_SECONDS,
            crate::steward::MAX_WATCH_SECONDS,
        ),
        row: crate::steward::SETTING_WATCH_SECONDS,
        writable: true,
        read: read_steward_watch_seconds,
        normalize: None,
    },
    SettingSpec {
        key: "steward_max_rounds",
        label: "Steward round cap",
        group: "automation",
        kind: SettingKind::Int(
            crate::steward::MIN_MAX_ROUNDS,
            crate::steward::MAX_MAX_ROUNDS,
        ),
        row: crate::steward::SETTING_MAX_ROUNDS,
        writable: true,
        read: read_steward_max_rounds,
        normalize: None,
    },
    SettingSpec {
        key: "steward_delivery_default",
        label: "Steward delivery",
        group: "automation",
        kind: SettingKind::Enum(DELIVERY_VALUES),
        row: crate::steward::SETTING_DELIVERY_DEFAULT,
        writable: true,
        read: read_steward_delivery_default,
        normalize: None,
    },
    SettingSpec {
        key: "steward_mail_recipients",
        label: "Steward mail allowlist",
        group: "automation",
        kind: SettingKind::Text,
        row: crate::steward::SETTING_MAIL_RECIPIENTS,
        writable: true,
        read: read_steward_mail_recipients,
        normalize: None,
    },
    SettingSpec {
        key: "sandbox",
        label: "Sandbox",
        group: "system",
        kind: SettingKind::Enum(SANDBOX_VALUES),
        row: crate::onboarding::SETTING_SANDBOX_MODE,
        writable: true,
        read: read_sandbox,
        normalize: None,
    },
    SettingSpec {
        key: "approval",
        label: "Approval",
        group: "system",
        kind: SettingKind::Enum(APPROVAL_VALUES),
        row: crate::onboarding::SETTING_APPROVAL_POLICY,
        writable: true,
        read: read_approval,
        normalize: None,
    },
    SettingSpec {
        key: "timezone",
        label: "Time zone",
        group: "system",
        kind: SettingKind::Zone,
        row: crate::zone::SETTING_TIMEZONE,
        writable: true,
        read: read_timezone,
        normalize: None,
    },
    SettingSpec {
        key: "clock_format",
        label: "Clock",
        group: "system",
        kind: SettingKind::Enum(CLOCK_FORMAT_VALUES),
        row: crate::zone::SETTING_CLOCK_FORMAT,
        writable: true,
        read: read_clock_format,
        normalize: None,
    },
    SettingSpec {
        key: "conversation_sort",
        label: "Conversation sort",
        group: "system",
        kind: SettingKind::Enum(CONVERSATION_SORT_VALUES),
        row: crate::web::chat::SETTING_CONVERSATION_SORT,
        writable: true,
        read: read_conversation_sort,
        normalize: None,
    },
    SettingSpec {
        key: "metrics_window_hours",
        label: "Metrics window",
        group: "system",
        kind: SettingKind::Int(
            crate::metrics::MIN_WINDOW_HOURS,
            crate::metrics::MAX_WINDOW_HOURS,
        ),
        row: crate::metrics::SETTING_WINDOW_HOURS,
        writable: true,
        read: read_metrics_window_hours,
        normalize: None,
    },
    SettingSpec {
        key: "workspace_path",
        label: "Workspace",
        group: "system",
        kind: SettingKind::Text,
        row: crate::onboarding::SETTING_WORKSPACE,
        // Read-only here on purpose: the wizard sets it, and moving it from a
        // phone would move every tool's sandbox in one unconfirmed write.
        writable: false,
        read: read_workspace,
        normalize: None,
    },
];

/// The spec for a key, when this route knows it.
#[must_use]
pub fn setting_spec(key: &str) -> Option<&'static SettingSpec> {
    SETTING_SPECS.iter().find(|spec| spec.key == key)
}

/// The capability record both clients render.
///
/// Built by iterating the table, so a field can never be in one and missing from
/// the other. Entries are in [`SETTING_GROUPS`] order so both clients can render
/// the tab order without sorting.
pub fn capability_record(engine: &SetupEngine) -> Result<Vec<serde_json::Value>, DeviceError> {
    let mut entries = Vec::with_capacity(SETTING_SPECS.len());
    for group in SETTING_GROUPS {
        for spec in SETTING_SPECS.iter().filter(|spec| spec.group == group) {
            let value = (spec.read)(engine)?;
            let mut entry = serde_json::json!({
                "key": spec.key,
                "label": spec.label,
                "group": spec.group,
                "type": spec.kind.as_str(),
                "writable": spec.writable,
                "value": value,
                "options": spec.kind.options(),
            });
            // An integer field published its type but not the range it accepts,
            // so a form control had to hardcode a ceiling the daemon refuses to
            // read past - two places to change and one of them wrong. The bounds
            // ride with the type now; absent min/max means the field has none.
            if let SettingKind::Int(min, max) = spec.kind
                && let Some(object) = entry.as_object_mut()
            {
                object.insert("min".to_owned(), serde_json::json!(min));
                object.insert("max".to_owned(), serde_json::json!(max));
            }
            entries.push(entry);
        }
    }
    Ok(entries)
}

/// The four fields this route accepted before the capability record existed.
///
/// Kept because a client written against the old shape reads them, and because
/// the four of them are the only ones with a validation rule of their own: a
/// model has to be one the endpoint publishes, the permission pair has to be
/// checked together, and the vault backend needs a directory. Everything else in
/// [`SETTING_SPECS`] is validated by its kind.
pub const SETTINGS_FIELDS: [&str; 4] = ["model", "sandbox", "memory", "approval"];

/// Every field `POST /v1/settings` accepts, in record order.
///
/// Derived from [`SETTING_SPECS`], so a field the record offers and the write
/// refuses cannot exist: the two would be the same list read twice.
#[must_use]
pub fn accepted_settings() -> Vec<&'static str> {
    SETTING_SPECS
        .iter()
        .filter(|spec| spec.writable)
        .map(|spec| spec.key)
        .collect()
}

/// The value a setting will be stored as, whatever spelling arrived.
///
/// Validating a value and then storing it verbatim would let `TRUE` and `True`
/// both sit in a row whose reader only ever writes `true`, and the record would
/// read back a spelling the form did not offer. A closed list keeps the option's
/// own spelling, a flag is lower case, and a number loses its padding.
fn canonical_value(spec: &SettingSpec, raw: &str) -> String {
    let trimmed = raw.trim();
    if let Some(normalize) = spec.normalize {
        return normalize(trimmed);
    }
    match spec.kind {
        SettingKind::Text => trimmed.to_owned(),
        SettingKind::Enum(values) => values
            .iter()
            .find(|known| known.eq_ignore_ascii_case(trimmed))
            .map_or_else(|| trimmed.to_owned(), |known| (*known).to_owned()),
        SettingKind::Bool => trimmed.to_ascii_lowercase(),
        SettingKind::Int(_, _) => trimmed
            .parse::<u32>()
            .map_or_else(|_| trimmed.to_owned(), |number| number.to_string()),
        // A zone keeps the spelling its own parser accepts and the record reads
        // back: `UTC` for `utc`, `+00:00` for `+0000`.
        SettingKind::Zone => {
            crate::zone::validate(trimmed).map_or_else(|_| trimmed.to_owned(), |zone| zone.as_str())
        }
    }
}

/// The values `approval` accepts, for a refusal that names them.
const APPROVAL_ALLOWED: &str = "ask or never";

/// The values a decision accepts, read from [`Decision`] itself.
///
/// The spellings are the ones the wire and the database already use, so a
/// decision a phone sends is the same word a browser row holds: `approved` and
/// `denied`.
const DECISION_ALLOWED: &str = "approved or denied";

/// One field a settings write will change, as the audit row records it.
struct SettingsChange {
    /// The field name the request used.
    field: &'static str,
    /// The value that will be written.
    value: String,
}

/// One validated settings write, assembled before anything is stored.
///
/// Every value is checked first and written second, so a body that carries one
/// invalid value leaves every row exactly as it was.
#[derive(Default)]
struct SettingsWrite {
    /// The default model, when the request named one that differs.
    model: Option<String>,
    /// The permission tuple, when `sandbox` or `approval` differs.
    permissions: Option<Permissions>,
    /// The memory backend, when the request named one that differs.
    memory: Option<crate::memory::Backend>,
    /// Every other setting to write, as its `settings` row and its value.
    ///
    /// The row comes from the spec rather than from the key, so a write can only
    /// ever touch a row the record already reads from.
    rows: Vec<(&'static str, String)>,
    /// What will change, in the order the body was read.
    changes: Vec<SettingsChange>,
    /// Whether the body named any field this route understands.
    named: bool,
}

/// `GET /v1/settings` - a read snapshot of the operator-facing settings.
///
/// Behind the bearer and the `admin` scope. The body is what a settings screen
/// draws: no credential, no key reference, no path and no base URL, because
/// there is nothing here for a response somebody reads over a shoulder to leak
/// beyond the choices the operator already made.
pub async fn settings(State(service): State<DeviceService>, headers: HeaderMap) -> Response {
    let token = match authenticate(&service, &headers) {
        Ok(token) => token,
        Err(error) => return error.into_response(),
    };
    if let Err(error) = require_admin(&token) {
        return error.into_response();
    }
    match read_settings(&service) {
        Ok(body) => axum::Json(body).into_response(),
        Err(error) => error.into_response(),
    }
}

/// `POST /v1/settings` - change a subset of the operator-facing settings.
///
/// Form or JSON, any subset of `model`, `sandbox`, `memory` and `approval`. Each
/// value is checked by the same parser the dashboard checks it with, a refusal
/// names the field and the values it would have accepted, and nothing is written
/// unless every field in the body is valid.
pub async fn update_settings(
    State(service): State<DeviceService>,
    headers: HeaderMap,
    body: Body,
) -> Response {
    let token = match authenticate(&service, &headers) {
        Ok(token) => token,
        Err(error) => return error.into_response(),
    };
    if let Err(error) = require_admin(&token) {
        return error.into_response();
    }
    let fields = match read_fields(&headers, body).await {
        Ok(fields) => fields,
        Err(error) => return error.into_response(),
    };
    let write = match parse_settings(&service, &fields) {
        Ok(write) => write,
        Err(error) => return error.into_response(),
    };
    if !write.named {
        return DeviceError::bad_request(
            "settings_empty",
            format!(
                "the body named none of {}: nothing was changed",
                accepted_settings().join(", ")
            ),
        )
        .into_response();
    }
    if let Err(error) = apply_settings(&service, &write) {
        return error.into_response();
    }
    // One row per request, carrying every field it changed. The dashboard audits
    // a settings post the same way; the actor here is the device, because a
    // paired phone made this change and not the browser.
    if !write.changes.is_empty() {
        let detail = write
            .changes
            .iter()
            .map(|change| format!("{}={}", change.field, change.value))
            .collect::<Vec<_>>()
            .join("; ");
        if let Err(error) = service.engine().auth().audit(
            token.device_id(),
            "settings.device_update",
            Some(&detail),
        ) {
            return DeviceError::db_unavailable(format!(
                "cannot append the settings.device_update audit row: {error}"
            ))
            .into_response();
        }
    }
    let changed: Vec<&'static str> = write.changes.iter().map(|change| change.field).collect();
    axum::Json(serde_json::json!({ "ok": true, "changed": changed })).into_response()
}

/// The snapshot `GET /v1/settings` answers with.
fn read_settings(service: &DeviceService) -> Result<serde_json::Value, DeviceError> {
    let engine = service.engine();
    let stored = |key: &str| engine.setting(key).map_err(settings_unavailable);
    let permissions = engine.permissions().map_err(settings_unavailable)?;
    let model = engine
        .model()
        .map_err(settings_unavailable)?
        .unwrap_or_default();
    let memory = crate::memory::backend(stored(crate::memory::SETTING_BACKEND)?.as_deref());
    let tools_enabled =
        crate::tools::enabled(stored(crate::tools::SETTING_TOOLS_ENABLED)?.as_deref());
    let tool_rounds =
        crate::tools::max_rounds(stored(crate::tools::SETTING_TOOL_ROUNDS)?.as_deref());
    let goal_rounds_ceiling = crate::tools::goal_rounds_ceiling(
        stored(crate::tools::SETTING_GOAL_ROUNDS_CEILING)?.as_deref(),
    );
    let timezone = crate::zone::Zone::parse(stored(crate::zone::SETTING_TIMEZONE)?.as_deref());
    let clock =
        crate::zone::ClockFormat::parse(stored(crate::zone::SETTING_CLOCK_FORMAT)?.as_deref());
    let notify_on_reply = crate::push::notify_on_reply_enabled(
        stored(crate::push::SETTING_NOTIFY_ON_REPLY)?.as_deref(),
    );
    let scope = crate::push::notify_scope(stored(crate::push::SETTING_NOTIFY_SCOPE)?.as_deref());
    let devices =
        crate::push::notify_devices(stored(crate::push::SETTING_NOTIFY_DEVICES)?.as_deref());
    // Where the listener binds, and the origin a paired phone should call. Both
    // are read-only here on purpose: a bind cannot be moved under a live phone,
    // and a phone locking itself out of its own daemon is not a setting, it is an
    // outage. They are reported so the phone can show what the host holds rather
    // than sending a person to the dashboard for two strings.
    let listen = stored(crate::device::SETTING_LISTEN)?
        .and_then(|raw| serde_json::from_str::<Vec<String>>(&raw).ok())
        .map(|list| list.join(", "))
        .unwrap_or_else(|| crate::device::DEVICE_ADDR.to_owned());
    let relay = stored(crate::device::SETTING_RELAY)?.unwrap_or_default();
    // The switch that decides whether `full` is a sandbox a save may pick. It is
    // not in the capability record because it is not a plain setting: turning it
    // on needs the word typed, and disabling it demotes the mode with it.
    let full_access = matches!(
        stored(crate::onboarding::SETTING_ALLOW_FULL),
        Ok(Some(ref value)) if value.trim().eq_ignore_ascii_case("true")
    );
    // The seven fields a client already reads, unchanged in shape and in order,
    // plus the three the settings record needs: the clock shape, the push routing,
    // and the capability list itself.
    Ok(serde_json::json!({
        "ok": true,
        "model": model,
        "sandbox": permissions.sandbox_mode.as_str(),
        "memory": memory.as_str(),
        "tools_enabled": tools_enabled,
        "tool_rounds": tool_rounds,
        "goal_rounds_ceiling": goal_rounds_ceiling,
        "approval": permissions.approval_policy.as_str(),
        "timezone": timezone.as_str(),
        "clock_format": clock.as_str(),
        "full_access": full_access,
        "listen": listen,
        "relay": relay,
        "push": {
            "notify_on_reply": notify_on_reply,
            "scope": scope.as_str(),
            "devices": devices,
        },
        "capabilities": capability_record(engine)?,
    }))
}

/// Validate every field the body named, or refuse naming one.
///
/// A value that is valid but already stored is not a change: it is recorded as
/// nothing, so `changed` in the response is a list of differences rather than a
/// list of fields somebody mentioned.
fn parse_settings(
    service: &DeviceService,
    fields: &BTreeMap<String, String>,
) -> Result<SettingsWrite, DeviceError> {
    let engine = service.engine();
    let mut write = SettingsWrite::default();

    if let Some(raw) = fields.get("model") {
        write.named = true;
        // Split first, then check per provider: a picker sends `provider/model`
        // and the catalogue it has to satisfy is that provider's own.
        let model = resolve_model_value(engine, raw)?;
        let current = engine
            .model()
            .map_err(settings_unavailable)?
            .unwrap_or_default();
        if model != current {
            write.changes.push(SettingsChange {
                field: "model",
                value: model.clone(),
            });
            write.model = Some(model);
        }
    }

    if fields.contains_key("sandbox") || fields.contains_key("approval") {
        write.named = true;
        let current = engine.permissions().map_err(settings_unavailable)?;
        let sandbox = fields
            .get("sandbox")
            .map_or(current.sandbox_mode.as_str(), |value| value.trim());
        let approval = fields
            .get("approval")
            .map_or(current.approval_policy.as_str(), |value| value.trim());
        let allow_full = full_allowed(engine);
        let parsed = Permissions::validate_with(
            sandbox,
            approval,
            current.autopilot_ceiling.as_str(),
            current.telemetry.as_str(),
            engine.paired_device_count().unwrap_or(0) > 0,
            engine.is_ready().unwrap_or(false),
            allow_full,
        )
        .map_err(|error| permission_refusal(error, sandbox, approval, allow_full))?;
        let sandbox_changed =
            fields.contains_key("sandbox") && parsed.sandbox_mode != current.sandbox_mode;
        let approval_changed =
            fields.contains_key("approval") && parsed.approval_policy != current.approval_policy;
        if sandbox_changed {
            write.changes.push(SettingsChange {
                field: "sandbox",
                value: parsed.sandbox_mode.as_str().to_owned(),
            });
        }
        if approval_changed {
            write.changes.push(SettingsChange {
                field: "approval",
                value: parsed.approval_policy.as_str().to_owned(),
            });
        }
        if sandbox_changed || approval_changed {
            write.permissions = Some(parsed);
        }
    }

    // The notes worker reads this key; without a way to write it through the
    // settings route the only way to change it was SQL, which is not a setting.
    if let Some(raw) = fields.get("notes.enrichment.free_read") {
        let on = match raw.trim().to_lowercase().as_str() {
            "true" | "1" | "yes" | "on" => true,
            "false" | "0" | "no" | "off" => false,
            other => {
                return Err(DeviceError::bad_request(
                    "free_read_invalid",
                    format!(
                        "notes.enrichment.free_read does not accept `{other}`: send true or false"
                    ),
                ));
            }
        };
        service
            .engine()
            .set_setting(
                crate::notes_worker::Mode::FREE_READ_SETTING,
                if on { "true" } else { "false" },
            )
            .map_err(|error| {
                DeviceError::db_unavailable(format!("cannot store the free-read switch: {error}"))
            })?;
        write.changes.push(SettingsChange {
            field: "notes.enrichment.free_read",
            value: if on {
                "true".to_owned()
            } else {
                "false".to_owned()
            },
        });
    }

    if let Some(raw) = fields.get("memory") {
        write.named = true;
        let backend = crate::memory::Backend::parse(raw).ok_or_else(|| {
            DeviceError::bad_request(
                "memory_invalid",
                format!(
                    "memory does not accept {}: the allowed values are {}",
                    shown_value(raw),
                    crate::memory::Backend::ALL
                        .iter()
                        .map(|known| known.as_str())
                        .collect::<Vec<_>>()
                        .join(", ")
                ),
            )
        })?;
        // The same rule the dashboard enforces: the vault backend needs a
        // directory of markdown that exists, and a device cannot supply one, so
        // choosing it here without one stored would be a backend that silently
        // remembers nothing.
        if backend == crate::memory::Backend::Vault {
            let vault = engine
                .setting(crate::memory::SETTING_VAULT)
                .map_err(settings_unavailable)?
                .unwrap_or_default();
            if vault.trim().is_empty() || !std::path::Path::new(vault.trim()).is_dir() {
                return Err(DeviceError::bad_request(
                    "memory_invalid",
                    format!(
                        "memory does not accept {}: the vault backend needs a directory of \
                         markdown, and no directory is stored, so set that on the dashboard first",
                        shown_value(raw)
                    ),
                ));
            }
        }
        let current = crate::memory::backend(
            engine
                .setting(crate::memory::SETTING_BACKEND)
                .map_err(settings_unavailable)?
                .as_deref(),
        );
        if backend != current {
            write.changes.push(SettingsChange {
                field: "memory",
                value: backend.as_str().to_owned(),
            });
            write.memory = Some(backend);
        }
    }

    // Everything else the record offers, through the table. The four above are
    // here because their validation is not a matter of kind: a model id has to be
    // one an endpoint published, the sandbox and the approval policy are checked
    // as a pair, and the vault backend needs a directory. Anything the table does
    // not hold is refused by name, so a typo is a named field rather than a
    // silently ignored one.
    for (key, raw) in fields {
        if SETTINGS_FIELDS.contains(&key.as_str()) {
            continue;
        }
        let Some(spec) = setting_spec(key) else {
            return Err(unknown_setting(key));
        };
        if !spec.writable {
            return Err(read_only_setting(spec));
        }
        write.named = true;
        validate_setting(spec, raw)?;
        let value = canonical_value(spec, raw);
        let current = (spec.read)(engine)?;
        if value != current {
            write.changes.push(SettingsChange {
                field: spec.key,
                value: value.clone(),
            });
            write.rows.push((spec.row, value));
        }
    }

    Ok(write)
}

/// A body field the route does not know, refused by name and with the list.
fn unknown_setting(key: &str) -> DeviceError {
    DeviceError::bad_request(
        "settings_unknown_field",
        format!(
            "`{key}` is not a setting this route accepts: the accepted fields are {}",
            accepted_settings().join(", ")
        ),
    )
}

/// A field the record lists as readable but not writable, refused by name.
///
/// Refusing the write is the whole point of the flag: the record shows the value
/// so a client can display it, and saying which surface does own the decision is
/// more use than a generic refusal.
fn read_only_setting(spec: &SettingSpec) -> DeviceError {
    DeviceError::bad_request(
        "settings_read_only",
        format!(
            "{} is read-only here: it is set by the setup wizard, not by this route",
            spec.key
        ),
    )
}

/// Write what [`parse_settings`] validated. Every value is already checked, so a
/// failure here is the database refusing rather than the body being wrong.
fn apply_settings(service: &DeviceService, write: &SettingsWrite) -> Result<(), DeviceError> {
    let engine = service.engine();
    if let Some(model) = &write.model {
        engine
            .set_setting(crate::onboarding::SETTING_MODEL, model)
            .map_err(settings_unavailable)?;
    }
    if let Some(permissions) = write.permissions {
        engine
            .set_permissions(permissions)
            .map_err(settings_unavailable)?;
    }
    if let Some(memory) = write.memory {
        engine
            .set_setting(crate::memory::SETTING_BACKEND, memory.as_str())
            .map_err(settings_unavailable)?;
    }
    for (row, value) in &write.rows {
        engine
            .set_setting(row, value)
            .map_err(settings_unavailable)?;
    }
    Ok(())
}

/// Save the `steward_*` fields of a dashboard form through the table that
/// `POST /v1/settings` uses, with the same kind, bound and enum checks.
///
/// Absent fields and unknown `steward_*` names are ignored, never zeroed. A
/// checkbox is the one exception: a form that posts the `steward_form` marker
/// means an unticked `steward_enabled` is off. Every field is checked before any
/// row is written, so one bad value saves nothing. Returns the rows that changed,
/// or the first refusal with the key it belongs to.
pub fn save_steward_fields(
    engine: &SetupEngine,
    fields: &BTreeMap<String, String>,
) -> Result<Vec<(&'static str, String)>, (&'static str, DeviceError)> {
    let mut named: BTreeMap<&str, &str> = fields
        .iter()
        .filter(|(key, _)| key.starts_with("steward_"))
        .map(|(key, value)| (key.as_str(), value.as_str()))
        .collect();
    if fields.contains_key("steward_form") && !fields.contains_key("steward_enabled") {
        named.insert("steward_enabled", "false");
    }
    let mut checked: Vec<(&'static SettingSpec, String)> = Vec::new();
    for (key, raw) in named {
        let Some(spec) = setting_spec(key) else {
            continue;
        };
        if !spec.writable {
            continue;
        }
        validate_setting(spec, raw).map_err(|error| (spec.key, error))?;
        let value = canonical_value(spec, raw);
        let current = (spec.read)(engine).map_err(|error| (spec.key, error))?;
        if value != current {
            checked.push((spec, value));
        }
    }
    let mut saved = Vec::with_capacity(checked.len());
    for (spec, value) in checked {
        engine
            .set_setting(spec.row, &value)
            .map_err(|error| (spec.key, settings_unavailable(error)))?;
        saved.push((spec.key, value));
    }
    Ok(saved)
}

/// Whether this process may select `full` sandbox mode.
///
/// The dashboard combines the `--allow-full` flag with the stored switch; the
/// device listener has no flag of its own to combine, so it reads the switch that
/// the dashboard's own full-access form writes. A device can therefore never turn
/// `full` on through this route and then use it: that still takes a restart.
fn full_allowed(engine: &SetupEngine) -> bool {
    matches!(
        engine.setting(crate::onboarding::SETTING_ALLOW_FULL),
        Ok(Some(value)) if value.trim().eq_ignore_ascii_case("true")
    )
}

/// The permission parser's refusal, said in the field names this route uses.
fn permission_refusal(
    error: PermissionError,
    sandbox: &str,
    approval: &str,
    allow_full: bool,
) -> DeviceError {
    let sandbox_allowed = if allow_full {
        "read-only, workspace-write, full"
    } else {
        "read-only or workspace-write, because full needs a restart of eris with --allow-full"
    };
    match error {
        PermissionError::UnknownValue {
            field: "approval_policy",
            ..
        } => refuse_value("approval", "approval_invalid", approval, APPROVAL_ALLOWED),
        PermissionError::NeverRequiresPairedDevice => DeviceError::bad_request(
            "approval_invalid",
            format!(
                "approval does not accept {}: never needs a paired device and a finished setup",
                shown_value(approval)
            ),
        ),
        PermissionError::UnknownValue { .. } | PermissionError::FullNotAvailableInOnboarding => {
            refuse_value("sandbox", "sandbox_invalid", sandbox, sandbox_allowed)
        }
        other => DeviceError::bad_request("settings_value_invalid", other.to_string()),
    }
}

/// The one refusal shape: the field, the value, and what the field accepts.
pub(crate) fn refuse_value(
    field: &'static str,
    code: &'static str,
    submitted: &str,
    allowed: &str,
) -> DeviceError {
    DeviceError::bad_request(
        code,
        format!(
            "{field} does not accept {}: the allowed values are {allowed}",
            shown_value(submitted)
        ),
    )
}

/// A submitted value as a refusal quotes it: never a secret, and an empty
/// submission says so rather than printing empty backticks.
pub(crate) fn shown_value(raw: &str) -> String {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        "an empty value".to_owned()
    } else {
        format!("`{trimmed}`")
    }
}

/// A settings read or write that the state store refused.
pub(crate) fn settings_unavailable(error: impl std::fmt::Display) -> DeviceError {
    DeviceError::db_unavailable(format!("cannot reach the settings: {error}"))
}

/// A model write that failed, said as the thing that actually went wrong.
///
/// A pin is refused for one of two reasons, and they are not the same event: the
/// state store would not take the write, which is an outage, or the value is not
/// a model this endpoint published, which is the caller's mistake. Reporting the
/// second as the first is what turned "that model is not in the catalogue" into a
/// `503 db_unavailable`, and sent the operator looking at a database that was
/// answering fine.
pub(crate) fn model_write_refusal(error: OnboardingError) -> DeviceError {
    match error {
        OnboardingError::Db(error) => settings_unavailable(error),
        other => DeviceError::bad_request("model_invalid", other.to_string()),
    }
}

/// A catalogue short enough to quote inside a refusal.
///
/// Past this, the count and the route that lists the ids say more than the ids
/// would: one provider publishes 93 models, and 93 ids is a wall a phone's error
/// banner cannot show.
const SHORT_CATALOGUE: usize = 8;

/// Every configured provider whose probed catalogue publishes `model`.
///
/// A provider with no catalogue is not a candidate: nothing was measured there,
/// so it can neither match nor rule the id out.
fn publishers_of(
    engine: &SetupEngine,
    registry: &[crate::providers::Provider],
    model: &str,
) -> Result<Vec<String>, DeviceError> {
    let mut found = Vec::new();
    for provider in registry {
        let catalog = engine
            .provider_catalog(&provider.id)
            .map_err(settings_unavailable)?;
        if catalog.iter().any(|id| id == model) {
            found.push(provider.id.clone());
        }
    }
    Ok(found)
}

/// The value to store for a submitted model, checked against the list that would
/// actually serve it, and returned in the one form a later turn can split again:
/// `provider/model`.
///
/// Three shapes arrive here, and all are legal because all are something this
/// daemon published itself.
///
/// - `provider/model` is the documented pin. The list it is checked against is
///   that provider's catalogue, and the split has to happen first: the old check
///   compared the whole `provider/model` string against a catalogue keyed by bare
///   ids, so a correct pin for a provider other than the legacy probe's owner
///   could never match and was refused as though the endpoint had never offered
///   it.
/// - A bare id is what `GET /v1/models` puts in each row's `id`, so it is exactly
///   what a picker sends when it pins the row it drew. There is no split to lean
///   on, so the provider is the one whose catalogue publishes the id. Falling
///   back to the primary instead - what `split_model_value` does for an
///   unrecognised head - is what refused `gemini-3-flash` on a daemon whose
///   primary is `commandcode`: the id was published all along, by `antigravity`.
/// - A slash-qualified model id (`deepseek/deepseek-v4-flash`) is one id that a
///   provider publishes, not a provider prefix. A gateway that resells other
///   companies' models names them that way, and the head can coincide with a
///   provider id on this daemon. The catalogue settles it: the whole string is
///   looked up first, and only a head whose own catalogue publishes the tail
///   keeps the `provider/model` reading.
///
/// Whatever arrives, `provider/model` is what gets stored. A bare id stored bare
/// would be split against the primary on every later turn, which is the same
/// wrong provider, only silent and only at the point the turn fails.
///
/// A provider that has never been probed has an empty list, and an empty list
/// means no check rather than a refusal: the endpoint is the authority until it
/// has said otherwise. That rule survives here as "no catalogue anywhere means
/// accept", so an install that has never completed a probe keeps working.
pub(crate) fn resolve_model_value(engine: &SetupEngine, raw: &str) -> Result<String, DeviceError> {
    let value = raw.trim();
    if value.is_empty() {
        return Err(DeviceError::bad_request(
            "model_missing",
            "a pin needs a model id: the body named an empty `model`".to_owned(),
        ));
    }
    let registry = chat::provider_registry(engine).map_err(settings_unavailable)?;
    let primary = engine
        .setting(crate::providers::SETTING_PRIMARY)
        .map_err(settings_unavailable)?
        .unwrap_or_default();

    // A model id that is itself slash-qualified: `deepseek/deepseek-v4-flash`.
    // A provider like CommandCode publishes its models under the publisher's
    // name, and some of those heads are also provider ids on this daemon
    // (`deepseek`, `minimax`). The catalogues decide which reading is real: when
    // no provider publishes the tail under that head's own id, the whole string
    // is one model id, and the provider that publishes it is what the picker row
    // meant. Without this, selecting a CommandCode DeepSeek row was refused as
    // though `deepseek` were the endpoint, which is exactly what a phone saw.
    //
    // The head-pin check is what keeps every pin that already worked working: a
    // value whose tail *is* in the head provider's catalogue is still that
    // provider's model, and nothing here changes it.
    if value.contains('/') {
        let whole = publishers_of(engine, &registry, value)?;
        let head_pins_validly = value.split_once('/').is_some_and(|(head, tail)| {
            registry.iter().any(|provider| provider.id == head)
                && engine
                    .provider_catalog(head)
                    .is_ok_and(|catalog| catalog.iter().any(|id| id == tail.trim()))
        });
        if !whole.is_empty() && !head_pins_validly {
            let chosen = if whole.iter().any(|id| id == &primary) {
                Some(primary.clone())
            } else if whole.len() == 1 {
                Some(whole[0].clone())
            } else {
                None
            };
            let Some(chosen) = chosen else {
                return Err(DeviceError::bad_request(
                    "model_invalid",
                    format!(
                        "model does not accept {}: {} providers publish that id ({}), so name \
                         the endpoint as `provider/{}`",
                        shown_value(value),
                        whole.len(),
                        whole.join(", "),
                        value
                    ),
                ));
            };
            return Ok(format!("{chosen}/{value}"));
        }
    }

    // An explicit `provider/model`, where the head is a provider this daemon
    // knows. Anything else is a bare id, including `cmc/deepseek/...`: that is
    // one model id on the primary, not a provider nobody configured.
    let explicit = value.split_once('/').and_then(|(head, rest)| {
        (!rest.trim().is_empty() && registry.iter().any(|provider| provider.id == head))
            .then(|| (head.to_owned(), rest.trim().to_owned()))
    });

    // A publisher-qualified id: `deepseek/deepseek-v4.1-flash`. The head is not a
    // provider this daemon knows, because it names the company rather than the
    // integration, and the phone's catalogue rows carry the publisher. Resolving the
    // tail against the model itself is honest: if exactly one provider publishes it,
    // that provider is what the caller meant. Previously this fell through to
    // "bare id", found nothing, and answered model_invalid for a model that was
    // there all along.
    if explicit.is_none()
        && let Some((_, rest)) = value.split_once('/')
        && !rest.trim().is_empty()
        && let Ok(mut publishers) = publishers_of(engine, &registry, rest.trim())
        && let Some(only) = (publishers.len() == 1).then(|| publishers.remove(0))
    {
        // The head named a publisher rather than a provider. The tail identifies the
        // model, so exactly one publishing provider is the answer the caller meant.
        // This used to fall through to "bare id", find nothing, and answer
        // model_invalid for a model that was there all along.
        return Ok(format!("{only}/{}", rest.trim()));
    }

    let (provider_id, model) = match explicit {
        Some(pair) => pair,
        None => {
            let mut publishers = publishers_of(engine, &registry, value)?;
            match publishers.len() {
                1 => {
                    let only = publishers.remove(0);
                    // When a split would land on that same provider - an install
                    // with one provider, or a bare id the primary publishes -
                    // the bare form already means the right thing, and it is
                    // what every pin written before this check looks like. Only
                    // a publisher the split would have missed is worth rewriting.
                    if chat::split_model_value(value, &registry, &primary).provider_id == only {
                        return Ok(value.to_owned());
                    }
                    (only, value.to_owned())
                }
                0 => {
                    // What a probe actually measured, so a refusal from a small
                    // install still names the ids it could have had. A large
                    // catalogue is named by size: pasting 93 ids into a phone's
                    // error banner is unreadable, and the picker is one tap away.
                    let probed: Vec<(&str, Vec<String>)> = registry
                        .iter()
                        .filter_map(|provider| {
                            let catalog = engine.provider_catalog(&provider.id).ok()?;
                            (!catalog.is_empty()).then_some((provider.id.as_str(), catalog))
                        })
                        .collect();
                    if probed.is_empty() {
                        // Nothing has been probed at all: nothing can rule the id
                        // out, and no provider can be claimed for it either. Stored
                        // byte for byte, which is exactly what every pin written
                        // before the registry could hold six providers looks like,
                        // and what a later split still resolves against the primary.
                        return Ok(value.to_owned());
                    }
                    let measured = if probed.len() == 1 && probed[0].1.len() <= SHORT_CATALOGUE {
                        format!(
                            ": {} publishes {} ({})",
                            probed[0].0,
                            probed[0].1.len(),
                            probed[0].1.join(", ")
                        )
                    } else {
                        format!(
                            ": none of the {} probed providers publishes it, and no turn would answer",
                            probed.len()
                        )
                    };
                    return Err(DeviceError::bad_request(
                        "model_invalid",
                        format!(
                            "model does not accept {}{measured}. Write `provider/model`, or \
                             pin one of the ids `GET /v1/models` lists",
                            shown_value(value)
                        ),
                    ));
                }
                _ => {
                    // Several catalogues publish it, so the id does not say which
                    // endpoint was meant.
                    //
                    // This used to pick the primary silently, because that is what
                    // a pin meant before providers were plural. The cost of that
                    // was not a wrong answer: it was a wrong BILL. The Claude
                    // models are published by both the OAuth endpoint and the
                    // gateway, so a picker row for the OAuth one - carrying its
                    // provider - was resolved to the gateway, and every turn was
                    // billed there while the account the operator had chosen was
                    // never touched. A month of one balance went into the other.
                    //
                    // So an ambiguous id is refused, and the refusal names every
                    // publisher. The caller knows which one it meant - it said so
                    // in the picker - and can say it again as `provider/model`.
                    return Err(DeviceError::bad_request(
                        "model_invalid",
                        format!(
                            "model does not accept {}: {} providers publish that id ({}), \
                             so name the one you mean as `provider/model`",
                            shown_value(value),
                            publishers.len(),
                            publishers.join(", ")
                        ),
                    ));
                }
            }
        }
    };

    let known = engine
        .provider_catalog(&provider_id)
        .map_err(settings_unavailable)?;
    if !known.is_empty() && !known.iter().any(|candidate| candidate == &model) {
        return Err(DeviceError::bad_request(
            "model_invalid",
            format!(
                "model does not accept {}: {} publishes {} models and that id is not one of \
                 them, so no turn would answer",
                shown_value(value),
                provider_id,
                known.len()
            ),
        ));
    }
    Ok(format!("{provider_id}/{model}"))
}

// ---------------------------------------------------------------------------
// The approvals queue, behind the admin scope
// ---------------------------------------------------------------------------

/// `GET /v1/approvals` - the calls a turn parked, newest first.
///
/// Behind the bearer and the `admin` scope, because answering a parked call is
/// exactly the authority a phone was paired with the administration box for.
/// Every row is what the turn already asked for: the tool, its arguments, the
/// advice the approval role wrote and the two timestamps. No credential, no key
/// reference and no workspace path, so a queue read over a shoulder leaks
/// nothing that the same call would not have written into a file.
pub async fn approvals(State(service): State<DeviceService>, headers: HeaderMap) -> Response {
    let token = match authenticate(&service, &headers) {
        Ok(token) => token,
        Err(error) => return error.into_response(),
    };
    if let Err(error) = require_admin(&token) {
        return error.into_response();
    }
    match read_approvals(&service) {
        Ok(body) => axum::Json(body).into_response(),
        Err(error) => error.into_response(),
    }
}

/// `POST /v1/approvals/{id}/decide` - settle one parked call.
///
/// Settling is the whole route: it flips the row, records who flipped it, and
/// appends one audit row with the device as the actor, so the queue has one
/// history whichever surface answered. It deliberately does not run the call -
/// running a parked write is the operator surfaces' job, and a decision is a
/// decision.
pub async fn decide_approval(
    State(service): State<DeviceService>,
    Path(approval_id): Path<String>,
    headers: HeaderMap,
    body: Body,
) -> Response {
    let token = match authenticate(&service, &headers) {
        Ok(token) => token,
        Err(error) => return error.into_response(),
    };
    if let Err(error) = require_admin(&token) {
        return error.into_response();
    }
    let fields = match read_fields(&headers, body).await {
        Ok(fields) => fields,
        Err(error) => return error.into_response(),
    };
    let decision = match parse_decision(field(&fields, "decision")) {
        Ok(decision) => decision,
        Err(error) => return error.into_response(),
    };

    let db = service.engine().db();
    // Read first, so the audit row can name the tool the decision settled. The
    // read is not the guard: [`approvals::decide`] re-checks that the row is
    // still pending and reports `false` when a racing decision got there first.
    let row = match approvals::get(db, &approval_id) {
        Ok(Some(row)) => row,
        Ok(None) => return DeviceError::approval_not_found().into_response(),
        Err(error) => {
            return DeviceError::db_unavailable(format!(
                "cannot read the approval with that id: {error}"
            ))
            .into_response();
        }
    };
    // An approval runs the call. Settling the row and returning "approved" without
    // executing would be a person saying yes to a form: the CLI runs it, so a phone
    // takes the same path instead of a second one that stops short.
    let mut ran_content: Option<String> = None;
    if decision == approvals::Decision::Approved {
        let paths = service.engine().paths().clone();
        match approvals::approve_and_run(db, &paths, &approval_id, token.device_id()) {
            Ok(approvals::Ran::Done { content, .. }) => ran_content = Some(content),
            Ok(approvals::Ran::Refused(message)) => {
                return DeviceError::new(
                    axum::http::StatusCode::UNPROCESSABLE_ENTITY,
                    "approval_not_run",
                    format!("{approval_id} was approved but running it was refused: {message}"),
                )
                .into_response();
            }
            Ok(approvals::Ran::AlreadySettled) => {
                return DeviceError::approval_not_found().into_response();
            }
            Err(error) => {
                return DeviceError::db_unavailable(format!(
                    "cannot run the approved call: {error}"
                ))
                .into_response();
            }
        }
    } else {
        match approvals::decide(db, &approval_id, decision, token.device_id()) {
            Ok(true) => {}
            Ok(false) => return DeviceError::approval_not_found().into_response(),
            Err(error) => {
                return DeviceError::db_unavailable(format!("cannot record the decision: {error}"))
                    .into_response();
            }
        }
    }

    // The queue's own audit row, appended after the row moved so a failure here
    // is reported rather than passed off as a decision that left no trace.
    let detail = format!(
        "approval={approval_id}; tool={}; decision={}",
        row.tool,
        decision.as_str()
    );
    if let Err(error) =
        service
            .engine()
            .auth()
            .audit(token.device_id(), "chat.approval.decided", Some(&detail))
    {
        return DeviceError::db_unavailable(format!(
            "{approval_id} was settled but the audit row could not be appended: {error}"
        ))
        .into_response();
    }

    let mut body = serde_json::json!({
        "ok": true,
        "id": approval_id,
        "decision": decision.as_str(),
    });
    if let Some(content) = ran_content {
        // What the call actually said, so a client can show the result rather
        // than only that a decision was recorded.
        body["result"] = serde_json::Value::String(content);
    }
    axum::Json(body).into_response()
}

/// `GET /v1/version` - what this daemon is, with no credential.
///
/// Deliberately unauthenticated: a client holds nothing to send before it has
/// paired, and "is anything even listening that speaks my protocol" is the first
/// question worth answering. It carries nothing an unpaired stranger could act on.
pub async fn version() -> axum::response::Response {
    axum::Json(serde_json::json!({
        "ok": true,
        "version": crate::admin::VERSION,
        "build": crate::admin::BUILD,
        "api": "v1",
        "frames": FrameKind::ALL.map(FrameKind::as_str),
    }))
    .into_response()
}

/// The most subagents one read returns.
///
/// The bar keeps four running at a time, so forty is a page of history rather
/// than a live view: enough that a phone reopening after a while sees what
/// happened, bounded so a long-running install cannot answer with a megabyte.
const SUBAGENT_LIST_LIMIT: usize = 40;

/// One subagent row on the wire.
///
/// The field names are the daemon's own words, not a second vocabulary: a status
/// is `queued`, `running`, `succeeded`, `failed` or `cancelled` exactly as the
/// table and the dashboard spell it, so a client branches on one set of values.
fn subagent_json(row: &crate::subagents::Subagent) -> serde_json::Value {
    serde_json::json!({
        "id": row.id,
        "label": row.label,
        "prompt": row.prompt,
        "model": row.model,
        "status": row.status.as_str(),
        "result": row.result,
        "error_code": row.error_code,
        "parent_conversation": row.parent_conversation,
        "parent_turn": row.parent_turn,
        "created_at": row.created_at,
        "started_at": row.started_at,
        "finished_at": row.finished_at,
        "elapsed_secs": row.elapsed_secs,
        "elapsed": row.elapsed_label(),
        // Present only while the parent turn is parked waiting for its
        // children; the phone draws the countdown from it.
        "checkin_secs": row
            .parent_turn
            .as_deref()
            .and_then(crate::subagents::waiting_seconds),
        "prompt_tokens": row.prompt_tokens,
        "completion_tokens": row.completion_tokens,
    })
}

/// `GET /v1/subagents` - the subagents the daemon has run, newest first.
///
/// Behind `sessions`, with the transcript: a subagent is work one of this
/// operator's turns handed off, so it is conversation state. The list is the
/// dashboard bar's own view - anything still working plus anything that finished
/// recently - so the phone and the page cannot disagree about what is live.
/// `GET /v1/commands` - the slash commands this daemon answers.
///
/// A phone that hardcodes the list will drift the first time a command is added or
/// withdrawn, so it reads the daemon's own table instead. The reply is the same
/// one `/help` prints, in a shape a client can render as a hint list.
pub async fn slash_commands(State(service): State<DeviceService>, headers: HeaderMap) -> Response {
    let token = match authenticate(&service, &headers) {
        Ok(token) => token,
        Err(error) => return error.into_response(),
    };
    if let Err(error) = require_scope(&token, Scope::Chat) {
        return error.into_response();
    }
    let rows: Vec<serde_json::Value> = crate::commands::SUPPORTED
        .iter()
        .map(|(name, summary)| serde_json::json!({ "name": name, "summary": summary }))
        .collect();
    axum::Json(serde_json::json!({
        "ok": true,
        "count": rows.len(),
        "commands": rows,
    }))
    .into_response()
}

pub async fn subagents(State(service): State<DeviceService>, headers: HeaderMap) -> Response {
    let token = match authenticate(&service, &headers) {
        Ok(token) => token,
        Err(error) => return error.into_response(),
    };
    if let Err(error) = require_scope(&token, Scope::Sessions) {
        return error.into_response();
    }
    let rows = match crate::subagents::bar(service.engine().db(), SUBAGENT_LIST_LIMIT + 1) {
        Ok(rows) => rows,
        Err(error) => {
            return DeviceError::db_unavailable(format!("cannot read the subagents: {error}"))
                .into_response();
        }
    };
    // Read one over the limit, so "there are more" is a fact rather than a guess.
    let truncated = rows.len() > SUBAGENT_LIST_LIMIT;
    let rows = &rows[..rows.len().min(SUBAGENT_LIST_LIMIT)];
    axum::Json(serde_json::json!({
        "ok": true,
        "count": rows.len(),
        "truncated": truncated,
        "subagents": rows.iter().map(subagent_json).collect::<Vec<_>>(),
    }))
    .into_response()
}

/// `GET /v1/subagents/{id}` - one row, whether or not the bar still lists it.
///
/// This is the read that makes a dispatch durable on a phone: a child that
/// finished while the app was closed is fetched by the id the tool returned.
pub async fn subagent(
    State(service): State<DeviceService>,
    Path(subagent_id): Path<String>,
    headers: HeaderMap,
) -> Response {
    let token = match authenticate(&service, &headers) {
        Ok(token) => token,
        Err(error) => return error.into_response(),
    };
    if let Err(error) = require_scope(&token, Scope::Sessions) {
        return error.into_response();
    }
    match crate::subagents::get(service.engine().db(), &subagent_id) {
        Ok(Some(row)) => axum::Json(serde_json::json!({
            "ok": true,
            "subagent": subagent_json(&row),
        }))
        .into_response(),
        Ok(None) => DeviceError::new(
            axum::http::StatusCode::NOT_FOUND,
            "subagent_not_found",
            "No subagent has that id.",
        )
        .into_response(),
        Err(error) => DeviceError::db_unavailable(format!("cannot read the subagent: {error}"))
            .into_response(),
    }
}

/// The list `GET /v1/approvals` answers with.
fn read_approvals(service: &DeviceService) -> Result<serde_json::Value, DeviceError> {
    let mut waiting = approvals::pending(service.engine().db()).map_err(|error| {
        DeviceError::db_unavailable(format!("cannot read the approvals queue: {error}"))
    })?;
    // `pending` is oldest first, for the dashboard's reading order. A phone wants
    // the call that just stopped a turn at the top, so the same rows are reversed
    // and then bounded: the oldest of a long queue falls off, not the newest.
    waiting.reverse();
    let truncated = waiting.len() > APPROVAL_LIST_LIMIT;
    waiting.truncate(APPROVAL_LIST_LIMIT);
    let rows: Vec<serde_json::Value> = waiting
        .iter()
        .map(|row| {
            serde_json::json!({
                "id": row.id,
                "tool": row.tool,
                "arguments": arguments_json(&row.arguments),
                // The approval role's reading, when one is pinned. It is advice
                // and never a decision, so it rides along named as advice is.
                "reason": row.advice,
                "created_at": row.created_at,
                // The queue does not expire a row: nothing sweeps it and nothing
                // waits on a clock, so the honest value is null rather than a
                // timestamp this daemon would have to invent.
                "expires_at": serde_json::Value::Null,
            })
        })
        .collect();
    Ok(serde_json::json!({
        "ok": true,
        "count": rows.len(),
        "truncated": truncated,
        "approvals": rows,
    }))
}

/// A parked call's arguments as JSON rather than as quoted JSON text.
///
/// The column holds the bytes the turn parked. They are parsed back for a client
/// that has to show the call; text that no longer parses is passed through as the
/// text it is, because dropping the row would hide a queue entry and answering
/// `null` would hide that it is unreadable.
fn arguments_json(raw: &str) -> serde_json::Value {
    serde_json::from_str(raw).unwrap_or_else(|_| serde_json::Value::String(raw.to_owned()))
}

/// The decision a body names, in the spellings [`Decision`] already uses.
fn parse_decision(raw: &str) -> Result<Decision, DeviceError> {
    match raw {
        "approved" => Ok(Decision::Approved),
        "denied" => Ok(Decision::Denied),
        other => Err(refuse_value(
            "decision",
            "decision_invalid",
            other,
            DECISION_ALLOWED,
        )),
    }
}

// ---------------------------------------------------------------------------
// MCP health, behind the sessions scope
// ---------------------------------------------------------------------------

/// `GET /v1/mcp` - the configured servers and the health this daemon observed.
///
/// Behind the bearer and the `sessions` scope, not `admin`: what is configured
/// and whether it answered is the same class of read as the transcript, and none
/// of it is a credential.
///
/// `health_known` is true only when every listed server has a state this process
/// actually observed. A server that was never started reports `healthy: null`, and
/// any such row makes `health_known` false: a green dot the daemon cannot back up
/// is worse than a client that says "unknown".
pub async fn mcp_servers(State(service): State<DeviceService>, headers: HeaderMap) -> Response {
    let token = match authenticate(&service, &headers) {
        Ok(token) => token,
        Err(error) => return error.into_response(),
    };
    if let Err(error) = require_scope(&token, Scope::Sessions) {
        return error.into_response();
    }
    match read_mcp(&service) {
        Ok(body) => axum::Json(body).into_response(),
        Err(error) => error.into_response(),
    }
}

/// The list and the health `GET /v1/mcp` answers with.
///
/// The names come from the stored list, so a server the operator saved after
/// start-up still appears; the health comes from the pool, so a server that was
/// never started in this process is reported as unknown rather than assumed good
/// or bad.
fn read_mcp(service: &DeviceService) -> Result<serde_json::Value, DeviceError> {
    let stored = service
        .engine()
        .setting(crate::mcp::SETTING_SERVERS)
        .map_err(|error| {
            DeviceError::db_unavailable(format!("cannot read the MCP server list: {error}"))
        })?;
    let servers = crate::mcp::parse(stored.as_deref().unwrap_or("")).map_err(|error| {
        DeviceError::new(
            StatusCode::INTERNAL_SERVER_ERROR,
            "mcp_list_invalid",
            format!(
                "the stored MCP server list does not parse, so no health can be reported for it: {}",
                error.message
            ),
        )
    })?;
    let health = service.mcp().map(|pool| pool.health()).unwrap_or_default();
    let mut rows = Vec::with_capacity(servers.len());
    let mut health_known = true;
    for server in &servers {
        let known = health.iter().find(|row| row.name == server.name);
        let per_server = known.and_then(|row| row.healthy);
        if per_server.is_none() {
            health_known = false;
        }
        rows.push(serde_json::json!({
            "name": server.name,
            "command": server.command,
            "healthy": per_server,
            "last_error": known.and_then(|row| row.last_error.clone()),
        }));
    }
    Ok(serde_json::json!({
        "ok": true,
        "health_known": health_known,
        "servers": rows,
    }))
}

// ---------------------------------------------------------------------------
// The administration half, behind the admin scope
// ---------------------------------------------------------------------------

/// `GET /v1/devices` - every device this daemon knows, newest first.
///
/// Behind the bearer and the `admin` scope: a phone that may change the settings
/// may also see which devices exist, what each of them may do, and which one
/// should not be there any more. The rows are the dashboard's own device rows, so
/// the two surfaces cannot disagree about who is paired.
///
/// `can_admin` is read from the stored token scope rather than guessed from a
/// name. `paired` is the dashboard's own definition - a live token exists, or a
/// code for that device was redeemed - so the two surfaces state one fact; today
/// the two cannot come apart, because a redeemed code mints the tokens and
/// nothing in the pairing flow rotates one away. `last_seen` is the newest
/// activity stamp this daemon actually recorded for that device - the session it
/// opened or an audit row it authored - and it is null when neither exists,
/// because a timestamp invented for a field is worse than an empty field.
pub async fn devices(State(service): State<DeviceService>, headers: HeaderMap) -> Response {
    let token = match authenticate(&service, &headers) {
        Ok(token) => token,
        Err(error) => return error.into_response(),
    };
    if let Err(error) = require_admin(&token) {
        return error.into_response();
    }
    match read_devices(&service) {
        Ok(body) => axum::Json(body).into_response(),
        Err(error) => error.into_response(),
    }
}

/// The list `GET /v1/devices` answers with.
fn read_devices(service: &DeviceService) -> Result<serde_json::Value, DeviceError> {
    let db = service.engine().db();
    let mut rows = crate::web::store::devices_list(db).map_err(|error| {
        DeviceError::db_unavailable(format!("cannot read the device rows: {error}"))
    })?;
    let last_seen = crate::web::store::device_last_seen(db).map_err(|error| {
        DeviceError::db_unavailable(format!("cannot read the device activity stamps: {error}"))
    })?;
    // The store sorts newest first, so the rows that fall off a capped page are
    // the oldest devices rather than the ones just paired.
    let truncated = rows.len() > DEVICE_LIST_LIMIT;
    rows.truncate(DEVICE_LIST_LIMIT);
    let devices: Vec<serde_json::Value> = rows
        .iter()
        .map(|row| {
            serde_json::json!({
                "id": row.id,
                "name": row.name,
                "created_at": row.created_at,
                "paired": row.paired,
                "can_admin": row.admin,
                // `None` serialises as null: the field is always present, so a
                // client does not have to tell "absent" from "never seen".
                "last_seen": last_seen.get(&row.id),
            })
        })
        .collect();
    Ok(serde_json::json!({
        "ok": true,
        "count": devices.len(),
        "truncated": truncated,
        "devices": devices,
    }))
}

/// `POST /v1/devices/{id}/revoke` - retire one device and every live token of it.
///
/// The body is empty. The work is [`crate::auth::AuthStore::revoke_device`], the
/// same call the dashboard's revoke form makes, so the device surface cannot
/// revoke half of what the browser revokes: the token rows and the device row
/// move together in one place.
///
/// Revoking the device whose token carried the call is allowed on purpose. It is
/// the operation an operator reaches for when the phone in their hand is the one
/// that should stop working, and refusing it would make a device able to keep
/// itself unrevocable. Its token stops verifying on the very next request,
/// because verification rereads `auth_tokens.revoked_at`; this response is
/// already being written when that happens.
///
/// The audit row names the acting device and uses the action the browser's revoke
/// writes, so the Activity page reads one history whichever surface revoked.
pub async fn revoke_device(
    State(service): State<DeviceService>,
    Path(device_id): Path<String>,
    headers: HeaderMap,
) -> Response {
    let token = match authenticate(&service, &headers) {
        Ok(token) => token,
        Err(error) => return error.into_response(),
    };
    if let Err(error) = require_admin(&token) {
        return error.into_response();
    }
    let auth = service.engine().auth();
    match auth.revoke_device(&device_id) {
        Ok(revoked) => {
            if let Err(error) = auth.audit(
                token.device_id(),
                "dashboard.device_revoked",
                Some(&device_id),
            ) {
                return DeviceError::db_unavailable(format!(
                    "{device_id} was revoked but the audit row could not be appended: {error}"
                ))
                .into_response();
            }
            axum::Json(serde_json::json!({
                "ok": true,
                "id": device_id,
                "revoked": revoked,
            }))
            .into_response()
        }
        Err(crate::auth::AuthError::UnknownDevice) => {
            DeviceError::device_not_found().into_response()
        }
        Err(error) => {
            DeviceError::db_unavailable(format!("cannot revoke the device with that id: {error}"))
                .into_response()
        }
    }
}

/// `GET /v1/audit?limit=N` - the operator's own trail, newest first.
///
/// Behind the bearer and the `admin` scope. The rows are the ones the Activity
/// page renders, read through the same two store calls, so there is one trail and
/// one bound: `limit` defaults to fifty and a larger value is capped rather than
/// refused, and `total` says how many rows exist so a client can tell what it is
/// not seeing.
///
/// A row names a device, a setting, a file or a job. There is no column that
/// could hold a token, a code or a passphrase, which is why the same rows can be
/// served to a phone.
pub async fn audit(
    State(service): State<DeviceService>,
    headers: HeaderMap,
    uri: axum::http::Uri,
) -> Response {
    let token = match authenticate(&service, &headers) {
        Ok(token) => token,
        Err(error) => return error.into_response(),
    };
    if let Err(error) = require_admin(&token) {
        return error.into_response();
    }
    let limit = match audit_limit(uri.query()) {
        Ok(limit) => limit,
        Err(error) => return error.into_response(),
    };
    match read_audit(&service, limit) {
        Ok(body) => axum::Json(body).into_response(),
        Err(error) => error.into_response(),
    }
}

/// The page size a request names, defaulted and capped.
fn audit_limit(query: Option<&str>) -> Result<usize, DeviceError> {
    let fields = query_fields(query.unwrap_or_default())?;
    let Some(raw) = fields.get("limit").map(|value| value.trim()) else {
        return Ok(AUDIT_DEFAULT_LIMIT);
    };
    if raw.is_empty() {
        return Ok(AUDIT_DEFAULT_LIMIT);
    }
    match raw.parse::<usize>() {
        Ok(0) | Err(_) => Err(DeviceError::bad_request(
            "limit_invalid",
            format!(
                "limit must be a positive integer: the default is {AUDIT_DEFAULT_LIMIT} and the \
                 cap is {AUDIT_MAX_LIMIT}"
            ),
        )),
        Ok(limit) => Ok(limit.min(AUDIT_MAX_LIMIT)),
    }
}

/// The trail `GET /v1/audit` answers with.
fn read_audit(service: &DeviceService, limit: usize) -> Result<serde_json::Value, DeviceError> {
    let db = service.engine().db();
    let limit = i64::try_from(limit).map_err(|_| {
        DeviceError::bad_request("limit_invalid", "limit is larger than a row count can be")
    })?;
    let rows = crate::web::store::audit_recent(db, limit).map_err(|error| {
        DeviceError::db_unavailable(format!("cannot read the audit trail: {error}"))
    })?;
    let total = crate::web::store::audit_count(db).map_err(|error| {
        DeviceError::db_unavailable(format!("cannot count the audit rows: {error}"))
    })?;
    let entries: Vec<serde_json::Value> = rows
        .iter()
        .map(|row| {
            serde_json::json!({
                "at": row.occurred_at,
                "actor": row.actor,
                "action": row.action,
                // The detail is a filename, a device id, a digest or a setting
                // value. Never a secret: the writers are the reason this holds.
                "detail": row.detail,
            })
        })
        .collect();
    Ok(serde_json::json!({
        "ok": true,
        "count": entries.len(),
        "total": total,
        "entries": entries,
    }))
}

/// `GET /v1/persona` - the identity text the next turn would be given.
///
/// Behind the bearer and the `admin` scope, because writing it changes what every
/// turn is told. `enabled` is the stored switch, so a client can tell text that is
/// in effect from text that is parked, and `limit` is the same byte cap the
/// settings page enforces.
pub async fn persona(State(service): State<DeviceService>, headers: HeaderMap) -> Response {
    let token = match authenticate(&service, &headers) {
        Ok(token) => token,
        Err(error) => return error.into_response(),
    };
    if let Err(error) = require_admin(&token) {
        return error.into_response();
    }
    let config = persona_config(&service);
    let text = match config.read_text() {
        Ok(text) => text,
        Err(error) => {
            return DeviceError::new(
                StatusCode::INTERNAL_SERVER_ERROR,
                "persona_unreadable",
                error.to_string(),
            )
            .into_response();
        }
    };
    let enabled = match persona_enabled(&service) {
        Ok(enabled) => enabled,
        Err(error) => return error.into_response(),
    };
    axum::Json(serde_json::json!({
        "ok": true,
        "persona": text,
        "enabled": enabled,
        "limit": crate::persona::MAX_PERSONA_BYTES,
    }))
    .into_response()
}

/// `POST /v1/persona` - write the identity text.
///
/// The field is `persona`, and it is written to the same file the settings page
/// writes at the same cap: a person-sized refusal is better than a truncated
/// persona nobody wrote. The enabled switch is deliberately not writable here,
/// because the switch is not the text and a body that carried both would let one
/// mistake turn the identity off.
///
/// The audit row carries the character count and the switch, never the text: the
/// operator's own words belong in the file and nowhere else.
///
/// The body ceiling is the device surface's usual [`MAX_BODY_BYTES`], which is
/// above the persona cap for a JSON body. A form-encoded body spends three bytes
/// per non-ASCII character, so a persona close to the cap in a language that is
/// not ASCII fits as JSON and may not fit as a form.
pub async fn update_persona(
    State(service): State<DeviceService>,
    headers: HeaderMap,
    body: Body,
) -> Response {
    let token = match authenticate(&service, &headers) {
        Ok(token) => token,
        Err(error) => return error.into_response(),
    };
    if let Err(error) = require_admin(&token) {
        return error.into_response();
    }
    let fields = match read_fields(&headers, body).await {
        Ok(fields) => fields,
        Err(error) => return error.into_response(),
    };
    let Some(text) = fields.get("persona").cloned() else {
        return DeviceError::bad_request(
            "persona_required",
            "a persona field is required: send an empty string to clear the text",
        )
        .into_response();
    };
    if text.len() > crate::persona::MAX_PERSONA_BYTES {
        return DeviceError::new(
            StatusCode::UNPROCESSABLE_ENTITY,
            "persona_too_large",
            format!(
                "the persona is {} bytes and the limit is {} bytes. Shorten it",
                text.len(),
                crate::persona::MAX_PERSONA_BYTES
            ),
        )
        .into_response();
    }
    let enabled = match persona_enabled(&service) {
        Ok(enabled) => enabled,
        Err(error) => return error.into_response(),
    };
    if enabled && text.trim().is_empty() {
        return DeviceError::new(
            StatusCode::UNPROCESSABLE_ENTITY,
            "persona_empty",
            "the persona is enabled but the text is empty. Write something, or switch the \
             persona off on the settings page first",
        )
        .into_response();
    }
    if let Err(error) = persona_config(&service).write(&text) {
        return DeviceError::new(
            StatusCode::INTERNAL_SERVER_ERROR,
            "persona_write_failed",
            error.to_string(),
        )
        .into_response();
    }
    let characters = crate::persona::character_count(&text);
    let stored = if enabled { "true" } else { "false" };
    let detail = format!("enabled={stored}; characters={characters}");
    if let Err(error) =
        service
            .engine()
            .auth()
            .audit(token.device_id(), "settings.persona", Some(&detail))
    {
        return DeviceError::db_unavailable(format!(
            "the persona was written but the audit row could not be appended: {error}"
        ))
        .into_response();
    }
    axum::Json(serde_json::json!({
        "ok": true,
        "characters": characters,
        "enabled": enabled,
    }))
    .into_response()
}

/// The persona file this daemon reads and writes.
fn persona_config(service: &DeviceService) -> crate::persona::PersonaConfig {
    crate::persona::PersonaConfig::at_path(service.engine().paths().persona_file())
}

/// Whether the persona is on, with the dashboard's stored row winning.
fn persona_enabled(service: &DeviceService) -> Result<bool, DeviceError> {
    let stored = service
        .engine()
        .setting(crate::persona::SETTING_PERSONA_ENABLED)
        .map_err(|error| {
            DeviceError::db_unavailable(format!("cannot read the persona switch: {error}"))
        })?;
    Ok(persona_config(service).effective_enabled(stored.as_deref()))
}

/// A query string as the same flat map a form body becomes.
///
/// The device surface has no query-string route yet, so this is the one place a
/// query is read, and it reuses the body decoder so both spellings of `a=b` mean
/// the same thing.
fn query_fields(query: &str) -> Result<BTreeMap<String, String>, DeviceError> {
    let mut fields = BTreeMap::new();
    for pair in query.split('&') {
        if pair.is_empty() {
            continue;
        }
        let (name, value) = match pair.split_once('=') {
            Some((name, value)) => (name, value),
            None => (pair, ""),
        };
        let name = percent_decode(name).map_err(|_| {
            DeviceError::bad_request("query_malformed", "a query name is malformed")
        })?;
        let value = percent_decode(value).map_err(|_| {
            DeviceError::bad_request("query_malformed", "a query value is malformed")
        })?;
        fields.insert(name, value);
    }
    Ok(fields)
}

// ---------------------------------------------------------------------------
// Backups and pairing codes: the two things an operator on a phone needs
// ---------------------------------------------------------------------------

/// The fields `POST /v1/backups` reads. Anything else is refused by name rather
/// than ignored, because a body that names a capability this route does not have
/// should say so out loud.
const BACKUP_CREATE_FIELDS: [&str; 2] = ["out", "allow_tmp"];

/// The field names a body could use to ask for the one file an archive never
/// carries.
const PASSPHRASE_FIELDS: [&str; 2] = ["passphrase", "include_passphrase"];

/// `GET /v1/backups` - every archive in the archive directory, newest first.
///
/// Behind the bearer and the `admin` scope. The rows are the ones the backups
/// page renders, read through the same [`crate::web::backups::list`], so the two
/// surfaces cannot disagree about what exists.
///
/// `bytes` is the size on disk, which the directory entry always carries. The
/// field that can be missing is `members`: it comes from the archive's manifest,
/// so a file in that directory which does not open as an archive reports null
/// rather than a zero nobody computed. Nothing here verifies the archives again -
/// that is what the page's `verifies` column is for, and a phone listing a
/// directory should not hash every member of every file to answer.
pub async fn backups(State(service): State<DeviceService>, headers: HeaderMap) -> Response {
    let token = match authenticate(&service, &headers) {
        Ok(token) => token,
        Err(error) => return error.into_response(),
    };
    if let Err(error) = require_admin(&token) {
        return error.into_response();
    }
    match read_backups(&service) {
        Ok(body) => axum::Json(body).into_response(),
        Err(error) => error.into_response(),
    }
}

/// The list `GET /v1/backups` answers with.
fn read_backups(service: &DeviceService) -> Result<serde_json::Value, DeviceError> {
    let rows = crate::web::backups::list(service.engine().paths()).map_err(|error| {
        DeviceError::new(
            StatusCode::INTERNAL_SERVER_ERROR,
            "backup_unreadable",
            format!("cannot read the archive directory: {error}"),
        )
    })?;
    let archives: Vec<serde_json::Value> = rows
        .iter()
        .map(|row| {
            serde_json::json!({
                "name": row.name,
                // The page calls this "written": it is the file's own stamp.
                "created_at": row.modified,
                "bytes": row.bytes,
                // null when the file does not open as an archive: the manifest
                // is where a member count comes from, and there is not one.
                "members": row.members,
            })
        })
        .collect();
    Ok(serde_json::json!({
        "ok": true,
        "count": archives.len(),
        "archives": archives,
    }))
}

/// `POST /v1/backups` - write one verified archive, and audit it.
///
/// The body is optional. With nothing in it the archive goes where the browser's
/// create puts it: a generated `kallisti-<stamp>.bk` in the archive directory.
/// Two fields let a phone ask for what the CLI's `eris backup --out` asks for,
/// and both are refused in the words the crate already uses:
///
/// - `out`, the absolute path to write. A path under the system temporary
///   directory is refused unless `allow_tmp` is true, with the crate's own
///   sentence; an existing file is refused rather than clobbered; a relative path
///   is refused. The write itself is [`crate::web::backups::create_archive_at`],
///   which is the same `create` the browser's button reaches.
/// - `allow_tmp`, the explicit allowance. Absent means the rule applies.
///
/// Any other field is a 400 that names it, and a field asking for the setup
/// passphrase is a 400 carrying the reason the backup format excludes it: that
/// file is the admin credential once onboarding is ready, and it is excluded
/// unconditionally, so there is nothing a body could set to get it in.
pub async fn create_backup(
    State(service): State<DeviceService>,
    headers: HeaderMap,
    body: Body,
) -> Response {
    let token = match authenticate(&service, &headers) {
        Ok(token) => token,
        Err(error) => return error.into_response(),
    };
    if let Err(error) = require_admin(&token) {
        return error.into_response();
    }
    let fields = match read_fields(&headers, body).await {
        Ok(fields) => fields,
        Err(error) => return error.into_response(),
    };
    if let Some(name) = PASSPHRASE_FIELDS
        .iter()
        .find(|name| !field(&fields, name).is_empty())
    {
        return DeviceError::bad_request(
            "passphrase_not_archivable",
            format!(
                "an archive never carries the setup passphrase, so {name} is refused rather than \
                 honoured: {} {}",
                crate::backup::FIRST_RUN_PATH,
                crate::backup::PASSPHRASE_EXCLUSION
            ),
        )
        .into_response();
    }
    if let Some(unknown) = fields
        .keys()
        .find(|name| !BACKUP_CREATE_FIELDS.contains(&name.as_str()))
    {
        return DeviceError::bad_request(
            "field_unknown",
            format!(
                "the body named {unknown}, which this route does not read: it accepts {}",
                BACKUP_CREATE_FIELDS.join(", ")
            ),
        )
        .into_response();
    }

    let allow_tmp = truthy(field(&fields, "allow_tmp"));
    let out = field(&fields, "out");
    let paths = service.engine().paths().clone();
    let report = if out.is_empty() {
        crate::web::backups::create_archive(&paths)
    } else {
        crate::web::backups::create_archive_at(&paths, std::path::PathBuf::from(out), allow_tmp)
    };
    let report = match report {
        Ok(report) => report,
        Err(error) => return backup_error(&error).into_response(),
    };

    let name = report
        .archive
        .file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_default();
    // A digest is not a secret, and it is the one field that lets an operator
    // match the audit row to the file on disk.
    let detail = format!(
        "filename={name} sha256={} bytes={}",
        report.archive_sha256, report.archive_bytes
    );
    if let Err(error) =
        service
            .engine()
            .auth()
            .audit(token.device_id(), "backup.created", Some(&detail))
    {
        return DeviceError::db_unavailable(format!(
            "the archive {name} was written and verified, but the audit row could not be appended: \
             {error}"
        ))
        .into_response();
    }
    (
        StatusCode::CREATED,
        axum::Json(serde_json::json!({
            "ok": true,
            "name": name,
            "members": report.members.len(),
            "bytes": report.archive_bytes,
        })),
    )
        .into_response()
}

/// `POST /v1/backups/{name}/restore` - replace the live state from one archive.
///
/// Behind the bearer and the `admin` scope, and gated in the browser's order, so
/// the two surfaces refuse the same things for the same stated reason:
///
/// 1. The name in the path must be a bare archive filename. A `/`, a `..`, a
///    leading dot, a backslash or an absolute path is a `400 bad_archive` by
///    rule, before any filesystem call, and the refusal never echoes the value.
/// 2. It must name a regular file in the archive directory. `symlink_metadata`
///    does not follow a link, so a link planted there is not an archive, and one
///    that is not there is a `404 archive_not_found`.
/// 3. Then the verified restore runs: verify every member into a sink, refuse a
///    newer schema, take a safety copy, place `eris.db` last. A verification
///    failure is a 422 and an I/O or database failure a 500, which is the CLI's
///    exit class kept visible over HTTP.
///
/// The browser's typed `confirm` field has no twin here on purpose: the name is
/// in the path rather than in a form a stray keypress submits, so naming it once
/// is the whole decision. Nothing here restarts the service.
///
/// The audit row goes into the database that was just placed, the way the
/// browser's does, because this process still holds the replaced file open: a row
/// written through that handle would land in the safety copy. The actor is the
/// device that asked.
pub async fn restore_backup(
    State(service): State<DeviceService>,
    Path(name): Path<String>,
    headers: HeaderMap,
) -> Response {
    let token = match authenticate(&service, &headers) {
        Ok(token) => token,
        Err(error) => return error.into_response(),
    };
    if let Err(error) = require_admin(&token) {
        return error.into_response();
    }
    if let Err(reason) = crate::web::backups::validate_archive_name(&name) {
        return DeviceError::bad_request(
            "bad_archive",
            format!("that is not an archive in the backups directory: {reason}"),
        )
        .into_response();
    }
    let paths = service.engine().paths().clone();
    let path = crate::web::backups::directory(&paths).join(&name);
    let is_file = std::fs::symlink_metadata(&path)
        .map(|metadata| metadata.file_type().is_file())
        .unwrap_or(false);
    if !is_file {
        return DeviceError::new(
            StatusCode::NOT_FOUND,
            "archive_not_found",
            "no archive with that name is in the backups directory",
        )
        .into_response();
    }

    let report = match crate::web::backups::restore_archive(&paths, &name) {
        Ok(report) => report,
        Err(error) => return backup_error(&error).into_response(),
    };
    let safety = report
        .safety_copy
        .as_ref()
        .map_or_else(|| "none".to_owned(), |path| path.display().to_string());
    let detail = format!(
        "archive={name} safety_copy={safety} sha256={} members={}",
        report.archive_sha256, report.members
    );
    if let Err(error) =
        crate::web::backups::audit_placed(&paths, token.device_id(), "backup.restored", &detail)
    {
        return DeviceError::db_unavailable(format!(
            "the archive {name} was restored, but recording it in the restored database failed: \
             {error}"
        ))
        .into_response();
    }
    axum::Json(serde_json::json!({
        "ok": true,
        "name": name,
        // Literal true: the archive verified and its members are in place. The
        // daemon still holds the replaced database file open, so the restored
        // state takes effect on the next service start.
        "restored": true,
    }))
    .into_response()
}

/// The status a backup refusal deserves, which is the CLI's exit class.
///
/// The same mapping the browser's create and restore use, so one failure is one
/// status whichever surface asked.
fn backup_error(error: &crate::backup::BackupError) -> DeviceError {
    let status = match error.exit_code() {
        crate::backup::EXIT_VERIFICATION => StatusCode::UNPROCESSABLE_ENTITY,
        crate::backup::EXIT_USAGE => StatusCode::BAD_REQUEST,
        _ => StatusCode::INTERNAL_SERVER_ERROR,
    };
    DeviceError::new(status, error.code(), error.to_string())
}

/// `POST /v1/devices/{id}/code` - mint one pairing code for that device.
///
/// `POST /v1/settings/full-access` - turn the full-host switch on or off.
///
/// The same three rules the dashboard's switch has had since it existed, because
/// a phone is not a weaker operator:
///
/// 1. Enabling needs the word typed. It is the one switch that can hand a turn
///    the whole host, and a confirmation dialog is a click, not a decision.
/// 2. Disabling needs nothing. A refusal should cost one tap, not a ritual.
/// 3. Turning it off demotes a `full` sandbox to the default. Leaving the mode
///    selected while the switch that allowed it is off would store a tuple the
///    next save refuses, so the record would disagree with its own rule.
///
/// The intent is explicit (`enable=on|off`) rather than "flip whatever is
/// stored": a client showing a switch has already decided which way it is
/// pointing, and a route that infers it turns a duplicate tap into the opposite
/// of what was asked.
pub async fn set_full_access(
    State(service): State<DeviceService>,
    headers: HeaderMap,
    body: Body,
) -> Response {
    let token = match authenticate(&service, &headers) {
        Ok(token) => token,
        Err(error) => return error.into_response(),
    };
    if let Err(error) = require_admin(&token) {
        return error.into_response();
    }
    let fields = match read_fields(&headers, body).await {
        Ok(fields) => fields,
        Err(error) => return error.into_response(),
    };
    let engine = service.engine();
    let enabled = match field(&fields, "enable").to_ascii_lowercase().as_str() {
        "on" | "true" | "yes" | "1" => true,
        "off" | "false" | "no" | "0" | "" => false,
        other => {
            return DeviceError::bad_request(
                "enable_invalid",
                format!("`{other}` is not a switch position: send on or off"),
            )
            .into_response();
        }
    };

    if enabled {
        // The typed word is the guard, exactly as it is in the browser.
        if !field(&fields, "confirm")
            .trim()
            .eq_ignore_ascii_case("full")
        {
            return DeviceError::bad_request(
                "confirm_required",
                "type full to enable full host access; nothing was changed",
            )
            .into_response();
        }
        if let Err(error) = engine.set_setting(crate::onboarding::SETTING_ALLOW_FULL, "true") {
            return DeviceError::db_unavailable(format!(
                "cannot write the full-access setting: {error}"
            ))
            .into_response();
        }
    } else {
        if let Err(error) = engine.set_setting(crate::onboarding::SETTING_ALLOW_FULL, "false") {
            return DeviceError::db_unavailable(format!(
                "cannot write the full-access setting: {error}"
            ))
            .into_response();
        }
        if let Ok(mut permissions) = engine.permissions()
            && permissions.sandbox_mode == crate::onboarding::SandboxMode::Full
        {
            permissions.sandbox_mode = crate::onboarding::SandboxMode::DEFAULT;
            if let Err(error) = engine.set_permissions(permissions) {
                return DeviceError::db_unavailable(format!(
                    "cannot demote the sandbox away from full: {error}"
                ))
                .into_response();
            }
        }
    }

    let detail = if enabled {
        "full host on"
    } else {
        "full host off"
    };
    if let Err(error) = engine
        .auth()
        .audit(token.device_id(), "settings.full_access", Some(detail))
    {
        return DeviceError::db_unavailable(format!(
            "cannot append the settings.full_access audit row: {error}"
        ))
        .into_response();
    }

    // The answer states the result rather than echoing the request: a client
    // showing a switch needs to know where it now points, including the sandbox
    // that disabling just demoted.
    let sandbox = engine
        .permissions()
        .map(|permissions| permissions.sandbox_mode.as_str().to_owned())
        .unwrap_or_default();
    axum::Json(serde_json::json!({
        "ok": true,
        "full_access": enabled,
        "sandbox": sandbox,
    }))
    .into_response()
}

/// This exists so a second device is onboarded from a phone that is already
/// paired, without reaching for a browser on the host. It is the same mint the
/// devices page performs: [`PairingService::issue_for_device_asking`] with the
/// administration flag read from the body, which is the one place `admin` can
/// enter a pairing.
///
/// `allow_admin` is true for `true`, `on` or `1`, and absent means the ordinary
/// code. The code exists in this response and nowhere else: the pairing service
/// stores only an Argon2id verifier, this handler never writes the value, and the
/// audit row carries the device name and the flag rather than the code. There is
/// no route that reads a code back, because there is nothing to read back.
pub async fn mint_device_code(
    State(service): State<DeviceService>,
    Path(device_id): Path<String>,
    headers: HeaderMap,
    body: Body,
) -> Response {
    let token = match authenticate(&service, &headers) {
        Ok(token) => token,
        Err(error) => return error.into_response(),
    };
    if let Err(error) = require_admin(&token) {
        return error.into_response();
    }
    let fields = match read_fields(&headers, body).await {
        Ok(fields) => fields,
        Err(error) => return error.into_response(),
    };
    let allow_admin = truthy(field(&fields, "allow_admin"));

    // The name is for the audit row, and the row is also how a caller learns the
    // id it named is not a device this daemon holds.
    let store = service.engine().auth();
    let record = match store.device(&device_id) {
        Ok(Some(record)) => record,
        Ok(None) => return DeviceError::device_not_found().into_response(),
        Err(error) => {
            return DeviceError::db_unavailable(format!("cannot read that device: {error}"))
                .into_response();
        }
    };
    if record.revoked_at.is_some() {
        return DeviceError::new(
            StatusCode::CONFLICT,
            "device_revoked",
            "that device is revoked, so a code minted for it could not redeem: pair a new device \
             instead of reviving a retired one",
        )
        .into_response();
    }

    let pairing = PairingService::new(service.engine().db().clone());
    let issued = match pairing.issue_for_device_asking(&device_id, allow_admin) {
        Ok(issued) => issued,
        Err(error) => {
            return DeviceError::db_unavailable(format!("cannot mint a pairing code: {error}"))
                .into_response();
        }
    };

    // The audit row names the device and never the code. An ordinary mint keeps
    // the bare name it always had; a mint that asked for administration says so,
    // which is the detail the devices page writes for the same act.
    let audited = if allow_admin {
        format!("{}; admin=true", record.name)
    } else {
        record.name.clone()
    };
    if let Err(error) = store.audit(
        token.device_id(),
        "device.pairing_code_issued",
        Some(&audited),
    ) {
        return DeviceError::db_unavailable(format!(
            "the code was minted but the audit row could not be appended: {error}"
        ))
        .into_response();
    }
    (
        StatusCode::CREATED,
        axum::Json(serde_json::json!({
            "ok": true,
            "device_id": device_id,
            "code": issued.code(),
            "expires_at": format_timestamp(issued.expires_at()),
            "admin": allow_admin,
        })),
    )
        .into_response()
}

/// A body value read as a switch: `true`, `on` or `1`, the three spellings a form
/// and a JSON client use for a ticked box.
fn truthy(value: &str) -> bool {
    matches!(
        value.trim().to_ascii_lowercase().as_str(),
        "true" | "on" | "1"
    )
}

// ---------------------------------------------------------------------------
// Sensor uploads and reads
// ---------------------------------------------------------------------------

/// Read one bounded JSON body and decode it into a typed shape.
async fn parse_json<T: serde::de::DeserializeOwned>(body: Body) -> Result<T, DeviceError> {
    let bytes = axum::body::to_bytes(body, MAX_BODY_BYTES)
        .await
        .map_err(|_| {
            DeviceError::bad_request(
                "body_too_large",
                format!("the body must be under {MAX_BODY_BYTES} bytes"),
            )
        })?;
    serde_json::from_slice(&bytes).map_err(|error| {
        DeviceError::bad_request(
            "body_not_json",
            format!("the JSON body did not parse: {error}"),
        )
    })
}

/// `POST /v1/device/sensors` - a whole batch, or none of it.
///
/// The batch is checked before a row of it is stored, then written in one
/// transaction, so a phone that retries after a refusal cannot double the rows
/// that would have landed. The answer states how many were taken and the oldest
/// and newest timestamps in the batch, which is what a client needs to trim its
/// own outbox without a second read.
pub async fn upload_sensor_batch(
    State(service): State<DeviceService>,
    headers: HeaderMap,
    body: Body,
) -> Response {
    let token = match authenticate(&service, &headers) {
        Ok(token) => token,
        Err(error) => return error.into_response(),
    };
    if let Err(error) = require_scope(&token, Scope::Chat) {
        return error.into_response();
    }
    let store = match sensor_store(&service) {
        Ok(store) => store,
        Err(error) => return error.into_response(),
    };
    let value: serde_json::Value = match parse_json(body).await {
        Ok(value) => value,
        Err(error) => return error.into_response(),
    };
    let rows = match crate::sensors::parse_batch(&value) {
        Ok(rows) => rows,
        Err(message) => {
            return DeviceError::bad_request("sensor_batch_invalid", message).into_response();
        }
    };
    // The contract's `off` is applied here, before the write: a value that
    // reached the table has already leaked into every backup of it. The mapping
    // is read once per distinct key rather than once per row.
    let mut rows = rows;
    let mut levels: std::collections::HashMap<String, crate::sensitivity::Level> =
        std::collections::HashMap::new();
    for row in &rows {
        let key = row.key.clone().unwrap_or_else(|| row.kind.clone());
        if let std::collections::hash_map::Entry::Vacant(slot) = levels.entry(key) {
            let level = crate::sensitivity::level_for(service.engine().db(), slot.key())
                .unwrap_or(crate::sensitivity::Level::Ask);
            slot.insert(level);
        }
    }
    crate::sensitivity::apply_to_batch(&mut rows, |key| {
        levels
            .get(key)
            .copied()
            .unwrap_or_else(|| crate::sensitivity::default_for(key))
    });
    let oldest = rows.iter().map(|row| row.recorded_at.clone()).min();
    let newest = rows.iter().map(|row| row.recorded_at.clone()).max();
    match store.record_batch(&rows) {
        Ok(count) => axum::Json(serde_json::json!({
            "ok": true,
            "accepted": count,
            "oldest": oldest,
            "newest": newest,
        }))
        .into_response(),
        Err(error) => {
            DeviceError::db_unavailable(format!("the sensor batch could not be stored: {error}"))
                .into_response()
        }
    }
}

/// `POST /v1/rpc` - one method, one envelope, whoever is calling.
///
/// The context is read from the bearer rather than from the path: admin scope is
/// the operator, anything else is a device. A method that needs the operator
/// refuses a phone with 403 instead of quietly answering less.
pub async fn rpc(State(service): State<DeviceService>, headers: HeaderMap, body: Body) -> Response {
    let token = match authenticate(&service, &headers) {
        Ok(token) => token,
        Err(error) => return error.into_response(),
    };
    let value: serde_json::Value = match parse_json(body).await {
        Ok(value) => value,
        Err(error) => return error.into_response(),
    };
    let (method, params) = match crate::device::rpc::parse_envelope(&value) {
        Ok(parsed) => parsed,
        Err(refusal) => {
            return (
                status_for(refusal.status),
                axum::Json(crate::device::rpc::failure(&refusal)),
            )
                .into_response();
        }
    };
    let context = crate::device::rpc::Context {
        device_id: token.device_id().to_owned(),
        operator: token.scope().has_admin(),
    };
    // turn.create is the one method that needs the whole creation path, and that
    // path is async. It runs here and its answer is re-wrapped in the envelope, so
    // there is still exactly one creation implementation.
    if method == crate::device::rpc::Method::TurnCreate {
        if let Err(error) = require_ready(&service) {
            return error.into_response();
        }
        if let Err(error) = require_accepting(&service) {
            return error.into_response();
        }
        let mut fields = std::collections::BTreeMap::new();
        for key in ["text", "conversation", "client_message_id"] {
            if let Some(text) = params.get(key).and_then(serde_json::Value::as_str) {
                fields.insert(key.to_owned(), text.to_owned());
            }
        }
        if let Some(ids) = params
            .get("attachments")
            .and_then(serde_json::Value::as_array)
        {
            let joined = ids
                .iter()
                .filter_map(serde_json::Value::as_str)
                .collect::<Vec<_>>()
                .join(",");
            fields.insert(attachments::ATTACHMENTS_FIELD.to_owned(), joined);
        }
        let idempotency = params
            .get("idempotency_key")
            .and_then(serde_json::Value::as_str)
            .map(str::trim)
            .filter(|value| !value.is_empty());
        let response = create_turn_with(
            &service,
            &token,
            &fields,
            idempotency,
            crate::device::turns::DEFAULT_SOURCE,
        )
        .await;
        let (parts, body) = response.into_parts();
        let bytes = axum::body::to_bytes(body, MAX_BODY_BYTES)
            .await
            .unwrap_or_default();
        let value: serde_json::Value =
            serde_json::from_slice(&bytes).unwrap_or(serde_json::Value::Null);
        let body = if parts.status.is_success() {
            crate::device::rpc::success(method, &context, value)
        } else {
            let code = value
                .get("code")
                .and_then(serde_json::Value::as_str)
                .unwrap_or("turn_not_created");
            crate::device::rpc::failure(&crate::device::rpc::Refusal {
                status: parts.status.as_u16(),
                code: leak_code(code),
                message: value
                    .get("message")
                    .and_then(serde_json::Value::as_str)
                    .unwrap_or("the turn was refused")
                    .to_owned(),
            })
        };
        return (parts.status, axum::Json(body)).into_response();
    }
    match crate::device::rpc::dispatch(method, &params, &context, &service) {
        Ok(result) => {
            axum::Json(crate::device::rpc::success(method, &context, result)).into_response()
        }
        Err(refusal) => (
            status_for(refusal.status),
            axum::Json(crate::device::rpc::failure(&refusal)),
        )
            .into_response(),
    }
}

/// A device error's code is a `&'static str`; the shim keeps it that way rather
/// than allocating, so the handful the turn path can produce are mapped by name
/// and anything else keeps a stable generic.
fn leak_code(code: &str) -> &'static str {
    match code {
        "text_required" => "text_required",
        "conversation_not_found" => "conversation_not_found",
        "conversation_required" => "conversation_required",
        "attachments_invalid" => "attachments_invalid",
        "db_unavailable" => "db_unavailable",
        _ => "turn_not_created",
    }
}

/// The status line for a refusal's number.
fn status_for(status: u16) -> axum::http::StatusCode {
    axum::http::StatusCode::from_u16(status).unwrap_or(axum::http::StatusCode::BAD_REQUEST)
}

/// `POST /mcp` - Eris as an MCP server, one JSON-RPC message per request.
///
/// Operator scope: an MCP client is another agent on this host, and the tools it
/// may call are read-only. A notification answers 202 with no body, which is what
/// JSON-RPC asks for and what a real client expects after `initialize`.
pub async fn mcp_jsonrpc(
    State(service): State<DeviceService>,
    headers: HeaderMap,
    body: Body,
) -> Response {
    let token = match authenticate(&service, &headers) {
        Ok(token) => token,
        Err(error) => return error.into_response(),
    };
    if let Err(error) = require_admin(&token) {
        return error.into_response();
    }
    let value: serde_json::Value = match parse_json(body).await {
        Ok(value) => value,
        Err(error) => return error.into_response(),
    };
    match crate::mcp_server::handle(service.engine().db(), &value) {
        Some(reply) => axum::Json(reply).into_response(),
        None => (StatusCode::ACCEPTED, axum::Json(serde_json::Value::Null)).into_response(),
    }
}

/// `GET /v1/deliveries` - the delivery journal, newest first.
///
/// Operator scope: it names runs and channels, and it is how a failed delivery is
/// found rather than guessed at.
pub async fn deliveries(State(service): State<DeviceService>, headers: HeaderMap) -> Response {
    let token = match authenticate(&service, &headers) {
        Ok(token) => token,
        Err(error) => return error.into_response(),
    };
    if let Err(error) = require_admin(&token) {
        return error.into_response();
    }
    let limit = headers
        .get("x-deliveries-limit")
        .and_then(|value| value.to_str().ok())
        .and_then(|text| text.parse::<usize>().ok())
        .map_or(50, |value| value.min(200));
    match crate::delivery::recent(service.engine().db(), limit) {
        Ok(rows) => axum::Json(serde_json::json!({
            "deliveries": rows
                .into_iter()
                .map(|row| serde_json::json!({
                    "channel": row.channel,
                    "status": row.status,
                    "note": row.note,
                    "created_at": row.created_at,
                }))
                .collect::<Vec<_>>(),
        }))
        .into_response(),
        Err(error) => {
            DeviceError::db_unavailable(format!("the delivery journal could not be read: {error}"))
                .into_response()
        }
    }
}

/// `POST /v1/skills/audit` - audit the skill library and open a report session.
///
/// The audit is deterministic and read-only: it builds a report with a
/// consolidation plan and a cleanup plan, writes the report into a fresh
/// conversation, and returns that conversation so the phone can open it. No
/// skill file changes and no provider call is made.
pub async fn skill_audit(State(service): State<DeviceService>, headers: HeaderMap) -> Response {
    let token = match authenticate(&service, &headers) {
        Ok(token) => token,
        Err(error) => return error.into_response(),
    };
    if let Err(error) = require_admin(&token) {
        return error.into_response();
    }
    let engine = service.engine();
    let db = engine.db();
    let stored = engine.setting(crate::skills::SETTING_DIR).ok().flatten();
    let report = match crate::skill_audit::build(db, stored.as_deref()) {
        Ok(report) => report,
        Err(error) => {
            return DeviceError::new(
                StatusCode::UNPROCESSABLE_ENTITY,
                "skill_audit_failed",
                format!("the skill library could not be audited: {error}"),
            )
            .into_response();
        }
    };
    let conversation_id = match chat::create_conversation(db) {
        Ok(id) => id,
        Err(error) => {
            return DeviceError::db_unavailable(format!(
                "cannot create the audit conversation: {error}"
            ))
            .into_response();
        }
    };
    let written = (|| -> Result<(), crate::db::DbError> {
        chat::rename_conversation(db, &conversation_id, &report.title)?;
        chat::append(
            db,
            &conversation_id,
            chat::Role::User,
            "Audit the skill library and produce a report with a consolidation plan and a cleanup plan.",
            chat::State::Complete,
        )?;
        chat::append(
            db,
            &conversation_id,
            chat::Role::Assistant,
            &report.report,
            chat::State::Complete,
        )?;
        Ok(())
    })();
    if let Err(error) = written {
        let _ = chat::delete_conversation(db, &conversation_id);
        return DeviceError::db_unavailable(format!(
            "cannot write the audit report into its conversation: {error}"
        ))
        .into_response();
    }
    if let Err(error) = engine.auth().audit(
        token.device_id(),
        "skills.audit",
        Some(&format!(
            "conversation={conversation_id}; total={}; duplicates={}; oversized={}; never_used={}",
            report.summary.total,
            report.summary.duplicates,
            report.summary.oversized,
            report.summary.never_used
        )),
    ) {
        return DeviceError::db_unavailable(format!("cannot append the skills.audit row: {error}"))
            .into_response();
    }
    (
        StatusCode::CREATED,
        axum::Json(serde_json::json!({
            "ok": true,
            "conversation_id": conversation_id,
            "title": report.title,
            "report": report.report,
            "summary": {
                "total": report.summary.total,
                "active": report.summary.active,
                "stale": report.summary.stale,
                "archived": report.summary.archived,
                "pinned": report.summary.pinned,
                "never_used": report.summary.never_used,
                "duplicates": report.summary.duplicates,
                "oversized": report.summary.oversized,
                "lint_warnings": report.summary.lint_warnings,
            },
        })),
    )
        .into_response()
}

/// `POST /v1/skills/install` - install one skill from the phone.
///
/// The body is instructions, not an archive: a key, the markdown, and whether to
/// replace an existing skill of that name. Operator scope, because a skill changes
/// what every later turn can do.
pub async fn install_skill(
    State(service): State<DeviceService>,
    headers: HeaderMap,
    body: Body,
) -> Response {
    let token = match authenticate(&service, &headers) {
        Ok(token) => token,
        Err(error) => return error.into_response(),
    };
    if let Err(error) = require_admin(&token) {
        return error.into_response();
    }
    let fields = match read_fields(&headers, body).await {
        Ok(fields) => fields,
        Err(error) => return error.into_response(),
    };
    let key = field(&fields, "key").trim().to_owned();
    let skill_body = field(&fields, "body");
    let replace = matches!(field(&fields, "replace").trim(), "true" | "1" | "on");
    let dir_key = crate::skills::setting_key("dir");
    let stored = service.engine().setting(&dir_key).ok().flatten();
    // A `url` installs from a hub, and the guard that stops the daemon fetching
    // its own network runs inside `install_from_url`.
    let url = field(&fields, "url").trim().to_owned();
    let installed = if url.is_empty() {
        crate::skills::install(stored.as_deref(), &key, skill_body, replace)
    } else {
        crate::skills::install_from_url(stored.as_deref(), &key, &url, replace)
    };
    match installed {
        Ok(path) => {
            // A description that local retrieval cannot match is worth saying out
            // loud at the moment it is written - but never worth refusing, because
            // the library already holds 222 skills and most would earn a warning.
            let warnings = crate::skills::lint_description(&key, skill_body);
            axum::Json(serde_json::json!({
                "ok": true,
                "key": key,
                "path": path.display().to_string(),
                "warnings": warnings,
            }))
            .into_response()
        }
        Err(message) => DeviceError::bad_request("skill_not_installed", message).into_response(),
    }
}

/// `GET /v1/diagnostics` - the one-tap bundle.
///
/// Operator scope only: the buffer names turns and timings, which is host
/// administration rather than a phone's business.
pub async fn diagnostics(State(service): State<DeviceService>, headers: HeaderMap) -> Response {
    let token = match authenticate(&service, &headers) {
        Ok(token) => token,
        Err(error) => return error.into_response(),
    };
    if let Err(error) = require_admin(&token) {
        return error.into_response();
    }
    let limit = headers
        .get("x-diagnostics-limit")
        .and_then(|value| value.to_str().ok())
        .and_then(|text| text.parse::<usize>().ok())
        .map_or(200, |value| value.min(200));
    axum::Json(crate::diagnostics::bundle(limit)).into_response()
}

/// `POST /v1/rooms/{id}/say` - one message into a room, answered by the bots the
/// room routes to.
///
/// The operator's message is written once, then one turn is created per routed
/// bot with that bot's instructions in front of the message. The turn limit is
/// enforced by the planner: once `max_turns` is spent, `plan` returns `None` and
/// this refuses rather than looping.
pub async fn room_say(
    State(service): State<DeviceService>,
    Path(room_id): Path<String>,
    headers: HeaderMap,
    body: Body,
) -> Response {
    let token = match authenticate(&service, &headers) {
        Ok(token) => token,
        Err(error) => return error.into_response(),
    };
    if let Err(error) = require_scope(&token, Scope::Chat) {
        return error.into_response();
    }
    let fields = match read_fields(&headers, body).await {
        Ok(fields) => fields,
        Err(error) => return error.into_response(),
    };
    let message = field(&fields, "text").trim().to_owned();
    if message.is_empty() {
        return DeviceError::bad_request("text_required", "the message must not be empty")
            .into_response();
    }
    let db = service.engine().db();
    let room = match crate::rooms::get(db, &room_id) {
        Ok(Some(room)) => room,
        Ok(None) => return DeviceError::job_not_found().into_response(),
        Err(error) => {
            return DeviceError::db_unavailable(format!("cannot read the room: {error}"))
                .into_response();
        }
    };
    let Some(conversation) = crate::rooms::conversation_of(db, &room_id).ok().flatten() else {
        return DeviceError::db_unavailable("the room has no conversation").into_response();
    };
    // The operator's own words, once, before any bot answers.
    if let Err(error) = chat::append(
        db,
        &conversation,
        chat::Role::User,
        &message,
        chat::State::Complete,
    ) {
        return DeviceError::db_unavailable(format!("cannot write the room message: {error}"))
            .into_response();
    }
    let bots: Vec<crate::rooms::BotProfile> = room
        .members
        .iter()
        .filter_map(|member| {
            crate::rooms::bot_profile(db, &member.id)
                .ok()
                .flatten()
                .map(|(id, name, instructions)| crate::rooms::BotProfile {
                    id,
                    name,
                    instructions,
                })
        })
        .collect();
    let spent = crate::rooms::turns_spent(db, &room_id, &message).unwrap_or(0);
    let Some(planned) = crate::rooms::plan(&room, &bots, &message, spent) else {
        return DeviceError::new(
            StatusCode::CONFLICT,
            "room_turn_limit",
            "this message has spent the room's turn budget; send a new message to continue",
        )
        .into_response();
    };
    let mut started: Vec<serde_json::Value> = Vec::new();
    for turn in &planned {
        let mut turn_fields = std::collections::BTreeMap::new();
        turn_fields.insert("text".to_owned(), turn.prompt.clone());
        turn_fields.insert("conversation".to_owned(), conversation.clone());
        let response = create_turn_with(
            &service,
            &token,
            &turn_fields,
            None,
            crate::device::turns::DEFAULT_SOURCE,
        )
        .await;
        let status = response.status();
        let (_, body) = response.into_parts();
        let bytes = axum::body::to_bytes(body, MAX_BODY_BYTES)
            .await
            .unwrap_or_default();
        let value: serde_json::Value =
            serde_json::from_slice(&bytes).unwrap_or(serde_json::Value::Null);
        started.push(serde_json::json!({
            "bot": turn.bot.name,
            "bot_id": turn.bot.id,
            "status": status.as_u16(),
            "job_id": value.get("job_id").cloned().unwrap_or(serde_json::Value::Null),
        }));
    }
    axum::Json(serde_json::json!({
        "ok": true,
        "room": room.name,
        "policy": room.policy.as_str(),
        "started": started,
    }))
    .into_response()
}

/// `POST /v1/device/sensitivity` - the phone's switch, as an ordinary upload.
///
/// Either one `{key, level}` or a `mappings` array. The answer states how many
/// were stored, so a client that uploads a batch of flips knows all of them
/// landed rather than guessing from a 200.
pub async fn upload_sensitivity(
    State(service): State<DeviceService>,
    headers: HeaderMap,
    body: Body,
) -> Response {
    let token = match authenticate(&service, &headers) {
        Ok(token) => token,
        Err(error) => return error.into_response(),
    };
    if let Err(error) = require_scope(&token, Scope::Chat) {
        return error.into_response();
    }
    let value: serde_json::Value = match parse_json(body).await {
        Ok(value) => value,
        Err(error) => return error.into_response(),
    };
    let mappings = match crate::sensitivity::parse_mappings(&value) {
        Ok(mappings) => mappings,
        Err(message) => {
            return DeviceError::bad_request("sensitivity_invalid", message).into_response();
        }
    };
    let db = service.engine().db();
    for (key, level) in &mappings {
        if let Err(error) = crate::sensitivity::record(db, key, *level) {
            return DeviceError::db_unavailable(format!(
                "the sensitivity mapping could not be stored: {error}"
            ))
            .into_response();
        }
    }
    axum::Json(serde_json::json!({
        "ok": true,
        "updated": mappings.len(),
    }))
    .into_response()
}

/// The sensor store this service opened at start-up, or a 503.
fn sensor_store(service: &DeviceService) -> Result<&crate::sensors::SensorStore, DeviceError> {
    service
        .sensors()
        .ok_or_else(|| DeviceError::db_unavailable("the sensor store is unavailable"))
}

/// Refuse a location whose numbers cannot live in SQLite.
fn validate_location(upload: &LocationUpload) -> Result<(), DeviceError> {
    if !upload.latitude.is_finite() || !upload.longitude.is_finite() || !upload.accuracy.is_finite()
    {
        return Err(DeviceError::bad_request(
            "value_invalid",
            "latitude, longitude and accuracy must be finite numbers",
        ));
    }
    if let Some(altitude) = upload.altitude
        && !altitude.is_finite()
    {
        return Err(DeviceError::bad_request(
            "value_invalid",
            "altitude must be a finite number",
        ));
    }
    if upload.recorded_at.trim().is_empty() {
        return Err(DeviceError::bad_request(
            "recorded_at_required",
            "recordedAt must not be empty",
        ));
    }
    Ok(())
}

/// Refuse a health upload with no samples or a sample that cannot be stored.
fn validate_health(upload: &HealthUpload) -> Result<(), DeviceError> {
    if upload.samples.is_empty() {
        return Err(DeviceError::bad_request(
            "samples_required",
            "the samples array must not be empty",
        ));
    }
    for sample in &upload.samples {
        if sample.metric.trim().is_empty() || sample.unit.trim().is_empty() {
            return Err(DeviceError::bad_request(
                "sample_invalid",
                "each sample needs a metric and a unit",
            ));
        }
        if !sample.value.is_finite() {
            return Err(DeviceError::bad_request(
                "sample_invalid",
                "each sample value must be a finite number",
            ));
        }
        if sample.start_at.trim().is_empty() {
            return Err(DeviceError::bad_request(
                "sample_invalid",
                "each sample needs a startAt",
            ));
        }
    }
    Ok(())
}

/// `POST /v1/device/sensor/location` - record one location point.
///
/// Behind the bearer and the `chat` scope, the same scope `/v1/turns` uses. The
/// ack is the exact `deliveryState == "delivered"` the iOS `DeliveryResult`
/// decoder requires.
pub async fn upload_location(
    State(service): State<DeviceService>,
    headers: HeaderMap,
    body: Body,
) -> Response {
    let token = match authenticate(&service, &headers) {
        Ok(token) => token,
        Err(error) => return error.into_response(),
    };
    if let Err(error) = require_scope(&token, Scope::Chat) {
        return error.into_response();
    }
    let upload = match parse_json::<LocationUpload>(body).await {
        Ok(upload) => upload,
        Err(error) => return error.into_response(),
    };
    if let Err(error) = validate_location(&upload) {
        return error.into_response();
    }
    let store = match sensor_store(&service) {
        Ok(store) => store,
        Err(error) => return error.into_response(),
    };
    if let Err(error) = store.record_location(&upload) {
        return DeviceError::db_unavailable(format!("cannot store the location: {error}"))
            .into_response();
    }
    axum::Json(Delivered::new()).into_response()
}

/// `POST /v1/device/sensor/health` - record health samples.
///
/// Same bearer and scope as the location upload. One row per sample lands in
/// `health_samples`, `health_latest` is upserted per metric, and duplicates are
/// dropped before either write.
pub async fn upload_health(
    State(service): State<DeviceService>,
    headers: HeaderMap,
    body: Body,
) -> Response {
    let token = match authenticate(&service, &headers) {
        Ok(token) => token,
        Err(error) => return error.into_response(),
    };
    if let Err(error) = require_scope(&token, Scope::Chat) {
        return error.into_response();
    }
    let upload = match parse_json::<HealthUpload>(body).await {
        Ok(upload) => upload,
        Err(error) => return error.into_response(),
    };
    if let Err(error) = validate_health(&upload) {
        return error.into_response();
    }
    let store = match sensor_store(&service) {
        Ok(store) => store,
        Err(error) => return error.into_response(),
    };
    if let Err(error) = store.record_health(&upload.samples) {
        return DeviceError::db_unavailable(format!("cannot store the health samples: {error}"))
            .into_response();
    }
    axum::Json(Delivered::new()).into_response()
}

/// `GET /v1/device/health/latest` - the latest reading per metric, ordered by
/// metric, behind the bearer and the `chat` scope.
pub async fn health_latest(State(service): State<DeviceService>, headers: HeaderMap) -> Response {
    let token = match authenticate(&service, &headers) {
        Ok(token) => token,
        Err(error) => return error.into_response(),
    };
    if let Err(error) = require_scope(&token, Scope::Chat) {
        return error.into_response();
    }
    let store = match sensor_store(&service) {
        Ok(store) => store,
        Err(error) => return error.into_response(),
    };
    match store.latest_health() {
        Ok(metrics) => axum::Json(HealthLatest { metrics }).into_response(),
        Err(error) => {
            DeviceError::db_unavailable(format!("cannot read the latest health: {error}"))
                .into_response()
        }
    }
}

/// `GET /v1/device/location` - the current location, behind the bearer and the
/// `chat` scope. A daemon with no recorded point answers 404 `location_not_found`.
pub async fn location(State(service): State<DeviceService>, headers: HeaderMap) -> Response {
    let token = match authenticate(&service, &headers) {
        Ok(token) => token,
        Err(error) => return error.into_response(),
    };
    if let Err(error) = require_scope(&token, Scope::Chat) {
        return error.into_response();
    }
    let store = match sensor_store(&service) {
        Ok(store) => store,
        Err(error) => return error.into_response(),
    };
    match store.current_location() {
        Ok(Some(snapshot)) => axum::Json(snapshot).into_response(),
        Ok(None) => DeviceError::new(
            StatusCode::NOT_FOUND,
            "location_not_found",
            "no location has been recorded yet",
        )
        .into_response(),
        Err(error) => {
            DeviceError::db_unavailable(format!("cannot read the current location: {error}"))
                .into_response()
        }
    }
}

// ---------------------------------------------------------------------------
// Inbox
// ---------------------------------------------------------------------------

/// The legacy `success(data)` envelope: `{data, meta:{requestId, timestamp}}`.
/// Used by the inbox, push and talk routes exactly as the relay wrapped them.
fn success(data: serde_json::Value) -> serde_json::Value {
    serde_json::json!({
        "data": data,
        "meta": {
            "requestId": uuid::Uuid::now_v7().to_string(),
            "timestamp": format_timestamp(crate::auth::now()),
        }
    })
}

/// The inbox store this service opened, or a 503.
fn inbox_store(service: &DeviceService) -> Result<&InboxStore, DeviceError> {
    service
        .inbox()
        .ok_or_else(|| DeviceError::db_unavailable("the inbox store is unavailable"))
}

/// The notes store this service opened, or a 503.
fn notes_store(service: &DeviceService) -> Result<&NotesStore, DeviceError> {
    service
        .notes()
        .ok_or_else(|| DeviceError::db_unavailable("the notes store is unavailable"))
}

/// The push store this service opened, or a 503.
fn push_store(service: &DeviceService) -> Result<&PushStore, DeviceError> {
    service
        .push()
        .ok_or_else(|| DeviceError::db_unavailable("the push store is unavailable"))
}

/// Read one bounded JSON body as an object. An empty body reads as `{}` (the
/// legacy `_parse_body` behaviour); malformed JSON is a 400 rather than a silent
/// `{}`, so a broken body never turns into a phantom write.
async fn parse_json_object(body: Body) -> Result<serde_json::Value, DeviceError> {
    let bytes = axum::body::to_bytes(body, MAX_BODY_BYTES)
        .await
        .map_err(|_| {
            DeviceError::bad_request(
                "body_too_large",
                format!("the body must be under {MAX_BODY_BYTES} bytes"),
            )
        })?;
    let text = String::from_utf8(bytes.to_vec())
        .map_err(|_| DeviceError::bad_request("body_not_utf8", "the body is not valid UTF-8"))?;
    let trimmed = text.trim();
    if trimmed.is_empty() {
        return Ok(serde_json::Value::Object(serde_json::Map::new()));
    }
    let value: serde_json::Value = serde_json::from_str(trimmed).map_err(|error| {
        DeviceError::bad_request(
            "body_not_json",
            format!("the JSON body did not parse: {error}"),
        )
    })?;
    if !value.is_object() {
        return Err(DeviceError::bad_request(
            "body_not_object",
            "the JSON body must be an object",
        ));
    }
    Ok(value)
}

/// A string field, when present and a JSON string.
fn obj_str(body: &serde_json::Value, key: &str) -> Option<String> {
    body.get(key)
        .and_then(serde_json::Value::as_str)
        .map(str::to_owned)
}

/// A boolean field, when present and a JSON bool.
fn obj_bool(body: &serde_json::Value, key: &str) -> Option<bool> {
    body.get(key).and_then(serde_json::Value::as_bool)
}

/// An integer field, when present and a JSON integer.
fn obj_i64(body: &serde_json::Value, key: &str) -> Option<i64> {
    body.get(key).and_then(serde_json::Value::as_i64)
}

/// `GET /v1/inbox` - the device's live inbox items, newest first.
pub async fn inbox(State(service): State<DeviceService>, headers: HeaderMap) -> Response {
    let token = match authenticate(&service, &headers) {
        Ok(token) => token,
        Err(error) => return error.into_response(),
    };
    if let Err(error) = require_scope(&token, Scope::Chat) {
        return error.into_response();
    }
    let store = match inbox_store(&service) {
        Ok(store) => store,
        Err(error) => return error.into_response(),
    };
    match store.list(token.device_id()) {
        Ok(items) => axum::Json(success(serde_json::json!({ "items": items }))).into_response(),
        Err(error) => {
            DeviceError::db_unavailable(format!("cannot read the inbox: {error}")).into_response()
        }
    }
}

/// `POST /v1/inbox/{item_id}/action` - act on one item.
pub async fn inbox_action(
    State(service): State<DeviceService>,
    headers: HeaderMap,
    Path(item_id): Path<String>,
    body: Body,
) -> Response {
    let token = match authenticate(&service, &headers) {
        Ok(token) => token,
        Err(error) => return error.into_response(),
    };
    if let Err(error) = require_scope(&token, Scope::Chat) {
        return error.into_response();
    }
    let request = match parse_json::<InboxActionRequest>(body).await {
        Ok(request) => request,
        Err(error) => return error.into_response(),
    };
    if request.action_id.trim().is_empty() {
        return DeviceError::bad_request("action_id_required", "actionId must not be empty")
            .into_response();
    }
    let store = match inbox_store(&service) {
        Ok(store) => store,
        Err(error) => return error.into_response(),
    };
    match store.record_action(token.device_id(), &item_id, &request.action_id, "user") {
        Ok(result) => axum::Json(success(serde_json::json!(result))).into_response(),
        Err(crate::inbox::InboxError::NotFound) => DeviceError::new(
            StatusCode::NOT_FOUND,
            "inbox_item_not_found",
            "no inbox item with that id belongs to this device",
        )
        .into_response(),
        Err(error) => DeviceError::db_unavailable(format!("cannot act on the inbox item: {error}"))
            .into_response(),
    }
}

/// `POST /internal/inbox/create` - create an inbox item behind the `admin` scope.
///
/// The legacy relay guarded this with an `X-Relay-Internal-Key` header; Eris has
/// no internal key, so a bearer token with the `admin` scope is the gate instead.
pub async fn internal_inbox_create(
    State(service): State<DeviceService>,
    headers: HeaderMap,
    body: Body,
) -> Response {
    let token = match authenticate(&service, &headers) {
        Ok(token) => token,
        Err(error) => return error.into_response(),
    };
    if let Err(error) = require_admin(&token) {
        return error.into_response();
    }
    let request = match parse_json::<InternalInboxCreateRequest>(body).await {
        Ok(request) => request,
        Err(error) => return error.into_response(),
    };
    if request.kind.trim().is_empty()
        || request.title.trim().is_empty()
        || request.body.trim().is_empty()
    {
        return DeviceError::bad_request("invalid_request", "kind, title and body are required")
            .into_response();
    }
    // The target device: an explicit `deviceId` (or legacy `userId` alias), else
    // the authenticated admin's own device.
    let target = request
        .device_id
        .as_deref()
        .or(request.user_id.as_deref())
        .unwrap_or_else(|| token.device_id());
    let store = match inbox_store(&service) {
        Ok(store) => store,
        Err(error) => return error.into_response(),
    };
    let priority = if request.priority.trim().is_empty() {
        "normal"
    } else {
        &request.priority
    };
    match store.create(
        target,
        &request.kind,
        &request.title,
        &request.body,
        priority,
        request.payload.as_ref(),
        request.expires_at.as_deref(),
    ) {
        Ok(item) => axum::Json(success(serde_json::json!({ "item": item }))).into_response(),
        Err(error) => DeviceError::db_unavailable(format!("cannot create the inbox item: {error}"))
            .into_response(),
    }
}

// ---------------------------------------------------------------------------
// Notes
// ---------------------------------------------------------------------------

/// The JSON body a note create/patch reads, without a model: field presence is
/// the contract (the legacy `_parse_body` + `in` checks).
fn note_store_or_503(service: &DeviceService) -> Result<&NotesStore, DeviceError> {
    notes_store(service)
}

/// `GET /v1/notes` - list live notes, newest first.
pub async fn list_notes(State(service): State<DeviceService>, headers: HeaderMap) -> Response {
    let token = match authenticate(&service, &headers) {
        Ok(token) => token,
        Err(error) => return error.into_response(),
    };
    if let Err(error) = require_scope(&token, Scope::Chat) {
        return error.into_response();
    }
    let store = match note_store_or_503(&service) {
        Ok(store) => store,
        Err(error) => return error.into_response(),
    };
    match store.list(token.device_id()) {
        Ok(notes) => {
            let count = notes.len();
            axum::Json(serde_json::json!({
                "data": notes,
                "meta": { "count": count }
            }))
            .into_response()
        }
        Err(error) => {
            DeviceError::db_unavailable(format!("cannot list notes: {error}")).into_response()
        }
    }
}

/// `POST /v1/notes` - create a note.
pub async fn create_note(
    State(service): State<DeviceService>,
    headers: HeaderMap,
    body: Body,
) -> Response {
    let token = match authenticate(&service, &headers) {
        Ok(token) => token,
        Err(error) => return error.into_response(),
    };
    if let Err(error) = require_scope(&token, Scope::Chat) {
        return error.into_response();
    }
    let body = match parse_json_object(body).await {
        Ok(body) => body,
        Err(error) => return error.into_response(),
    };
    let title = obj_str(&body, "title").unwrap_or_default();
    let folder_id = obj_str(&body, "folderId");
    let pinned = obj_bool(&body, "pinned").unwrap_or(false);
    let store = match note_store_or_503(&service) {
        Ok(store) => store,
        Err(error) => return error.into_response(),
    };
    match store.create(token.device_id(), &title, folder_id.as_deref(), pinned) {
        Ok(note) => (
            StatusCode::CREATED,
            axum::Json(serde_json::json!({ "data": note })),
        )
            .into_response(),
        Err(error) => {
            DeviceError::db_unavailable(format!("cannot create the note: {error}")).into_response()
        }
    }
}

/// `GET /v1/notes/{id}` - one note.
pub async fn get_note(
    State(service): State<DeviceService>,
    headers: HeaderMap,
    Path(note_id): Path<String>,
) -> Response {
    let token = match authenticate(&service, &headers) {
        Ok(token) => token,
        Err(error) => return error.into_response(),
    };
    if let Err(error) = require_scope(&token, Scope::Chat) {
        return error.into_response();
    }
    let store = match note_store_or_503(&service) {
        Ok(store) => store,
        Err(error) => return error.into_response(),
    };
    match store.get(token.device_id(), &note_id) {
        Ok(Some(note)) => axum::Json(serde_json::json!({ "data": note })).into_response(),
        Ok(None) => note_not_found().into_response(),
        Err(error) => {
            DeviceError::db_unavailable(format!("cannot read the note: {error}")).into_response()
        }
    }
}

/// `PATCH /v1/notes/{id}` - update note metadata, optimistic concurrency via
/// the `If-Match` header (`"<revision>"`).
pub async fn patch_note(
    State(service): State<DeviceService>,
    headers: HeaderMap,
    Path(note_id): Path<String>,
    body: Body,
) -> Response {
    let token = match authenticate(&service, &headers) {
        Ok(token) => token,
        Err(error) => return error.into_response(),
    };
    if let Err(error) = require_scope(&token, Scope::Chat) {
        return error.into_response();
    }
    let if_match = match headers
        .get(header::IF_MATCH)
        .and_then(|value| value.to_str().ok())
    {
        Some(value) => value,
        None => {
            return DeviceError::new(
                StatusCode::CONFLICT,
                "if_match_required",
                "If-Match header is required for note updates.",
            )
            .into_response();
        }
    };
    let body = match parse_json_object(body).await {
        Ok(body) => body,
        Err(error) => return error.into_response(),
    };
    let title = obj_str(&body, "title");
    let folder_id = body
        .get("folderId")
        .map(|value| value.as_str().map(str::to_owned));
    let pinned = obj_bool(&body, "pinned");
    let store = match note_store_or_503(&service) {
        Ok(store) => store,
        Err(error) => return error.into_response(),
    };
    match store.patch(
        token.device_id(),
        &note_id,
        if_match,
        title.as_deref(),
        folder_id,
        pinned,
    ) {
        Ok(PatchOutcome::Updated(note)) => {
            axum::Json(serde_json::json!({ "data": note })).into_response()
        }
        Ok(PatchOutcome::NoteNotFound) => note_not_found().into_response(),
        Ok(PatchOutcome::RevisionMismatch) => DeviceError::new(
            StatusCode::CONFLICT,
            "revision_mismatch",
            "Note revision mismatch.",
        )
        .into_response(),
        Err(error) => {
            DeviceError::db_unavailable(format!("cannot update the note: {error}")).into_response()
        }
    }
}

/// `DELETE /v1/notes/{id}` - soft-delete a note.
pub async fn delete_note(
    State(service): State<DeviceService>,
    headers: HeaderMap,
    Path(note_id): Path<String>,
) -> Response {
    let token = match authenticate(&service, &headers) {
        Ok(token) => token,
        Err(error) => return error.into_response(),
    };
    if let Err(error) = require_scope(&token, Scope::Chat) {
        return error.into_response();
    }
    let store = match note_store_or_503(&service) {
        Ok(store) => store,
        Err(error) => return error.into_response(),
    };
    match store.delete(token.device_id(), &note_id) {
        Ok(true) => axum::Json(serde_json::json!({
            "data": { "id": note_id, "deleted": true }
        }))
        .into_response(),
        Ok(false) => note_not_found().into_response(),
        Err(error) => {
            DeviceError::db_unavailable(format!("cannot delete the note: {error}")).into_response()
        }
    }
}

/// `PUT /v1/notes/{id}/blobs/{revision}` - record a drawing blob's metadata.
pub async fn upload_note_blob(
    State(service): State<DeviceService>,
    headers: HeaderMap,
    Path((note_id, revision)): Path<(String, i64)>,
) -> Response {
    let token = match authenticate(&service, &headers) {
        Ok(token) => token,
        Err(error) => return error.into_response(),
    };
    if let Err(error) = require_scope(&token, Scope::Chat) {
        return error.into_response();
    }
    let content_length = headers
        .get(header::CONTENT_LENGTH)
        .and_then(|value| value.to_str().ok())
        .and_then(|text| text.parse::<i64>().ok())
        .unwrap_or(0);
    if content_length > 25 * 1024 * 1024 {
        return DeviceError::new(
            StatusCode::PAYLOAD_TOO_LARGE,
            "blob_too_large",
            "Blob exceeds 25 MB limit.",
        )
        .into_response();
    }
    let content_hash = headers
        .get("x-content-sha256")
        .and_then(|value| value.to_str().ok())
        .map(str::to_owned)
        .unwrap_or_else(|| "pending".to_owned());
    let storage_path = format!("notes/{note_id}/rev-{revision}.pkdrawing");
    let store = match note_store_or_503(&service) {
        Ok(store) => store,
        Err(error) => return error.into_response(),
    };
    match store.upload_blob(
        token.device_id(),
        &note_id,
        revision,
        &content_hash,
        content_length,
        &storage_path,
    ) {
        Ok(BlobUploadOutcome::Ok(view)) => {
            axum::Json(serde_json::json!({ "data": view })).into_response()
        }
        Ok(BlobUploadOutcome::NoteNotFound) => note_not_found().into_response(),
        Ok(BlobUploadOutcome::RevisionExists) => DeviceError::new(
            StatusCode::CONFLICT,
            "revision_exists",
            format!("Revision {revision} already exists."),
        )
        .into_response(),
        Err(error) => {
            DeviceError::db_unavailable(format!("cannot store the blob: {error}")).into_response()
        }
    }
}

/// `GET /v1/notes/{id}/blobs/{revision}` - one drawing blob's metadata.
pub async fn download_note_blob(
    State(service): State<DeviceService>,
    headers: HeaderMap,
    Path((note_id, revision)): Path<(String, i64)>,
) -> Response {
    let token = match authenticate(&service, &headers) {
        Ok(token) => token,
        Err(error) => return error.into_response(),
    };
    if let Err(error) = require_scope(&token, Scope::Chat) {
        return error.into_response();
    }
    let store = match note_store_or_503(&service) {
        Ok(store) => store,
        Err(error) => return error.into_response(),
    };
    match store.download_blob(token.device_id(), &note_id, revision) {
        Ok(BlobDownloadOutcome::Ok(view)) => {
            axum::Json(serde_json::json!({ "data": view })).into_response()
        }
        Ok(BlobDownloadOutcome::NoteNotFound) => note_not_found().into_response(),
        Ok(BlobDownloadOutcome::BlobNotFound) => {
            DeviceError::new(StatusCode::NOT_FOUND, "blob_not_found", "Blob not found.")
                .into_response()
        }
        Err(error) => {
            DeviceError::db_unavailable(format!("cannot read the blob: {error}")).into_response()
        }
    }
}

/// `POST /v1/notes/{id}/recognitions` - store an OCR/handwriting result.
pub async fn create_recognition(
    State(service): State<DeviceService>,
    headers: HeaderMap,
    Path(note_id): Path<String>,
    body: Body,
) -> Response {
    let token = match authenticate(&service, &headers) {
        Ok(token) => token,
        Err(error) => return error.into_response(),
    };
    if let Err(error) = require_scope(&token, Scope::Chat) {
        return error.into_response();
    }
    let body = match parse_json_object(body).await {
        Ok(body) => body,
        Err(error) => return error.into_response(),
    };
    let drawing_revision = obj_i64(&body, "drawingRevision");
    let engine = obj_str(&body, "engine").filter(|value| !value.trim().is_empty());
    let raw_text = obj_str(&body, "rawText").filter(|value| !value.trim().is_empty());
    let (Some(drawing_revision), Some(engine), Some(raw_text)) =
        (drawing_revision, engine, raw_text)
    else {
        return DeviceError::bad_request(
            "invalid_request",
            "drawingRevision, engine, and rawText are required; drawingRevision may be 0 when the note has no ink.",
        )
        .into_response();
    };
    let engine_version = obj_str(&body, "engineVersion");
    let languages = body.get("languages").cloned();
    let user_corrected_text = obj_str(&body, "userCorrectedText");
    let store = match note_store_or_503(&service) {
        Ok(store) => store,
        Err(error) => return error.into_response(),
    };
    match store.create_recognition(
        token.device_id(),
        &note_id,
        drawing_revision,
        &engine,
        engine_version.as_deref(),
        languages.as_ref(),
        &raw_text,
        user_corrected_text.as_deref(),
    ) {
        Ok(RecognitionOutcome::Ok(view)) => (
            StatusCode::CREATED,
            axum::Json(serde_json::json!({ "data": view })),
        )
            .into_response(),
        Ok(RecognitionOutcome::NoteNotFound) => note_not_found().into_response(),
        Err(error) => DeviceError::db_unavailable(format!("cannot store the recognition: {error}"))
            .into_response(),
    }
}

/// `POST /v1/notes/{id}/runs` - start an enrichment run (stub execution).
pub async fn create_note_run(
    State(service): State<DeviceService>,
    headers: HeaderMap,
    Path(note_id): Path<String>,
    body: Body,
) -> Response {
    let token = match authenticate(&service, &headers) {
        Ok(token) => token,
        Err(error) => return error.into_response(),
    };
    if let Err(error) = require_scope(&token, Scope::Chat) {
        return error.into_response();
    }
    let body = match parse_json_object(body).await {
        Ok(body) => body,
        Err(error) => return error.into_response(),
    };
    let client_run_id = obj_str(&body, "clientRunId").filter(|value| !value.trim().is_empty());
    let Some(client_run_id) = client_run_id else {
        return DeviceError::bad_request("invalid_request", "clientRunId is required.")
            .into_response();
    };
    let source_drawing_revision = obj_i64(&body, "sourceDrawingRevision");
    let source_text_revision = obj_i64(&body, "sourceTextRevision");
    let requested_directives = body
        .get("directives")
        .cloned()
        .unwrap_or_else(|| serde_json::Value::Array(Vec::new()));
    let store = match note_store_or_503(&service) {
        Ok(store) => store,
        Err(error) => return error.into_response(),
    };
    match store.create_run(
        token.device_id(),
        &note_id,
        &client_run_id,
        source_drawing_revision,
        source_text_revision,
        requested_directives,
    ) {
        Ok(RunCreateOutcome::Created(view)) => (
            StatusCode::CREATED,
            axum::Json(serde_json::json!({ "data": view })),
        )
            .into_response(),
        Ok(RunCreateOutcome::Existing(view)) => {
            axum::Json(serde_json::json!({ "data": view })).into_response()
        }
        Ok(RunCreateOutcome::NoteNotFound) => note_not_found().into_response(),
        Err(error) => {
            DeviceError::db_unavailable(format!("cannot start the run: {error}")).into_response()
        }
    }
}

/// `GET /v1/note-runs/{run_id}` - one run.
pub async fn get_note_run(
    State(service): State<DeviceService>,
    headers: HeaderMap,
    Path(run_id): Path<String>,
) -> Response {
    let token = match authenticate(&service, &headers) {
        Ok(token) => token,
        Err(error) => return error.into_response(),
    };
    if let Err(error) = require_scope(&token, Scope::Chat) {
        return error.into_response();
    }
    let store = match note_store_or_503(&service) {
        Ok(store) => store,
        Err(error) => return error.into_response(),
    };
    match store.get_run(token.device_id(), &run_id) {
        Ok(Some(run)) => axum::Json(serde_json::json!({ "data": run })).into_response(),
        Ok(None) => run_not_found().into_response(),
        Err(error) => {
            DeviceError::db_unavailable(format!("cannot read the run: {error}")).into_response()
        }
    }
}

/// The query `GET /v1/note-runs/{run_id}/events` accepts: `after` (cursor) and
/// `limit` (bounded to 500). Both are strings so a malformed value is ignored,
/// the way the legacy route swallowed a bad `int(...)`.
#[derive(serde::Deserialize)]
pub struct NoteRunEventsQuery {
    after: Option<String>,
    limit: Option<String>,
}

/// `GET /v1/note-runs/{run_id}/events` - cursor-paginated event log.
pub async fn note_run_events(
    State(service): State<DeviceService>,
    headers: HeaderMap,
    Path(run_id): Path<String>,
    Query(query): Query<NoteRunEventsQuery>,
) -> Response {
    let token = match authenticate(&service, &headers) {
        Ok(token) => token,
        Err(error) => return error.into_response(),
    };
    if let Err(error) = require_scope(&token, Scope::Chat) {
        return error.into_response();
    }
    // Last-Event-ID header takes precedence, then ?after=.
    let cursor = headers
        .get(LAST_EVENT_ID_HEADER)
        .and_then(|value| value.to_str().ok())
        .and_then(|text| text.parse::<i64>().ok())
        .or_else(|| {
            query
                .after
                .as_deref()
                .and_then(|text| text.parse::<i64>().ok())
        });
    let limit = query
        .limit
        .as_deref()
        .and_then(|text| text.parse::<i64>().ok())
        .unwrap_or(100)
        .clamp(1, 500);
    let store = match note_store_or_503(&service) {
        Ok(store) => store,
        Err(error) => return error.into_response(),
    };
    match store.run_events(token.device_id(), &run_id, cursor, limit) {
        Ok(Some(events)) => {
            let count = events.len();
            axum::Json(serde_json::json!({
                "data": events,
                "meta": { "count": count, "runId": run_id }
            }))
            .into_response()
        }
        Ok(None) => run_not_found().into_response(),
        Err(error) => DeviceError::db_unavailable(format!("cannot read the run events: {error}"))
            .into_response(),
    }
}

/// `POST /v1/note-runs/{run_id}/cancel` - cancel a run (idempotent).
pub async fn cancel_note_run(
    State(service): State<DeviceService>,
    headers: HeaderMap,
    Path(run_id): Path<String>,
) -> Response {
    let token = match authenticate(&service, &headers) {
        Ok(token) => token,
        Err(error) => return error.into_response(),
    };
    if let Err(error) = require_scope(&token, Scope::Chat) {
        return error.into_response();
    }
    let store = match note_store_or_503(&service) {
        Ok(store) => store,
        Err(error) => return error.into_response(),
    };
    match store.cancel_run(token.device_id(), &run_id) {
        Ok(Some(run)) => axum::Json(serde_json::json!({ "data": run })).into_response(),
        Ok(None) => run_not_found().into_response(),
        Err(error) => {
            DeviceError::db_unavailable(format!("cannot cancel the run: {error}")).into_response()
        }
    }
}

/// A 404 for a note the device does not own (or that does not exist).
fn note_not_found() -> DeviceError {
    DeviceError::new(
        StatusCode::NOT_FOUND,
        "note_not_found",
        "no note with that id belongs to this device",
    )
}

/// A 404 for a run the device does not own (or that does not exist).
fn run_not_found() -> DeviceError {
    DeviceError::new(
        StatusCode::NOT_FOUND,
        "run_not_found",
        "no run with that id belongs to this device",
    )
}

// ---------------------------------------------------------------------------
// Push
// ---------------------------------------------------------------------------

/// `POST /v1/push/register` - upsert a device's push token.
pub async fn register_push(
    State(service): State<DeviceService>,
    headers: HeaderMap,
    body: Body,
) -> Response {
    let token = match authenticate(&service, &headers) {
        Ok(token) => token,
        Err(error) => return error.into_response(),
    };
    if let Err(error) = require_scope(&token, Scope::Chat) {
        return error.into_response();
    }
    let request = match parse_json::<PushRegisterRequest>(body).await {
        Ok(request) => request,
        Err(error) => return error.into_response(),
    };
    // The token is authoritative; a body that names another device is refused.
    if let Some(device_id) = request.device_id.as_deref()
        && device_id != token.device_id()
    {
        return DeviceError::new(
            StatusCode::FORBIDDEN,
            "scope_denied",
            "Cannot register push token for another device.",
        )
        .into_response();
    }
    if request.push_environment.trim().is_empty() || request.bundle_id.trim().is_empty() {
        return DeviceError::bad_request(
            "invalid_request",
            "pushEnvironment and bundleId are required.",
        )
        .into_response();
    }
    if request.transport == "direct" && request.apns_token.is_none() {
        return DeviceError::bad_request(
            "invalid_request",
            "Direct push registration requires apnsToken.",
        )
        .into_response();
    }
    if request.transport == "relay"
        && [
            request.relay_handle.as_ref(),
            request.send_grant.as_ref(),
            request.relay_id.as_ref(),
            request.relay_public_key.as_ref(),
        ]
        .iter()
        .any(Option::is_none)
    {
        return DeviceError::bad_request(
            "invalid_request",
            "Relay push registration requires relayHandle, sendGrant, relayId, and relayPublicKey.",
        )
        .into_response();
    }
    let store = match push_store(&service) {
        Ok(store) => store,
        Err(error) => return error.into_response(),
    };
    match store.upsert(
        token.device_id(),
        &request.transport,
        request.apns_token.as_deref(),
        &request.push_environment,
        &request.bundle_id,
        request.relay_handle.as_deref(),
        request.send_grant.as_deref(),
        request.relay_id.as_deref(),
        request.relay_public_key.as_deref(),
        request.token_debug_suffix.as_deref(),
    ) {
        Ok(updated_at) => axum::Json(success(serde_json::json!({
            "registered": true,
            "updatedAt": updated_at,
        })))
        .into_response(),
        Err(error) => {
            DeviceError::db_unavailable(format!("cannot register push: {error}")).into_response()
        }
    }
}

/// `POST /v1/push/deactivate` - deactivate a device's push registrations.
pub async fn deactivate_push(State(service): State<DeviceService>, headers: HeaderMap) -> Response {
    let token = match authenticate(&service, &headers) {
        Ok(token) => token,
        Err(error) => return error.into_response(),
    };
    if let Err(error) = require_scope(&token, Scope::Chat) {
        return error.into_response();
    }
    let store = match push_store(&service) {
        Ok(store) => store,
        Err(error) => return error.into_response(),
    };
    match store.deactivate(token.device_id()) {
        Ok(count) => axum::Json(success(serde_json::json!({
            "deactivated": true,
            "count": count,
        })))
        .into_response(),
        Err(error) => {
            DeviceError::db_unavailable(format!("cannot deactivate push: {error}")).into_response()
        }
    }
}

/// The body `POST /v1/push/send` accepts. The legacy relay's shape plus the two
/// addressing fields this daemon needs, because Eris has no `user_id` to fan out
/// from: a token belongs to a device.
#[derive(Debug, Default, Deserialize)]
struct PushSendRequest {
    /// Deliver to one device. Omitted with `all`, it is the caller's own device.
    #[serde(rename = "deviceId", default)]
    device_id: Option<String>,
    /// Deliver to every active registration. Requires `admin`, which this route
    /// already demands, so one compromised phone cannot spam every other phone.
    #[serde(default)]
    all: bool,
    /// `silent` (default) or `alert`.
    #[serde(rename = "type", default)]
    kind: Option<String>,
    #[serde(default)]
    title: Option<String>,
    #[serde(default)]
    body: Option<String>,
    #[serde(default)]
    category: Option<String>,
    #[serde(rename = "userInfo", default)]
    user_info: Option<serde_json::Value>,
}

/// One delivered-or-not answer, so a caller sees which device failed and why.
fn push_report(
    device_id: &str,
    token_suffix: &str,
    outcome: &crate::apns::Outcome,
) -> serde_json::Value {
    let (state, reason) = match outcome {
        crate::apns::Outcome::Sent => ("sent", None),
        crate::apns::Outcome::TokenInvalid => ("token_invalid", None),
        crate::apns::Outcome::Rejected { status, reason } => {
            ("rejected", Some(format!("{status} {reason}")))
        }
        crate::apns::Outcome::Transient { detail } => ("transient", Some(detail.clone())),
    };
    let mut value = serde_json::json!({
        "deviceId": device_id,
        "tokenSuffix": token_suffix,
        "state": state,
    });
    if let Some(reason) = reason
        && let Some(object) = value.as_object_mut()
    {
        object.insert("reason".to_owned(), serde_json::json!(reason));
    }
    value
}

/// The last four characters of a token. A log or a response names the token
/// without carrying it: eight characters of a push token is enough to address a
/// phone, and a report is not a place to keep one.
fn token_suffix(token: &str) -> String {
    let trimmed = token.trim();
    let start = trimmed.len().saturating_sub(4);
    trimmed[start..].to_owned()
}

/// `POST /v1/push/send` - deliver a push through APNs.
///
/// `admin` scope, because a push can wake every phone the operator owns. A host
/// with no APNs key answers `503 apns_not_configured` exactly as it did before,
/// which is honest: nothing was sent. A host with a key but a token APNs has
/// retired answers `sent: 0` and a per-device report saying
/// `token_invalid`, and the registration is deactivated so the next send does
/// not repeat the round trip.
pub async fn send_push(
    State(service): State<DeviceService>,
    headers: HeaderMap,
    body: Body,
) -> Response {
    let token = match authenticate(&service, &headers) {
        Ok(token) => token,
        Err(error) => return error.into_response(),
    };
    if let Err(error) = require_admin(&token) {
        return error.into_response();
    }
    let Some(sender) = service.apns().cloned() else {
        if let Some(fault) = service.apns_fault() {
            // Somebody configured APNs and got a variable wrong. Saying "not
            // configured" here would send them looking for a setting they
            // already set, which is exactly how this stayed broken for a week.
            return DeviceError::new(
                StatusCode::SERVICE_UNAVAILABLE,
                "apns_misconfigured",
                format!("APNs is configured but unusable: {fault}"),
            )
            .into_response();
        }
        tracing::info!(
            device_id = token.device_id(),
            "push send requested but APNs is not configured"
        );
        return DeviceError::new(
            StatusCode::SERVICE_UNAVAILABLE,
            "apns_not_configured",
            "APNs not configured. Set APNS_KEY_PATH, APNS_KEY_ID, APNS_TEAM_ID.",
        )
        .into_response();
    };
    let request: PushSendRequest = match parse_json(body).await {
        Ok(request) => request,
        Err(error) => return error.into_response(),
    };
    let store = match push_store(&service) {
        Ok(store) => store,
        Err(error) => return error.into_response(),
    };

    let alert = request.kind.as_deref().unwrap_or("silent") == "alert";
    if alert && request.title.as_deref().unwrap_or("").trim().is_empty() {
        return DeviceError::bad_request(
            "invalid_request",
            "an alert push needs a title; a silent one does not.",
        )
        .into_response();
    }

    // Which registrations to reach: every active one, or one device's. A
    // request that names neither reaches the caller's own device, which is what
    // makes the route usable from a phone without handing it a device id.
    let targets: Vec<crate::push::PushTarget> = if request.all {
        match store.all_active() {
            // `all` is every paired device, not every token this host was ever
            // handed. `push.db` outlives the `devices` rows it points at, so a
            // deleted phone leaves an active registration behind. Filtering here
            // keeps a broadcast's per-device report honest: a row whose device
            // is gone would otherwise be counted as a delivery.
            Ok(rows) => {
                // `None` when the device list cannot be read: a broadcast that
                // reached nobody because a lookup failed would be a worse lie
                // than one that reached every registration, and the failure is
                // logged rather than swallowed.
                let live: Option<Vec<String>> = match crate::web::store::devices_list(
                    service.engine().db(),
                ) {
                    Ok(rows) => Some(
                        rows.into_iter()
                            .filter(|device| device.paired && device.revoked_at.is_none())
                            .map(|device| device.id)
                            .collect(),
                    ),
                    Err(error) => {
                        tracing::warn!(
                            %error,
                            "cannot read the device list; broadcasting without a paired-device filter"
                        );
                        None
                    }
                };
                rows.into_iter()
                    .filter(|row| match &live {
                        Some(live) => live.iter().any(|device| device == &row.0),
                        None => true,
                    })
                    .collect()
            }
            Err(error) => {
                return DeviceError::db_unavailable(format!(
                    "cannot read the push registrations: {error}"
                ))
                .into_response();
            }
        }
    } else {
        let device = request.device_id.as_deref().unwrap_or(token.device_id());
        match store.active_registrations(device) {
            Ok(rows) => rows
                .into_iter()
                .map(|(apns_token, environment, bundle)| {
                    (device.to_owned(), apns_token, environment, bundle)
                })
                .collect(),
            Err(error) => {
                return DeviceError::db_unavailable(format!(
                    "cannot read the push registrations: {error}"
                ))
                .into_response();
            }
        }
    };

    if targets.is_empty() {
        return DeviceError::new(
            StatusCode::CONFLICT,
            "no_registration",
            "this device has no active push registration, so there is nothing to send to",
        )
        .into_response();
    }

    let mut reports = Vec::with_capacity(targets.len());
    for (device_id, apns_token, environment, bundle) in targets {
        let Some(apns_token) = apns_token.filter(|value| !value.trim().is_empty()) else {
            // A `relay` transport registration has no token this host can use.
            // Reported rather than skipped silently.
            reports.push(serde_json::json!({
                "deviceId": device_id,
                "tokenSuffix": serde_json::Value::Null,
                "state": "no_token",
                "reason": "the registration carries no APNs token",
            }));
            continue;
        };
        let outcome = if alert {
            sender
                .send_alert(
                    &apns_token,
                    bundle.as_deref(),
                    Some(environment.as_str()),
                    request.title.as_deref().unwrap_or_default(),
                    request.body.as_deref().unwrap_or_default(),
                    request.category.as_deref(),
                    request.user_info.as_ref(),
                )
                .await
        } else {
            sender
                .send_silent(&apns_token, bundle.as_deref(), Some(environment.as_str()))
                .await
        };

        // A token that Apple does not recognise on the recorded host may still
        // be a good token on the other one: which host a token belongs to is a
        // property of the entitlement it was minted under, and an app can report
        // the wrong environment. This one does exactly that: its entitlements
        // say `production`, it is a development build, and it guesses from an
        // App Store receipt that is absent on a device-installed build. One
        // retry against the other host turns that into a delivered push instead
        // of a registration retired in error.
        let recorded_host = sender.host_for(Some(environment.as_str()));
        let (outcome, delivered_host) = if outcome.retires_token() {
            let other = sender.other_host(recorded_host);
            tracing::info!(
                device_id = %device_id,
                recorded = %environment,
                retrying_against = %other,
                "the recorded APNs host did not recognise this token; trying the other one"
            );
            let retried = if alert {
                sender
                    .send_alert_to(
                        other,
                        &apns_token,
                        bundle.as_deref(),
                        request.title.as_deref().unwrap_or_default(),
                        request.body.as_deref().unwrap_or_default(),
                        request.category.as_deref(),
                        request.user_info.as_ref(),
                    )
                    .await
            } else {
                sender
                    .send_silent_to(other, &apns_token, bundle.as_deref())
                    .await
            };
            (retried, other)
        } else {
            (outcome, recorded_host)
        };

        // Write the proved host down so every later send goes straight there. A
        // token is valid against one host only, and paying for a rejected
        // request each time is the kind of quiet waste that hides for a week.
        if outcome == crate::apns::Outcome::Sent {
            let proved = if delivered_host == crate::apns::PRODUCTION_HOST {
                "production"
            } else {
                "development"
            };
            if proved != environment {
                let _ = store.set_environment(&device_id, &apns_token, proved);
                tracing::info!(
                    device_id = %device_id,
                    environment = %proved,
                    "corrected the recorded APNs environment from a delivered retry"
                );
            }
        }

        if outcome.retires_token() {
            // The token is dead. Retire the row so the count of live
            // registrations means something and the next send is cheaper.
            let _ = store.deactivate_token(&device_id, &apns_token);
            tracing::info!(
                device_id = %device_id,
                "APNs retired a push token; the registration is now inactive"
            );
        }
        reports.push(push_report(
            &device_id,
            &token_suffix(&apns_token),
            &outcome,
        ));
    }

    let sent = reports
        .iter()
        .filter(|report| report["state"] == "sent")
        .count();
    let detail = format!(
        "type={}; targets={}; sent={}",
        if alert { "alert" } else { "silent" },
        reports.len(),
        sent
    );
    if let Err(error) = service
        .engine()
        .auth()
        .audit(token.device_id(), "push.sent", Some(&detail))
    {
        tracing::warn!(%error, "could not audit the push send");
    }

    axum::Json(success(serde_json::json!({
        "sent": sent,
        "attempted": reports.len(),
        "results": reports,
    })))
    .into_response()
}

// ---------------------------------------------------------------------------
// Talk: readiness, sessions and turns
// ---------------------------------------------------------------------------

/// One talk session, as the store keeps it.
struct TalkSessionRow {
    id: String,
    status: String,
    voice: String,
    started_at: String,
    ended_at: Option<String>,
}

/// One stored turn, plus the barge-in cursor it recorded.
struct TalkTurnRow {
    role: String,
    text: String,
    heard_text: Option<String>,
    barge_in: bool,
}

/// The wire shape one session takes, which is what the phone decodes.
fn talk_session_json(row: &TalkSessionRow, model: Option<&str>) -> serde_json::Value {
    serde_json::json!({
        "id": row.id,
        "status": row.status,
        "model": model,
        "voice": row.voice,
        "startedAt": row.started_at,
        "endedAt": row.ended_at,
        "lastError": serde_json::Value::Null,
    })
}

/// A store failure, in the shape the client already reads.
fn talk_store_error(error: crate::db::DbError) -> DeviceError {
    DeviceError::db_unavailable(format!("the talk store could not be read: {error}"))
}

/// One session by id, or `None` when no row holds it.
fn read_talk_session(db: &crate::db::Db, id: &str) -> Result<Option<TalkSessionRow>, DeviceError> {
    use rusqlite::OptionalExtension;
    db.with_conn(|conn| {
        conn.query_row(
            "SELECT id, status, voice, started_at, ended_at FROM talk_sessions WHERE id = ?1",
            rusqlite::params![id],
            |row| {
                Ok(TalkSessionRow {
                    id: row.get(0)?,
                    status: row.get(1)?,
                    voice: row.get(2)?,
                    started_at: row.get(3)?,
                    ended_at: row.get(4)?,
                })
            },
        )
        .optional()
    })
    .map_err(talk_store_error)
}

/// Every turn of one session, in the order it was spoken.
fn read_talk_turns(db: &crate::db::Db, session_id: &str) -> Result<Vec<TalkTurnRow>, DeviceError> {
    db.with_conn(|conn| {
        let mut statement = conn.prepare(
            "SELECT role, text, heard_text, barge_in FROM talk_turns \
             WHERE session_id = ?1 ORDER BY created_at, rowid",
        )?;
        let rows = statement.query_map(rusqlite::params![session_id], |row| {
            Ok(TalkTurnRow {
                role: row.get(0)?,
                text: row.get(1)?,
                heard_text: row.get(2)?,
                barge_in: row.get::<_, i64>(3)? != 0,
            })
        })?;
        rows.collect()
    })
    .map_err(talk_store_error)
}

/// `GET /v1/talk/readiness` - the voice lane's state, in the field set the phone
/// decodes.
///
/// `ready` is a conjunction and the refusal names which half failed, because an
/// operator who reads `tts_disabled` and an operator who reads
/// `engine_unreachable` have two different things to fix.
pub async fn talk_readiness(State(service): State<DeviceService>, headers: HeaderMap) -> Response {
    let token = match authenticate(&service, &headers) {
        Ok(token) => token,
        Err(error) => return error.into_response(),
    };
    if let Err(error) = require_scope(&token, Scope::Chat) {
        return error.into_response();
    }
    let engine = service.engine();
    let db = engine.db();
    let configured = crate::speech::enabled(db);
    let speech_config = crate::web::chat::turn_config(engine).ok().flatten();
    let reachable = configured && crate::speech::engine_healthy(db, speech_config.as_ref()).await;
    let blocked = if !configured {
        Some("tts_disabled")
    } else if !reachable {
        Some("engine_unreachable")
    } else {
        None
    };
    let preferred = engine.primary_provider_catalog().unwrap_or_default();
    let selected = engine.model().ok().flatten();
    axum::Json(success(serde_json::json!({
        "ready": reachable,
        "hostOnline": true,
        "configured": configured,
        "blockedReason": blocked,
        "preferredModels": preferred,
        "selectedModel": selected,
        "voice": crate::speech::voice(db),
        "voiceContextUpdatedAt": serde_json::Value::Null,
        // Which surface asked. A watch draws different words from the same
        // numbers, and the name it paired under is the only durable fact that
        // says which one this is.
        "transport": match service.engine().auth().device(token.device_id()) {
            Ok(Some(device)) if device.name.starts_with(crate::device::WATCH_DEVICE_PREFIX) => "watch",
            _ => "phone",
        },
    })))
    .into_response()
}

/// `POST /v1/talk/session` - open one spoken conversation.
pub async fn create_talk_session(
    State(service): State<DeviceService>,
    headers: HeaderMap,
) -> Response {
    let token = match authenticate(&service, &headers) {
        Ok(token) => token,
        Err(error) => return error.into_response(),
    };
    if let Err(error) = require_scope(&token, Scope::Chat) {
        return error.into_response();
    }
    let engine = service.engine();
    let db = engine.db();
    let id = uuid::Uuid::now_v7().to_string();
    let voice = crate::speech::voice(db);
    let inserted = db.with_conn(|conn| {
        conn.execute(
            "INSERT INTO talk_sessions (id, device_id, status, voice) VALUES (?1, ?2, 'open', ?3)",
            rusqlite::params![id, token.device_id(), voice],
        )
    });
    if let Err(error) = inserted {
        return talk_store_error(error).into_response();
    }
    let Some(row) = (match read_talk_session(db, &id) {
        Ok(row) => row,
        Err(error) => return error.into_response(),
    }) else {
        return DeviceError::db_unavailable("the talk session was written and not read back")
            .into_response();
    };
    if let Err(error) = service.engine().auth().audit(
        token.device_id(),
        "talk.session_opened",
        Some(&format!("session={id}")),
    ) {
        tracing::warn!(%error, "could not audit the talk session open");
    }
    let model = engine.model().ok().flatten();
    let body = success(serde_json::json!({
        "voiceSession": talk_session_json(&row, model.as_deref()),
        "bootstrap": {
            // The daemon runs no realtime transport, so this is a per-session
            // opaque handle rather than a provider credential: it exists because
            // the client's shape requires the field, and it names nothing.
            "clientSecret": uuid::Uuid::now_v7().to_string(),
            "expiresAt": serde_json::Value::Null,
            "session": { "id": row.id },
            "model": model,
            "voice": row.voice,
        },
    }));
    (StatusCode::CREATED, axum::Json(body)).into_response()
}

/// `POST /v1/talk/session/{id}/end` - close one conversation.
///
/// Ending an ended session is not an error: a client that retried a lost reply
/// gets the row it already has.
pub async fn end_talk_session(
    State(service): State<DeviceService>,
    headers: HeaderMap,
    Path(session_id): Path<String>,
) -> Response {
    let token = match authenticate(&service, &headers) {
        Ok(token) => token,
        Err(error) => return error.into_response(),
    };
    if let Err(error) = require_scope(&token, Scope::Chat) {
        return error.into_response();
    }
    let engine = service.engine();
    let db = engine.db();
    let ended = db.with_conn(|conn| {
        conn.execute(
            "UPDATE talk_sessions \
             SET status = 'ended', ended_at = strftime('%Y-%m-%dT%H:%M:%fZ', 'now') \
             WHERE id = ?1 AND status = 'open'",
            rusqlite::params![session_id],
        )
    });
    if let Err(error) = ended {
        return talk_store_error(error).into_response();
    }
    let Some(row) = (match read_talk_session(db, &session_id) {
        Ok(row) => row,
        Err(error) => return error.into_response(),
    }) else {
        return DeviceError::new(
            StatusCode::NOT_FOUND,
            "talk_session_not_found",
            "no talk session has that id",
        )
        .into_response();
    };
    let model = engine.model().ok().flatten();
    axum::Json(success(serde_json::json!({
        "voiceSession": talk_session_json(&row, model.as_deref()),
    })))
    .into_response()
}

/// `POST /v1/talk/session/{id}/turns` - record one turn.
///
/// `clientTurnId` is the idempotency key: a retried turn is the same row, not a
/// second one, so a dropped reply cannot double the transcript.
pub async fn create_talk_turn(
    State(service): State<DeviceService>,
    headers: HeaderMap,
    Path(session_id): Path<String>,
    body: Body,
) -> Response {
    let token = match authenticate(&service, &headers) {
        Ok(token) => token,
        Err(error) => return error.into_response(),
    };
    if let Err(error) = require_scope(&token, Scope::Chat) {
        return error.into_response();
    }
    let fields = match read_fields(&headers, body).await {
        Ok(fields) => fields,
        Err(error) => return error.into_response(),
    };
    let client_turn_id = field(&fields, "clientTurnId").to_owned();
    if client_turn_id.is_empty() {
        return DeviceError::bad_request(
            "talk_turn_missing_id",
            "a turn needs the clientTurnId the client will retry under",
        )
        .into_response();
    }
    let role = field(&fields, "role").to_owned();
    if !matches!(role.as_str(), "user" | "assistant") {
        return DeviceError::bad_request(
            "talk_role_invalid",
            "a turn is either `user` or `assistant`",
        )
        .into_response();
    }
    let source = {
        let value = field(&fields, "source");
        if value.is_empty() {
            "voice".to_owned()
        } else {
            value.to_owned()
        }
    };
    let text = field(&fields, "text").to_owned();
    if text.is_empty() {
        return DeviceError::bad_request("talk_turn_empty", "a turn needs text").into_response();
    }

    let db = service.engine().db();
    let Some(session) = (match read_talk_session(db, &session_id) {
        Ok(row) => row,
        Err(error) => return error.into_response(),
    }) else {
        return DeviceError::new(
            StatusCode::NOT_FOUND,
            "talk_session_not_found",
            "no talk session has that id",
        )
        .into_response();
    };
    if session.status != "open" {
        return DeviceError::new(
            StatusCode::CONFLICT,
            "talk_session_ended",
            "the session is closed, so it takes no new turns",
        )
        .into_response();
    }

    let inserted = db.with_conn(|conn| {
        conn.execute(
            "INSERT INTO talk_turns (id, session_id, client_turn_id, role, source, text) \
             VALUES (?1, ?2, ?3, ?4, ?5, ?6) \
             ON CONFLICT (session_id, client_turn_id) DO NOTHING",
            rusqlite::params![
                uuid::Uuid::now_v7().to_string(),
                session_id,
                client_turn_id,
                role,
                source,
                text
            ],
        )
    });
    if let Err(error) = inserted {
        return talk_store_error(error).into_response();
    }
    let turn_id = db
        .with_conn(|conn| {
            conn.query_row(
                "SELECT id FROM talk_turns WHERE session_id = ?1 AND client_turn_id = ?2",
                rusqlite::params![session_id, client_turn_id],
                |row| row.get::<_, String>(0),
            )
        })
        .map_err(talk_store_error);
    let turn_id = match turn_id {
        Ok(turn_id) => turn_id,
        Err(error) => return error.into_response(),
    };
    if let Err(error) = service.engine().auth().audit(
        token.device_id(),
        "talk.turn_recorded",
        Some(&format!("session={session_id} role={role}")),
    ) {
        tracing::warn!(%error, "could not audit the talk turn");
    }
    (
        StatusCode::CREATED,
        axum::Json(success(serde_json::json!({ "turn": { "id": turn_id } }))),
    )
        .into_response()
}

/// `POST /v1/talk/session/{id}/inject` - hand the model what was heard.
///
/// The split is the barge-in cursor: an interrupted answer contributes the text
/// the client recorded as heard, and the rest as unheard. An answer that was not
/// interrupted is fully heard.
pub async fn inject_talk_transcript(
    State(service): State<DeviceService>,
    headers: HeaderMap,
    Path(session_id): Path<String>,
) -> Response {
    let token = match authenticate(&service, &headers) {
        Ok(token) => token,
        Err(error) => return error.into_response(),
    };
    if let Err(error) = require_scope(&token, Scope::Chat) {
        return error.into_response();
    }
    let db = service.engine().db();
    let Some(_session) = (match read_talk_session(db, &session_id) {
        Ok(row) => row,
        Err(error) => return error.into_response(),
    }) else {
        return DeviceError::new(
            StatusCode::NOT_FOUND,
            "talk_session_not_found",
            "no talk session has that id",
        )
        .into_response();
    };
    let turns = match read_talk_turns(db, &session_id) {
        Ok(turns) => turns,
        Err(error) => return error.into_response(),
    };

    let mut heard = String::new();
    let mut unheard = String::new();
    if let Some(last) = turns.iter().rev().find(|turn| turn.role == "assistant") {
        if last.barge_in {
            heard = last.heard_text.clone().unwrap_or_else(|| last.text.clone());
            if let Some(rest) = last.text.strip_prefix(heard.as_str()) {
                unheard = rest.trim().to_owned();
            }
        } else {
            heard = last.text.clone();
        }
    }
    let transcript: Vec<serde_json::Value> = turns
        .iter()
        .map(|turn| serde_json::json!({"role": turn.role, "text": turn.text}))
        .collect();
    axum::Json(success(serde_json::json!({
        "heard": heard,
        "unheard": unheard,
        "turns": transcript,
    })))
    .into_response()
}

/// The `provider/model` a turn asked for, checked against that provider's own
/// probe. A caller that names a model it cannot have is refused by name rather
/// than silently run on the default.
fn resolve_turn_model(engine: &SetupEngine, requested: &str) -> Result<String, DeviceError> {
    let registry = chat::provider_registry(engine).map_err(|error| {
        DeviceError::db_unavailable(format!("cannot read the providers: {error}"))
    })?;
    let primary = engine
        .setting(crate::providers::SETTING_PRIMARY)
        .map_err(|error| {
            DeviceError::db_unavailable(format!("cannot read the primary provider: {error}"))
        })?
        .unwrap_or_default();
    let choice = chat::split_model_value(requested, &registry, &primary);
    let known = engine
        .provider_catalog(&choice.provider_id)
        .map_err(|error| {
            DeviceError::db_unavailable(format!("cannot read that provider's catalogue: {error}"))
        })?;
    if !known.is_empty() && !known.iter().any(|model| model == &choice.model) {
        return Err(DeviceError::bad_request(
            "model_not_in_probe",
            format!(
                "`{}` is not in the list {} returned, so no turn would answer",
                choice.model, choice.provider_id
            ),
        ));
    }
    Ok(format!("{}/{}", choice.provider_id, choice.model))
}

/// Everything a turn needs after the client has been authenticated, in one place
/// so the route and the RPC shim create turns the same way.
///
/// The `202` is returned before the provider is called: the worker owns the turn
/// from that point, and a client that waits for a reply here is waiting for the
/// wrong thing.
pub(crate) async fn create_turn_with(
    service: &DeviceService,
    token: &crate::auth::VerifiedToken,
    fields: &std::collections::BTreeMap<String, String>,
    idempotency_key: Option<&str>,
    source: &str,
) -> Response {
    let text: String = field(fields, "text").to_owned();
    // Files this turn carries. Ids only: the bytes were uploaded first and are
    // already rows, so a turn never carries a body that can fail halfway.
    let attachment_ids = match attachments::parse_ids(field(fields, attachments::ATTACHMENTS_FIELD))
    {
        Ok(ids) => ids,
        Err(message) => {
            return DeviceError::bad_request("attachments_invalid", message).into_response();
        }
    };
    // A turn that carries files does not need words. The operator who drops a
    // screenshot and presses send has said everything with the picture, and
    // refusing it with text_required taught the app nothing: it answered 400 and
    // nothing reached the host at all.
    if text.is_empty() && attachment_ids.is_empty() {
        return DeviceError::bad_request("text_required", "the turn text must not be empty")
            .into_response();
    }

    // A conversation is optional. Naming one makes this turn a transcript row
    // pair, so a client can read history after the stream closes; leaving it out
    // keeps the turn a session of its own, exactly as before. An id the daemon
    // does not hold is refused here, before anything is written, so a refused
    // turn leaves no half a conversation behind.
    let conversation = {
        let requested = field(fields, "conversation").to_owned();
        if requested.is_empty() {
            None
        } else {
            match chat::conversation(service.engine().db(), &requested) {
                Ok(Some(row)) => Some(row.id),
                Ok(None) => return DeviceError::conversation_not_found().into_response(),
                Err(error) => {
                    return DeviceError::db_unavailable(format!(
                        "cannot read the conversation: {error}"
                    ))
                    .into_response();
                }
            }
        }
    };

    // A turn with no conversation is streamed but never stored, so the answer
    // exists only until the socket closes. That is what a phone with a broken bind
    // does by accident, and the difference is invisible from the phone - it reads
    // as a reply that appeared and then vanished. A device turn therefore always
    // lands on a transcript: when the caller names none, this creates one rather
    // than answering into nowhere.
    let conversation = match conversation {
        Some(conversation) => Some(conversation),
        None => match chat::create_conversation(service.engine().db()) {
            Ok(created) => {
                tracing::info!(
                    device = %token.device_id(),
                    conversation = %created,
                    "turn had no conversation: one was created so the answer is stored"
                );
                Some(created)
            }
            Err(error) => {
                return DeviceError::db_unavailable(format!(
                    "cannot open a conversation for the turn: {error}"
                ))
                .into_response();
            }
        },
    };

    if conversation.is_none() && !attachment_ids.is_empty() {
        return DeviceError::bad_request(
            "conversation_required",
            "a turn that carries files has to name the conversation they belong to",
        )
        .into_response();
    }

    let store = service.hub().store();
    if let Some(key) = idempotency_key {
        match store.find_idempotent(token.device_id(), key) {
            Ok(Some(job_id)) => {
                let job = store.job(&job_id).ok().flatten();
                let session_id = job
                    .as_ref()
                    .and_then(|job| job.session_id.clone())
                    .unwrap_or_default();
                let state = job
                    .map(|job| job.status)
                    .unwrap_or_else(|| "queued".to_owned());
                return (
                    StatusCode::ACCEPTED,
                    axum::Json(serde_json::json!({
                        "ok": true,
                        "job_id": job_id,
                        "session_id": session_id,
                        "state": state,
                        "conversation_id": conversation,
                    })),
                )
                    .into_response();
            }
            Ok(None) => {}
            Err(error) => {
                return DeviceError::db_unavailable(format!("cannot read job state: {error}"))
                    .into_response();
            }
        }
    }

    // A message that begins with a slash is a command, not a prompt. It is
    // dispatched here, before a session or a job exists and before the provider
    // settings are even read: a command has no turn to spend a token on, so the
    // guarantee is structural rather than a rule somebody has to remember. This
    // is the same parser and the same answer copy the browser's send handler
    // uses.
    let mut goal_prompt: Option<String> = None;
    if let Some(command) = crate::commands::parse(&text) {
        // Setting a goal starts the work. A goal that waits for the operator to
        // type again is a note with extra steps: `/goal <objective>` stores the
        // objective and then runs the turn that begins it, with the objective in
        // the prompt and the larger round budget a long job needs.
        let mut starts_a_turn = false;
        if command.name == "goal" {
            let argument = command.argument.trim().to_owned();
            if !argument.is_empty()
                && argument != "status"
                && argument != "stop"
                && argument != "clear"
            {
                // The goal belongs to the conversation this turn files into, and to no other.
                // `conversation` is always `Some` here: a device turn without one has just had
                // one created for it.
                let stored = match conversation.as_deref() {
                    Some(conversation) => {
                        crate::goal::set(service.engine().db(), conversation, &argument)
                    }
                    None => Ok(false),
                };
                match stored {
                    Ok(true) => {}
                    Ok(false) => {
                        return DeviceError::conversation_not_found().into_response();
                    }
                    Err(error) => {
                        return DeviceError::db_unavailable(format!(
                            "cannot store the goal: {error}"
                        ))
                        .into_response();
                    }
                }
                // The operator's own words stay their row: the transcript keeps
                // `/goal ...` exactly as typed, and only what the model is given
                // changes. Rewriting `text` put machine instructions in the
                // operator's mouth, which read as the app sending messages for them.
                goal_prompt = Some(format!(
                    "Objective: {argument}\n\nStart on it now. Work it through with the \
                     tools available until it is done or you run out of rounds, then say \
                     exactly what is finished and what is left."
                ));
                starts_a_turn = true;
            }
        }
        if !starts_a_turn {
            return run_command(
                service,
                token.device_id(),
                conversation.as_deref(),
                &text,
                &command,
                idempotency_key,
            );
        }
    }

    // The writing half of a named conversation: the question and the answer row
    // are created before the provider is called, so a client that reads history
    // mid-answer sees the question and a row that says it is still streaming,
    // rather than a transcript that appears only after the stream closes. The
    // prompt itself is built by the worker from the same text, so a turn cannot
    // stream one thing and store another.
    // The device's own id for the message it just sent, when it sent one. Bounded
    // and trimmed here rather than trusted: it is a copy of a client's value, and
    // a device that pastes a kilobyte into it should not grow a transcript row by
    // a kilobyte. Anything longer is treated as absent rather than truncated, so
    // the id a client gets back is always the id it sent or nothing at all.
    let client_message_id = {
        let raw = field(fields, "client_message_id");
        if raw.is_empty() || raw.len() > MAX_CLIENT_MESSAGE_ID {
            None
        } else {
            Some(raw.to_owned())
        }
    };

    // The vision role, resolved here and carried by the turn rather than called
    // here: describing a picture is a provider call that takes seconds, and doing
    // it before the `202` is what made a phone time out with the turn unqueued.
    let vision = chat::aux_pinned_config(service.engine(), "vision")
        .ok()
        .flatten();
    // A caller that names a model pins this conversation to it for the turn and
    // every turn after it. The note sync uses this to run enrichment on its own
    // model without moving the daemon default or the chat picker.
    if let (Some(conversation_id), requested) = (&conversation, field(fields, "model")) {
        let requested = requested.trim();
        if !requested.is_empty() {
            let qualified = match resolve_turn_model(service.engine(), requested) {
                Ok(value) => value,
                Err(error) => return error.into_response(),
            };
            // The pin belongs to whichever chat the picker was in. This turn
            // named its model explicitly, so the pin loses.
            let _ = service
                .engine()
                .clear_setting(crate::device::turns::SETTING_PENDING_MODEL);
            if let Err(error) =
                chat::set_conversation_model(service.engine().db(), conversation_id, &qualified)
            {
                return DeviceError::db_unavailable(format!(
                    "cannot store the model for this conversation: {error}"
                ))
                .into_response();
            }
        }
    }

    // A background turn can name its conversation. Without this the note sync
    // would be named from the first line of its instruction block, which is a
    // header, not a title.
    if let Some(conversation_id) = &conversation {
        let requested = field(fields, "title").trim();
        if !requested.is_empty() {
            // A titled turn is a background turn. It must not spend the model
            // pin the phone's picker left for the chat the operator is in.
            let _ = service
                .engine()
                .clear_setting(crate::device::turns::SETTING_PENDING_MODEL);
            let _ = chat::set_title(service.engine().db(), conversation_id, &text, requested);
        }
    }

    let mut attachment_files: Vec<chat::Attachment> = Vec::new();
    let conversation_turn = match &conversation {
        None => None,
        Some(conversation_id) => {
            let db = service.engine().db();
            let question_row = match chat::append_identified(
                db,
                conversation_id,
                chat::Role::User,
                &text,
                chat::State::Complete,
                client_message_id.as_deref(),
            ) {
                Ok(id) => id,
                Err(error) => {
                    return DeviceError::db_unavailable(format!(
                        "cannot write the question into the conversation: {error}"
                    ))
                    .into_response();
                }
            };
            // The files were uploaded against this conversation and are waiting
            // unclaimed. Claiming them for the row just written is what puts them
            // in the transcript and takes them out of the sweeper's reach.
            attachment_files = match attachments::claim_for_turn(
                db,
                conversation_id,
                &question_row,
                &attachment_ids,
            ) {
                Ok(files) => files,
                Err(message) => {
                    return DeviceError::bad_request("attachments_invalid", message)
                        .into_response();
                }
            };
            // The model this conversation is on, and the window that belongs to
            // the provider serving it. Asking the primary for the window is right
            // only while the pin is on the primary: a conversation the composer
            // moved to a second provider would claim the first one's window and
            // the meter in the client would lie about what the turn can hold.
            // Resolved for this conversation, not for the daemon: a chat the
            // operator moved to another provider keeps that model when they come
            // back to it, and a second chat picking one does not move this one.
            let turn_provider = store
                .provider_config_for(Some(conversation_id))
                .ok()
                .flatten();
            let model = turn_provider
                .as_ref()
                .map(|config| config.model.clone())
                .unwrap_or_default();
            let context_window = turn_provider.as_ref().and_then(|config| {
                service
                    .engine()
                    .provider_contexts_for(&config.provider_id)
                    .ok()
                    .and_then(|contexts| contexts.get(&config.model).copied())
            });
            let question_id = match chat::question_id(db, conversation_id) {
                Ok(Some(id)) => id,
                // Reading back is not allowed to fail the turn: the rows are
                // already written, and a question id nobody could read means the
                // job is simply not stamped. A turn that answers is worth more
                // than a turn whose two rows are labelled.
                Ok(None) => String::new(),
                Err(error) => {
                    return DeviceError::db_unavailable(format!(
                        "cannot read the question row back: {error}"
                    ))
                    .into_response();
                }
            };
            let answer_id = match chat::append_answer(db, conversation_id, &model, context_window) {
                Ok(answer_id) => answer_id,
                Err(error) => {
                    return DeviceError::db_unavailable(format!(
                        "cannot open the answer row: {error}"
                    ))
                    .into_response();
                }
            };
            // The first question names the conversation, the model is recorded on
            // it, and the rail bumps it to the top, through the same helpers the
            // browser calls. Recording the model is what lets the picker restore
            // what this conversation is actually on when the operator comes back
            // to it, instead of quietly moving it to the global default.
            let _ = chat::name_from_first_message(db, conversation_id, &text);
            // Recorded provider-qualified, because that is the shape the next turn
            // resolves: a bare id would be re-read against whichever provider the
            // registry happens to offer first, and two providers publishing one
            // model id is exactly the case this chat is allowed to be on.
            let recorded = turn_provider
                .as_ref()
                .map(|config| format!("{}/{}", config.provider_id, config.model))
                .unwrap_or_default();
            let _ = chat::set_conversation_model(db, conversation_id, &recorded);
            let _ = chat::touch_conversation(db, conversation_id);
            // The naming role, when the operator pinned one. A role on the primary
            // is a no-op, so this is `None` on every install that never chose a
            // naming model.
            let title = chat::aux_pinned_config(service.engine(), "title_generation")
                .ok()
                .flatten()
                // The role is "primary" by default, and that used to mean no
                // title call at all: every phone chat kept its truncated first
                // sentence while the browser's got a real name. The turn's own
                // provider is the primary config, so a role left on it now
                // generates a name too.
                .or_else(|| {
                    turn_provider.as_ref().map(|config| chat::TurnConfig {
                        base_url: config.base_url.clone(),
                        key_ref: config.key_ref.clone(),
                        model: config.model.clone(),
                        dialect: config.dialect,
                        reasoning_split: config.reasoning_split,
                        direct: config.direct,
                        project: config.project.clone(),
                        session_header: config.session_header.clone(),
                    })
                });
            Some(ConversationTurn {
                conversation: conversation_id.clone(),
                question_id,
                answer_id,
                question: text.to_owned(),
                title,
                files: attachment_files.clone(),
                vision: vision.clone(),
            })
        }
    };

    let session_id = match store.ensure_session(token.device_id()) {
        Ok(session_id) => session_id,
        Err(error) => {
            return DeviceError::db_unavailable(format!("cannot open a session: {error}"))
                .into_response();
        }
    };
    // What the worker reads. The operator's words and the files by name; the
    // picture itself is described later, by the worker, because the model serving
    // the turn may be one that cannot see and that call takes seconds. The
    // transcript row keeps the words alone - the description is a prompt, not a
    // thing that was said.
    //
    // The fast half of the prompt: the operator's words and the file list. The
    // picture itself is described in the worker, because that call takes seconds
    // and a `202` that waits on it is a `202` the phone gives up on.
    let model_text = goal_prompt.clone().unwrap_or_else(|| text.clone());
    let prompt = attachments::prompt_with_attachments(&model_text, &attachment_files);
    // The job records the transcript it lands on. `create_job` passes `None` for
    // the conversation, which is why every device turn in this database carried a
    // null there even when the phone had named one: the transcript row was written
    // and the job was not told, so nothing could relate a turn to its chat.
    let job_id = match store.create_job_in(
        token.device_id(),
        &session_id,
        idempotency_key,
        &prompt,
        conversation.as_deref(),
        0,
        source,
    ) {
        Ok(job_id) => job_id,
        Err(error) => {
            return DeviceError::db_unavailable(format!("cannot queue the turn: {error}"))
                .into_response();
        }
    };

    // The channel exists before the response does, so a client that subscribes
    // the instant it reads the 202 cannot miss the first frame. The policy is
    // what the dashboard last saved: the same sandbox, gate, tool and display
    // settings the browser's turn reads.
    let sender = service.hub().begin(&job_id);
    // The policy is built from the settings, then told which conversation and
    // turn it is running for: a delegated run started from this turn carries the
    // same link the browser's turn does.
    let mut policy = TurnPolicy::from_engine(service.engine());
    // The budget follows the model THIS turn runs on.
    //
    // It came from the daemon's primary instead, so a chat pinned to a local model
    // with a hundred-thousand token window was budgeted against the cloud
    // primary's million. Nothing in that turn was ever bounded, and it overflowed a
    // window a quarter of the size it believed it had - the turn reported itself at
    // a quarter full and was then refused.
    if let Some(conversation_id) = &conversation
        && let Some(model) =
            crate::web::chat::conversation_model(service.engine().db(), conversation_id)
                .ok()
                .flatten()
    {
        policy.context_budget = crate::web::chat::context_budget_for_turn(
            service.engine(),
            &model,
            service
                .engine()
                .setting(crate::web::chat::SETTING_CONTEXT_SHARE)
                .ok()
                .flatten()
                .as_deref(),
        );
    }
    policy.sandbox = policy
        .sandbox
        .clone()
        .with_turn_context(conversation.clone(), Some(job_id.clone()));
    service
        .hub()
        .spawn(job_id.clone(), sender, policy, conversation_turn);

    (
        StatusCode::ACCEPTED,
        axum::Json(serde_json::json!({
            "ok": true,
            "job_id": job_id,
            "session_id": session_id,
            "state": "queued",
            "conversation_id": conversation,
        })),
    )
        .into_response()
}

/// The transcript a session is in has to be readable.
///
/// The app loads a conversation from `session.history` and the daemon did not
/// serve it, so a turn whose stream dropped left an empty bubble that no
/// refresh could fill - the answer was written and stored and the app had no
/// route to it.
#[test]
fn a_session_can_read_its_own_transcript() {
    let root = tempfile::tempdir().expect("temp dir");
    let paths = crate::config::Paths::for_root(root.path());
    let db = crate::db::Db::open(&paths.db_file).expect("database");
    let engine = crate::onboarding::SetupEngine::new(db.clone(), paths.clone());

    let conversation = "conv-1";
    let session = "session-1";
    crate::web::chat::append(
        &db,
        conversation,
        crate::web::chat::Role::User,
        "look at dispatcharr",
        crate::web::chat::State::Complete,
    )
    .expect("the question");
    crate::web::chat::append(
        &db,
        conversation,
        crate::web::chat::Role::Assistant,
        "The stream was up and the picture was fine.",
        crate::web::chat::State::Complete,
    )
    .expect("the answer");
    db.with_conn(|conn| {
        conn.execute(
            "INSERT INTO devices (id, name, platform, created_at) \
                 VALUES ('device-1', 'iPad', 'ios', ?1)",
            ["2026-01-01T00:00:00Z"],
        )?;
        conn.execute(
            "INSERT INTO sessions (id, device_id, user_agent, created_at, expires_at) \
                 VALUES (?1, 'device-1', 'test', ?2, ?3)",
            rusqlite::params![session, "2026-01-01T00:00:00Z", "2027-01-01T00:00:00Z"],
        )?;
        conn.execute(
            "INSERT INTO chat_conversations (id, title, created_at, updated_at) \
                 VALUES (?1, 'Test', ?2, ?2)",
            rusqlite::params![conversation, "2026-01-01T00:00:00Z"],
        )?;
        conn.execute(
            "INSERT INTO jobs (id, kind, status, created_at, updated_at, session_id, \
                 conversation_id, device_id) \
                 VALUES (?1, 'chat', 'succeeded', ?2, ?2, ?3, ?4, 'device-1')",
            rusqlite::params!["job-1", "2026-01-01T00:00:00Z", session, conversation],
        )?;
        Ok(())
    })
    .expect("the job");

    let history =
        crate::device::handlers::session_history(&engine, session).expect("the transcript");
    let messages = history["messages"].as_array().expect("the rows");
    assert_eq!(messages.len(), 2, "the question and the answer: {history}");
    assert_eq!(messages[0]["role"], "user");
    assert_eq!(messages[0]["content"], "look at dispatcharr");
    assert_eq!(messages[1]["role"], "assistant");
    assert_eq!(
        messages[1]["content"], "The stream was up and the picture was fine.",
        "the finished answer has to be readable"
    );

    // A session with no turns is an empty list, not a failure.
    let empty =
        crate::device::handlers::session_history(&engine, "session-nobody").expect("no turns");
    assert_eq!(empty["messages"].as_array().map(Vec::len), Some(0));
}

#[cfg(test)]
mod tests {
    use super::*;
    use tower::ServiceExt;

    /// A ready device service plus a chat token and an admin token, on a scratch
    /// root so nothing touches the operator's state directory.
    struct Fixture {
        _dir: tempfile::TempDir,
        service: DeviceService,
        chat: String,
        admin: String,
    }

    fn fixture() -> Fixture {
        let dir = tempfile::tempdir().expect("temp dir");
        let paths = crate::config::Paths::for_root(dir.path());
        let db = crate::db::Db::open(&paths.db_file).expect("db");
        let engine = crate::onboarding::SetupEngine::new(db.clone(), paths);
        let service = DeviceService::new(engine, 32);
        let tokens = TokenService::new(db);
        let device_id = tokens.register_device("test", "ios").expect("device");
        let chat = tokens
            .mint_access(&device_id, ScopeSet::device_default(), TokenOrigin::Device)
            .expect("chat token");
        let admin = tokens
            .mint_access(
                &device_id,
                ScopeSet::device_default().with(Scope::Admin),
                TokenOrigin::Loopback,
            )
            .expect("admin token");
        Fixture {
            _dir: dir,
            service,
            chat: chat.token().to_owned(),
            admin: admin.token().to_owned(),
        }
    }

    /// Send one request to the device router and return status + parsed JSON.
    async fn send(
        service: &DeviceService,
        method: &str,
        path: &str,
        token: &str,
        body: &str,
    ) -> (StatusCode, serde_json::Value) {
        let mut builder = axum::http::Request::builder()
            .method(method)
            .uri(path)
            .header("content-type", "application/json");
        if !token.is_empty() {
            builder = builder.header("authorization", format!("Bearer {token}"));
        }
        let request = builder.body(Body::from(body.to_owned())).expect("request");
        let response = service.router().oneshot(request).await.expect("router");
        let status = response.status();
        let bytes = axum::body::to_bytes(response.into_body(), 1024 * 1024)
            .await
            .expect("body");
        let value = serde_json::from_slice(&bytes).unwrap_or(serde_json::Value::Null);
        (status, value)
    }

    /// The full-host switch is the one setting a phone could pick and never
    /// set: `sandbox=full` is refused until this is on, and the route to turn it
    /// on existed only on the dashboard. Same three rules as the dashboard's
    /// switch, so a phone is not a weaker operator.
    #[tokio::test]
    async fn full_access_needs_the_word_and_demotes_the_sandbox_when_switched_off() {
        let fx = fixture();

        // A device paired without administration cannot flip it at all.
        let (status, _) = send(
            &fx.service,
            "POST",
            "/v1/settings/full-access",
            &fx.chat,
            r#"{"enable":"on","confirm":"full"}"#,
        )
        .await;
        assert_eq!(status, StatusCode::FORBIDDEN);

        // Enabling without the word changes nothing and says what to do.
        let (status, body) = send(
            &fx.service,
            "POST",
            "/v1/settings/full-access",
            &fx.admin,
            r#"{"enable":"on"}"#,
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
        assert_eq!(body["code"], "confirm_required");

        // ... and the switch really is still off, rather than off in the answer
        // and on in the row.
        let (_, settings) = send(&fx.service, "GET", "/v1/settings", &fx.admin, "").await;
        assert_eq!(settings["full_access"], false, "{settings}");

        // With the word, it turns on and the answer states the result.
        let (status, body) = send(
            &fx.service,
            "POST",
            "/v1/settings/full-access",
            &fx.admin,
            r#"{"enable":"on","confirm":"FULL"}"#,
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["full_access"], true);
        let (_, settings) = send(&fx.service, "GET", "/v1/settings", &fx.admin, "").await;
        assert_eq!(settings["full_access"], true);

        // A stored `full` sandbox is what switching it off has to demote: the
        // tuple would otherwise name a mode the switch no longer allows.
        let mut permissions = fx.service.engine().permissions().expect("permissions");
        permissions.sandbox_mode = crate::onboarding::SandboxMode::Full;
        fx.service
            .engine()
            .set_permissions(permissions)
            .expect("stored permissions");

        let (status, body) = send(
            &fx.service,
            "POST",
            "/v1/settings/full-access",
            &fx.admin,
            r#"{"enable":"off"}"#,
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["full_access"], false);
        assert_ne!(
            body["sandbox"], "full",
            "turning the switch off demotes the mode it allowed: {body}"
        );

        // A position nobody can read is refused rather than guessed at.
        let (status, body) = send(
            &fx.service,
            "POST",
            "/v1/settings/full-access",
            &fx.admin,
            r#"{"enable":"maybe"}"#,
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
        assert_eq!(body["code"], "enable_invalid");
    }

    #[tokio::test]
    async fn inbox_routes_work_end_to_end() {
        let fx = fixture();

        let (status, body) = send(&fx.service, "GET", "/v1/inbox", &fx.chat, "").await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body["data"]["items"], serde_json::json!([]));

        // The internal create is admin-only.
        let (status, _) = send(
            &fx.service,
            "POST",
            "/internal/inbox/create",
            &fx.chat,
            r#"{"kind":"alert","title":"Hi","body":"There"}"#,
        )
        .await;
        assert_eq!(status, StatusCode::FORBIDDEN);

        let (status, body) = send(
            &fx.service,
            "POST",
            "/internal/inbox/create",
            &fx.admin,
            r#"{"kind":"alert","title":"Hi","body":"There"}"#,
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        let item_id = body["data"]["item"]["id"].as_str().expect("id").to_owned();

        let (status, body) = send(&fx.service, "GET", "/v1/inbox", &fx.chat, "").await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body["data"]["items"][0]["id"], serde_json::json!(item_id));

        let (status, body) = send(
            &fx.service,
            "POST",
            &format!("/v1/inbox/{item_id}/action"),
            &fx.chat,
            r#"{"actionId":"dismiss"}"#,
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body["data"]["status"], serde_json::json!("dismissed"));
    }

    #[tokio::test]
    async fn notes_routes_work_end_to_end() {
        let fx = fixture();

        let (status, body) = send(
            &fx.service,
            "POST",
            "/v1/notes",
            &fx.chat,
            r#"{"title":"M","pinned":true}"#,
        )
        .await;
        assert_eq!(status, StatusCode::CREATED);
        assert_eq!(body["data"]["title"], serde_json::json!("M"));
        assert_eq!(body["data"]["pinned"], serde_json::json!(true));
        let id = body["data"]["id"].as_str().expect("id").to_owned();

        let (status, body) = send(&fx.service, "GET", "/v1/notes", &fx.chat, "").await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body["meta"]["count"], serde_json::json!(1));

        let (status, body) =
            send(&fx.service, "GET", &format!("/v1/notes/{id}"), &fx.chat, "").await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body["data"]["id"], serde_json::json!(id));

        // Patch without the If-Match header refuses with a 409.
        let (status, _) = send(
            &fx.service,
            "PATCH",
            &format!("/v1/notes/{id}"),
            &fx.chat,
            r#"{"title":"X"}"#,
        )
        .await;
        assert_eq!(status, StatusCode::CONFLICT);
    }

    #[tokio::test]
    async fn push_routes_work_end_to_end() {
        let fx = fixture();

        let (status, body) = send(
            &fx.service,
            "POST",
            "/v1/push/register",
            &fx.chat,
            r#"{"transport":"direct","apnsToken":"tok","pushEnvironment":"production","bundleId":"com.example"}"#,
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body["data"]["registered"], serde_json::json!(true));

        let (status, body) = send(&fx.service, "POST", "/v1/push/deactivate", &fx.chat, "").await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body["data"]["deactivated"], serde_json::json!(true));
        assert_eq!(body["data"]["count"], serde_json::json!(1));

        // Send is admin-only, and with admin on an unconfigured host it is the
        // honest 503: nothing was sent, and it says so.
        let (status, _) = send(&fx.service, "POST", "/v1/push/send", &fx.chat, "{}").await;
        assert_eq!(status, StatusCode::FORBIDDEN);
        let (status, body) = send(&fx.service, "POST", "/v1/push/send", &fx.admin, "{}").await;
        assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
        assert_eq!(body["code"], "apns_not_configured");
    }

    /// A throwaway ES256 key in PEM form. Not a real APNs key.
    fn test_pem() -> String {
        use base64::Engine as _;
        let rng = ring::rand::SystemRandom::new();
        let document = ring::signature::EcdsaKeyPair::generate_pkcs8(
            &ring::signature::ECDSA_P256_SHA256_FIXED_SIGNING,
            &rng,
        )
        .expect("generate");
        let encoded = base64::engine::general_purpose::STANDARD.encode(document.as_ref());
        format!("-----BEGIN PRIVATE KEY-----\n{encoded}\n-----END PRIVATE KEY-----\n")
    }

    #[tokio::test]
    async fn a_misconfigured_host_says_so_rather_than_claiming_nothing_is_set() {
        let mut fx = fixture();
        fx.service = fx
            .service
            .with_apns_fault("APNS_KEY_ID is set but APNS_TEAM_ID is not".to_owned());
        let (status, body) = send(&fx.service, "POST", "/v1/push/send", &fx.admin, "{}").await;
        assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
        // The distinction that matters: this is not `apns_not_configured`, so a
        // reader is not sent looking for a setting they already set.
        assert_eq!(body["code"], "apns_misconfigured");
        assert!(
            body["message"]
                .as_str()
                .unwrap_or_default()
                .contains("APNS_TEAM_ID")
        );
    }

    #[tokio::test]
    async fn a_configured_host_with_no_registration_says_there_is_nowhere_to_send() {
        let mut fx = fixture();
        let sender = crate::apns::ApnsSender::new(
            &test_pem(),
            "TESTKEY123",
            "TESTTEAM99",
            Some("net.fihonline.kallisti".to_owned()),
            "development",
        )
        .expect("the generated key builds a sender");
        fx.service = fx.service.with_apns(std::sync::Arc::new(sender));

        let (status, body) = send(&fx.service, "POST", "/v1/push/send", &fx.admin, "{}").await;
        assert_eq!(status, StatusCode::CONFLICT);
        assert_eq!(body["code"], "no_registration");
    }

    #[tokio::test]
    async fn an_alert_push_without_a_title_is_refused_before_any_send() {
        let mut fx = fixture();
        let sender = crate::apns::ApnsSender::new(
            &test_pem(),
            "TESTKEY123",
            "TESTTEAM99",
            Some("net.fihonline.kallisti".to_owned()),
            "development",
        )
        .expect("the generated key builds a sender");
        fx.service = fx.service.with_apns(std::sync::Arc::new(sender));

        let (status, body) = send(
            &fx.service,
            "POST",
            "/v1/push/send",
            &fx.admin,
            r#"{"type":"alert","body":"no title here"}"#,
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert_eq!(body["code"], "invalid_request");
    }

    #[test]
    fn a_token_is_named_by_its_last_four_only() {
        assert_eq!(token_suffix("0123456789abcdef"), "cdef");
        assert_eq!(token_suffix("ab"), "ab");
        assert_eq!(token_suffix(""), "");
        // Never the whole token, and never longer than four.
        assert!(!token_suffix("0123456789abcdef").contains("0123"));
    }

    #[test]
    fn a_report_states_the_outcome_without_carrying_the_token() {
        let report = push_report(
            "device-1",
            "cdef",
            &crate::apns::Outcome::Transient {
                detail: "could not connect to APNs".to_owned(),
            },
        );
        assert_eq!(report["deviceId"], "device-1");
        assert_eq!(report["tokenSuffix"], "cdef");
        assert_eq!(report["state"], "transient");
        assert!(
            report["reason"]
                .as_str()
                .unwrap_or_default()
                .contains("connect")
        );

        let sent = push_report("device-2", "1234", &crate::apns::Outcome::Sent);
        assert_eq!(sent["state"], "sent");
        assert!(sent.get("reason").is_none());

        let dead = push_report("device-3", "abcd", &crate::apns::Outcome::TokenInvalid);
        assert_eq!(dead["state"], "token_invalid");
    }

    /// A watch cannot dial this host's loopback, so the origin it is handed is
    /// the first address that is not loopback.
    #[test]
    fn the_lan_origin_skips_loopback() {
        assert_eq!(
            watch_lan_origin(Some(r#"["127.0.0.1:7341","192.168.1.5:7341"]"#.to_owned())),
            "http://192.168.1.5:7341"
        );
        assert_eq!(
            watch_lan_origin(Some(r#"["127.0.0.1:7341"]"#.to_owned())),
            "http://127.0.0.1:7341"
        );
        assert_eq!(watch_lan_origin(None), "");
        assert_eq!(watch_lan_origin(Some("not json".to_owned())), "");
    }

    /// A phone pairs a watch, the watch reads the glance, and readiness says
    /// which surface asked.
    #[tokio::test]
    async fn a_phone_pairs_a_watch_and_the_watch_reads_the_state() {
        let fx = fixture();
        let (status, body) = send(
            &fx.service,
            "POST",
            "/v1/watch/pair",
            &fx.chat,
            r#"{"deviceName":"wrist"}"#,
        )
        .await;
        assert_eq!(status, StatusCode::CREATED, "{body}");
        assert_eq!(body["ok"], serde_json::json!(true));
        let device = body["device_id"].as_str().expect("device id").to_owned();
        let watch = body["access_token"]
            .as_str()
            .expect("access token")
            .to_owned();
        assert!(body["refresh_token"].is_string(), "{body}");
        assert!(
            body["scopes"]
                .as_array()
                .is_some_and(|scopes| !scopes.is_empty()),
            "{body}"
        );
        assert!(
            body.get("relay").is_some() && body.get("lan").is_some(),
            "{body}"
        );

        // The name carries the prefix the transport hint and the dashboard key on.
        let record = fx
            .service
            .engine()
            .auth()
            .device(&device)
            .expect("device read")
            .expect("device row");
        assert_eq!(record.name, "watch-wrist");
        assert_eq!(record.platform, "watch");

        let (status, body) = send(&fx.service, "GET", "/v1/watch/state", &watch, "").await;
        assert_eq!(status, StatusCode::OK, "{body}");
        for key in [
            "hostOnline",
            "turnActive",
            "unreadCount",
            "lastLine",
            "generatedAt",
        ] {
            assert!(body.get(key).is_some(), "{key} missing: {body}");
        }
        assert_eq!(body["unreadCount"], serde_json::json!(0));

        let (_, body) = send(&fx.service, "GET", "/v1/talk/readiness", &fx.chat, "").await;
        assert_eq!(body["data"]["transport"], serde_json::json!("phone"));
        let (_, body) = send(&fx.service, "GET", "/v1/talk/readiness", &watch, "").await;
        assert_eq!(body["data"]["transport"], serde_json::json!("watch"));

        // A second pairing on every radio flap must replace the watch's pair,
        // not pile a second live refresh grant onto the verifier table.
        let (status, body) = send(
            &fx.service,
            "POST",
            "/v1/watch/pair",
            &fx.chat,
            r#"{"deviceName":"wrist"}"#,
        )
        .await;
        assert_eq!(status, StatusCode::CREATED, "{body}");
        let new_watch = body["access_token"].as_str().expect("new access token");
        let tokens: i64 = fx
            .service
            .engine()
            .db()
            .with_conn(|conn| {
                conn.query_row(
                    "SELECT COUNT(*) FROM auth_tokens WHERE device_id = ?1",
                    rusqlite::params![device],
                    |row| row.get(0),
                )
            })
            .unwrap();
        assert_eq!(tokens, 2, "one access and one refresh remain for the watch");
        let (status, _) = send(&fx.service, "GET", "/v1/watch/state", &watch, "").await;
        assert_eq!(status, StatusCode::UNAUTHORIZED, "the old pair was retired");
        let (status, _) = send(&fx.service, "GET", "/v1/watch/state", new_watch, "").await;
        assert_eq!(status, StatusCode::OK, "the replacement pair works");
    }

    /// The splicer speaks a finished clause and holds the fragment that may
    /// still be half a word, which is the only way a clause boundary can be
    /// trusted mid-stream.
    #[tokio::test]
    async fn the_splicer_holds_back_the_half_written_clause() {
        let mut splicer = SpeechSplicer {
            db: crate::db::Db::open_in_memory().expect("db"),
            config: None,
            turn_id: "turn-1".to_owned(),
            pending: "The first clause is long enough to stand alone. And the sec".to_owned(),
            index: 0,
        };
        let complete = splicer.take_complete();
        assert_eq!(complete.len(), 1, "{complete:?}");
        assert!(complete[0].ends_with("alone."), "{complete:?}");
        assert_eq!(splicer.pending, "And the sec");
    }

    #[tokio::test]
    async fn talk_routes_answer_with_their_shapes() {
        let fx = fixture();

        // Speech off: the refusal names the switch, and the field set is the one
        // the phone decodes.
        let (status, body) = send(&fx.service, "GET", "/v1/talk/readiness", &fx.chat, "").await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body["data"]["ready"], serde_json::json!(false));
        assert_eq!(body["data"]["hostOnline"], serde_json::json!(true));
        assert_eq!(body["data"]["configured"], serde_json::json!(false));
        assert_eq!(
            body["data"]["blockedReason"],
            serde_json::json!("tts_disabled")
        );
        assert!(body["data"].get("preferredModels").is_some());

        // Speech on with no engine behind it: the other half of the conjunction.
        fx.service
            .engine()
            .set_setting("tts.enabled", "true")
            .expect("speech on");
        let (status, body) = send(&fx.service, "GET", "/v1/talk/readiness", &fx.chat, "").await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body["data"]["configured"], serde_json::json!(true));
        assert_eq!(
            body["data"]["blockedReason"],
            serde_json::json!("engine_unreachable")
        );

        let (status, body) = send(&fx.service, "POST", "/v1/talk/session", &fx.chat, "").await;
        assert_eq!(status, StatusCode::CREATED);
        let session_id = body["data"]["voiceSession"]["id"]
            .as_str()
            .expect("session id")
            .to_owned();
        assert_eq!(
            body["data"]["voiceSession"]["status"],
            serde_json::json!("open")
        );
        assert!(body["data"]["bootstrap"]["clientSecret"].is_string());
        assert_eq!(
            body["data"]["bootstrap"]["session"]["id"],
            serde_json::json!(session_id)
        );

        let turns = format!("/v1/talk/session/{session_id}/turns");
        let turn = serde_json::json!({
            "clientTurnId": "turn-1",
            "role": "user",
            "source": "voice",
            "text": "hello there",
        });
        let (status, body) = send(&fx.service, "POST", &turns, &fx.chat, &turn.to_string()).await;
        assert_eq!(status, StatusCode::CREATED);
        let turn_id = body["data"]["turn"]["id"]
            .as_str()
            .expect("turn id")
            .to_owned();

        // The same client turn id is the same row, so a retried reply cannot
        // double the transcript.
        let (status, body) = send(&fx.service, "POST", &turns, &fx.chat, &turn.to_string()).await;
        assert_eq!(status, StatusCode::CREATED);
        assert_eq!(body["data"]["turn"]["id"], serde_json::json!(turn_id));

        let inject = format!("/v1/talk/session/{session_id}/inject");
        let (status, body) = send(&fx.service, "POST", &inject, &fx.chat, "").await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(
            body["data"]["turns"][0]["text"],
            serde_json::json!("hello there")
        );

        let end = format!("/v1/talk/session/{session_id}/end");
        let (status, body) = send(&fx.service, "POST", &end, &fx.chat, "").await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(
            body["data"]["voiceSession"]["status"],
            serde_json::json!("ended")
        );

        // A closed session takes no new turns, and says so by name.
        let (status, body) = send(&fx.service, "POST", &turns, &fx.chat, &turn.to_string()).await;
        assert_eq!(status, StatusCode::CONFLICT);
        assert_eq!(body["code"], serde_json::json!("talk_session_ended"));
    }

    #[test]
    fn a_bearer_is_read_only_from_the_authorization_header() {
        let mut headers = HeaderMap::new();
        assert!(bearer(&headers).is_none());
        headers.insert(header::AUTHORIZATION, "Basic abc".parse().expect("value"));
        assert!(bearer(&headers).is_none());
        headers.insert(
            header::AUTHORIZATION,
            "Bearer  deadbeef ".parse().expect("value"),
        );
        assert_eq!(bearer(&headers), Some("deadbeef"));
        headers.insert(header::AUTHORIZATION, "Bearer   ".parse().expect("value"));
        assert!(bearer(&headers).is_none());
    }

    #[tokio::test]
    async fn a_form_body_decodes_and_a_json_body_decodes_to_the_same_map() {
        let mut headers = HeaderMap::new();
        let body = Body::from("code=AB2CD3EF&device_name=iPhone");
        let form = read_fields(&headers, body).await.expect("form body");
        assert_eq!(form.get("code").map(String::as_str), Some("AB2CD3EF"));
        assert_eq!(form.get("device_name").map(String::as_str), Some("iPhone"));

        headers.insert(
            header::CONTENT_TYPE,
            "application/json".parse().expect("value"),
        );
        let body = Body::from(r#"{"code":"AB2CD3EF","device_name":"iPhone"}"#);
        let json = read_fields(&headers, body).await.expect("json body");
        assert_eq!(json, form);
    }

    #[test]
    fn a_frame_reports_its_own_termination() {
        let delta = TurnFrame {
            seq: 1,
            kind: FrameKind::Delta,
            data: serde_json::json!({ "text": "ok" }),
        };
        assert!(!delta.is_terminal());
        for kind in [FrameKind::Done, FrameKind::Error, FrameKind::Cancelled] {
            let frame = TurnFrame {
                seq: 2,
                kind,
                data: serde_json::Value::Null,
            };
            assert!(frame.is_terminal(), "{kind:?} must end the stream");
        }
    }

    #[tokio::test]
    async fn a_terminal_job_without_a_terminal_frame_ends_its_stream() {
        let fx = fixture();
        let db = fx.service.engine().db().clone();
        let device_id: String = db
            .with_conn(|conn| {
                conn.query_row("SELECT id FROM devices LIMIT 1", [], |row| row.get(0))
            })
            .expect("device id");
        // A failed job whose log stops at a delta: the shape a process that
        // died mid-turn leaves behind. No worker will ever append to it.
        db.with_conn(|conn| {
            conn.execute(
                "INSERT INTO jobs (id, kind, status, device_id, finished_at) \
                 VALUES ('job-1', 'chat', 'failed', ?1, \
                         strftime('%Y-%m-%dT%H:%M:%fZ', 'now'))",
                [&device_id],
            )?;
            conn.execute(
                "INSERT INTO job_events (job_id, seq, kind, payload) \
                 VALUES ('job-1', 1, 'delta', '{\"text\":\"par\"}')",
                [],
            )?;
            Ok(())
        })
        .expect("job rows");

        let request = axum::http::Request::builder()
            .method("GET")
            .uri("/v1/turns/job-1/events")
            .header("authorization", format!("Bearer {}", fx.chat))
            .body(Body::empty())
            .expect("request");
        let response = fx.service.router().oneshot(request).await.expect("router");
        assert_eq!(response.status(), StatusCode::OK);
        let bytes = axum::body::to_bytes(response.into_body(), 1024 * 1024)
            .await
            .expect("body");
        let body = String::from_utf8(bytes.to_vec()).expect("utf8");

        let events: Vec<&str> = body
            .lines()
            .filter(|line| line.starts_with("event:"))
            .collect();
        assert_eq!(
            events,
            ["event: delta", "event: error"],
            "the delta replays and the status supplies the ending"
        );
        assert!(
            body.contains("id: 2"),
            "the synthesised frame follows the replayed one: {body}"
        );
        assert!(
            body.contains("\"code\":\"interrupted\""),
            "the ending names the interruption: {body}"
        );
    }

    /// A fixture whose service can ask, plus one running job belonging to the
    /// paired device. Returns the registry so a test can park a question on it the
    /// way a turn would.
    fn asking_fixture() -> (Fixture, std::sync::Arc<crate::web::clarify::Registry>) {
        let mut fx = fixture();
        let registry = std::sync::Arc::new(crate::web::clarify::Registry::new());
        fx.service = fx
            .service
            .clone()
            .with_clarify(std::sync::Arc::clone(&registry));
        let db = fx.service.engine().db().clone();
        let device_id: String = db
            .with_conn(|conn| {
                conn.query_row("SELECT id FROM devices LIMIT 1", [], |row| row.get(0))
            })
            .expect("device id");
        db.with_conn(|conn| {
            conn.execute(
                "INSERT INTO jobs (id, kind, status, device_id) \
                 VALUES ('job-ask', 'chat', 'running', ?1)",
                [&device_id],
            )?;
            Ok(())
        })
        .expect("job row");
        (fx, registry)
    }

    /// One question, in the shape the model calls.
    fn a_question() -> crate::web::clarify::Request {
        crate::web::clarify::Request::parse(&serde_json::json!({
            "title": "Which lane?",
            "questions": [{
                "question": "Which lane should this land on?",
                "choices": ["Web first", "All three"]
            }]
        }))
        .expect("a valid question")
    }

    #[tokio::test]
    async fn a_turn_with_no_question_says_so_rather_than_an_error() {
        let fx = fixture();
        let db = fx.service.engine().db().clone();
        let device_id: String = db
            .with_conn(|conn| {
                conn.query_row("SELECT id FROM devices LIMIT 1", [], |row| row.get(0))
            })
            .expect("device id");
        db.with_conn(|conn| {
            conn.execute(
                "INSERT INTO jobs (id, kind, status, device_id) \
                 VALUES ('job-1', 'chat', 'running', ?1)",
                [&device_id],
            )?;
            Ok(())
        })
        .expect("job row");

        let (status, body) = send(&fx.service, "GET", "/v1/turns/job-1/asked", &fx.chat, "").await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["ok"], serde_json::json!(true));
        assert_eq!(
            body["waiting"],
            serde_json::json!(false),
            "a turn that asked nothing is not waiting: {body}"
        );
        assert_eq!(body["asked"], serde_json::Value::Null);
    }

    #[tokio::test]
    async fn a_parked_question_is_readable_and_answerable_over_v1() {
        let (fx, registry) = asking_fixture();
        // Parked under the job id, which is where a turn that names no
        // conversation parks: the route falls back to the job id for exactly this.
        let gate = registry.park_for("job-ask", a_question());

        let (status, body) =
            send(&fx.service, "GET", "/v1/turns/job-ask/asked", &fx.chat, "").await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(
            body["waiting"],
            serde_json::json!(true),
            "the question a turn is blocked on has to be readable: {body}"
        );
        assert_eq!(body["asked"]["id"], serde_json::json!(gate.id()));
        assert_eq!(
            body["asked"]["request"]["questions"][0]["question"],
            serde_json::json!("Which lane should this land on?")
        );

        let (status, body) = send(
            &fx.service,
            "POST",
            "/v1/turns/job-ask/answer",
            &fx.chat,
            &serde_json::json!({
                "labels": "Web first",
                "question": "Which lane should this land on?",
            })
            .to_string(),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["ok"], serde_json::json!(true));
        assert!(
            body["rendered"]
                .as_str()
                .unwrap_or_default()
                .contains("Web first"),
            "the model is told what was picked: {body}"
        );

        // One-way, like an approval: the second read finds nothing, because the
        // turn has already been woken with its answer.
        let (status, body) =
            send(&fx.service, "GET", "/v1/turns/job-ask/asked", &fx.chat, "").await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["waiting"], serde_json::json!(false));

        // The parked handle saw the answer, which is the whole point of the route:
        // a settle that landed nowhere would leave a thread waiting out the hour.
        let answer = gate
            .wait(std::time::Duration::from_secs(0), || {
                crate::web::clarify::WaitPoll::Continue
            })
            .expect("the wait reports an answer rather than a stop");
        assert!(matches!(answer, crate::web::clarify::Answer::Chosen { .. }));
    }

    #[tokio::test]
    async fn an_answer_with_nothing_waiting_is_refused_by_name() {
        let (fx, _registry) = asking_fixture();
        let (status, body) = send(
            &fx.service,
            "POST",
            "/v1/turns/job-ask/answer",
            &fx.chat,
            &serde_json::json!({ "labels": "Web first" }).to_string(),
        )
        .await;
        assert_eq!(status, StatusCode::CONFLICT, "{body}");
        assert_eq!(
            body["code"],
            serde_json::json!("nothing_waiting"),
            "a settle nobody received must not read as a decision: {body}"
        );
    }

    #[tokio::test]
    async fn an_answer_needs_a_choice_or_some_words() {
        let (fx, registry) = asking_fixture();
        let _gate = registry.park_for("job-ask", a_question());
        let (status, body) = send(
            &fx.service,
            "POST",
            "/v1/turns/job-ask/answer",
            &fx.chat,
            "{}",
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
        assert_eq!(body["code"], serde_json::json!("answer_empty"));
    }

    #[tokio::test]
    async fn answering_a_finished_turn_says_the_turn_is_over() {
        let (fx, registry) = asking_fixture();
        let _gate = registry.park_for("job-ask", a_question());
        fx.service
            .engine()
            .db()
            .with_conn(|conn| {
                conn.execute(
                    "UPDATE jobs SET status = 'succeeded' WHERE id = 'job-ask'",
                    [],
                )?;
                Ok(())
            })
            .expect("job update");
        let (status, body) = send(
            &fx.service,
            "POST",
            "/v1/turns/job-ask/answer",
            &fx.chat,
            &serde_json::json!({ "labels": "Web first" }).to_string(),
        )
        .await;
        assert_eq!(status, StatusCode::CONFLICT, "{body}");
        assert_eq!(
            body["code"],
            serde_json::json!("turn_finished"),
            "an answer for a turn that ended has nowhere to land: {body}"
        );
    }

    #[tokio::test]
    async fn another_devices_question_is_not_readable() {
        let (fx, registry) = asking_fixture();
        let db = fx.service.engine().db().clone();
        // A job belonging to a second device, with a question parked on it.
        let other = crate::auth::AuthStore::new(db.clone())
            .register_device("another", "ios")
            .expect("second device");
        db.with_conn(|conn| {
            conn.execute(
                "INSERT INTO jobs (id, kind, status, device_id) \
                 VALUES ('job-other', 'chat', 'running', ?1)",
                [&other],
            )?;
            Ok(())
        })
        .expect("the other device's job");
        let _gate = registry.park_for("job-other", a_question());

        let (status, body) = send(
            &fx.service,
            "GET",
            "/v1/turns/job-other/asked",
            &fx.chat,
            "",
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
        assert_eq!(
            body["code"],
            serde_json::json!("job_not_found"),
            "another device's question is reported as missing, not as visible"
        );
        assert!(
            !body.to_string().contains(&other),
            "the answer says nothing about the other device: {body}"
        );
    }

    // -----------------------------------------------------------------------
    // The settings capability record
    // -----------------------------------------------------------------------

    /// The record, read the way a client reads it.
    fn record(fx: &Fixture) -> Vec<serde_json::Value> {
        read_settings(&fx.service).expect("the record")["capabilities"]
            .as_array()
            .expect("a capability list")
            .clone()
    }

    #[test]
    fn every_capability_carries_a_group_the_two_clients_can_render() {
        let fx = fixture();
        let entries = record(&fx);
        assert_eq!(
            entries.len(),
            SETTING_SPECS.len(),
            "every spec is in the record: {entries:?}"
        );
        for entry in &entries {
            let key = entry["key"].as_str().expect("a key");
            assert!(
                !entry["label"].as_str().unwrap_or_default().is_empty(),
                "{key} has a label"
            );
            let group = entry["group"].as_str().expect("a group");
            assert!(
                SETTING_GROUPS.contains(&group),
                "{key} is in `{group}`, which is not one of the six the clients render"
            );
            let kind = entry["type"].as_str().expect("a type");
            assert!(
                ["string", "enum", "bool", "int"].contains(&kind),
                "{key} is typed `{kind}`, which is not one of the four"
            );
            assert!(
                entry["writable"].is_boolean(),
                "{key} says whether it is writable"
            );
            assert!(
                entry["value"].is_string(),
                "{key} carries a value as a string"
            );
            match kind {
                "enum" => {
                    let options = entry["options"].as_array().expect("options for an enum");
                    assert!(!options.is_empty(), "{key} is an enum with no options");
                    let value = entry["value"].as_str().expect("a value");
                    assert!(
                        options.iter().any(|option| option.as_str() == Some(value)),
                        "{key} holds `{value}`, which is not one of its options"
                    );
                }
                "int" => {
                    // A form control needs the range it may offer, and it cannot
                    // read the daemon's ceiling from anywhere else.
                    assert!(
                        entry["options"].is_null(),
                        "{key} is an int with no options"
                    );
                    let min = entry["min"]
                        .as_i64()
                        .unwrap_or_else(|| panic!("{key} has a min"));
                    let max = entry["max"]
                        .as_i64()
                        .unwrap_or_else(|| panic!("{key} has a max"));
                    assert!(min <= max, "{key} has min {min} above max {max}");
                    let value: i64 = entry["value"]
                        .as_str()
                        .and_then(|text| text.parse().ok())
                        .unwrap_or_else(|| panic!("{key} holds a number"));
                    assert!(
                        (min..=max).contains(&value),
                        "{key} holds {value}, outside {min}..={max}"
                    );
                }
                _ => {
                    assert!(
                        entry["options"].is_null(),
                        "{key} is a {kind} and carries no options"
                    );
                    assert!(entry["min"].is_null(), "{key} is a {kind} with no min");
                    assert!(entry["max"].is_null(), "{key} is a {kind} with no max");
                }
            }
        }
        // The six groups, and no field outside them.
        for group in SETTING_GROUPS {
            assert!(
                entries.iter().any(|entry| entry["group"] == group),
                "the `{group}` group has no field, so its tab would be empty"
            );
        }
        // The two the card names, at the group it names: permissions are `system`.
        for (key, group) in [("sandbox", "system"), ("approval", "system")] {
            let entry = entries
                .iter()
                .find(|entry| entry["key"] == key)
                .unwrap_or_else(|| panic!("{key} is in the record"));
            assert_eq!(entry["group"], group, "{key} lives in the system tab");
        }
        assert!(
            entries.iter().all(|entry| entry["group"] != "permissions"),
            "there is no permissions group"
        );
    }

    #[test]
    fn no_setup_key_and_no_derived_catalogue_reaches_the_record() {
        let fx = fixture();
        for entry in record(&fx) {
            let key = entry["key"].as_str().expect("a key");
            assert!(!key.starts_with("setup."), "{key} is a setup key");
            assert!(
                !key.starts_with("provider."),
                "{key} is the provider table's"
            );
        }
        assert!(setting_spec("setup.passphrase_hash").is_none());
    }

    /// The record's groups are exactly the six tabs, in the order both clients
    /// draw. A group outside them renders nowhere while looking present.
    #[test]
    fn every_record_group_is_one_of_the_six() {
        let fx = fixture();
        let entries = record(&fx);
        let mut seen: Vec<String> = Vec::new();
        for entry in &entries {
            let group = entry["group"].as_str().expect("a group").to_owned();
            assert!(
                SETTING_GROUPS.contains(&group.as_str()),
                "`{group}` is a group neither client has a surface for"
            );
            if seen.last() != Some(&group) {
                assert!(!seen.contains(&group), "`{group}` is not contiguous");
                seen.push(group);
            }
        }
        let expected: Vec<String> = SETTING_GROUPS.iter().map(|g| (*g).to_owned()).collect();
        assert_eq!(seen, expected, "the record is the group order, all six");
    }

    /// A phone row is narrow, and a label nobody can read is a field nobody
    /// finds. Forty characters is the budget.
    #[test]
    fn every_label_is_short_enough_for_a_phone_row() {
        for spec in SETTING_SPECS {
            assert!(!spec.label.trim().is_empty(), "`{}` has no label", spec.key);
            assert!(
                spec.label.chars().count() <= 40,
                "`{}`'s label is {} characters: {}",
                spec.key,
                spec.label.chars().count(),
                spec.label
            );
        }
    }

    #[tokio::test]
    async fn the_record_and_the_write_path_are_one_table_read_twice() {
        let fx = fixture();
        let entries = record(&fx);
        let writable: Vec<String> = entries
            .iter()
            .filter(|entry| entry["writable"] == serde_json::json!(true))
            .map(|entry| entry["key"].as_str().expect("a key").to_owned())
            .collect();
        let read_only: Vec<String> = entries
            .iter()
            .filter(|entry| entry["writable"] == serde_json::json!(false))
            .map(|entry| entry["key"].as_str().expect("a key").to_owned())
            .collect();
        assert!(!read_only.is_empty(), "the workspace path is read-only");
        assert_eq!(
            accepted_settings(),
            writable,
            "the accepted list is the record's writable entries"
        );

        // Every writable key reaches the route's own validation rather than being
        // refused as a field it does not know.
        for key in &writable {
            let current = entries
                .iter()
                .find(|entry| entry["key"] == key.as_str())
                .map(|entry| entry["value"].as_str().unwrap_or_default().to_owned())
                .expect("the entry");
            let body = serde_json::json!({ key: current }).to_string();
            let (status, answer) =
                send(&fx.service, "POST", "/v1/settings", &fx.admin, &body).await;
            let code = answer["code"].as_str().unwrap_or_default();
            assert_ne!(
                code, "settings_unknown_field",
                "{key} is in the record and the write refuses it as unknown: {answer}"
            );
            assert_ne!(
                code, "settings_read_only",
                "{key} is writable in the record and read-only on the write: {answer}"
            );
            // Sending the value it already holds is a 200 that changes nothing.
            if status == StatusCode::OK {
                assert_eq!(
                    answer["changed"],
                    serde_json::json!([]),
                    "{key} was sent its stored value and reported a change: {answer}"
                );
            }
        }

        // Every read-only key is refused, by name, with the code that says why.
        for key in &read_only {
            let body = serde_json::json!({ key: "anything" }).to_string();
            let (status, answer) =
                send(&fx.service, "POST", "/v1/settings", &fx.admin, &body).await;
            assert_eq!(status, StatusCode::BAD_REQUEST, "{key}: {answer}");
            assert_eq!(answer["code"], "settings_read_only", "{key}: {answer}");
            assert!(
                answer["message"].as_str().unwrap_or_default().contains(key),
                "the refusal names the field: {answer}"
            );
        }
    }

    #[tokio::test]
    async fn the_four_original_fields_behave_exactly_as_they_did() {
        let fx = fixture();
        // `sandbox` and `approval` together, the way a permissions form posts them.
        let (status, changed) = send(
            &fx.service,
            "POST",
            "/v1/settings",
            &fx.admin,
            r#"{"sandbox":"workspace-write"}"#,
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{changed}");
        assert_eq!(changed["changed"], serde_json::json!(["sandbox"]));

        // A field mentioned with the value it already holds is not a change.
        let (status, again) = send(
            &fx.service,
            "POST",
            "/v1/settings",
            &fx.admin,
            r#"{"sandbox":"workspace-write","approval":"ask"}"#,
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{again}");
        assert_eq!(again["changed"], serde_json::json!([]));

        // A refusal still names the field and still writes nothing.
        let (status, refused) = send(
            &fx.service,
            "POST",
            "/v1/settings",
            &fx.admin,
            r#"{"sandbox":"yolo"}"#,
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{refused}");
        assert_eq!(refused["code"], "sandbox_invalid");
        let after = read_settings(&fx.service).expect("the snapshot");
        assert_eq!(
            after["sandbox"], "workspace-write",
            "the refusal wrote nothing"
        );
    }

    #[tokio::test]
    async fn a_new_setting_is_written_read_back_and_audited() {
        let fx = fixture();
        let before = read_settings(&fx.service).expect("the snapshot");
        assert_eq!(before["clock_format"], "24h", "the default clock");
        assert_eq!(before["push"]["scope"], "origin", "the default scope");

        let body = serde_json::json!({
            "clock_format": " 12H ",
            "conversation_sort": "day",
            "push_notify_scope": "targeted",
            "push_notify_devices": " dev-a , dev-b , dev-a ,, ",
            "tools_enabled": false,
            "tool_rounds": "0030",
            "timezone": "-04:00",
        })
        .to_string();
        let (status, changed) = send(&fx.service, "POST", "/v1/settings", &fx.admin, &body).await;
        assert_eq!(status, StatusCode::OK, "{changed}");
        let listed = changed["changed"].as_array().expect("a changed list");
        for field in [
            "clock_format",
            "conversation_sort",
            "push_notify_scope",
            "push_notify_devices",
            "tools_enabled",
            "tool_rounds",
            "timezone",
        ] {
            assert!(
                listed.iter().any(|value| value == field),
                "{field} is not in the changed list: {changed}"
            );
        }

        // The spellings the form sent are stored as the spellings every reader
        // uses, so the record reads back what it offered.
        let after = read_settings(&fx.service).expect("the snapshot");
        assert_eq!(after["clock_format"], "12h", "the case is normalized");
        assert_eq!(after["push"]["scope"], "targeted");
        assert_eq!(
            after["push"]["devices"],
            serde_json::json!(["dev-a", "dev-b"]),
            "the list is trimmed and deduplicated"
        );
        assert_eq!(after["tools_enabled"], false);
        assert_eq!(after["tool_rounds"], 30, "the padding is dropped");
        assert_eq!(after["timezone"], "-04:00");
        let record = after["capabilities"].as_array().expect("a record");
        let entry = |key: &str| {
            record
                .iter()
                .find(|entry| entry["key"] == key)
                .unwrap_or_else(|| panic!("{key} is in the record"))
                .clone()
        };
        assert_eq!(entry("clock_format")["value"], "12h");
        assert_eq!(entry("conversation_sort")["value"], "day");
        assert_eq!(entry("push_notify_devices")["value"], "dev-a,dev-b");
        assert_eq!(entry("tool_rounds")["value"], "30");

        // One audit row, the device as the actor, every field it changed.
        let detail: String = fx
            .service
            .engine()
            .db()
            .with_conn(|conn| {
                conn.query_row(
                    "SELECT detail FROM audit_log WHERE action = 'settings.device_update'",
                    [],
                    |row| row.get(0),
                )
            })
            .expect("the audit row");
        for pair in [
            "clock_format=12h",
            "push_notify_scope=targeted",
            "push_notify_devices=dev-a,dev-b",
            "tool_rounds=30",
        ] {
            assert!(
                detail.contains(pair),
                "the audit row names {pair}: {detail}"
            );
        }
    }

    /// The long-job ceiling is a first-class device setting: the phone writes it
    /// with the same key the browser does, and reads it back by name.
    #[tokio::test]
    async fn the_goal_rounds_ceiling_is_written_and_echoed() {
        let fx = fixture();
        // The shipped default, before anything is written.
        let before = read_settings(&fx.service).expect("the snapshot");
        assert_eq!(
            before["goal_rounds_ceiling"],
            serde_json::json!(crate::tools::DEFAULT_GOAL_ROUNDS_CEILING),
            "the default ceiling is reported before a write"
        );
        assert!(
            accepted_settings().contains(&"goal_rounds_ceiling"),
            "POST /v1/settings accepts the key"
        );

        let (status, changed) = send(
            &fx.service,
            "POST",
            "/v1/settings",
            &fx.admin,
            r#"{"goal_rounds_ceiling":"30"}"#,
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{changed}");
        assert_eq!(
            changed["changed"],
            serde_json::json!(["goal_rounds_ceiling"])
        );

        let after = read_settings(&fx.service).expect("the snapshot");
        assert_eq!(after["goal_rounds_ceiling"], serde_json::json!(30));
        assert_eq!(
            fx.service
                .engine()
                .setting(crate::tools::SETTING_GOAL_ROUNDS_CEILING)
                .expect("readable"),
            Some("30".to_owned()),
            "the write lands on the row both surfaces read"
        );
        let record = after["capabilities"].as_array().expect("a record");
        let entry = record
            .iter()
            .find(|entry| entry["key"] == "goal_rounds_ceiling")
            .expect("the capability is in the record");
        assert_eq!(entry["value"], "30", "the record reads the same row");
        assert_eq!(entry["writable"], true);
    }

    #[tokio::test]
    async fn a_value_outside_a_setting_own_range_is_refused_by_name() {
        let fx = fixture();
        for (field, value, allowed) in [
            ("tool_rounds", "0", "1"),
            ("tool_rounds", "100000", "99999"),
            ("tool_rounds", "twelve", "whole number"),
            ("goal_rounds_ceiling", "0", "1"),
            ("goal_rounds_ceiling", "121", "120"),
            ("goal_rounds_ceiling", "sixty", "whole number"),
            ("clock_format", "13h", "12h"),
            ("push_notify_scope", "everyone", "origin"),
            ("conversation_sort", "sideways", "updated"),
            ("tools_enabled", "yes", "true or false"),
        ] {
            let body = serde_json::json!({ field: value }).to_string();
            let (status, answer) =
                send(&fx.service, "POST", "/v1/settings", &fx.admin, &body).await;
            assert_eq!(status, StatusCode::BAD_REQUEST, "{field}={value}: {answer}");
            assert_eq!(
                answer["code"], "settings_value_invalid",
                "{field}: {answer}"
            );
            assert!(
                answer["message"]
                    .as_str()
                    .unwrap_or_default()
                    .contains(allowed),
                "the refusal says what {field} accepts: {answer}"
            );
        }
        // A zone is checked by the zone parser, so it is named the same way.
        let (status, answer) = send(
            &fx.service,
            "POST",
            "/v1/settings",
            &fx.admin,
            r#"{"timezone":"Mars/Olympus"}"#,
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{answer}");
        assert!(
            answer["message"]
                .as_str()
                .unwrap_or_default()
                .contains("Mars/Olympus"),
            "the refusal quotes the value: {answer}"
        );
    }

    #[tokio::test]
    async fn one_bad_value_leaves_every_row_exactly_as_it_was() {
        let fx = fixture();
        let before = read_settings(&fx.service).expect("the snapshot");
        // A valid clock format beside an invalid scope: the body is refused whole.
        let (status, refused) = send(
            &fx.service,
            "POST",
            "/v1/settings",
            &fx.admin,
            r#"{"clock_format":"12h","push_notify_scope":"everyone","tool_rounds":"40"}"#,
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{refused}");
        assert_eq!(refused["code"], "settings_value_invalid");
        let after = read_settings(&fx.service).expect("the snapshot");
        assert_eq!(
            after["clock_format"], before["clock_format"],
            "nothing was written"
        );
        assert_eq!(
            after["tool_rounds"], before["tool_rounds"],
            "nothing was written"
        );
        let rows: i64 = fx
            .service
            .engine()
            .db()
            .with_conn(|conn| {
                conn.query_row(
                    "SELECT COUNT(*) FROM audit_log WHERE action = 'settings.device_update'",
                    [],
                    |row| row.get(0),
                )
            })
            .expect("the audit count");
        assert_eq!(rows, 0, "a refused write appends no audit row");
    }

    #[tokio::test]
    async fn an_unknown_field_is_refused_by_name_and_lists_the_accepted_ones() {
        let fx = fixture();
        let (status, refused) = send(
            &fx.service,
            "POST",
            "/v1/settings",
            &fx.admin,
            r#"{"sandbox":"read-only","permissions.sandbox_mode":"full"}"#,
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{refused}");
        assert_eq!(refused["code"], "settings_unknown_field");
        let message = refused["message"].as_str().expect("a message");
        assert!(
            message.contains("permissions.sandbox_mode"),
            "the refusal names the field: {message}"
        );
        assert!(
            message.contains("clock_format") && message.contains("conversation_sort"),
            "the refusal lists what it accepts: {message}"
        );
        // The read-only field is not offered here: it is listed by the record and
        // refused by its own code, which is a different answer from "unknown".
        assert!(
            !message.contains("workspace_path"),
            "the accepted list is the writable ones: {message}"
        );
        // The valid field in the same body was not written either.
        let after = read_settings(&fx.service).expect("the snapshot");
        assert_eq!(
            after["sandbox"], "read-only",
            "the fixture default is untouched"
        );
    }

    // -----------------------------------------------------------------------
    // The conversation list
    // -----------------------------------------------------------------------

    /// Four conversations with distinct titles, starts and last-touched stamps.
    fn seeded_conversations(fx: &Fixture) {
        let db = fx.service.engine().db().clone();
        db.with_conn(|conn| {
            for (id, title, created, updated) in [
                (
                    "conv-b",
                    "bravo",
                    "2026-10-01T10:00:00.000Z",
                    "2026-10-26T12:00:00.000Z",
                ),
                (
                    "conv-a",
                    "Alpha",
                    "2026-10-02T10:00:00.000Z",
                    "2026-10-24T12:00:00.000Z",
                ),
                (
                    "conv-d",
                    "delta",
                    "2026-10-03T10:00:00.000Z",
                    "2026-10-26T02:00:00.000Z",
                ),
                (
                    "conv-c",
                    "Charlie",
                    "2026-10-04T10:00:00.000Z",
                    "2026-10-25T12:00:00.000Z",
                ),
            ] {
                conn.execute(
                    "INSERT INTO chat_conversations (id, title, created_at, updated_at) \
                     VALUES (?1, ?2, ?3, ?4)",
                    rusqlite::params![id, title, created, updated],
                )?;
            }
            Ok(())
        })
        .expect("the conversations");
    }

    #[tokio::test]
    async fn the_device_list_honours_all_four_sort_modes() {
        let fx = fixture();
        seeded_conversations(&fx);
        let ids = |body: &serde_json::Value| -> Vec<String> {
            body["conversations"]
                .as_array()
                .expect("a list")
                .iter()
                .map(|row| row["id"].as_str().expect("an id").to_owned())
                .collect()
        };

        let (status, body) = send(&fx.service, "GET", "/v1/conversations", &fx.chat, "").await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["sort"], "updated", "the default mode is named");
        assert_eq!(ids(&body), vec!["conv-b", "conv-d", "conv-c", "conv-a"]);
        assert!(body["groups"].is_null(), "only the day mode groups");
        assert!(
            body["conversations"][0]["created_at"].is_string(),
            "the row carries when it started: {body}"
        );

        let (status, body) = send(
            &fx.service,
            "GET",
            "/v1/conversations?sort=created",
            &fx.chat,
            "",
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["sort"], "created");
        assert_eq!(ids(&body), vec!["conv-c", "conv-d", "conv-a", "conv-b"]);

        let (status, body) = send(
            &fx.service,
            "GET",
            "/v1/conversations?sort=title",
            &fx.chat,
            "",
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["sort"], "title");
        assert_eq!(
            ids(&body),
            vec!["conv-a", "conv-b", "conv-c", "conv-d"],
            "alphabetical ignores case"
        );

        // An unknown mode is the default, not a lost archive.
        let (status, body) = send(
            &fx.service,
            "GET",
            "/v1/conversations?sort=sideways",
            &fx.chat,
            "",
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["sort"], "updated");
        assert_eq!(ids(&body), vec!["conv-b", "conv-d", "conv-c", "conv-a"]);
    }

    #[tokio::test]
    async fn the_day_mode_groups_on_the_operators_clock() {
        let fx = fixture();
        seeded_conversations(&fx);
        // A fixed offset, so the day boundaries are the test's fact rather than
        // the host's. At -04:00 the 02:00Z stamp on the 26th is the 25th, 22:00.
        fx.service
            .engine()
            .set_setting(crate::zone::SETTING_TIMEZONE, "-04:00")
            .expect("the zone");
        let (status, body) = send(
            &fx.service,
            "GET",
            "/v1/conversations?sort=day",
            &fx.chat,
            "",
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["sort"], "day");
        let groups = body["groups"].as_array().expect("the day groups");
        let keys: Vec<&str> = groups
            .iter()
            .map(|group| group["key"].as_str().expect("a key"))
            .collect();
        assert_eq!(
            keys,
            vec!["2026-10-26", "2026-10-25", "2026-10-24"],
            "days descend, and the 02:00Z stamp is on the previous day at -04:00: {body}"
        );
        // Inside a day the order is `updated`, newest first.
        let first = groups[0]["conversations"].as_array().expect("a day");
        assert_eq!(first.len(), 1);
        assert_eq!(first[0]["id"], "conv-b");
        let second = groups[1]["conversations"].as_array().expect("a day");
        let second_ids: Vec<&str> = second
            .iter()
            .map(|row| row["id"].as_str().expect("an id"))
            .collect();
        assert_eq!(
            second_ids,
            vec!["conv-d", "conv-c"],
            "inside a day the order is `updated`, newest first"
        );
        for group in groups {
            assert!(
                group["label"]
                    .as_str()
                    .is_some_and(|label| !label.is_empty()),
                "every day has a heading: {group}"
            );
        }
        // And the flat list is still there, in the same order as the days.
        let flat: Vec<&str> = body["conversations"]
            .as_array()
            .expect("a list")
            .iter()
            .map(|row| row["id"].as_str().expect("an id"))
            .collect();
        assert_eq!(flat, vec!["conv-b", "conv-d", "conv-c", "conv-a"]);
    }

    #[tokio::test]
    async fn a_doubled_v1_prefix_is_a_typed_404() {
        let fx = fixture();
        let (status, body) = send(&fx.service, "POST", "/v1/v1/pair", "", "{}").await;
        assert_eq!(status, StatusCode::NOT_FOUND);
        assert_eq!(body["ok"], serde_json::json!(false));
        assert_eq!(body["code"], serde_json::json!("not_found"));
    }

    /// Two providers with catalogues, and the primary is the one that does *not*
    /// publish the model the picker is about to pin. This is the shape that made
    /// a phone's model tap a 400: `GET /v1/models` hands out `id` per row with the
    /// provider beside it, the app posts that bare `id` back, and the old check
    /// split a bare id against the primary.
    fn two_providers(engine: &crate::onboarding::SetupEngine) {
        let registry = r#"[
            {"id":"commandcode","name":"CommandCode","base_url":"https://cc.test/v1","key_ref":"env:CC"},
            {"id":"antigravity","name":"Antigravity","base_url":"https://ag.test","key_ref":"token:antigravity"}
        ]"#;
        engine
            .set_setting(crate::providers::SETTING_REGISTRY, registry)
            .expect("registry");
        engine
            .set_setting(crate::providers::SETTING_PRIMARY, "commandcode")
            .expect("primary");
        for (provider, models) in [
            ("commandcode", r#"["MiniMax-M3"]"#),
            ("antigravity", r#"["gemini-3-flash","gemini-3-pro"]"#),
        ] {
            engine
                .set_setting(
                    &crate::onboarding::SetupEngine::provider_catalog_key(provider),
                    models,
                )
                .expect("catalogue");
        }
    }

    /// A model two providers publish is not the caller's to guess.
    ///
    /// The Claude models are published by both the OAuth endpoint and the gateway.
    /// The bare id used to resolve to the primary silently, so a picker row for the
    /// OAuth one was billed to the gateway - and the account the operator had chosen
    /// was never touched. A month of one balance went into the other.
    ///
    /// So an ambiguous id is refused, and the refusal names the publishers.
    #[test]
    fn a_model_two_providers_publish_is_refused_rather_than_guessed() {
        let fx = fixture();
        let engine = fx.service.engine();
        let registry = r#"[
            {"id":"commandcode","name":"Gateway","base_url":"https://gateway.example/v1",
             "key_ref":"env:GATEWAY_KEY"},
            {"id":"claude","name":"OAuth","base_url":"https://oauth.example/v1",
             "key_ref":"env:OAUTH_KEY"}
        ]"#;
        engine
            .set_setting(crate::providers::SETTING_REGISTRY, registry)
            .expect("registry");
        engine
            .set_setting(crate::providers::SETTING_PRIMARY, "commandcode")
            .expect("primary");
        for (provider, models) in [
            ("commandcode", r#"["claude-sonnet-5-5","MiniMax-M3"]"#),
            ("claude", r#"["claude-sonnet-5-5"]"#),
        ] {
            engine
                .set_setting(
                    &crate::onboarding::SetupEngine::provider_catalog_key(provider),
                    models,
                )
                .expect("catalogue");
        }

        let refusal = resolve_model_value(engine, "claude-sonnet-5-5")
            .expect_err("an ambiguous id is refused");
        assert_eq!(refusal.code(), "model_invalid");
        let detail = format!("{refusal:?}");
        assert!(
            detail.contains("provider/model") && detail.contains("claude"),
            "the refusal names the shape it wants and the publishers: {detail}"
        );

        // The qualified form is what the caller meant, and it is stored as it was
        // written.
        assert_eq!(
            resolve_model_value(engine, "claude/claude-sonnet-5-5").expect("explicit pins"),
            "claude/claude-sonnet-5-5",
            "the provider the caller named is the provider that serves it"
        );
        // An id only one provider publishes is still fine bare.
        assert_eq!(
            resolve_model_value(engine, "MiniMax-M3").expect("one publisher"),
            "MiniMax-M3"
        );
    }

    #[test]
    fn a_bare_model_id_is_pinned_on_the_provider_that_publishes_it() {
        let fx = fixture();
        let engine = fx.service.engine();
        two_providers(engine);

        assert_eq!(
            resolve_model_value(engine, "gemini-3-flash").expect("the row's own id pins"),
            "antigravity/gemini-3-flash",
            "a bare id resolves to the catalogue that publishes it, not to the primary"
        );
        // The explicit form is unchanged, and is stored the same way.
        assert_eq!(
            resolve_model_value(engine, "antigravity/gemini-3-flash").expect("explicit pins"),
            "antigravity/gemini-3-flash"
        );
        // A model the primary publishes stays bare: a split already lands on the
        // primary, so rewriting it would change a value that is already right.
        assert_eq!(
            resolve_model_value(engine, "MiniMax-M3").expect("primary pins"),
            "MiniMax-M3"
        );

        // An id nothing publishes is refused, and the refusal says what to do
        // rather than dumping the catalogue into an error line.
        let refusal = resolve_model_value(engine, "gemini-9-typo").expect_err("refused");
        assert_eq!(refusal.code(), "model_invalid");
        // `DeviceError` has no `Display`; its `Debug` carries the message.
        let detail = format!("{refusal:?}");
        assert!(
            detail.contains("provider/model"),
            "the refusal names the shape it wants: {detail}"
        );
        assert!(
            !detail.contains("gemini-3-pro"),
            "the refusal does not paste a 93-model catalogue: {detail}"
        );
    }

    #[test]
    fn a_bare_id_two_providers_publish_needs_the_provider_named() {
        let fx = fixture();
        let engine = fx.service.engine();
        // Three providers, and the id lives in the two that are *not* the
        // primary: the primary-wins rule below must not be what answers this.
        let registry = r#"[
            {"id":"commandcode","name":"CommandCode","base_url":"https://cc.test/v1","key_ref":"env:CC"},
            {"id":"antigravity","name":"Antigravity","base_url":"https://ag.test","key_ref":"token:antigravity"},
            {"id":"claude","name":"Claude","base_url":"https://api.anthropic.test/v1","key_ref":"token:claude"}
        ]"#;
        engine
            .set_setting(crate::providers::SETTING_REGISTRY, registry)
            .expect("registry");
        engine
            .set_setting(crate::providers::SETTING_PRIMARY, "commandcode")
            .expect("primary");
        for (provider, models) in [
            ("commandcode", r#"["MiniMax-M3","shared-model"]"#),
            ("antigravity", r#"["gemini-3-flash","shared-model"]"#),
            ("claude", r#"["claude-opus-5","shared-model"]"#),
        ] {
            engine
                .set_setting(
                    &crate::onboarding::SetupEngine::provider_catalog_key(provider),
                    models,
                )
                .expect("catalogue");
        }

        // Three providers publish it, the primary among them, and the pin has to
        // name which endpoint it means instead of guessing.
        //
        // This used to assert that the primary wins. The test's own name and its
        // own comment said the opposite - "must not be what answers this" - and the
        // assertion said the primary wins anyway. The code was then made to match
        // the assertion.
        //
        // The cost was a wrong BILL rather than a wrong answer: the Claude models
        // are published by both the OAuth endpoint and the gateway, so a picker row
        // for the OAuth one was resolved to the gateway, and every turn was billed
        // there while the account the operator had chosen was never touched.
        let refusal = resolve_model_value(engine, "shared-model").expect_err("ambiguous");
        assert_eq!(refusal.code(), "model_invalid");
        let message = format!("{refusal:?}");
        assert!(
            message.contains("antigravity")
                && message.contains("claude")
                && message.contains("commandcode"),
            "every publisher is named: {message}"
        );

        // Take it out of the primary and two providers are left saying the same
        // id. The pin still has to name which endpoint it means.
        engine
            .set_setting(
                &crate::onboarding::SetupEngine::provider_catalog_key("commandcode"),
                r#"["MiniMax-M3"]"#,
            )
            .expect("catalogue");
        let refusal = resolve_model_value(engine, "shared-model").expect_err("ambiguous");
        assert_eq!(refusal.code(), "model_invalid");
        let message = format!("{refusal:?}");
        assert!(
            message.contains("antigravity") && message.contains("claude"),
            "both publishers are named: {message}"
        );

        // Naming the provider is the way through it.
        assert_eq!(
            resolve_model_value(engine, "antigravity/shared-model").expect("explicit wins"),
            "antigravity/shared-model"
        );
    }

    #[test]
    fn a_daemon_with_no_probe_still_takes_a_model_at_face_value() {
        let fx = fixture();
        let engine = fx.service.engine();
        // Registry written, catalogues never probed. The endpoint is the
        // authority until it has said otherwise, so a pin is accepted and no
        // provider can be invented for it.
        let registry = r#"[
            {"id":"commandcode","name":"CommandCode","base_url":"https://cc.test/v1","key_ref":"env:CC"}
        ]"#;
        engine
            .set_setting(crate::providers::SETTING_REGISTRY, registry)
            .expect("registry");
        assert_eq!(
            resolve_model_value(engine, "whatever-model").expect("accepted"),
            "whatever-model",
            "nothing was measured, so nothing is claimed: the value is stored as written"
        );
    }

    /// A turn may name its model. The note sync uses that to run enrichment on
    /// its own model without moving the daemon default. The name is checked
    /// against that provider's probe, so a typo is refused by field-like code
    /// rather than answered on the default in silence.
    #[test]
    fn a_turn_model_is_qualified_and_checked_against_the_probe() {
        let fx = fixture();
        let engine = fx.service.engine();
        let registry = r#"[
            {"id":"cmc","name":"CommandCode","base_url":"https://cc.test/v1","key_ref":"env:CC"}
        ]"#;
        engine
            .set_setting(crate::providers::SETTING_REGISTRY, registry)
            .expect("registry");
        engine
            .set_setting(crate::providers::SETTING_PRIMARY, "cmc")
            .expect("primary");
        engine
            .set_setting(
                &crate::onboarding::SetupEngine::provider_catalog_key("cmc"),
                r#"["MiniMaxAI/MiniMax-M3"]"#,
            )
            .expect("catalogue");

        assert_eq!(
            resolve_turn_model(engine, "MiniMaxAI/MiniMax-M3").expect("published"),
            "cmc/MiniMaxAI/MiniMax-M3"
        );
        let refusal = resolve_turn_model(engine, "MiniMaxAI/not-a-model").expect_err("unpublished");
        assert_eq!(refusal.code(), "model_not_in_probe");
    }

    /// A gateway that resells models names them `publisher/model`, and two of
    /// those heads (`deepseek`, `minimax`) are provider ids on this daemon. A
    /// picker row carrying one of those ids was refused as though the publisher
    /// were the endpoint. The catalogue decides which reading is real.
    #[test]
    fn a_slash_qualified_model_id_beats_a_provider_that_shares_its_head() {
        let fx = fixture();
        let engine = fx.service.engine();
        let registry = r#"[
            {"id":"cmc","name":"CommandCode","base_url":"https://cc.test/v1","key_ref":"env:CC"},
            {"id":"deepseek","name":"DeepSeek","base_url":"https://ds.test","key_ref":"env:DS"}
        ]"#;
        engine
            .set_setting(crate::providers::SETTING_REGISTRY, registry)
            .expect("registry");
        engine
            .set_setting(crate::providers::SETTING_PRIMARY, "cmc")
            .expect("primary");
        for (provider, models) in [
            (
                "cmc",
                r#"["deepseek/deepseek-v4-flash","deepseek/deepseek-v4-pro"]"#,
            ),
            ("deepseek", r#"["deepseek-flash","deepseek-v4-pro"]"#),
        ] {
            engine
                .set_setting(
                    &crate::onboarding::SetupEngine::provider_catalog_key(provider),
                    models,
                )
                .expect("catalogue");
        }

        // The row the picker drew: one model id, published by cmc, whose head is
        // also a provider id. It pins on the provider that publishes it.
        assert_eq!(
            resolve_model_value(engine, "deepseek/deepseek-v4-flash").expect("the row pins"),
            "cmc/deepseek/deepseek-v4-flash"
        );
        // A pin whose tail the head provider really publishes keeps its old
        // meaning: `deepseek` owns `deepseek-v4-pro`, so that reading stands.
        assert_eq!(
            resolve_model_value(engine, "deepseek/deepseek-v4-pro").expect("explicit wins"),
            "deepseek/deepseek-v4-pro"
        );
        // The fully-qualified form is how a caller names the endpoint itself.
        assert_eq!(
            resolve_model_value(engine, "cmc/deepseek/deepseek-v4-flash").expect("qualified"),
            "cmc/deepseek/deepseek-v4-flash"
        );
    }

    /// When two providers publish the same slash-qualified id and neither is the
    /// primary, the pin has to name the endpoint. Naming `provider/model` is not
    /// enough here, because the head is already the publisher, so the refusal
    /// says the form that does work.
    #[test]
    fn a_slash_qualified_id_two_providers_publish_names_the_endpoint() {
        let fx = fixture();
        let engine = fx.service.engine();
        let registry = r#"[
            {"id":"cmc","name":"CommandCode","base_url":"https://cc.test/v1","key_ref":"env:CC"},
            {"id":"mirror","name":"Mirror","base_url":"https://mirror.test/v1","key_ref":"env:MR"},
            {"id":"deepseek","name":"DeepSeek","base_url":"https://ds.test","key_ref":"env:DS"}
        ]"#;
        engine
            .set_setting(crate::providers::SETTING_REGISTRY, registry)
            .expect("registry");
        engine
            .set_setting(crate::providers::SETTING_PRIMARY, "deepseek")
            .expect("primary");
        for (provider, models) in [
            ("cmc", r#"["minimax/minimax-m3.1-flash"]"#),
            ("mirror", r#"["minimax/minimax-m3.1-flash"]"#),
            ("deepseek", r#"["deepseek-flash"]"#),
        ] {
            engine
                .set_setting(
                    &crate::onboarding::SetupEngine::provider_catalog_key(provider),
                    models,
                )
                .expect("catalogue");
        }

        let refusal =
            resolve_model_value(engine, "minimax/minimax-m3.1-flash").expect_err("ambiguous");
        assert_eq!(refusal.code(), "model_invalid");
        let message = format!("{refusal:?}");
        assert!(
            message.contains("cmc") && message.contains("mirror"),
            "both publishers are named: {message}"
        );
        assert!(
            message.contains("provider/minimax/minimax-m3.1-flash"),
            "the refusal names the form that disambiguates: {message}"
        );

        // And the form it named works.
        assert_eq!(
            resolve_model_value(engine, "cmc/minimax/minimax-m3.1-flash").expect("pins"),
            "cmc/minimax/minimax-m3.1-flash"
        );
    }

    // -----------------------------------------------------------------------
    // Harness runs
    // -----------------------------------------------------------------------

    /// Send one request and return the status and the response headers, without
    /// reading the body. The SSE route never ends its body, so a test that read
    /// it would wait for a disconnect that is not going to come.
    async fn send_head(
        service: &DeviceService,
        method: &str,
        path: &str,
        token: &str,
    ) -> (StatusCode, axum::http::HeaderMap) {
        let mut builder = axum::http::Request::builder().method(method).uri(path);
        if !token.is_empty() {
            builder = builder.header("authorization", format!("Bearer {token}"));
        }
        let request = builder.body(Body::from(String::new())).expect("request");
        let response = service.router().oneshot(request).await.expect("router");
        (response.status(), response.headers().clone())
    }

    /// Register one run in the process-wide registry and return its id.
    ///
    /// The route tests read the same table the daemon reads, so the record is
    /// made the way the tool makes one rather than fabricated.
    fn a_registered_run(marker: &str, finish_as: Option<crate::harness_runs::RunStatus>) -> String {
        let id = crate::harness_runs::start(
            "dsh",
            &format!("route test {marker}"),
            Some("conversation-route".to_owned()),
            Some("turn-route".to_owned()),
            600,
        );
        crate::harness_runs::append_stdout(&id, b"compiling\n");
        crate::harness_runs::append_stderr(&id, b"a warning\n");
        if let Some(status) = finish_as {
            crate::harness_runs::finish(&id, status, Some(0));
        }
        id
    }

    /// The list route answers the documented shape: one item per run, newest
    /// first, with `running` counting the runs that have not ended.
    #[tokio::test]
    async fn the_harness_run_list_answers_its_documented_shape() {
        let fx = fixture();
        let marker = "list-shape-marker";
        let id = a_registered_run(marker, None);

        let (status, body) = send(&fx.service, "GET", "/v1/harness/runs", &fx.chat, "").await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["ok"], serde_json::json!(true));

        let runs = body["runs"].as_array().expect("runs is an array");
        let item = runs
            .iter()
            .find(|run| run["id"] == serde_json::json!(id))
            .unwrap_or_else(|| panic!("the registered run is listed: {body}"));

        let mut keys: Vec<&str> = item
            .as_object()
            .expect("an object")
            .keys()
            .map(String::as_str)
            .collect();
        keys.sort_unstable();
        assert_eq!(
            keys,
            [
                "elapsed_ms",
                "exit_code",
                "finished_at",
                "harness",
                "id",
                "silent_ms",
                "stalled",
                "started_at",
                "status",
                "task",
            ],
            "the list item carries exactly the documented fields"
        );
        assert_eq!(item["status"], serde_json::json!("queued"));
        assert_eq!(item["harness"], serde_json::json!("dsh"));
        assert_eq!(item["stalled"], serde_json::json!(false));
        assert!(
            item["task"]
                .as_str()
                .is_some_and(|task| task.contains(marker))
        );

        // Newest first. Other tests register runs in the same process while this
        // one runs, so the order is asserted over the whole list rather than by
        // assuming this run is the head of it.
        let stamps: Vec<&str> = runs
            .iter()
            .map(|run| run["started_at"].as_str().unwrap_or_default())
            .collect();
        let mut descending = stamps.clone();
        descending.sort_unstable_by(|left, right| right.cmp(left));
        assert_eq!(stamps, descending, "the list is newest first: {body}");

        // `running` is the number of listed runs that have not ended.
        let live = runs
            .iter()
            .filter(|run| {
                !matches!(
                    run["status"].as_str().unwrap_or_default(),
                    "succeeded" | "failed" | "timed_out" | "killed"
                )
            })
            .count();
        assert_eq!(body["running"], serde_json::json!(live));

        crate::harness_runs::finish(&id, crate::harness_runs::RunStatus::Succeeded, Some(0));
    }

    /// The detail route carries the two tails and the deadline as well.
    #[tokio::test]
    async fn the_harness_run_detail_carries_the_tails_and_the_deadline() {
        let fx = fixture();
        let id = a_registered_run("detail-shape-marker", None);

        let (status, body) = send(
            &fx.service,
            "GET",
            &format!("/v1/harness/runs/{id}"),
            &fx.chat,
            "",
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["ok"], serde_json::json!(true));
        let run = &body["run"];
        assert_eq!(run["id"], serde_json::json!(id));
        assert_eq!(run["stdout"], serde_json::json!("compiling\n"));
        assert_eq!(run["stderr"], serde_json::json!("a warning\n"));
        assert_eq!(run["timeout_secs"], serde_json::json!(600));
        assert_eq!(
            run["conversation_id"],
            serde_json::json!("conversation-route")
        );
        assert_eq!(run["turn_id"], serde_json::json!("turn-route"));
        assert!(run["started_at"].as_str().is_some());

        crate::harness_runs::finish(&id, crate::harness_runs::RunStatus::Succeeded, Some(0));
    }

    /// An id the registry never held is a named 404, not an empty body.
    #[tokio::test]
    async fn an_unknown_harness_run_is_a_named_404() {
        let fx = fixture();
        let (status, body) = send(
            &fx.service,
            "GET",
            "/v1/harness/runs/no-such-run",
            &fx.chat,
            "",
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND);
        assert_eq!(body["code"], serde_json::json!("harness_run_unknown"));

        let (status, body) = send(
            &fx.service,
            "POST",
            "/v1/harness/runs/no-such-run/kill",
            &fx.admin,
            "",
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
        assert_eq!(body["code"], serde_json::json!("harness_run_unknown"));
    }

    /// A finished run cannot be killed, and the refusal says it already ended.
    #[tokio::test]
    async fn killing_a_finished_harness_run_is_a_conflict() {
        let fx = fixture();
        let id = a_registered_run(
            "finished-kill-marker",
            Some(crate::harness_runs::RunStatus::Succeeded),
        );

        let (status, body) = send(
            &fx.service,
            "POST",
            &format!("/v1/harness/runs/{id}/kill"),
            &fx.admin,
            "",
        )
        .await;
        assert_eq!(status, StatusCode::CONFLICT, "{body}");
        assert_eq!(body["code"], serde_json::json!("harness_run_finished"));
        assert!(
            body["message"]
                .as_str()
                .is_some_and(|message| message.contains("succeeded")),
            "the refusal names how it ended: {body}"
        );
    }

    /// Killing a live run records the intent and answers the run as it stands.
    /// A chat token cannot do it: stopping work is an administrative act.
    #[tokio::test]
    async fn killing_a_live_harness_run_answers_the_snapshot() {
        let fx = fixture();
        let id = a_registered_run("live-kill-marker", None);

        let (status, body) = send(
            &fx.service,
            "POST",
            &format!("/v1/harness/runs/{id}/kill"),
            &fx.chat,
            "",
        )
        .await;
        assert_eq!(
            status,
            StatusCode::FORBIDDEN,
            "a chat-only device cannot stop work: {body}"
        );
        assert_eq!(body["code"], serde_json::json!("scope_denied"));

        let (status, body) = send(
            &fx.service,
            "POST",
            &format!("/v1/harness/runs/{id}/kill"),
            &fx.admin,
            "",
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["run"]["id"], serde_json::json!(id));
        assert_eq!(body["run"]["status"], serde_json::json!("killed"));
        assert!(body["run"]["finished_at"].as_str().is_some());
    }

    /// The event stream speaks the framing the turn stream speaks, and refuses
    /// a caller with no token before any of it is opened.
    #[tokio::test]
    async fn the_harness_event_stream_is_an_authenticated_sse_route() {
        let fx = fixture();

        let (status, _) = send_head(&fx.service, "GET", "/v1/harness/events", "").await;
        assert_eq!(status, StatusCode::UNAUTHORIZED);

        let (status, headers) = send_head(&fx.service, "GET", "/v1/harness/events", &fx.chat).await;
        assert_eq!(status, StatusCode::OK);
        let content_type = headers
            .get("content-type")
            .and_then(|value| value.to_str().ok())
            .unwrap_or_default();
        assert!(
            content_type.starts_with("text/event-stream"),
            "the stream is an event stream: {content_type}"
        );
    }

    /// The conversation read carries the receipt the footer draws under an
    /// answer: the model that replied, and an accounting object with the
    /// measured numbers. Before this the payload named no model at all, so a
    /// reopened chat could not say which model answered no matter what else it
    /// knew, and the footer's context reading was blank on the phone.
    #[tokio::test]
    async fn a_conversation_read_carries_the_model_and_the_receipt() {
        use crate::web::chat;
        let fx = fixture();
        let db = fx.service.engine().db();
        let conversation = chat::create_conversation(db).expect("conversation");
        let answer = chat::append_answer(db, &conversation, "ds/deepseek-v4-flash", Some(128_000))
            .expect("answer row");
        let tools = [
            chat::ToolRecord {
                name: "run_command".to_owned(),
                arguments: "{}".to_owned(),
                output: "ok".to_owned(),
                is_error: false,
                asked: None,
            },
            chat::ToolRecord {
                name: "read_skill".to_owned(),
                arguments: r#"{"key":"pdf"}"#.to_owned(),
                output: "body".to_owned(),
                is_error: false,
                asked: None,
            },
        ];
        chat::settle(
            db,
            &answer,
            "the reply",
            None,
            &tools,
            None,
            chat::Accounting {
                prompt_tokens: Some(1_000),
                completion_tokens: Some(500),
                cached_tokens: Some(2_000),
                duration_ms: Some(4_200),
                rounds: Some(3),
                context_tokens: Some(96_000),
                capped: None,
                wrapped_up: None,
            },
        )
        .expect("settle");

        let (status, body) = send(
            &fx.service,
            "GET",
            &format!("/v1/conversations/{conversation}"),
            &fx.chat,
            "",
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        let row = &body["messages"][0];
        assert_eq!(row["model"], serde_json::json!("ds/deepseek-v4-flash"));
        assert_eq!(row["accounting"]["prompt_tokens"], serde_json::json!(1_000));
        assert_eq!(
            row["accounting"]["completion_tokens"],
            serde_json::json!(500)
        );
        assert_eq!(row["accounting"]["cached_tokens"], serde_json::json!(2_000));
        assert_eq!(row["accounting"]["duration_ms"], serde_json::json!(4_200));
        assert_eq!(row["accounting"]["rounds"], serde_json::json!(3));
        // The context reading the turn loop measured. It used to stop at the
        // signal and leave this NULL on every phone turn.
        assert_eq!(
            row["accounting"]["context_tokens"],
            serde_json::json!(96_000)
        );
        assert_eq!(
            row["accounting"]["context_window"],
            serde_json::json!(128_000)
        );

        // No price is declared, so no cost is claimed. A daemon that invented
        // one would put a confident dollar figure under every answer.
        assert_eq!(row["accounting"]["cost_usd"], serde_json::json!(null));

        // Declaring a price turns the same row into a costed one.
        crate::web::store::settings_put(
            db,
            crate::web::pricing::SETTING_PRICES,
            r#"{"deepseek-v4-flash":{"input":0.10,"output":0.40,"cache":0.02}}"#,
        )
        .expect("price row");
        let (status, body) = send(
            &fx.service,
            "GET",
            &format!("/v1/conversations/{conversation}"),
            &fx.chat,
            "",
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        let cost = body["messages"][0]["accounting"]["cost_usd"]
            .as_f64()
            .expect("a declared price produces a number");
        // 1k prompt with 1k of the 2k cached claim clamped... the cached count
        // exceeds the prompt here, so the clamp applies and the whole prompt
        // bills at the cache rate: 1000/1e6*0.02 + 500/1e6*0.40.
        assert!(cost > 0.0 && cost < 0.001, "a real but tiny charge: {cost}");
        // The session total covers the one priced answer.
        assert_eq!(body["totals"]["priced_answers"], serde_json::json!(1));
        assert!(body["totals"]["session_cost_usd"].as_f64().is_some());
    }
    #[tokio::test]
    async fn skill_audit_creates_a_report_conversation_and_requires_admin() {
        let fx = fixture();
        let library = fx._dir.path().join("skills");
        std::fs::create_dir_all(&library).unwrap();
        for (key, description) in [
            (
                "openscreens-build",
                "Build the OpenScreens iOS app for a physical device using Xcode.",
            ),
            (
                "openscreens-deploy",
                "Builds the OpenScreens iOS app for a physical device using Xcode.",
            ),
        ] {
            let directory = library.join(key);
            std::fs::create_dir_all(&directory).unwrap();
            std::fs::write(
                directory.join(crate::skills::FILE_NAME),
                format!("---\nname: {key}\ndescription: {description}\n---\n\nbody\n"),
            )
            .unwrap();
        }
        fx.service
            .engine()
            .set_setting(crate::skills::SETTING_DIR, &library.to_string_lossy())
            .unwrap();

        let (status, body) = send(&fx.service, "POST", "/v1/skills/audit", &fx.chat, "").await;
        assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
        assert_eq!(body["code"], serde_json::json!("scope_denied"));

        let (status, body) = send(&fx.service, "POST", "/v1/skills/audit", &fx.admin, "").await;
        assert_eq!(status, StatusCode::CREATED, "{body}");
        let id = body["conversation_id"]
            .as_str()
            .expect("the audit opens a conversation");
        assert!(
            body["title"]
                .as_str()
                .unwrap_or_default()
                .starts_with("Skill audit - ")
        );
        assert_eq!(body["summary"]["duplicates"], serde_json::json!(1));
        assert!(
            body["report"]
                .as_str()
                .is_some_and(|report| report.contains("## Consolidation plan")
                    && report.contains("## Cleanup plan"))
        );

        let db = fx.service.engine().db();
        let (title, messages): (String, Vec<(String, String)>) = db
            .with_conn(|conn| {
                let title: String = conn.query_row(
                    "SELECT title FROM chat_conversations WHERE id = ?1",
                    rusqlite::params![id],
                    |row| row.get(0),
                )?;
                let mut statement = conn.prepare(
                    "SELECT role, body FROM chat_messages WHERE conversation_id = ?1 ORDER BY rowid",
                )?;
                let rows = statement
                    .query_map(rusqlite::params![id], |row| Ok((row.get(0)?, row.get(1)?)))?
                    .collect::<Result<Vec<_>, _>>()?;
                Ok((title, rows))
            })
            .unwrap();
        assert!(title.starts_with("Skill audit - "), "{title}");
        assert_eq!(messages.len(), 2);
        assert_eq!(messages[0].0, "user");
        assert_eq!(messages[1].0, "assistant");
        assert!(messages[1].1.contains("# Skill library audit"));
        assert!(messages[1].1.contains("openscreens-build"));
        let audited: i64 = db
            .with_conn(|conn| {
                conn.query_row(
                    "SELECT COUNT(*) FROM audit_log WHERE action = 'skills.audit'",
                    [],
                    |row| row.get(0),
                )
            })
            .unwrap();
        assert_eq!(audited, 1);
        // The audit is read-only: both skill files still exist.
        assert!(library.join("openscreens-build").exists());
        assert!(library.join("openscreens-deploy").exists());
    }
}
