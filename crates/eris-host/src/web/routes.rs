//! The wizard and dashboard handlers.
//!
//! Two response modes, one handler each. A request is answered as HTML when its
//! `Accept` header names `text/html` (which is what a browser sends for a form
//! post), and as JSON otherwise (which is what `curl` sends). That is what makes
//! the page progressive: a browser gets a 303 to the next step, `curl` gets the
//! documented `{ok:true}` body, and both come from the same validation code.
//!
//! A failed POST is never a redirect. The browser gets the same page back with
//! status 400, the message in an `aria-live` region, and `autofocus` on the field
//! that failed; an API client gets `{ok:false, field, code, message}`.

use std::collections::BTreeMap;

use std::convert::Infallible;
use std::io::Read as _;

use axum::body::Body;
use axum::extract::FromRequest;
use axum::extract::multipart::Multipart;
use axum::extract::{DefaultBodyLimit, Extension, Path, State};
use axum::http::{HeaderMap, HeaderValue, StatusCode, Uri, header};
use axum::response::sse::{Event as SseEvent, KeepAlive as SseKeepAlive, Sse};
use axum::response::{Html, IntoResponse, Response};
use axum::routing::{get, post};
use tokio_stream::wrappers::UnboundedReceiverStream;

use crate::admin::{
    AppState, ROUTE_ACCOUNTS_CONNECT, ROUTE_ACCOUNTS_DISCONNECT, ROUTE_ACCOUNTS_REGISTER,
    ROUTE_ACCOUNTS_VERIFY, ROUTE_ACTIVITY, ROUTE_BACKUPS, ROUTE_BACKUPS_CREATE,
    ROUTE_BACKUPS_RESTORE, ROUTE_CHAT, ROUTE_CHAT_ANSWER, ROUTE_CHAT_ATTACHMENTS, ROUTE_CHAT_CLEAR,
    ROUTE_CHAT_COMPRESS, ROUTE_CHAT_DELETE, ROUTE_CHAT_FILE, ROUTE_CHAT_ID, ROUTE_CHAT_LIVE,
    ROUTE_CHAT_MODE, ROUTE_CHAT_NEW, ROUTE_CHAT_SEND, ROUTE_CHAT_SESSIONS, ROUTE_CHAT_SORT,
    ROUTE_CHAT_WORKSPACE, ROUTE_DASHBOARD, ROUTE_DASHBOARD_PROCESS_KILL, ROUTE_DEVICE_REMOVE,
    ROUTE_DEVICES, ROUTE_ENV, ROUTE_ENV_DELETE, ROUTE_JOB_CANCEL, ROUTE_LEARNING,
    ROUTE_LEARNING_CURATOR, ROUTE_LEARNING_SAVE, ROUTE_LEARNING_SKILL, ROUTE_LOGIN, ROUTE_LOGOUT,
    ROUTE_PROJECTS, ROUTE_PROJECTS_ASSIGN, ROUTE_ROSTER, ROUTE_ROSTER_DELETE, ROUTE_ROSTER_SAVE,
    ROUTE_ROSTER_TOGGLE, ROUTE_SEARCH, ROUTE_SECURITY, ROUTE_SESSION, ROUTE_SESSIONS,
    ROUTE_SETTINGS, ROUTE_SETTINGS_AUX, ROUTE_SETTINGS_DELIVERY, ROUTE_SETTINGS_DEVICE,
    ROUTE_SETTINGS_FULL_ACCESS, ROUTE_SETTINGS_GREETING, ROUTE_SETTINGS_HARNESS_COMPLETE,
    ROUTE_SETTINGS_HARNESS_LOGOUT, ROUTE_SETTINGS_HARNESS_START, ROUTE_SETTINGS_JOBS,
    ROUTE_SETTINGS_LEARNING, ROUTE_SETTINGS_MCP, ROUTE_SETTINGS_MEMORY, ROUTE_SETTINGS_PERMISSIONS,
    ROUTE_SETTINGS_PERSONA, ROUTE_SETTINGS_PROVIDER, ROUTE_SETTINGS_PROVIDERS,
    ROUTE_SETTINGS_PROVIDERS_ADD, ROUTE_SETTINGS_PROVIDERS_DELETE, ROUTE_SETTINGS_PROVIDERS_EDIT,
    ROUTE_SETTINGS_PROVIDERS_PROBE, ROUTE_SETTINGS_PUSH, ROUTE_SETTINGS_QUOTA,
    ROUTE_SETTINGS_REASONING, ROUTE_SETTINGS_RESTART, ROUTE_SETTINGS_SCHEDULES,
    ROUTE_SETTINGS_SEARCH, ROUTE_SETTINGS_SKILLS, ROUTE_SETTINGS_STANDING, ROUTE_SETTINGS_STEWARD,
    ROUTE_SETTINGS_STREAMING, ROUTE_SETTINGS_TIMEZONE, ROUTE_SETTINGS_TOOLS, ROUTE_SETTINGS_UPDATE,
    ROUTE_SETTINGS_UPDATE_APPLY, ROUTE_SETTINGS_UPDATE_CHECK, ROUTE_SETTINGS_UPDATE_PROGRESS,
    ROUTE_SETTINGS_WORKSPACE, ROUTE_SIDEBAR, ROUTE_SKILLS, ROUTE_SKILLS_DELETE,
    ROUTE_SKILLS_RESTORE, ROUTE_SKILLS_SAVE, ROUTE_TRIGGERS, ROUTE_TRIGGERS_DELETE,
    ROUTE_TRIGGERS_SAVE, ROUTE_TRIGGERS_TOGGLE, ROUTE_WORKBOARD, ROUTE_WORKBOARD_ADD,
    ROUTE_WORKBOARD_ITEM, VERSION, session_path,
};
use crate::auth::{AuthStore, PairingService};
use crate::backup::BackupError;
use crate::error::{ApiError, RequestId};
use crate::onboarding::{
    OnboardingError, PermissionError, Permissions, SETTING_MODEL, SETTING_PROVIDER_BASE_URL,
    SETTING_PROVIDER_KEY_REF, SETTING_PROVIDER_PROBED_AT, SETTING_WORKSPACE, Step, Wizard, session,
    workspace,
};
use crate::persona::{MAX_PERSONA_BYTES, SETTING_PERSONA_ENABLED, character_count};
use crate::web::backups;
use crate::web::chat;
use crate::web::proxy::ClientContext;
use crate::web::store;
use crate::web::templates::{
    ActivityView, Attachment as ChatAttachment, BackupsView, ChatLine, ChatView, DEVICE_NAME_LIMIT,
    DashboardView, DeviceRow, DevicesView, EnvRow, EnvView, FormError, IssuedCodeView,
    LearningView, MintedToken, RosterDraft, RosterView, SearchView, SessionDetailView,
    SessionsView, SettingsGroup, SettingsView, SetupView, SkillEditor, SkillsView, TriggerDraft,
    TriggersView, UpdateCard, WorkView, activity_page, backups_page, chat_page, dashboard_page,
    devices_page, env_page, error_page, learning_page, login_page, roster_page, search_page,
    session_page, sessions_page, settings_page, setup_page, skills_page, triggers_page, type_badge,
    workboard_page,
};
use crate::web::wallpaper;

/// The client context the middleware attached, or a plain direct context when a
/// test drives a handler without it.
///
/// The real router always attaches one; this keeps a handler honest about the
/// case where it did not, instead of panicking on an extractor.
fn context_of(context: Option<Extension<ClientContext>>) -> ClientContext {
    match context {
        Some(Extension(context)) => context,
        None => ClientContext::default(),
    }
}

/// The upload ceiling for one form post. Every field is a short string.
const MAX_BODY_BYTES: usize = 16 * 1024;

/// The ceiling on one skill edit's form body.
///
/// The semantic cap is [`crate::skills::MAX_SKILL_BYTES`], checked on the decoded
/// text; this one pads for form encoding, which can spend three bytes per byte.
const SKILL_FORM_BYTES: usize = 3 * crate::skills::MAX_SKILL_BYTES as usize + 8 * 1024;

/// The roster form's ceiling.
///
/// One brief is capped at 4,000 characters and a character is at most three bytes
/// in this form, so the body ceiling is that many bytes plus room for the other
/// five fields and the encoding overhead. A body over this is refused with the
/// ceiling named, rather than arriving truncated.
const ROSTER_FORM_BYTES: usize = 4 * crate::roster::MAX_INSTRUCTIONS_CHARS + 8 * 1024;

/// The trigger form's ceiling: one prompt, at three bytes a character at worst.
const TRIGGER_FORM_BYTES: usize = 3 * crate::trigger::MAX_PROMPT_CHARS + 8 * 1024;

/// The ceiling on one chat send: every attachment the turn may carry, plus the
/// multipart framing and the text fields around them.
const CHAT_BODY_BYTES: usize = chat::MAX_ATTACHMENT_TOTAL_BYTES + 8 * 1024 * 1024;

/// The wizard routes. Registered before the ready gate, because onboarding has to
/// be reachable while the daemon is in `setup`.
pub fn setup_routes() -> axum::Router<AppState> {
    axum::Router::new()
        .route("/setup", get(wizard))
        .route("/setup/claim", post(claim))
        .route("/setup/provider", post(provider))
        .route("/setup/models", post(models))
        .route("/setup/permissions", post(permissions))
        .route("/setup/workspace", post(workspace))
        .route("/setup/device", post(device))
        .route("/setup/finish", post(finish))
}

/// The dashboard routes. Every one of them sits behind the ready gate, which the
/// admin router applies before merging this group.
///
/// `/login` is here rather than in the wizard group on purpose: signing in is
/// only meaningful once the wizard is closed, and before `ready` the claim form
/// is the surface that owns the credential.
pub fn dashboard_routes() -> axum::Router<AppState> {
    axum::Router::new()
        .route(ROUTE_LOGIN, get(login_form).post(login))
        .route(ROUTE_LOGOUT, post(logout))
        .route(ROUTE_DASHBOARD, get(dashboard))
        .route(ROUTE_SETTINGS, get(settings))
        .route(ROUTE_SECURITY, get(security).post(save_credential))
        .route(ROUTE_SETTINGS_DEVICE, post(save_device_listen))
        .route(ROUTE_SETTINGS_PROVIDER, post(save_provider))
        .route(ROUTE_SETTINGS_WORKSPACE, post(save_workspace))
        .route(ROUTE_SETTINGS_PERMISSIONS, post(save_permissions))
        .route(ROUTE_SETTINGS_PERSONA, post(save_persona))
        .route(ROUTE_SETTINGS_REASONING, post(save_reasoning))
        .route(ROUTE_SETTINGS_STREAMING, post(save_streaming))
        .route(ROUTE_SETTINGS_QUOTA, post(save_quota))
        .route(ROUTE_SETTINGS_MEMORY, post(save_memory))
        .route(ROUTE_SETTINGS_STEWARD, post(save_steward))
        .route(ROUTE_SETTINGS_TIMEZONE, post(save_timezone))
        .route(ROUTE_SETTINGS_PUSH, post(save_push))
        .route(ROUTE_SIDEBAR, post(toggle_sidebar))
        .route(ROUTE_SETTINGS_TOOLS, post(save_tools))
        .route(ROUTE_SETTINGS_HARNESS_START, post(harness_signin_start))
        .route(
            ROUTE_SETTINGS_HARNESS_COMPLETE,
            post(harness_signin_complete),
        )
        .route(ROUTE_SETTINGS_HARNESS_LOGOUT, post(harness_signin_logout))
        .route(ROUTE_SETTINGS_PROVIDERS, post(save_providers))
        .route(ROUTE_SETTINGS_PROVIDERS_PROBE, post(probe_providers))
        .route(ROUTE_SETTINGS_PROVIDERS_ADD, post(add_provider))
        .route(ROUTE_SETTINGS_PROVIDERS_EDIT, post(edit_provider))
        .route(ROUTE_SETTINGS_PROVIDERS_DELETE, post(delete_provider))
        .route(ROUTE_SETTINGS_RESTART, post(restart_daemon))
        .route(ROUTE_SETTINGS_UPDATE_CHECK, post(update_check))
        .route(ROUTE_SETTINGS_UPDATE_APPLY, post(update_apply))
        .route(ROUTE_SETTINGS_UPDATE_PROGRESS, get(update_progress))
        .route(ROUTE_SETTINGS_UPDATE, post(update_install))
        .route(ROUTE_SETTINGS_AUX, post(save_aux))
        .route(ROUTE_SETTINGS_MCP, post(save_mcp))
        .route(ROUTE_SETTINGS_GREETING, post(save_greeting))
        .route(ROUTE_SETTINGS_SEARCH, post(save_search))
        .route(ROUTE_SETTINGS_LEARNING, post(save_learning_repair))
        .route(ROUTE_SETTINGS_JOBS, post(save_jobs))
        .route(ROUTE_SETTINGS_DELIVERY, post(save_delivery))
        .route(ROUTE_SETTINGS_STANDING, post(save_standing))
        .route(ROUTE_ACCOUNTS_CONNECT, post(connect_account))
        .route(ROUTE_ACCOUNTS_VERIFY, post(verify_account))
        .route(ROUTE_ACCOUNTS_DISCONNECT, post(disconnect_account))
        .route(ROUTE_ACCOUNTS_REGISTER, post(register_account))
        .route(ROUTE_SETTINGS_SCHEDULES, post(save_schedules))
        .route(ROUTE_SETTINGS_SKILLS, post(save_skills))
        .route(ROUTE_SETTINGS_FULL_ACCESS, post(save_full_access))
        .route(ROUTE_ENV, get(environment).post(save_environment))
        .route(ROUTE_ENV_DELETE, post(delete_environment))
        .route(ROUTE_LEARNING, get(learning))
        .route(ROUTE_LEARNING_SAVE, post(save_learning))
        .route(ROUTE_LEARNING_SKILL, post(learning_skill))
        .route(ROUTE_LEARNING_CURATOR, post(run_learning_curator))
        .route(ROUTE_SEARCH, get(search))
        .route(ROUTE_DASHBOARD_PROCESS_KILL, post(kill_background_process))
        .route(ROUTE_SKILLS, get(skills_page_handler))
        .route(ROUTE_SKILLS_RESTORE, post(restore_skill))
        // The editor carries a whole file, which is far larger than the 16 KiB
        // the other forms allow, so this one route states its own ceiling.
        .route(
            ROUTE_SKILLS_SAVE,
            post(save_skill).layer(DefaultBodyLimit::max(SKILL_FORM_BYTES)),
        )
        .route(ROUTE_SKILLS_DELETE, post(delete_skill))
        .route(ROUTE_ROSTER, get(roster_page_handler))
        .route(ROUTE_ROSTER_SAVE, post(save_roster_agent))
        .route(ROUTE_ROSTER_TOGGLE, post(toggle_roster_agent))
        .route(ROUTE_ROSTER_DELETE, post(delete_roster_agent))
        .route(ROUTE_ACTIVITY, get(activity))
        .route(ROUTE_WORKBOARD, get(workboard))
        .route(ROUTE_WORKBOARD_ADD, post(add_work))
        .route(ROUTE_WORKBOARD_ITEM, post(change_work))
        .route(crate::admin::ROUTE_STEWARD, get(steward_page_get))
        .route(crate::admin::ROUTE_STEWARD_DUTY_ADD, post(steward_duty_add))
        .route(crate::admin::ROUTE_STEWARD_DUTY, post(steward_duty_change))
        .route(crate::admin::ROUTE_STEWARD_SEED, post(steward_seed_charter))
        .route(ROUTE_SESSIONS, get(sessions))
        .route(ROUTE_SESSION, get(session_detail))
        .route(ROUTE_DEVICES, get(devices).post(mint_pairing_code))
        .route(ROUTE_DEVICE_REMOVE, post(remove_devices))
        .route(ROUTE_BACKUPS, get(backups_page_handler))
        .route(ROUTE_BACKUPS_CREATE, post(create_backup))
        .route(ROUTE_BACKUPS_RESTORE, post(restore_backup))
        .route(ROUTE_JOB_CANCEL, post(cancel_job))
        .route(ROUTE_CHAT, get(chat_page_handler))
        // Attachments are capped at 64 MiB across a message and 25 MiB each.
        // Axum's 2 MiB default would refuse the operator's first photo before
        // the route's own, better-worded checks ever ran.
        .route(
            ROUTE_CHAT_SEND,
            post(chat_send).layer(DefaultBodyLimit::max(CHAT_BODY_BYTES)),
        )
        .route(ROUTE_CHAT_CLEAR, post(chat_clear))
        .route(ROUTE_CHAT_COMPRESS, post(chat_compress))
        .route(ROUTE_CHAT_ANSWER, post(chat_answer))
        .route(ROUTE_CHAT_MODE, post(chat_mode))
        .route(ROUTE_CHAT_NEW, post(chat_new))
        .route(ROUTE_CHAT_SESSIONS, get(chat_sessions))
        .route(ROUTE_CHAT_SORT, post(chat_sort))
        .route(ROUTE_CHAT_LIVE, get(chat_live))
        .route(ROUTE_CHAT_FILE, get(chat_file))
        .route(ROUTE_CHAT_ATTACHMENTS, get(chat_attachments))
        .route(ROUTE_CHAT_WORKSPACE, get(chat_workspace_file))
        .route(ROUTE_CHAT_ID, get(chat_conversation_handler))
        .route(ROUTE_CHAT_DELETE, post(chat_delete))
        .route(ROUTE_PROJECTS, post(save_project))
        .route(ROUTE_PROJECTS_ASSIGN, post(save_project_assignment))
        .route(wallpaper::ROUTE_WALLPAPER_SAVE, post(save_wallpaper))
        .route(wallpaper::ROUTE_WALLPAPER_UPLOAD, post(upload_wallpaper))
        .route("/dashboard/provider/rotate", post(rotate_provider))
        .route("/dashboard/device/revoke", post(revoke_device))
        .route("/dashboard/mode", post(mode))
        // The webhook receiver. POST only, admin listener only, and its own body
        // ceiling so an oversized fire is refused with the number named rather
        // than read and then rejected.
        .route(
            "/hooks/{token}",
            post(fire_hook).layer(DefaultBodyLimit::max(HOOK_BODY_BYTES)),
        )
        .route(ROUTE_TRIGGERS, get(triggers_page_handler))
        .route(ROUTE_TRIGGERS_SAVE, post(save_trigger))
        .route(ROUTE_TRIGGERS_TOGGLE, post(toggle_trigger))
        .route(ROUTE_TRIGGERS_DELETE, post(delete_trigger))
}

// ---------------------------------------------------------------------------
// Webhook triggers
// ---------------------------------------------------------------------------

/// The request body one fire may carry.
///
/// The route states its own ceiling rather than inheriting axum's 2 MiB default:
/// a caller that sends more than this gets a 413 with the number named, instead of
/// a body read into memory first and refused second.
const HOOK_BODY_BYTES: usize = crate::trigger::MAX_FIRE_BYTES;

/// `POST /hooks/{token}` - one request, one durable turn.
///
/// The token is the only credential, so this route sits on the admin listener and
/// nowhere else, and it is POST only. Everything about a refusal is deliberately
/// uniform: an unknown token, a revoked token and a disabled one all answer 404
/// with the same body, because a distinguishable refusal is a token oracle.
///
/// The order of operations is the whole design:
///
/// 1. resolve the token, and answer 404 before writing anything;
/// 2. count the trailing hour and refuse over the ceiling with a `refused` row,
///    so a hammering client is visible rather than invisible;
/// 3. record the fire as `queued`;
/// 4. start the turn through [`run_one_turn`], the same path the ticker uses;
/// 5. settle the fire with the conversation and how the turn ended.
///
/// Nothing here reads a body into a log, and nothing here logs the token.
async fn fire_hook(
    State(state): State<AppState>,
    Extension(request_id): Extension<RequestId>,
    axum::extract::Path(token): axum::extract::Path<String>,
    body: Body,
) -> Response {
    let db = state.engine.db().clone();
    // A token that resolves to nothing is one answer, whatever the reason was.
    let trigger = match crate::trigger::resolve_by_token(&db, &token) {
        Ok(Some(trigger)) => trigger,
        Ok(None) => return hook_not_found(),
        Err(error) => {
            tracing::error!(%error, "hooks: cannot resolve the presented credential");
            return ApiError::internal(
                request_id.0,
                "the trigger table could not be read, so nothing fired",
            )
            .into_response();
        }
    };
    // The appended text is optional and capped. A body over the ceiling is a 413
    // that names the ceiling, not a truncated prompt.
    let appended = match axum::body::to_bytes(body, HOOK_BODY_BYTES).await {
        Ok(bytes) => match std::str::from_utf8(&bytes) {
            Ok(text) => parse_hook_text(text),
            Err(_) => {
                return hook_refused(
                    "hook_body_not_utf8",
                    "the body must be UTF-8, so nothing fired",
                );
            }
        },
        Err(_) => {
            return hook_refused(
                "hook_body_too_large",
                &format!("a fire's body is at most {HOOK_BODY_BYTES} bytes, so nothing fired"),
            );
        }
    };
    let prompt = match appended {
        Some(text) if !text.trim().is_empty() => {
            let combined = format!("{}\n\n{}", trigger.prompt, text.trim());
            if combined.chars().count() > crate::trigger::MAX_PROMPT_CHARS {
                return hook_refused(
                    "hook_prompt_too_long",
                    &format!(
                        "the trigger's prompt plus this request is over {} characters, so \
                         nothing fired",
                        crate::trigger::MAX_PROMPT_CHARS
                    ),
                );
            }
            combined
        }
        _ => trigger.prompt.clone(),
    };

    // The trailing hour, from the trigger's own clock rather than the process's:
    // a restart does not reset a rate limit.
    let since = trailing_hour();
    let recent = match crate::trigger::fires_since(&db, &trigger.id, &since) {
        Ok(count) => count,
        Err(error) => {
            tracing::error!(%error, trigger = %trigger.name, "hooks: cannot count fires");
            return ApiError::internal(
                request_id.0,
                "the fire ledger could not be read, so nothing fired",
            )
            .into_response();
        }
    };
    if recent >= trigger.max_per_hour {
        // The refusal is recorded and answered as a 429 that names both numbers.
        let _ =
            crate::trigger::record_fire(&db, &trigger.id, "refused", None, Some("rate_limited"));
        return (
            StatusCode::TOO_MANY_REQUESTS,
            axum::Json(serde_json::json!({
                "status": "refused",
                "error": "rate_limited",
                "detail": format!(
                    "this trigger allows {} fires an hour and it has had {}",
                    trigger.max_per_hour,
                    recent
                ),
            })),
        )
            .into_response();
    }

    let fire = match crate::trigger::record_fire(&db, &trigger.id, "queued", None, None) {
        Ok(fire) => fire,
        Err(error) => {
            tracing::error!(%error, trigger = %trigger.name, "hooks: cannot record a fire");
            return ApiError::internal(
                request_id.0,
                "the fire could not be recorded, so nothing fired",
            )
            .into_response();
        }
    };
    // The byte count, never the body and never the token.
    tracing::info!(
        trigger = %trigger.id,
        fire = %fire.id,
        bytes = prompt.len(),
        "hooks: firing"
    );

    let (status, error_code) = match run_one_turn(&state, &prompt, &trigger.name).await {
        TurnOutcome::NoProvider => ("failed", Some("no_provider")),
        TurnOutcome::Conversation {
            conversation,
            status,
            error_code,
            summary,
        } => {
            // The answer is the turn's own row; the fire records where it landed
            // and how it ended, and the summary is the note an operator reads on
            // the dashboard without opening the conversation.
            let _ = crate::trigger::settle_fire(
                &db,
                &fire.id,
                status,
                Some(&conversation),
                summary.as_deref().or(error_code.as_deref()),
            );
            return hook_queued(&fire.id, &conversation, status);
        }
    };
    let _ = crate::trigger::settle_fire(&db, &fire.id, status, None, error_code);
    hook_queued(&fire.id, "", status)
}

/// The text a fire's body carried, from either a JSON object or a plain body.
///
/// `{"text": "..."}` is the documented shape. Anything else is taken as the text
/// itself, which is what makes `curl -d 'check the build'` work without a JSON
/// encoder on the caller's side.
fn parse_hook_text(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    if trimmed.starts_with('{')
        && let Ok(value) = serde_json::from_str::<serde_json::Value>(trimmed)
    {
        return value
            .get("text")
            .and_then(|text| text.as_str())
            .map(str::to_owned);
    }
    // A body that starts with a brace and does not parse is text the caller meant
    // to send, not a JSON document. Treating it as the prompt is the forgiving
    // answer that cannot silently drop a person's words.
    Some(trimmed.to_owned())
}

/// The one 404 every unauthenticated fire earns.
fn hook_not_found() -> Response {
    (
        StatusCode::NOT_FOUND,
        axum::Json(serde_json::json!({
            "status": "not_found",
            "error": "no_such_hook",
        })),
    )
        .into_response()
}

/// A refusal that is the caller's fault, with the rule named.
fn hook_refused(code: &str, message: &str) -> Response {
    (
        StatusCode::PAYLOAD_TOO_LARGE,
        axum::Json(serde_json::json!({
            "status": "refused",
            "error": code,
            "detail": message,
        })),
    )
        .into_response()
}

/// The 202 a fire earns.
fn hook_queued(fire: &str, conversation: &str, status: &str) -> Response {
    (
        StatusCode::ACCEPTED,
        axum::Json(serde_json::json!({
            "status": "queued",
            "fire": fire,
            "conversation": conversation,
            "turn": status,
        })),
    )
        .into_response()
}

/// One hour ago, in the format the fire rows are stamped with.
fn trailing_hour() -> String {
    let now = time::OffsetDateTime::now_utc() - time::Duration::hours(1);
    now.format(&time::format_description::well_known::Rfc3339)
        .unwrap_or_else(|_| String::from("1970-01-01T00:00:00Z"))
}

// ---------------------------------------------------------------------------
// Response helpers
// ---------------------------------------------------------------------------

/// A 200 page.
fn page(markup: maud::Markup) -> Response {
    Html(markup.into_string()).into_response()
}

/// A page with an explicit status, which is how a failed form post is answered.
fn page_with_status(markup: maud::Markup, status: StatusCode) -> Response {
    (status, Html(markup.into_string())).into_response()
}

/// A 303 to a path, which is what a browser should follow after a form post.
fn see_other(location: &'static str) -> Response {
    (
        StatusCode::SEE_OTHER,
        [(header::LOCATION, HeaderValue::from_static(location))],
    )
        .into_response()
}

/// A 303 to a path that is built at run time, as a cancel is: the browser goes
/// back to the page that offered the button.
fn see_other_to(location: String) -> Response {
    match HeaderValue::from_str(&location) {
        Ok(value) => (StatusCode::SEE_OTHER, [(header::LOCATION, value)]).into_response(),
        // A value that cannot be a header is a value a job id cannot be, so this
        // is a refusal rather than a redirect anywhere unexpected.
        Err(_) => see_other(ROUTE_SESSIONS),
    }
}

/// A JSON success body.
fn ok_json(value: serde_json::Value) -> Response {
    (StatusCode::OK, axum::Json(value)).into_response()
}

/// Whether the caller is a browser form post rather than an API client.
fn wants_html(headers: &HeaderMap) -> bool {
    headers
        .get(header::ACCEPT)
        .and_then(|value| value.to_str().ok())
        .is_some_and(|value| value.to_ascii_lowercase().contains("text/html"))
}

/// Whether the composer's script asked for the event stream.
///
/// One question with two readers: a turn streams its answer over it, and a
/// command uses it to answer in a frame the page can act on rather than in a
/// redirect a `fetch` would swallow.
fn wants_stream(headers: &HeaderMap) -> bool {
    headers
        .get(header::ACCEPT)
        .and_then(|value| value.to_str().ok())
        .is_some_and(|value| value.to_ascii_lowercase().contains("text/event-stream"))
}

/// The status a refusal deserves. Every code not listed is a field error.
fn failure_status(code: &str) -> StatusCode {
    match code {
        "rate_limited" => StatusCode::TOO_MANY_REQUESTS,
        "wizard_locked" | "step_out_of_order" | "step_incomplete" => StatusCode::CONFLICT,
        "no_session" => StatusCode::FORBIDDEN,
        // A delete that names a skill the library does not hold is a 404 on the
        // page too, not a 400: the path is well formed and the row is absent.
        "skill_unknown" => StatusCode::NOT_FOUND,
        "db_error" | "session_db_error" | "first_run_file_failed" => {
            StatusCode::INTERNAL_SERVER_ERROR
        }
        _ => StatusCode::BAD_REQUEST,
    }
}

/// One failure in whichever mode the caller speaks.
fn fail(state: &AppState, as_html: bool, error: FormError) -> Response {
    let status = failure_status(&error.code);
    if as_html {
        match build_setup_view(state) {
            Ok(mut view) => {
                view.error = Some(error);
                page_with_status(setup_page(&view), status)
            }
            // A wizard that cannot be rebuilt cannot be described by a rendered
            // page either; the JSON body is still a complete answer.
            Err(build_error) => refusal(build_error),
        }
    } else {
        refusal(error)
    }
}

/// One failure on the dashboard.
fn fail_dashboard(state: &AppState, as_html: bool, error: FormError) -> Response {
    let status = failure_status(&error.code);
    if as_html {
        match build_dashboard_view(state) {
            Ok(mut view) => {
                view.error = Some(error);
                page_with_status(dashboard_page(&view), status)
            }
            Err(build_error) => refusal(build_error),
        }
    } else {
        refusal(error)
    }
}

/// The JSON refusal: `{ok:false, field, code, message}`.
fn refusal(error: FormError) -> Response {
    let status = failure_status(&error.code);
    (status, axum::Json(error.to_json())).into_response()
}

/// Map an engine refusal onto the wire shape.
fn form_error(error: &OnboardingError) -> FormError {
    FormError::new(error.field(), error.code(), error.to_string())
}

// ---------------------------------------------------------------------------
// Session handling
// ---------------------------------------------------------------------------

/// True when the request carries a live admin session cookie.
fn session_valid(state: &AppState, headers: &HeaderMap) -> bool {
    session::cookie_from_headers(headers).is_some_and(|value| state.sessions.verify(&value).is_ok())
}

/// The 403 a missing session earns, or a 303 to a page that can mint one.
///
/// The destination is a parameter because the two halves of the admin surface
/// have different ones: a wizard post sends the browser back to the wizard, and
/// the dashboard sends it to the sign-in form. An API client always gets the
/// documented `403 no_session`.
fn no_session_to(headers: &HeaderMap, request_id: &str, target: &'static str) -> Response {
    if wants_html(headers) {
        return see_other(target);
    }
    ApiError::new(
        StatusCode::FORBIDDEN,
        "no_session",
        "the admin session cookie is missing or no longer verifies",
        request_id,
    )
    .into_response()
}

/// The refusal for a wizard route: back to the wizard.
fn no_session(headers: &HeaderMap, request_id: &str) -> Response {
    no_session_to(headers, request_id, "/setup")
}

/// The refusal for the dashboard: to the sign-in form, which is the only route
/// that can mint a session once the wizard is closed.
fn no_dashboard_session(headers: &HeaderMap, request_id: &str) -> Response {
    no_session_to(headers, request_id, ROUTE_LOGIN)
}

// ---------------------------------------------------------------------------
// Form bodies
// ---------------------------------------------------------------------------

/// Parse a form body: `application/json` or `application/x-www-form-urlencoded`.
///
/// Both are accepted so `curl -d field=value` and `curl -d '{"field":...}'` work
/// without a second code path, and both arrive as a flat string map.
async fn read_fields(
    headers: &HeaderMap,
    body: Body,
) -> Result<BTreeMap<String, String>, FormError> {
    let pairs = read_fields_all(headers, body, MAX_BODY_BYTES).await?;
    // Last wins, which is what the map did when it was built one `insert` at a
    // time: every form on this daemon names its fields once, and the one form
    // that can name a field more than once reads the list instead.
    Ok(pairs.into_iter().collect())
}

/// Every submitted pair, in order, repeated names kept.
///
/// A browser posts one name per ticked box, so a form with a checkbox list needs
/// the repeats a map quietly drops. The push scope is that form: the devices it
/// reaches are the boxes the operator ticked, and a reader that kept only the
/// last one would store a single device and look like it had worked.
async fn read_fields_all(
    headers: &HeaderMap,
    body: Body,
    max_bytes: usize,
) -> Result<Vec<(String, String)>, FormError> {
    read_pairs_within(headers, body, max_bytes).await
}

/// Parse a form body with an explicit ceiling.
///
/// The persona form needs more than [`MAX_BODY_BYTES`]: the text is capped at
/// 32 KiB decoded, and form encoding can spend three bytes per character, so a
/// legitimate maximum-sized persona is up to 96 KiB on the wire. Every other
/// form keeps the smaller ceiling.
async fn read_fields_within(
    headers: &HeaderMap,
    body: Body,
    max_bytes: usize,
) -> Result<BTreeMap<String, String>, FormError> {
    Ok(read_pairs_within(headers, body, max_bytes)
        .await?
        .into_iter()
        .collect())
}

/// The body as pairs, with the ceiling and both encodings handled.
async fn read_pairs_within(
    headers: &HeaderMap,
    body: Body,
    max_bytes: usize,
) -> Result<Vec<(String, String)>, FormError> {
    let bytes = axum::body::to_bytes(body, max_bytes).await.map_err(|_| {
        FormError::new(
            None,
            "body_too_large",
            format!("the form body must be under {max_bytes} bytes"),
        )
    })?;
    let content_type = headers
        .get(header::CONTENT_TYPE)
        .and_then(|value| value.to_str().ok())
        .unwrap_or("")
        .to_ascii_lowercase();
    let text = String::from_utf8(bytes.to_vec())
        .map_err(|_| FormError::new(None, "body_not_utf8", "the form body is not valid UTF-8"))?;

    if content_type.starts_with("application/json") {
        let value: serde_json::Value = serde_json::from_str(&text)
            .map_err(|_| FormError::new(None, "body_not_json", "the JSON body did not parse"))?;
        let object = value.as_object().ok_or_else(|| {
            FormError::new(None, "body_not_object", "the JSON body must be an object")
        })?;
        let mut pairs = Vec::with_capacity(object.len());
        for (key, value) in object {
            let text = match value {
                serde_json::Value::String(text) => text.clone(),
                serde_json::Value::Bool(flag) => flag.to_string(),
                serde_json::Value::Number(number) => number.to_string(),
                serde_json::Value::Null => String::new(),
                other => other.to_string(),
            };
            pairs.push((key.clone(), text));
        }
        return Ok(pairs);
    }

    // Form encoded, the browser default.
    let mut pairs = Vec::new();
    for pair in text.split('&') {
        if pair.is_empty() {
            continue;
        }
        let (name, value) = match pair.split_once('=') {
            Some((name, value)) => (name, value),
            None => (pair, ""),
        };
        let name = percent_decode(name)?;
        let value = percent_decode(value)?;
        pairs.push((name, value));
    }
    Ok(pairs)
}

/// Percent-decode one form component, with `+` as a space.
/// Percent-encode a value for a query string.
///
/// The counterpart to [`percent_decode`]. Written here rather than pulled in as a
/// dependency for one function: the set of characters that must be escaped in a
/// query value is small and fixed, and a value that is not escaped goes into the
/// URL raw - which is how an authorize URL, with its own `&` and `#` in it, would
/// otherwise be cut in half by the page's own parameters.
fn percent_encode(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    for byte in input.as_bytes() {
        match byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                out.push(*byte as char);
            }
            other => out.push_str(&format!("%{other:02X}")),
        }
    }
    out
}

fn percent_decode(input: &str) -> Result<String, FormError> {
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
                    return Err(FormError::new(
                        None,
                        "body_malformed",
                        "a percent escape in the form body is truncated",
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
        FormError::new(
            None,
            "body_malformed",
            "a percent escape in the form body is not valid UTF-8",
        )
    })
}

/// One hex digit, or a typed refusal.
fn hex_digit(byte: u8) -> Result<u8, FormError> {
    match byte {
        b'0'..=b'9' => Ok(byte - b'0'),
        b'a'..=b'f' => Ok(byte - b'a' + 10),
        b'A'..=b'F' => Ok(byte - b'A' + 10),
        _ => Err(FormError::new(
            None,
            "body_malformed",
            "a percent escape in the form body is not hexadecimal",
        )),
    }
}

/// One field, trimmed. A missing field is the empty string, so validation owns
/// the message rather than the extractor.
fn field<'a>(fields: &'a BTreeMap<String, String>, name: &str) -> &'a str {
    fields.get(name).map(String::as_str).unwrap_or("").trim()
}

/// A checkbox-style field: present and not `false` means true.
fn flag(fields: &BTreeMap<String, String>, name: &str) -> bool {
    matches!(field(fields, name), "true" | "on" | "1" | "yes")
}

// ---------------------------------------------------------------------------
// View builders
// ---------------------------------------------------------------------------

/// Assemble the wizard view from stored state. Nothing here invents a value: a
/// missing setting reads as the documented default.
fn build_setup_view(state: &AppState) -> Result<SetupView, FormError> {
    let engine = &state.engine;
    let state_now = engine
        .reconcile_first_boot()
        .map_err(|error| form_error(&error))?;
    let wizard = engine.wizard().map_err(|error| form_error(&error))?;
    let mut view = SetupView::new(state_now, wizard, VERSION);
    view.chrome = state.chrome();
    view.provider_base_url = engine
        .provider_base_url()
        .map_err(|error| form_error(&error))?
        .unwrap_or_default();
    view.provider_key_ref = engine
        .provider_key_ref()
        .map_err(|error| form_error(&error))?
        .unwrap_or_else(|| "env:NINEROUTER_API_KEY".to_owned());
    view.models = engine
        .provider_models()
        .map_err(|error| form_error(&error))?;
    view.model = engine
        .model()
        .map_err(|error| form_error(&error))?
        .unwrap_or_default();
    view.permissions = engine.permissions().map_err(|error| form_error(&error))?;
    view.permission_rows = engine
        .permission_rows()
        .map_err(|error| form_error(&error))?;
    view.workspace = engine
        .workspace_path()
        .map_err(|error| form_error(&error))?
        .display()
        .to_string();
    view.device_listener = engine
        .device_listener_enabled()
        .map_err(|error| form_error(&error))?;
    Ok(view)
}

/// Assemble the dashboard view from stored state.
fn build_dashboard_view(state: &AppState) -> Result<DashboardView, FormError> {
    let engine = &state.engine;
    let db = engine.db();
    let mut view = DashboardView::new(engine.state().map_err(|error| form_error(&error))?, VERSION);
    view.chrome = state.chrome();
    view.db_ok = db.quick_check().is_ok();
    view.sessions_live = state.sessions.live_count().unwrap_or(0);
    view.device_sessions = store::session_count(db).map_err(|error| db_error(&error))?;
    view.devices_known = store::device_count(db).map_err(|error| db_error(&error))?;
    view.paired_devices = engine
        .paired_device_count()
        .map_err(|error| form_error(&error))?;
    view.jobs = store::jobs_by_status(db).map_err(|error| db_error(&error))?;
    // Background work, from the one table the `process` tool and the device route
    // also read, so this card cannot disagree with them.
    let workspace = engine
        .workspace_path()
        .unwrap_or_else(|_| std::path::PathBuf::from("."));
    let snapshot = crate::process::Desk::new(db.clone(), &workspace).snapshot();
    view.processes = snapshot["processes"]
        .as_array()
        .cloned()
        .unwrap_or_default();
    view.processes_running = snapshot["running"].as_u64().unwrap_or(0) as usize;
    // What the transcript says about cost and time, over the two windows the
    // panel draws. One query each, through the index migration 0027 added.
    view.cost_day = crate::metrics::summary(db, crate::metrics::Window::Day)
        .map_err(|error| db_error(&error))?;
    view.cost_week = crate::metrics::summary(db, crate::metrics::Window::Week)
        .map_err(|error| db_error(&error))?;
    // Facts this page was missing while the rest of the list grew: what is
    // waiting on the operator, what is broken, and when the last answer landed.
    view.approvals_waiting = crate::approvals::pending(db)
        .map(|rows| rows.len())
        .unwrap_or(0);
    view.mcp_servers = state.mcp.names().len();
    view.mcp_errors = state.mcp.errors().len();
    view.memory_backend = crate::memory::backend(
        state
            .engine
            .setting(crate::memory::SETTING_BACKEND)
            .ok()
            .flatten()
            .as_deref(),
    )
    .as_str()
    .to_owned();
    view.last_turn = db
        .with_conn(|conn| {
            let mut statement = conn.prepare(
                "SELECT created_at, coalesce(model, 'unknown model'), state
                   FROM chat_messages WHERE role = 'assistant'
                  ORDER BY created_at DESC LIMIT 1",
            )?;
            let rows = statement.query_map([], |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, String>(2)?,
                ))
            })?;
            rows.collect::<rusqlite::Result<Vec<_>>>()
        })
        .ok()
        .and_then(|rows| rows.into_iter().next())
        .map(|(at, model, state)| format!("{at} - {model} - {state}"));
    view.db_size = std::fs::metadata(engine.paths().db_file.as_path())
        .map(|meta| {
            let bytes = meta.len();
            if bytes > 1_048_576 {
                format!("{:.1} MiB", bytes as f64 / 1_048_576.0)
            } else {
                format!("{:.0} KiB", bytes as f64 / 1024.0)
            }
        })
        .unwrap_or_else(|_| "unknown".to_owned());
    view.provider_base_url = engine
        .provider_base_url()
        .map_err(|error| form_error(&error))?;
    view.provider_key_ref = engine
        .provider_key_ref()
        .map_err(|error| form_error(&error))?;
    view.model = engine.model().map_err(|error| form_error(&error))?;
    view.probed_at = engine
        .setting(SETTING_PROVIDER_PROBED_AT)
        .map_err(|error| form_error(&error))?;
    view.model_count = engine
        .primary_provider_catalog()
        .map_err(|error| form_error(&error))?
        .len();
    view.devices = read_devices(&engine.auth()).map_err(|error| form_error(&error))?;
    view.permissions = engine.permissions().map_err(|error| form_error(&error))?;
    view.permission_rows = engine
        .permission_rows()
        .map_err(|error| form_error(&error))?;
    view.device_listener = engine
        .device_listener_enabled()
        .map_err(|error| form_error(&error))?;
    view.device_listener_bound = state.device.is_bound();
    Ok(view)
}

/// Assemble the settings view from stored state.
///
/// Every field is a database read with the documented default behind it, so the
/// page renders what is stored and never a placeholder that disagrees with the
/// rows.
fn build_settings_view(state: &AppState) -> Result<SettingsView, FormError> {
    let engine = &state.engine;
    let mut view = SettingsView::new(engine.state().map_err(|error| form_error(&error))?, VERSION);
    view.chrome = state.chrome();
    view.allow_full = state.allow_full();
    // The Update card: what is installed, what the cached manifest says is newest,
    // and how the last install went. Reads two files and no network.
    view.update = build_update_card(state);
    view.assistant_name = engine
        .setting(crate::persona::SETTING_ASSISTANT_NAME)
        .ok()
        .flatten()
        .map(|value| value.trim().to_owned())
        .filter(|value| !value.is_empty())
        .unwrap_or_else(|| crate::persona::DEFAULT_ASSISTANT_NAME.to_owned());
    view.allow_full_from_flag = state.allow_full;
    view.allow_full_stored = matches!(
        engine.setting(crate::onboarding::SETTING_ALLOW_FULL),
        Ok(Some(ref value)) if value.trim().eq_ignore_ascii_case("true")
    );
    view.provider_base_url = engine
        .provider_base_url()
        .map_err(|error| form_error(&error))?
        .unwrap_or_default();
    view.provider_key_ref = engine
        .provider_key_ref()
        .map_err(|error| form_error(&error))?
        .unwrap_or_else(|| "env:NINEROUTER_API_KEY".to_owned());
    view.model = engine
        .model()
        .map_err(|error| form_error(&error))?
        .unwrap_or_default();
    view.workspace = engine
        .workspace_path()
        .map_err(|error| form_error(&error))?
        .display()
        .to_string();
    view.permissions = engine.permissions().map_err(|error| form_error(&error))?;
    view.paired_devices = engine
        .paired_device_count()
        .map_err(|error| form_error(&error))?;
    view.device_listener = engine
        .device_listener_enabled()
        .map_err(|error| form_error(&error))?;
    view.device_listener_bound = state.device.is_bound();
    // The persona is a file, not a row: the page shows what the next turn would
    // send, and a read failure is stated rather than rendered as an empty box.
    view.persona_path = state.persona.path().display().to_string();
    view.persona_text = state.persona.read_text().unwrap_or_default();
    view.persona_enabled = state.persona.effective_enabled(
        engine
            .setting(SETTING_PERSONA_ENABLED)
            .map_err(|error| form_error(&error))?
            .as_deref(),
    );
    view.timezone = crate::zone::Zone::parse(
        engine
            .setting(crate::zone::SETTING_TIMEZONE)
            .map_err(|error| form_error(&error))?
            .as_deref(),
    )
    .as_str();
    // The clock shape and the time zone are one question to the operator - what
    // time is it - so they are read together and answered on one form.
    view.consolidate_nightly = crate::memconsolidate::nightly(state.engine.db());
    view.metrics_window_hours = crate::metrics::window_hours(state.engine.db()).to_string();
    view.clock_format = crate::zone::ClockFormat::parse(
        engine
            .setting(crate::zone::SETTING_CLOCK_FORMAT)
            .map_err(|error| form_error(&error))?
            .as_deref(),
    );
    // The master switch, read through the same function the turn path uses, so
    // the checkbox shows what the daemon would actually do rather than what a
    // row happens to hold. Absent means on, and the page must say so.
    view.notify_on_reply = crate::push::notify_on_reply_enabled(
        engine
            .setting(crate::push::SETTING_NOTIFY_ON_REPLY)
            .map_err(|error| form_error(&error))?
            .as_deref(),
    );
    view.tts_enabled = crate::speech::enabled(state.engine.db());
    view.tts_voice = crate::speech::voice(state.engine.db());
    view.tts_base_url = engine
        .setting(crate::speech::SETTING_BASE_URL)
        .map_err(|error| form_error(&error))?
        .unwrap_or_default();
    view.tts_keyless = matches!(
        engine
            .setting(crate::speech::SETTING_KEYLESS)
            .map_err(|error| form_error(&error))?
            .as_deref()
            .map(str::trim),
        Some("true")
    );
    view.notify_scope = crate::push::notify_scope(
        engine
            .setting(crate::push::SETTING_NOTIFY_SCOPE)
            .map_err(|error| form_error(&error))?
            .as_deref(),
    );
    view.notify_devices = engine
        .setting(crate::push::SETTING_NOTIFY_DEVICES)
        .map_err(|error| form_error(&error))?
        .unwrap_or_default();
    // The picker offers the devices a notification can actually reach: a revoked
    // row is not a target, and a row that never redeemed a code has no token to
    // push through. Offering one would be a checkbox that cannot do anything.
    view.push_devices = store::devices_list(engine.db())
        .map_err(|error| db_error(&error))?
        .into_iter()
        .filter(|device| device.paired && device.revoked_at.is_none())
        .map(|device| (device.id, device.name))
        .collect();
    let registry = chat::provider_registry(engine).unwrap_or_default();
    view.provider_ids = registry.iter().map(|p| p.id.clone()).collect();
    view.providers_json = crate::providers::to_json(&registry);
    view.providers_primary = engine
        .setting(crate::providers::SETTING_PRIMARY)
        .map_err(|error| form_error(&error))?
        .unwrap_or_else(|| crate::providers::DEFAULT_ID.to_owned());
    view.tools_enabled = crate::tools::enabled(
        engine
            .setting(crate::tools::SETTING_TOOLS_ENABLED)
            .map_err(|error| form_error(&error))?
            .as_deref(),
    );
    view.tool_rounds = engine
        .setting(crate::tools::SETTING_TOOL_ROUNDS)
        .map_err(|error| form_error(&error))?
        .map(|stored| crate::tools::max_rounds(Some(&stored)))
        .unwrap_or_else(|| crate::tools::DEFAULT_TOOL_ROUNDS)
        .to_string();
    // Beside the budget rather than in its own group, because the two are one
    // decision: the budget is what a turn gets, and this caps the raise a long
    // job may ask for. Read through the same resolver the turn reads, so the page
    // shows exactly the number a turn would use.
    view.goal_rounds_ceiling = crate::tools::goal_rounds_ceiling(
        engine
            .setting(crate::tools::SETTING_GOAL_ROUNDS_CEILING)
            .map_err(|error| form_error(&error))?
            .as_deref(),
    )
    .to_string();
    // Read through the resolver the turn reads, with `long_job = true`, so the page shows
    // the number a long job would actually use rather than a raw unset row.
    view.auto_rounds = crate::queue::auto_rounds(
        engine
            .setting(crate::queue::SETTING_AUTO_ROUNDS)
            .map_err(|error| form_error(&error))?
            .as_deref(),
        true,
    )
    .to_string();
    view.tool_index_enabled = tool_index_enabled(engine.db());
    view.agents_enabled = crate::subagents::enabled(
        engine
            .setting(crate::subagents::SETTING_AGENTS_ENABLED)
            .map_err(|error| form_error(&error))?
            .as_deref(),
    );
    view.greeting_enabled = crate::greeting::enabled(
        engine
            .setting(crate::greeting::SETTING_GREETING_ENABLED)
            .map_err(|error| form_error(&error))?
            .as_deref(),
    );
    // Read through `crate::search` so the form shows exactly what a search
    // would use rather than a second copy of the same clamp.
    view.learning_repair = crate::learning::review_repair(engine.db());
    view.curator_archive_days = crate::learning::unused_days(engine.db()).to_string();
    view.curator_stale_days = crate::learning::stale_days(engine.db()).to_string();
    view.curator_idle_archive_days = crate::learning::archive_days(engine.db()).to_string();
    view.standing_orders_enabled = crate::standing::enabled(engine.db());
    view.schedule_delivery_default = crate::delivery::default_channel(engine.db());
    view.schedule_email_enabled = crate::delivery::email_enabled(engine.db());
    view.jobs_notify_on_complete = crate::process::notify_on_complete(engine.db());
    view.jobs_receipt_days = crate::process::receipt_days(engine.db()).to_string();
    view.steward_enabled = crate::steward::enabled(engine.db());
    view.steward_watch_seconds = crate::steward::watch_seconds(engine.db()).to_string();
    view.steward_max_rounds = crate::steward::max_rounds(engine.db()).to_string();
    view.steward_note_window = crate::steward::note_window(engine.db()).to_string();
    view.steward_field_note_days = crate::steward::field_note_days(engine.db()).to_string();
    view.steward_delivery_default = crate::steward::delivery_default(engine.db());
    view.steward_mail_recipients = crate::steward::mail_recipients(engine.db()).join(", ");
    view.steward_call_urgency_default = crate::steward::call_urgency_default(engine.db());
    view.steward_charter = crate::steward::charter(engine.db());
    view.steward_board_columns = crate::steward::board_columns(engine.db());
    view.search_limit = crate::search::stored_limit(engine.db()).to_string();
    view.workboard_default_project =
        crate::workboard::default_project(engine.db()).unwrap_or_default();
    view.search_scope_default = crate::search::stored_scope(engine.db());
    view.greeting_model = engine
        .setting(crate::greeting::SETTING_GREETING_MODEL)
        .map_err(|error| form_error(&error))?
        .map(|stored| crate::greeting::store_model(&stored))
        .map(|value| chat::qualify_model(&value, &registry, &view.providers_primary.clone()))
        .unwrap_or_else(|| crate::greeting::INHERIT.to_owned());
    view.chat_hint = crate::greeting::hint(
        state
            .engine
            .setting(crate::greeting::SETTING_HINT)
            .ok()
            .flatten()
            .as_deref(),
    );
    view.greeting_refresh = crate::greeting::Refresh::parse(
        engine
            .setting(crate::greeting::SETTING_GREETING_REFRESH)
            .map_err(|error| form_error(&error))?
            .as_deref(),
    )
    .as_str()
    .to_owned();
    // The account panel: one row per login this build can run, from the store the
    // daemon itself writes. Read on every render rather than cached, because the
    // one thing this panel exists to state is the truth as of now.
    let account_registry = chat::provider_registry(engine).unwrap_or_default();
    // The coding harnesses, with their sign-in state. Read from the same detector
    // the device route uses, so the page and the phone never disagree about who is
    // signed in.
    view.harnesses = {
        let env = crate::harness_tools::detect_env();
        crate::harness_tools::detect_in(&env)
            .tools
            .iter()
            .map(|tool| crate::web::templates::HarnessView {
                id: tool.id.to_owned(),
                name: tool.name.to_owned(),
                installed: tool.installed,
                has_oauth: tool.auth.is_some(),
                signed_in: tool.auth.as_ref().is_some_and(|auth| auth.verified),
                account: tool.auth.as_ref().and_then(|auth| auth.account.clone()),
            })
            .collect()
    };
    view.accounts = crate::web::accounts::rows(
        &state.oauth,
        crate::zone::offset_minutes(
            engine.db(),
            crate::zone::Zone::parse(
                engine
                    .setting(crate::zone::SETTING_TIMEZONE)
                    .map_err(|error| form_error(&error))?
                    .as_deref(),
            ),
        ),
        &account_registry,
    );
    view.models = engine.primary_provider_catalog().unwrap_or_default();
    // Every model on every configured provider, provider-qualified. The picker
    // offers this list; the text field below it stays, because an endpoint's
    // catalogue is not a closed set and an operator pasting a model id should
    // not have to wait for a probe.
    view.model_options = chat::model_options(engine);
    view.model_selection = chat::model_value(engine);
    view.provider_labels = registry
        .iter()
        .map(|provider| (provider.id.clone(), provider.name.clone()))
        .collect();
    // The table the operator reads. It is built from the same registry the
    // editor and the pickers read, so a row cannot describe an entry that is not
    // there and an entry cannot be missing from the table.
    view.providers = registry
        .iter()
        .map(|provider| crate::web::templates::ProviderRow::of(provider, &view.providers_primary))
        .collect();
    view.aux_roles = crate::aux::ROLES
        .iter()
        .map(|role| {
            let stored = engine
                .setting(&crate::aux::setting_key(role.key))
                .ok()
                .flatten();
            let role_provider = crate::aux::provider_for(
                engine
                    .setting(&crate::aux::provider_key(role.key))
                    .ok()
                    .flatten()
                    .as_deref(),
                &registry,
                &view.providers_primary.clone(),
            )
            .map(|provider| provider.id.clone())
            .unwrap_or_else(|| view.providers_primary.clone());
            crate::web::templates::AuxRow {
                key: role.key.to_owned(),
                label: role.label.to_owned(),
                purpose: role.purpose.to_owned(),
                selected: stored
                    .as_deref()
                    .map(crate::aux::store_value)
                    .map(|value| chat::qualify_model(&value, &registry, &role_provider))
                    .unwrap_or_else(|| crate::aux::INHERIT.to_owned()),
                provider_selected: engine
                    .setting(&crate::aux::provider_key(role.key))
                    .ok()
                    .flatten()
                    .map(|id| crate::aux::store_value(&id))
                    .unwrap_or_else(|| crate::aux::INHERIT.to_owned()),
                consumed_by: role.consumed_by.to_owned(),
            }
        })
        .collect();
    view.mcp_errors = state.mcp.errors();
    view.mcp_servers = engine
        .setting(crate::mcp::SETTING_SERVERS)
        .map_err(|error| form_error(&error))?
        .and_then(|stored| crate::mcp::parse(&stored).ok())
        .map(|servers| crate::mcp::to_json(&servers))
        .unwrap_or_else(|| "[]".to_owned());
    view.device_listen = state
        .engine
        .setting(crate::device::SETTING_LISTEN)
        .ok()
        .flatten()
        .and_then(|raw| serde_json::from_str::<Vec<String>>(&raw).ok())
        .map(|list| list.join(", "))
        .unwrap_or_else(|| crate::device::DEVICE_ADDR.to_owned());
    view.device_relay = state
        .engine
        .setting(crate::device::SETTING_RELAY)
        .ok()
        .flatten()
        .unwrap_or_default();
    view.memory_backend = crate::memory::backend(
        state
            .engine
            .setting(crate::memory::SETTING_BACKEND)
            .ok()
            .flatten()
            .as_deref(),
    )
    .as_str()
    .to_owned();
    view.memory_vault = state
        .engine
        .setting(crate::memory::SETTING_VAULT)
        .ok()
        .flatten()
        .unwrap_or_default();
    view.memory_cap_chars = crate::selfmemory::Target::Memory
        .cap_for(
            state
                .engine
                .setting(crate::selfmemory::SETTING_CAP_CHARS)
                .ok()
                .flatten()
                .as_deref(),
        )
        .to_string();
    view.reply_state = chat::reply_state(
        state
            .engine
            .setting(chat::SETTING_REPLY_STATE)
            .ok()
            .flatten()
            .as_deref(),
    )
    .as_str()
    .to_owned();
    view.tool_log_mode = {
        let stored = state
            .engine
            .setting(chat::SETTING_SHOW_TOOL_LOG)
            .ok()
            .flatten();
        chat::tool_log(stored.as_deref()).as_str().to_owned()
    };
    view.show_tool_log = chat::show_tool_log(
        state
            .engine
            .setting(chat::SETTING_SHOW_TOOL_LOG)
            .ok()
            .flatten()
            .as_deref(),
    );
    view.show_reasoning = chat::show_reasoning(
        engine
            .setting(chat::SETTING_SHOW_REASONING)
            .map_err(|error| form_error(&error))?
            .as_deref(),
    );
    view.streaming = chat::streaming_enabled(
        engine
            .setting(chat::SETTING_STREAMING)
            .map_err(|error| form_error(&error))?
            .as_deref(),
    );
    view.soft_cap_tokens = crate::budget::soft_cap(
        engine
            .setting(crate::budget::SETTING_SOFT_CAP)
            .map_err(|error| form_error(&error))?
            .as_deref(),
    );
    view.show_quota = crate::web::quota::show_quota(
        engine
            .setting(crate::web::quota::SETTING_SHOW_QUOTA)
            .map_err(|error| form_error(&error))?
            .as_deref(),
    );
    let (selected, custom_present) = wallpaper_choice(state)?;
    view.wallpaper = selected;
    view.wallpaper_custom = custom_present;

    view.schedules_enabled = crate::scheduler::enabled(
        engine
            .setting(crate::scheduler::SETTING_ENABLED)
            .map_err(|error| form_error(&error))?
            .as_deref(),
    );
    view.schedules_clock = crate::zone::Zone::parse(
        engine
            .setting(crate::zone::SETTING_TIMEZONE)
            .map_err(|error| form_error(&error))?
            .as_deref(),
    )
    .as_str();
    view.schedules = crate::scheduler::list(engine.db()).map_err(|error| db_error(&error))?;
    for schedule in &view.schedules {
        let history =
            crate::scheduler::runs(engine.db(), &schedule.id, crate::scheduler::RUNS_SHOWN)
                .map_err(|error| db_error(&error))?;
        view.schedule_runs.insert(schedule.id.clone(), history);
    }

    view.skills_enabled = crate::skills::enabled(
        engine
            .setting(crate::skills::SETTING_ENABLED)
            .map_err(|error| form_error(&error))?
            .as_deref(),
    );
    view.skills_dir = engine
        .setting(crate::skills::SETTING_DIR)
        .map_err(|error| form_error(&error))?
        .unwrap_or_default();
    match crate::skills::list(engine.db(), Some(&view.skills_dir)) {
        Ok((skills, path)) => {
            view.skills = skills;
            view.skills_path = path.display().to_string();
        }
        Err(error) => {
            view.skills = Vec::new();
            view.skills_path = crate::skills::library_dir(Some(&view.skills_dir))
                .map(|path| path.display().to_string())
                .unwrap_or_else(|| "the default library".to_owned());
            view.skills_error = Some(error.to_string());
        }
    }
    Ok(view)
}

/// Assemble the activity view: the newest hundred audit rows.
fn build_activity_view(state: &AppState) -> Result<ActivityView, FormError> {
    let engine = &state.engine;
    let mut view = ActivityView::new(engine.state().map_err(|error| form_error(&error))?);
    view.chrome = state.chrome();
    view.rows =
        store::audit_recent(engine.db(), AUDIT_PAGE_SIZE).map_err(|error| db_error(&error))?;
    view.total = store::audit_count(engine.db()).map_err(|error| db_error(&error))?;
    // The one handle table the tool, the device route and the dashboard all read,
    // so this card cannot disagree with any of them.
    let workspace = engine
        .workspace_path()
        .unwrap_or_else(|_| std::path::PathBuf::from("."));
    let desk = crate::process::Desk::new(engine.db().clone(), &workspace);
    view.processes = desk.snapshot()["processes"]
        .as_array()
        .cloned()
        .unwrap_or_default();
    view.receipts = crate::process::receipts(&workspace.join(".processes"), 20);
    // The same numbers the phone's chat footer reads, over the operator's window.
    view.metrics_hours = crate::metrics::window_hours(engine.db());
    view.metrics = crate::metrics::summary_in_hours(engine.db(), view.metrics_hours, None)
        .map_err(|error| db_error(&error))?;
    Ok(view)
}

/// How many audit rows the activity page shows.
const AUDIT_PAGE_SIZE: i64 = 100;

/// Whether the compressed tool list is on, from the stored row.
fn tool_index_enabled(db: &crate::db::Db) -> bool {
    !matches!(
        store::settings_get(db, crate::tools::SETTING_TOOL_INDEX_ENABLED)
            .ok()
            .flatten()
            .as_deref()
            .map(str::trim),
        Some("false")
    )
}

/// A database failure as a form error, so a page is never replaced by a blank
/// 200: the caller gets a 500 with a rendered message.
fn db_error(error: &crate::db::DbError) -> FormError {
    FormError::new(
        None,
        "db_error",
        format!("the database read failed: {error}"),
    )
}

/// Every device row, newest first.
fn read_devices(store: &AuthStore) -> Result<Vec<DeviceRow>, OnboardingError> {
    // The same facts that unlock `never`: a redeemed code or a live token. A row
    // with nothing behind it is "awaiting pairing", not "paired".
    const SQL: &str = "
SELECT d.id, d.name, d.platform, d.paired_at, d.revoked_at,
       (
         EXISTS (
           SELECT 1 FROM auth_tokens t
           WHERE t.device_id = d.id AND t.revoked_at IS NULL AND t.rotated_at IS NULL
         )
         OR EXISTS (
           SELECT 1 FROM pairing_codes p
           WHERE p.device_id = d.id AND p.consumed_at IS NOT NULL
         )
       ) AS paired,
       EXISTS (
         SELECT 1 FROM auth_tokens a
         WHERE a.device_id = d.id AND a.revoked_at IS NULL AND a.rotated_at IS NULL
           AND instr(' ' || a.scope || ' ', ' admin ') > 0
       ) AS admin
FROM devices d
ORDER BY d.created_at DESC";
    store
        .db()
        .with_conn(|conn| {
            let mut statement = conn.prepare(SQL)?;
            let mut rows = statement.query([])?;
            let mut out = Vec::new();
            while let Some(row) = rows.next()? {
                out.push(DeviceRow {
                    id: row.get(0)?,
                    name: row.get(1)?,
                    platform: row.get(2)?,
                    paired_at: row.get(3)?,
                    revoked_at: row.get(4)?,
                    paired: row.get(5)?,
                    admin: row.get(6)?,
                });
            }
            Ok(out)
        })
        .map_err(OnboardingError::Db)
}

/// The wire shape of a permission tuple.
fn permissions_json(permissions: Permissions) -> serde_json::Value {
    serde_json::json!({
        "sandbox_mode": permissions.sandbox_mode.as_str(),
        "approval_policy": permissions.approval_policy.as_str(),
        "autopilot_ceiling": permissions.autopilot_ceiling.as_str(),
        "telemetry": permissions.telemetry.as_str(),
        "external_comm": "draft only",
        "financial": "disabled",
        "network": "loopback only",
    })
}

/// Serialise a [`Wizard`].
fn wizard_json(wizard: &Wizard) -> serde_json::Value {
    let steps: Vec<serde_json::Value> = wizard
        .steps
        .iter()
        .map(|status| {
            serde_json::json!({
                "id": status.step.as_str(),
                "title": status.step.title(),
                "optional": status.optional,
                "completed_at": status.completed_at,
            })
        })
        .collect();
    serde_json::json!({
        "ok": true,
        "state": wizard.state.as_str(),
        "next_step": wizard.next_step.map(Step::as_str),
        "steps": steps,
    })
}

// ---------------------------------------------------------------------------
// GET handlers
// ---------------------------------------------------------------------------

/// `GET /setup` - the wizard, at whichever step the rows say.
async fn wizard(
    State(state): State<AppState>,
    Extension(request_id): Extension<RequestId>,
) -> Response {
    match build_setup_view(&state) {
        Ok(view) => page(setup_page(&view)),
        Err(error) => ApiError::internal(request_id.0, error.message).into_response(),
    }
}

/// `GET /setup/state` - wizard progress as JSON.
pub async fn setup_state(
    State(state): State<AppState>,
    Extension(request_id): Extension<RequestId>,
    headers: HeaderMap,
) -> Response {
    if !session_valid(&state, &headers) {
        return no_session(&headers, &request_id.0);
    }
    match state.engine.wizard() {
        Ok(wizard) => ok_json(wizard_json(&wizard)),
        Err(error) => refusal(form_error(&error)),
    }
}

/// `GET /dashboard` - health, provider, devices, kill switches.
///
/// A browser without a session is sent to the sign-in form rather than being
/// shown a JSON refusal: landing on a 403 page is a dead end, and the whole point
/// of the listener is a browser session. An API client keeps the documented
/// `403 no_session`.
async fn dashboard(
    State(state): State<AppState>,
    Extension(request_id): Extension<RequestId>,
    headers: HeaderMap,
) -> Response {
    if !session_valid(&state, &headers) {
        return no_dashboard_session(&headers, &request_id.0);
    }
    match build_dashboard_view(&state) {
        Ok(view) => page(dashboard_page(&view)),
        Err(error) => ApiError::internal(request_id.0, error.message).into_response(),
    }
}

/// `GET /dashboard/settings` - the three forms, pre-filled from the database.
///
/// The optional `saved` query value names the group that was just written, so a
/// successful save lands on the page with the notice in that group's own live
/// region rather than in a banner at the top that the reader has to connect to
/// the form below it.
async fn settings(
    State(state): State<AppState>,
    Extension(request_id): Extension<RequestId>,
    headers: HeaderMap,
    uri: Uri,
) -> Response {
    if !session_valid(&state, &headers) {
        return no_dashboard_session(&headers, &request_id.0);
    }
    match build_settings_view(&state) {
        Ok(mut view) => {
            if let Some(group) = saved_group(&uri) {
                view.notice = Some((group, group.saved_notice().to_owned()));
            }
            view.tab = settings_tab(&uri);
            // `?edit=<id>` pre-fills the provider form with that entry. An id
            // that names nothing leaves the form in its add state rather than
            // showing an empty edit form that would refuse every save.
            if let Some(id) = query_value(&uri, "edit") {
                view.provider_edit = view.providers.iter().find(|row| row.id == id).cloned();
            }
            // A sign-in in progress, carried in the query so the page can be a plain
            // form with no script. Absent means no sign-in is being finished.
            if let Some(harness) = query_value(&uri, "harness_signin") {
                view.harness_signin = Some(crate::web::templates::HarnessSignInView {
                    id: query_value(&uri, "harness_id").unwrap_or_default(),
                    signin_id: harness,
                    url: query_value(&uri, "harness_url").unwrap_or_default(),
                    flow: query_value(&uri, "harness_flow").unwrap_or_default(),
                    prompt: query_value(&uri, "harness_prompt").unwrap_or_default(),
                    browser_code: query_value(&uri, "harness_browser_code"),
                });
            }
            page(settings_page(&view))
        }
        Err(error) => ApiError::internal(request_id.0, error.message).into_response(),
    }
}

/// The tab a settings request is showing.
///
/// Three things decide it, in this order:
///
/// 1. `?tab=`, which is what the strip's links carry and what a bookmark holds.
/// 2. `?saved=`, because a save redirects with the group it saved and the notice
///    belongs on the card that produced it - without this, saving the persona
///    would land the operator on Models and the notice would be nowhere.
/// 3. Models, the default.
///
/// An unknown `?tab=` value is not an error: it falls through to the rest of the
/// rules, so a stale bookmark lands on a page rather than on a refusal.
fn settings_tab(uri: &Uri) -> crate::web::templates::SettingsTab {
    use crate::web::templates::SettingsTab;
    if let Some(name) = query_value(uri, "tab")
        && let Some(tab) = SettingsTab::parse(&name)
    {
        return tab;
    }
    if let Some(name) = query_value(uri, "saved") {
        return SettingsTab::for_saved(&name);
    }
    SettingsTab::default()
}

/// `GET /dashboard/activity` - the audit trail, newest first.
async fn activity(
    State(state): State<AppState>,
    Extension(request_id): Extension<RequestId>,
    headers: HeaderMap,
) -> Response {
    if !session_valid(&state, &headers) {
        return no_dashboard_session(&headers, &request_id.0);
    }
    match build_activity_view(&state) {
        Ok(view) => page(activity_page(&view)),
        Err(error) => ApiError::internal(request_id.0, error.message).into_response(),
    }
}

// ---------------------------------------------------------------------------
// Learning
// ---------------------------------------------------------------------------

/// The redirect after the loop's switches save.
const SAVED_LEARNING: &str = "/dashboard/learning?saved=loop";

/// The redirect after one skill is pinned, unpinned or restored.
const SAVED_SKILL: &str = "/dashboard/learning?saved=skill";

/// The redirect after a maintenance pass.
const SAVED_PASS: &str = "/dashboard/learning?saved=pass";

/// `GET /dashboard/learning` - what the loop learned and its two controls.
async fn learning(
    State(state): State<AppState>,
    Extension(request_id): Extension<RequestId>,
    headers: HeaderMap,
    axum::extract::Query(query): axum::extract::Query<BTreeMap<String, String>>,
) -> Response {
    if !session_valid(&state, &headers) {
        return no_dashboard_session(&headers, &request_id.0);
    }
    let notice = match query.get("saved").map(String::as_str) {
        Some("loop") => Some("The learning loop's switches are saved.".to_owned()),
        Some("skill") => Some("The skill was changed.".to_owned()),
        Some("pass") => Some("The maintenance pass ran. Its counts are below.".to_owned()),
        _ => None,
    };
    match build_learning_view(&state, notice) {
        Ok(view) => page(learning_page(&view)),
        Err(error) => ApiError::internal(request_id.0, error.message).into_response(),
    }
}

/// `GET /dashboard/search` - the transcript, searched from the page.
///
/// The search is the same function the turn's `search_sessions` tool calls, so a
/// page and an assistant answer from one index and one expression builder. A
/// failed read is a `500` rather than a page with an empty list: "nothing matched"
/// and "the search did not run" are different facts, and a list that renders the
/// second as the first is a lie the operator cannot see through.
async fn search(
    State(state): State<AppState>,
    Extension(request_id): Extension<RequestId>,
    headers: HeaderMap,
    axum::extract::Query(query): axum::extract::Query<BTreeMap<String, String>>,
) -> Response {
    if !session_valid(&state, &headers) {
        return no_dashboard_session(&headers, &request_id.0);
    }
    let text = query
        .get("q")
        .map(String::as_str)
        .unwrap_or_default()
        .trim()
        .to_owned();
    let engine = &state.engine;
    let setup = match engine.state() {
        Ok(state) => state,
        Err(error) => {
            return ApiError::internal(request_id.0, form_error(&error).message).into_response();
        }
    };
    let mut view = SearchView::new(setup);
    view.chrome = state.chrome();
    view.query = text.clone();
    view.scope = query
        .get("scope")
        .map(|value| value.trim().to_ascii_lowercase())
        .filter(|value| crate::search::SCOPE_VALUES.contains(&value.as_str()))
        .unwrap_or_else(|| crate::search::stored_scope(engine.db()));
    view.role = query
        .get("role")
        .map(|value| value.trim().to_ascii_lowercase())
        .filter(|value| crate::search::ROLE_VALUES.contains(&value.as_str()))
        .unwrap_or_else(|| "all".to_owned());
    if !text.is_empty() || query.contains_key("conversation_id") {
        let request = crate::search::Request {
            query: text.clone(),
            scope: view.scope.clone(),
            conversation_id: query.get("conversation_id").cloned(),
            role: view.role.clone(),
            since: None,
            until: None,
            mode: crate::search::Mode::Discovery,
            limit: crate::search::stored_limit(engine.db()),
            cursor: query.get("cursor").cloned(),
        };
        match crate::search::search(engine.db(), &request) {
            Ok(page) => {
                view.hits = page.hits;
                view.total = page.total;
                view.cursor = page.cursor;
            }
            Err(error) => {
                return ApiError::internal(
                    request_id.0,
                    format!("the transcript could not be searched: {error}"),
                )
                .into_response();
            }
        }
    }
    page(search_page(&view))
}

/// `GET /dashboard/workboard` - the board, filtered by the query.
async fn workboard(
    State(state): State<AppState>,
    Extension(request_id): Extension<RequestId>,
    headers: HeaderMap,
    axum::extract::Query(query): axum::extract::Query<BTreeMap<String, String>>,
) -> Response {
    if !session_valid(&state, &headers) {
        return no_dashboard_session(&headers, &request_id.0);
    }
    let mut view = match build_work_view(&state) {
        Ok(view) => view,
        Err(error) => return refusal(error),
    };
    let filter = query
        .get("status")
        .map(|value| value.trim().to_ascii_lowercase())
        .filter(|value| crate::workboard::STATUSES.contains(&value.as_str()));
    if let Some(status) = &filter {
        view.items.retain(|item| item.status == *status);
        view.filter = Some(status.clone());
    }
    view.notice = match query.get("saved").map(String::as_str) {
        Some("add") => Some("The task is on the board.".to_owned()),
        Some("move") => Some("The task moved.".to_owned()),
        Some("drop") => Some("The task is off the board.".to_owned()),
        _ => None,
    };
    page(workboard_page(&view))
}

fn build_work_view(state: &AppState) -> Result<WorkView, FormError> {
    let engine = &state.engine;
    let mut view = WorkView::new(engine.state().map_err(|error| form_error(&error))?);
    view.chrome = state.chrome();
    view.items =
        crate::workboard::list(engine.db(), None, 200).map_err(|error| db_error(&error))?;
    view.default_project = crate::workboard::default_project(engine.db()).unwrap_or_default();
    Ok(view)
}

/// `POST /dashboard/workboard/add` - one new task.
async fn add_work(
    State(state): State<AppState>,
    Extension(request_id): Extension<RequestId>,
    headers: HeaderMap,
    body: Body,
) -> Response {
    let as_html = wants_html(&headers);
    if !session_valid(&state, &headers) {
        return no_dashboard_session(&headers, &request_id.0);
    }
    let fields = match read_fields(&headers, body).await {
        Ok(fields) => fields,
        Err(error) => return fail_work(&state, as_html, error),
    };
    let draft = crate::workboard::Draft {
        title: field(&fields, "title").to_owned(),
        project: Some(field(&fields, "project").to_owned()),
        due: Some(field(&fields, "due").to_owned()),
        owner_kind: Some("operator".to_owned()),
        ..crate::workboard::Draft::default()
    };
    match crate::workboard::create(state.engine.db(), &draft) {
        Ok(id) => {
            let _ = state.engine.auth().audit(
                "loopback",
                "workboard.changed",
                Some(&format!("create id={id}")),
            );
            see_other(SAVED_WORK_ADD)
        }
        Err(error) => fail_work(
            &state,
            as_html,
            FormError::new(Some("title"), "workboard_invalid", error),
        ),
    }
}

/// `POST /dashboard/workboard/item` - move or drop one task.
async fn change_work(
    State(state): State<AppState>,
    Extension(request_id): Extension<RequestId>,
    headers: HeaderMap,
    body: Body,
) -> Response {
    let as_html = wants_html(&headers);
    if !session_valid(&state, &headers) {
        return no_dashboard_session(&headers, &request_id.0);
    }
    let fields = match read_fields(&headers, body).await {
        Ok(fields) => fields,
        Err(error) => return fail_work(&state, as_html, error),
    };
    let id = field(&fields, "id").to_owned();
    let detail = format!("{} id={id}", field(&fields, "action"));
    let outcome = if field(&fields, "action") == "delete" {
        crate::workboard::remove(state.engine.db(), &id)
            .map(|found| (found, SAVED_WORK_DROP))
            .map_err(|error| error.to_string())
    } else {
        let change = crate::workboard::Change {
            title: None,
            status: Some(field(&fields, "status").to_owned()),
            project: None,
            due: None,
        };
        crate::workboard::patch(state.engine.db(), &id, &change)
            .map(|found| (found, SAVED_WORK_MOVE))
    };
    match outcome {
        Ok((true, target)) => {
            let _ = state
                .engine
                .auth()
                .audit("loopback", "workboard.changed", Some(&detail));
            see_other(target)
        }
        Ok((false, _)) => fail_work(
            &state,
            as_html,
            FormError::new(None, "workboard_missing", "no such task on the board"),
        ),
        Err(error) => fail_work(
            &state,
            as_html,
            FormError::new(None, "workboard_invalid", error),
        ),
    }
}

/// A workboard refusal, rendered on its own page.
fn fail_work(state: &AppState, as_html: bool, error: FormError) -> Response {
    let status = failure_status(&error.code);
    if as_html {
        match build_work_view(state) {
            Ok(mut view) => {
                view.error = Some(error);
                page_with_status(workboard_page(&view), status)
            }
            Err(build_error) => refusal(build_error),
        }
    } else {
        refusal(error)
    }
}

const SAVED_WORK_ADD: &str = "/dashboard/workboard?saved=add";
const SAVED_WORK_MOVE: &str = "/dashboard/workboard?saved=move";
const SAVED_WORK_DROP: &str = "/dashboard/workboard?saved=drop";

/// `POST /dashboard/processes/{id}/kill` - stop one background process.
///
/// The page's hand on the same handle table the `process` tool and the device
/// route use. Stop means SIGTERM and then SIGKILL, exactly as the tool does, so
/// the two surfaces cannot stop work differently.
async fn kill_background_process(
    State(state): State<AppState>,
    Extension(request_id): Extension<RequestId>,
    headers: HeaderMap,
    axum::extract::Path(id): axum::extract::Path<String>,
) -> Response {
    if !session_valid(&state, &headers) {
        return no_dashboard_session(&headers, &request_id.0);
    }
    let engine = &state.engine;
    let workspace = engine
        .workspace_path()
        .unwrap_or_else(|_| std::path::PathBuf::from("."));
    let _ = crate::process::Desk::new(engine.db().clone(), &workspace).kill_by_id(&id);
    axum::response::Redirect::to(crate::admin::ROUTE_DASHBOARD).into_response()
}

/// `POST /dashboard/learning/save` - the master switch, review and curator.
async fn save_learning(
    State(state): State<AppState>,
    Extension(request_id): Extension<RequestId>,
    headers: HeaderMap,
    body: Body,
) -> Response {
    let as_html = wants_html(&headers);
    if !session_valid(&state, &headers) {
        return no_dashboard_session(&headers, &request_id.0);
    }
    let fields = match read_fields(&headers, body).await {
        Ok(fields) => fields,
        Err(error) => return fail_learning(&state, as_html, error),
    };
    let switches = crate::learning::Switches {
        enabled: flag(&fields, "learning_enabled"),
        review: flag(&fields, "learning_review"),
        curator: flag(&fields, "learning_curator"),
    };
    let db = state.engine.db();
    if let Err(error) = crate::learning::save_switches(db, switches) {
        return store_failure(&request_id.0, "the learning switches", error);
    }
    let detail = format!(
        "enabled={}; review={}; curator={}",
        switches.enabled, switches.review, switches.curator
    );
    if let Err(error) = state
        .engine
        .auth()
        .audit("loopback", "settings.learning", Some(&detail))
    {
        return audit_failure(&request_id.0, "settings.learning", error);
    }
    see_other(SAVED_LEARNING)
}

/// `POST /dashboard/learning/skill` - pin, unpin or restore one learned skill.
async fn learning_skill(
    State(state): State<AppState>,
    Extension(request_id): Extension<RequestId>,
    headers: HeaderMap,
    body: Body,
) -> Response {
    let as_html = wants_html(&headers);
    if !session_valid(&state, &headers) {
        return no_dashboard_session(&headers, &request_id.0);
    }
    let fields = match read_fields(&headers, body).await {
        Ok(fields) => fields,
        Err(error) => return fail_learning(&state, as_html, error),
    };
    let key = field(&fields, "key").to_owned();
    let action = field(&fields, "action").to_owned();
    if !crate::skills::valid_key(&key) {
        return fail_learning(
            &state,
            as_html,
            FormError::new(Some("key"), "key_invalid", "that is not a skill key"),
        );
    }
    let Some(shelf) = crate::learning::Shelf::for_engine(&state.engine) else {
        return fail_learning(
            &state,
            as_html,
            FormError::new(
                None,
                "library_missing",
                "no skill library resolves on this host",
            ),
        );
    };
    let db = state.engine.db();
    let detail = match action.as_str() {
        "pin" | "unpin" => {
            let pinned = action == "pin";
            match crate::learning::set_pinned(db, &key, pinned) {
                Ok(true) => format!("{action} {key}"),
                Ok(false) => {
                    return fail_learning(
                        &state,
                        as_html,
                        FormError::new(
                            None,
                            "skill_unknown",
                            "no skill with that key is in the ledger",
                        ),
                    );
                }
                Err(error) => return store_failure(&request_id.0, "the skill row", error),
            }
        }
        "restore" => match crate::learning::restore(&shelf, &key) {
            Ok(path) => {
                let _ = crate::learning::set_state(db, &key, crate::learning::State::Active);
                format!("restore {key} from {}", path.display())
            }
            Err(error) => {
                return fail_learning(
                    &state,
                    as_html,
                    FormError::new(None, "restore_refused", error.to_string()),
                );
            }
        },
        other => {
            return fail_learning(
                &state,
                as_html,
                FormError::new(
                    None,
                    "action_invalid",
                    format!("`{other}` is not an action this page offers"),
                ),
            );
        }
    };
    if let Err(error) = state
        .engine
        .auth()
        .audit("loopback", "learning.skill", Some(&detail))
    {
        return audit_failure(&request_id.0, "learning.skill", error);
    }
    see_other(SAVED_SKILL)
}

/// `POST /dashboard/learning/curator` - run one maintenance pass now.
async fn run_learning_curator(
    State(state): State<AppState>,
    Extension(request_id): Extension<RequestId>,
    headers: HeaderMap,
) -> Response {
    if !session_valid(&state, &headers) {
        return no_dashboard_session(&headers, &request_id.0);
    }
    let Some(shelf) = crate::learning::Shelf::for_engine(&state.engine) else {
        return ApiError::internal(
            request_id.0,
            "no skill library resolves on this host".to_owned(),
        )
        .into_response();
    };
    // The pass may make one provider call for the consolidation review, so it runs
    // on a blocking task rather than holding the listener's runtime.
    let engine = state.engine.clone();
    let task = tokio::task::spawn_blocking(move || {
        let config = crate::learning_worker::review_config_for(&engine);
        let review = config.as_ref().map(|config| {
            let runner: &crate::learning_worker::Runner =
                &crate::learning_worker::production_runner;
            (runner, config)
        });
        crate::learning_worker::run_curator_with(engine.db(), &shelf, review)
    });
    match task.await {
        Ok(Ok(outcome)) => {
            let detail = format!(
                "checked={}; stale={}; archived={}; reactivated={}; consolidate_candidates={}; \
                 consolidate_merged={}; consolidate_archived={}",
                outcome.checked,
                outcome.marked_stale,
                outcome.archived,
                outcome.reactivated,
                outcome.consolidation.candidates,
                outcome.consolidation.merged,
                outcome.consolidation.archived
            );
            if let Err(error) =
                state
                    .engine
                    .auth()
                    .audit("loopback", "learning.curator", Some(&detail))
            {
                return audit_failure(&request_id.0, "learning.curator", error);
            }
            see_other(SAVED_PASS)
        }
        Ok(Err(error)) => ApiError::internal(
            request_id.0,
            format!("the maintenance pass failed: {error}"),
        )
        .into_response(),
        Err(join) => ApiError::internal(
            request_id.0,
            format!("the maintenance pass did not finish: {join}"),
        )
        .into_response(),
    }
}

/// Build the learning page.
fn build_learning_view(
    state: &AppState,
    notice: Option<String>,
) -> Result<LearningView, FormError> {
    let engine = &state.engine;
    let db = engine.db();
    let mut view = LearningView::new(engine.state().map_err(|error| form_error(&error))?);
    view.chrome = state.chrome();
    view.switches = crate::learning::Switches::read(db);
    view.totals = crate::learning::totals(db).map_err(|error| db_error(&error))?;
    view.rows = crate::learning::rows(db).map_err(|error| db_error(&error))?;
    view.runs =
        crate::learning::recent_runs(db, LEARNING_RUNS_SHOWN).map_err(|error| db_error(&error))?;
    view.curator = crate::learning::last_curator(db).map_err(|error| db_error(&error))?;
    let stored = engine.setting(crate::skills::SETTING_DIR).ok().flatten();
    view.library = crate::skills::library_dir(stored.as_deref())
        .map(|dir| dir.display().to_string())
        .unwrap_or_default();
    view.interval_hours = crate::learning::interval_hours(db);
    view.stale_days = crate::learning::stale_days(db);
    view.archive_days = crate::learning::archive_days(db);
    view.notice = notice;
    Ok(view)
}

/// How many review runs the page lists.
const LEARNING_RUNS_SHOWN: usize = 20;

/// A refusal on the learning page, rendered where the operator already is.
fn fail_learning(state: &AppState, as_html: bool, error: FormError) -> Response {
    let status = failure_status(&error.code);
    if as_html {
        match build_learning_view(state, None) {
            Ok(mut view) => {
                view.error = Some(error);
                page_with_status(learning_page(&view), status)
            }
            Err(build_error) => refusal(build_error),
        }
    } else {
        refusal(error)
    }
}

// ---------------------------------------------------------------------------
// Skills
// ---------------------------------------------------------------------------

/// The redirect after one skill file saves, back to that skill's editor.
#[must_use]
fn saved_skill_path(key: &str) -> String {
    format!("{ROUTE_SKILLS}?saved=write&edit={key}")
}

/// The redirect after one skill is deleted.
#[must_use]
fn deleted_skill_path(removed: &str) -> String {
    format!("{ROUTE_SKILLS}?saved=deleted&removed={removed}")
}

/// `GET /dashboard/skills` - the library, one editor, and the delete button.
///
/// `?edit=<key>` names the skill in the editor; without it the first skill in the
/// list is, because a page with no editor would make every save a second request.
async fn skills_page_handler(
    State(state): State<AppState>,
    Extension(request_id): Extension<RequestId>,
    headers: HeaderMap,
    axum::extract::Query(query): axum::extract::Query<BTreeMap<String, String>>,
) -> Response {
    if !session_valid(&state, &headers) {
        return no_dashboard_session(&headers, &request_id.0);
    }
    let notice = match query.get("saved").map(String::as_str) {
        Some("write") => Some("The skill file is saved.".to_owned()),
        Some("deleted") => Some(match query.get("removed") {
            Some(path) => format!("The skill is deleted. `{path}` is gone."),
            None => "The skill is deleted.".to_owned(),
        }),
        _ => None,
    };
    let edit = query.get("edit").map(String::as_str);
    // `?delete=<key>` is how another page asks this one to run its confirmation:
    // the Learning page sends a learned skill here instead of growing a second
    // delete of its own.
    let confirming = query.get("delete").cloned();
    let archived_only = matches!(
        query.get("archived").map(String::as_str),
        Some("1" | "true")
    );
    match build_skills_view(&state, notice, edit, confirming, None, archived_only) {
        Ok(view) => page(skills_page(&view)),
        Err(error) => refusal(error),
    }
}

/// `POST /dashboard/skills/restore` - put an archived skill back.
///
/// Archiving is a ledger state now: the file never moved, so this clears the
/// state and nothing else. A directory an older build moved into `.archive/` is
/// renamed back by [`crate::learning::restore`], so both shapes restore.
async fn restore_skill(
    State(state): State<AppState>,
    Extension(request_id): Extension<RequestId>,
    headers: HeaderMap,
    body: Body,
) -> Response {
    let as_html = wants_html(&headers);
    if !session_valid(&state, &headers) {
        return no_dashboard_session(&headers, &request_id.0);
    }
    let fields = match read_fields(&headers, body).await {
        Ok(fields) => fields,
        Err(error) => return fail_skills(&state, as_html, error, None),
    };
    let key = field(&fields, "key").to_owned();
    if !crate::skills::valid_key(&key) {
        return fail_skills(
            &state,
            as_html,
            FormError::new(Some("key"), "key_invalid", "that is not a skill key"),
            None,
        );
    }
    let Some(shelf) = crate::learning::Shelf::for_engine(&state.engine) else {
        return fail_skills(
            &state,
            as_html,
            FormError::new(
                None,
                "no_library",
                "there is no skill library to restore into",
            ),
            None,
        );
    };
    if let Err(error) = crate::learning::restore(&shelf, &key) {
        return fail_skills(
            &state,
            as_html,
            FormError::new(Some("key"), "restore_failed", error.to_string()),
            None,
        );
    }
    if let Err(error) =
        crate::learning::set_state(state.engine.db(), &key, crate::learning::State::Active)
    {
        return store_failure(&request_id.0, "the skill row", error);
    }
    if let Err(error) =
        state
            .engine
            .auth()
            .audit("loopback", "skills.restore", Some(&format!("key={key}")))
    {
        return audit_failure(&request_id.0, "skills.restore", error);
    }
    see_other(ROUTE_SKILLS)
}

/// `POST /dashboard/skills/save` - replace one skill's whole file.
///
/// The write is [`crate::skills::write`], the same function `PUT /v1/skills/{key}`
/// calls: the two surfaces cannot disagree about what a body is, where it lands,
/// or which keys exist.
async fn save_skill(
    State(state): State<AppState>,
    Extension(request_id): Extension<RequestId>,
    headers: HeaderMap,
    body: Body,
) -> Response {
    let as_html = wants_html(&headers);
    if !session_valid(&state, &headers) {
        return no_dashboard_session(&headers, &request_id.0);
    }
    let fields = match read_fields_within(&headers, body, SKILL_FORM_BYTES).await {
        Ok(fields) => fields,
        Err(error) => return fail_skills(&state, as_html, error, None),
    };
    let key = field(&fields, "key").to_owned();
    // Not trimmed: the file is the operator's text, and a leading blank line is
    // theirs to keep. The empty check is the service's, on `trim()`.
    let content = fields.get("content").cloned().unwrap_or_default();
    let stored = state
        .engine
        .setting(crate::skills::SETTING_DIR)
        .ok()
        .flatten();
    match crate::skills::write(state.engine.db(), stored.as_deref(), &key, &content) {
        Ok(bytes) => {
            let detail = format!("write {key} ({bytes} bytes)");
            if let Err(error) = state
                .engine
                .auth()
                .audit("loopback", "skills.write", Some(&detail))
            {
                return audit_failure(&request_id.0, "skills.write", error);
            }
            see_other_to(saved_skill_path(&key))
        }
        // The refusal keeps the draft in the box. Losing what the operator typed
        // to a validation error would teach them to write elsewhere.
        Err(error) => fail_skills(
            &state,
            as_html,
            skill_form_error(error),
            Some((&key, &content)),
        ),
    }
}

/// `POST /dashboard/skills/delete` - archive one skill, in two presses.
///
/// The first press renders the confirmation and writes nothing. The second
/// carries `confirm=true` and calls [`crate::skills::delete`], which is the same
/// function `DELETE /v1/skills/{key}` calls. A confirmation is a page state rather
/// than a script, so it works with JavaScript off.
async fn delete_skill(
    State(state): State<AppState>,
    Extension(request_id): Extension<RequestId>,
    headers: HeaderMap,
    body: Body,
) -> Response {
    let as_html = wants_html(&headers);
    if !session_valid(&state, &headers) {
        return no_dashboard_session(&headers, &request_id.0);
    }
    let fields = match read_fields(&headers, body).await {
        Ok(fields) => fields,
        Err(error) => return fail_skills(&state, as_html, error, None),
    };
    let key = field(&fields, "key").to_owned();
    if !flag(&fields, "confirm") {
        return match build_skills_view(&state, None, Some(&key), Some(key.clone()), None, false) {
            Ok(view) => page(skills_page(&view)),
            Err(error) => refusal(error),
        };
    }
    let stored = state
        .engine
        .setting(crate::skills::SETTING_DIR)
        .ok()
        .flatten();
    match crate::skills::delete(state.engine.db(), stored.as_deref(), &key) {
        Ok(removed) => {
            let detail = format!("delete {key} ({removed})");
            if let Err(error) =
                state
                    .engine
                    .auth()
                    .audit("loopback", "skills.delete", Some(&detail))
            {
                return audit_failure(&request_id.0, "skills.delete", error);
            }
            see_other_to(deleted_skill_path(&removed))
        }
        Err(error) => fail_skills(&state, as_html, skill_form_error(error), None),
    }
}

/// `GET /dashboard/roster` - the standing agents, and the form that edits one.
///
/// `?edit=<name>` fills the form with a row; `?saved=` carries the notice a
/// redirect left behind. A name in `?delete=` asks the page to render its
/// confirmation instead of the form, which is the same two-press shape the skill
/// library uses so the two pages cannot differ about what a delete costs.
async fn roster_page_handler(
    State(state): State<AppState>,
    Extension(request_id): Extension<RequestId>,
    headers: HeaderMap,
    axum::extract::Query(query): axum::extract::Query<BTreeMap<String, String>>,
) -> Response {
    if !session_valid(&state, &headers) {
        return no_dashboard_session(&headers, &request_id.0);
    }
    let notice = match query.get("saved").map(String::as_str) {
        Some("create") => Some("The standing agent is added.".to_owned()),
        Some("update") => Some("The standing agent is saved.".to_owned()),
        Some("toggle") => Some("The standing agent is switched.".to_owned()),
        Some("delete") => Some("The standing agent is deleted.".to_owned()),
        _ => None,
    };
    let edit = query.get("edit").map(String::as_str);
    let confirming = query.get("delete").cloned();
    match build_roster_view(&state, notice, edit, confirming, None) {
        Ok(view) => page(roster_page(&view)),
        Err(error) => refusal(error),
    }
}

/// `POST /dashboard/roster/save` - create a row, or replace the one with that name.
///
/// One handler for both, because a row's identity is its name. The refusal path
/// keeps the operator's text in the form: a save that lost the brief it was
/// editing would make a bound a data-loss bug.
async fn save_roster_agent(
    State(state): State<AppState>,
    Extension(request_id): Extension<RequestId>,
    headers: HeaderMap,
    body: Body,
) -> Response {
    let as_html = wants_html(&headers);
    if !session_valid(&state, &headers) {
        return no_dashboard_session(&headers, &request_id.0);
    }
    let fields = match read_fields_within(&headers, body, ROSTER_FORM_BYTES).await {
        Ok(fields) => fields,
        Err(error) => return fail_roster(&state, as_html, error, None),
    };
    let draft = RosterDraft {
        name: field(&fields, "name").trim().to_owned(),
        role: field(&fields, "role").trim().to_owned(),
        instructions: field(&fields, "instructions").trim().to_owned(),
        tool_policy: if field(&fields, "tool_policy")
            == crate::roster::ToolPolicy::ReadOnly.as_str()
        {
            crate::roster::ToolPolicy::ReadOnly.as_str()
        } else {
            crate::roster::ToolPolicy::Inherit.as_str()
        },
        model_role: field(&fields, "model_role").trim().to_owned(),
        memory_scope: field(&fields, "memory_scope").trim().to_owned(),
        // A create omits the box when it is off, and an edit that leaves it
        // unchecked means the same thing, so absence is the off signal here too.
        enabled: flag(&fields, "enabled"),
    };
    let canonical = crate::roster::canonical_name(&draft.name);
    let stored = crate::roster::Draft {
        name: canonical.clone(),
        role: draft.role.clone(),
        instructions: draft.instructions.clone(),
        tool_policy: if draft.tool_policy == crate::roster::ToolPolicy::ReadOnly.as_str() {
            crate::roster::ToolPolicy::ReadOnly
        } else {
            crate::roster::ToolPolicy::Inherit
        },
        model_role: Some(draft.model_role.clone()).filter(|value| !value.is_empty()),
        memory_scope: Some(draft.memory_scope.clone()).filter(|value| !value.is_empty()),
    };
    let existing = match crate::roster::get_by_name(state.engine.db(), &canonical) {
        Ok(row) => row,
        Err(error) => {
            return fail_roster(
                &state,
                as_html,
                FormError::new(None, "roster_unavailable", error.to_string()),
                None,
            );
        }
    };
    let result = match &existing {
        Some(_) => crate::roster::update(state.engine.db(), &canonical, &stored).map(|_| ()),
        None => crate::roster::create(state.engine.db(), &stored).map(|_| ()),
    };
    match result {
        Ok(()) => {
            // The switch is a separate column from the brief, so a save states it
            // explicitly rather than leaving a disabled row enabled by omission.
            if let Err(error) =
                crate::roster::set_enabled(state.engine.db(), &canonical, draft.enabled)
            {
                return fail_roster(&state, as_html, roster_form_error(error), Some(draft));
            }
            let action = if existing.is_some() {
                "roster.update"
            } else {
                "roster.create"
            };
            let detail = format!("name={canonical}; enabled={}", draft.enabled);
            if let Err(error) = state.engine.auth().audit("loopback", action, Some(&detail)) {
                return audit_failure(&request_id.0, action, error);
            }
            see_other_to(format!(
                "{}?saved={}",
                ROUTE_ROSTER,
                if existing.is_some() {
                    "update"
                } else {
                    "create"
                }
            ))
        }
        Err(error) => fail_roster(&state, as_html, roster_form_error(error), Some(draft)),
    }
}

/// `POST /dashboard/roster/toggle` - enable or disable one row.
async fn toggle_roster_agent(
    State(state): State<AppState>,
    Extension(request_id): Extension<RequestId>,
    headers: HeaderMap,
    body: Body,
) -> Response {
    let as_html = wants_html(&headers);
    if !session_valid(&state, &headers) {
        return no_dashboard_session(&headers, &request_id.0);
    }
    let fields = match read_fields_within(&headers, body, ROSTER_FORM_BYTES).await {
        Ok(fields) => fields,
        Err(error) => return fail_roster(&state, as_html, error, None),
    };
    let name = crate::roster::canonical_name(field(&fields, "name"));
    let enabled = flag(&fields, "enabled");
    match crate::roster::set_enabled(state.engine.db(), &name, enabled) {
        Ok(()) => {
            let detail = format!("name={name}; enabled={enabled}");
            if let Err(error) =
                state
                    .engine
                    .auth()
                    .audit("loopback", "roster.toggle", Some(&detail))
            {
                return audit_failure(&request_id.0, "roster.toggle", error);
            }
            see_other_to(format!("{ROUTE_ROSTER}?saved=toggle"))
        }
        Err(error) => fail_roster(&state, as_html, roster_form_error(error), None),
    }
}

/// `POST /dashboard/roster/delete` - remove one row, on the second press.
async fn delete_roster_agent(
    State(state): State<AppState>,
    Extension(request_id): Extension<RequestId>,
    headers: HeaderMap,
    body: Body,
) -> Response {
    let as_html = wants_html(&headers);
    if !session_valid(&state, &headers) {
        return no_dashboard_session(&headers, &request_id.0);
    }
    let fields = match read_fields_within(&headers, body, ROSTER_FORM_BYTES).await {
        Ok(fields) => fields,
        Err(error) => return fail_roster(&state, as_html, error, None),
    };
    let name = crate::roster::canonical_name(field(&fields, "name"));
    if !flag(&fields, "confirm") {
        return match build_roster_view(&state, None, None, Some(name), None) {
            Ok(view) => page(roster_page(&view)),
            Err(error) => refusal(error),
        };
    }
    match crate::roster::delete(state.engine.db(), &name) {
        Ok(true) => {
            let detail = format!("name={name}");
            if let Err(error) =
                state
                    .engine
                    .auth()
                    .audit("loopback", "roster.delete", Some(&detail))
            {
                return audit_failure(&request_id.0, "roster.delete", error);
            }
            see_other_to(format!("{ROUTE_ROSTER}?saved=delete"))
        }
        Ok(false) => fail_roster(
            &state,
            as_html,
            FormError::new(
                Some("name"),
                "roster_unknown_agent",
                format!("`{name}` is not on the roster, so nothing was deleted"),
            ),
            None,
        ),
        Err(error) => fail_roster(&state, as_html, roster_form_error(error), None),
    }
}

/// Build the roster page.
///
/// A roster that cannot be read still draws, for the same reason the skills page
/// does: the table is the thing the operator came for, and a page that refused to
/// render would hide the fact that the read failed rather than report it.
fn build_roster_view(
    state: &AppState,
    notice: Option<String>,
    edit: Option<&str>,
    confirming: Option<String>,
    draft: Option<RosterDraft>,
) -> Result<RosterView, FormError> {
    let engine = &state.engine;
    let mut view = RosterView::new(engine.state().map_err(|error| form_error(&error))?);
    view.chrome = state.chrome();
    view.notice = notice;
    view.confirming = confirming;
    view.workspace = match engine.setting(SETTING_WORKSPACE).ok().flatten() {
        Some(stored) if !stored.trim().is_empty() => stored,
        _ => engine
            .workspace_path()
            .map(|path| path.display().to_string())
            .unwrap_or_default(),
    };
    match crate::roster::list(engine.db()) {
        Ok(rows) => {
            // The row being edited, then a failed save's own text, then nothing.
            view.editing = match draft {
                Some(draft) => Some(draft),
                None => edit
                    .and_then(|name| {
                        let canonical = crate::roster::canonical_name(name);
                        rows.iter().find(|row| row.name == canonical)
                    })
                    .map(|row| RosterDraft {
                        name: row.name.clone(),
                        role: row.role.clone(),
                        instructions: row.instructions.clone(),
                        tool_policy: row.tool_policy.as_str(),
                        model_role: row.model_role.clone().unwrap_or_default(),
                        memory_scope: row.memory_scope.clone().unwrap_or_default(),
                        enabled: row.enabled,
                    }),
            };
            view.agents = rows;
        }
        Err(error) => {
            view.error = Some(FormError::new(
                None,
                "roster_unavailable",
                format!("the roster could not be read: {error}"),
            ));
        }
    }
    Ok(view)
}

/// Answer a refused roster form, keeping the operator's text in HTML mode.
fn fail_roster(
    state: &AppState,
    as_html: bool,
    error: FormError,
    draft: Option<RosterDraft>,
) -> Response {
    let status = failure_status(&error.code);
    if as_html {
        let name = draft.as_ref().map(|draft| draft.name.clone());
        match build_roster_view(state, None, name.as_deref(), None, draft) {
            Ok(mut view) => {
                view.error = Some(error);
                page_with_status(roster_page(&view), status)
            }
            Err(build_error) => refusal(build_error),
        }
    } else {
        refusal(error)
    }
}

/// `GET /dashboard/triggers` - the trigger table and the form that mints one.
///
/// `?minted=<token>` is how the one response that carried a token hands it to the
/// page that shows it. The token is in the redirect URL once, which is the same
/// single exposure as rendering it inline, and it is never stored.
async fn triggers_page_handler(
    State(state): State<AppState>,
    Extension(request_id): Extension<RequestId>,
    headers: HeaderMap,
    axum::extract::Query(query): axum::extract::Query<BTreeMap<String, String>>,
) -> Response {
    if !session_valid(&state, &headers) {
        return no_dashboard_session(&headers, &request_id.0);
    }
    let notice = match query.get("saved").map(String::as_str) {
        Some("create") => Some("The trigger is added. Its token is below.".to_owned()),
        Some("rotate") => Some("The trigger is saved and its token is rotated.".to_owned()),
        Some("toggle") => Some("The trigger is switched.".to_owned()),
        Some("delete") => Some("The trigger is deleted.".to_owned()),
        _ => None,
    };
    let minted = query
        .get("minted")
        .filter(|token| !token.is_empty())
        .map(|token| MintedToken {
            name: query.get("name").cloned().unwrap_or_default(),
            token: token.clone(),
            path: format!("/hooks/{token}"),
        });
    let edit = query.get("edit").map(String::as_str);
    let confirming = query.get("delete").cloned();
    match build_triggers_view(&state, notice, edit, confirming, None, minted) {
        Ok(view) => page(triggers_page(&view)),
        Err(error) => refusal(error),
    }
}

/// `POST /dashboard/triggers/save` - create a trigger, or replace one and rotate.
async fn save_trigger(
    State(state): State<AppState>,
    Extension(request_id): Extension<RequestId>,
    headers: HeaderMap,
    body: Body,
) -> Response {
    let as_html = wants_html(&headers);
    if !session_valid(&state, &headers) {
        return no_dashboard_session(&headers, &request_id.0);
    }
    let fields = match read_fields_within(&headers, body, TRIGGER_FORM_BYTES).await {
        Ok(fields) => fields,
        Err(error) => return fail_triggers(&state, as_html, error, None),
    };
    let draft = TriggerDraft {
        name: crate::trigger::canonical_name(field(&fields, "name")),
        prompt: field(&fields, "prompt").trim().to_owned(),
        max_per_hour: field(&fields, "max_per_hour")
            .trim()
            .parse::<i64>()
            .unwrap_or(crate::trigger::DEFAULT_MAX_PER_HOUR),
        enabled: flag(&fields, "enabled"),
    };
    let stored = crate::trigger::Draft {
        name: draft.name.clone(),
        prompt: draft.prompt.clone(),
        max_per_hour: draft.max_per_hour,
    };
    let existing = match crate::trigger::get_by_name(state.engine.db(), &draft.name) {
        Ok(row) => row,
        Err(error) => {
            return fail_triggers(
                &state,
                as_html,
                FormError::new(None, error.code(), error.reason()),
                None,
            );
        }
    };
    let result = match &existing {
        Some(_) => crate::trigger::update(state.engine.db(), &draft.name, &stored),
        None => crate::trigger::create(state.engine.db(), &stored),
    };
    let minted = match result {
        Ok(minted) => minted,
        Err(error) => {
            return fail_triggers(&state, as_html, trigger_form_error(error), Some(draft));
        }
    };
    if let Err(error) = crate::trigger::set_enabled(state.engine.db(), &draft.name, draft.enabled) {
        return fail_triggers(&state, as_html, trigger_form_error(error), Some(draft));
    }
    let action = if existing.is_some() {
        "trigger.rotate"
    } else {
        "trigger.create"
    };
    // The audit row names the row and never the token: a credential in the audit
    // trail is a credential in every export of it.
    let detail = format!(
        "name={}; enabled={}; max_per_hour={}",
        draft.name, draft.enabled, draft.max_per_hour
    );
    if let Err(error) = state.engine.auth().audit("loopback", action, Some(&detail)) {
        return audit_failure(&request_id.0, action, error);
    }
    see_other_to(format!(
        "{}?saved={}&minted={}&name={}",
        ROUTE_TRIGGERS,
        if existing.is_some() {
            "rotate"
        } else {
            "create"
        },
        minted.token,
        draft.name
    ))
}

/// `POST /dashboard/triggers/toggle` - enable or disable one row.
async fn toggle_trigger(
    State(state): State<AppState>,
    Extension(request_id): Extension<RequestId>,
    headers: HeaderMap,
    body: Body,
) -> Response {
    let as_html = wants_html(&headers);
    if !session_valid(&state, &headers) {
        return no_dashboard_session(&headers, &request_id.0);
    }
    let fields = match read_fields_within(&headers, body, TRIGGER_FORM_BYTES).await {
        Ok(fields) => fields,
        Err(error) => return fail_triggers(&state, as_html, error, None),
    };
    let name = crate::trigger::canonical_name(field(&fields, "name"));
    let enabled = flag(&fields, "enabled");
    match crate::trigger::set_enabled(state.engine.db(), &name, enabled) {
        Ok(()) => {
            let detail = format!("name={name}; enabled={enabled}");
            if let Err(error) =
                state
                    .engine
                    .auth()
                    .audit("loopback", "trigger.toggle", Some(&detail))
            {
                return audit_failure(&request_id.0, "trigger.toggle", error);
            }
            see_other_to(format!("{ROUTE_TRIGGERS}?saved=toggle"))
        }
        Err(error) => fail_triggers(&state, as_html, trigger_form_error(error), None),
    }
}

/// `POST /dashboard/triggers/delete` - remove one row, on the second press.
async fn delete_trigger(
    State(state): State<AppState>,
    Extension(request_id): Extension<RequestId>,
    headers: HeaderMap,
    body: Body,
) -> Response {
    let as_html = wants_html(&headers);
    if !session_valid(&state, &headers) {
        return no_dashboard_session(&headers, &request_id.0);
    }
    let fields = match read_fields_within(&headers, body, TRIGGER_FORM_BYTES).await {
        Ok(fields) => fields,
        Err(error) => return fail_triggers(&state, as_html, error, None),
    };
    let name = crate::trigger::canonical_name(field(&fields, "name"));
    if !flag(&fields, "confirm") {
        return match build_triggers_view(&state, None, None, Some(name), None, None) {
            Ok(view) => page(triggers_page(&view)),
            Err(error) => refusal(error),
        };
    }
    match crate::trigger::delete(state.engine.db(), &name) {
        Ok(true) => {
            let detail = format!("name={name}");
            if let Err(error) =
                state
                    .engine
                    .auth()
                    .audit("loopback", "trigger.delete", Some(&detail))
            {
                return audit_failure(&request_id.0, "trigger.delete", error);
            }
            see_other_to(format!("{ROUTE_TRIGGERS}?saved=delete"))
        }
        Ok(false) => fail_triggers(
            &state,
            as_html,
            FormError::new(
                Some("name"),
                "trigger_unknown",
                format!("`{name}` is not a trigger, so nothing was deleted"),
            ),
            None,
        ),
        Err(error) => fail_triggers(&state, as_html, trigger_form_error(error), None),
    }
}

/// Build the triggers page.
fn build_triggers_view(
    state: &AppState,
    notice: Option<String>,
    edit: Option<&str>,
    confirming: Option<String>,
    draft: Option<TriggerDraft>,
    minted: Option<MintedToken>,
) -> Result<TriggersView, FormError> {
    let engine = &state.engine;
    let mut view = TriggersView::new(engine.state().map_err(|error| form_error(&error))?);
    view.chrome = state.chrome();
    view.notice = notice;
    view.confirming = confirming;
    view.minted = minted;
    match crate::trigger::list(engine.db()) {
        Ok(rows) => {
            view.editing = match draft {
                Some(draft) => Some(draft),
                None => edit
                    .and_then(|name| {
                        let canonical = crate::trigger::canonical_name(name);
                        rows.iter().find(|row| row.name == canonical)
                    })
                    .map(|row| TriggerDraft {
                        name: row.name.clone(),
                        prompt: row.prompt.clone(),
                        max_per_hour: row.max_per_hour,
                        enabled: row.enabled,
                    }),
            };
            // The fires of the most recent few rows, so the page answers "did it
            // run" without an operator opening every conversation.
            let mut fires = Vec::new();
            for row in rows.iter().take(5) {
                if let Ok(mut recent) = crate::trigger::recent_fires(engine.db(), &row.id, 5) {
                    fires.append(&mut recent);
                }
            }
            fires.sort_by(|left, right| right.fired_at.cmp(&left.fired_at));
            fires.truncate(20);
            view.fires = fires;
            view.triggers = rows;
        }
        Err(error) => {
            view.error = Some(FormError::new(None, error.code(), error.reason()));
        }
    }
    Ok(view)
}

/// Answer a refused trigger form, keeping the operator's text in HTML mode.
fn fail_triggers(
    state: &AppState,
    as_html: bool,
    error: FormError,
    draft: Option<TriggerDraft>,
) -> Response {
    let status = failure_status(&error.code);
    if as_html {
        let name = draft.as_ref().map(|draft| draft.name.clone());
        match build_triggers_view(state, None, name.as_deref(), None, draft, None) {
            Ok(mut view) => {
                view.error = Some(error);
                page_with_status(triggers_page(&view), status)
            }
            Err(build_error) => refusal(build_error),
        }
    } else {
        refusal(error)
    }
}

/// Map a trigger refusal onto the page's field shape.
fn trigger_form_error(error: crate::trigger::TriggerError) -> FormError {
    let field = match error.code() {
        "trigger_name_invalid" | "trigger_name_taken" | "trigger_unknown" => Some("name"),
        "trigger_prompt_invalid" => Some("prompt"),
        "trigger_rate_invalid" => Some("max_per_hour"),
        _ => None,
    };
    FormError::new(field, error.code(), error.reason())
}

/// Map a roster refusal onto the page's field shape.
fn roster_form_error(error: crate::roster::RosterError) -> FormError {
    let field = match error.code() {
        "roster_name_invalid" | "roster_unknown_agent" | "roster_agent_disabled" => Some("name"),
        "roster_role_invalid" => Some("role"),
        "roster_instructions_invalid" => Some("instructions"),
        "roster_tool_policy_invalid" => Some("tool_policy"),
        "roster_scope_outside_workspace" | "roster_scope_missing" | "roster_scope_unusable" => {
            Some("memory_scope")
        }
        _ => None,
    };
    FormError::new(field, error.code(), error.reason())
}

/// Build the skills page.
///
/// A library that cannot be listed still draws: the directory is a setting this
/// page sits beside, and a page that refused to render would hide the field that
/// fixes it. The row that could not be listed is the notice instead.
fn build_skills_view(
    state: &AppState,
    notice: Option<String>,
    edit: Option<&str>,
    confirming: Option<String>,
    draft: Option<(&str, &str)>,
    archived_only: bool,
) -> Result<SkillsView, FormError> {
    let engine = &state.engine;
    let db = engine.db();
    let mut view = SkillsView::new(engine.state().map_err(|error| form_error(&error))?);
    view.chrome = state.chrome();
    let stored = engine.setting(crate::skills::SETTING_DIR).ok().flatten();
    view.enabled = crate::skills::enabled(
        engine
            .setting(crate::skills::SETTING_ENABLED)
            .ok()
            .flatten()
            .as_deref(),
    );
    view.library = crate::skills::library_dir(stored.as_deref())
        .map(|dir| dir.display().to_string())
        .unwrap_or_default();
    view.notice = notice;
    view.confirming = confirming;
    let (mut skills, _library) = match crate::skills::list(db, stored.as_deref()) {
        Ok(found) => found,
        Err(error) => {
            view.error = Some(FormError::new(
                None,
                "library_unreadable",
                error.to_string(),
            ));
            return Ok(view);
        }
    };
    view.archived_only = archived_only;
    // Consolidation candidates are computed from the live library, not only the
    // rows the current filter happens to show: an archived duplicate is already
    // out of the catalog, and the operator is comparing what a turn still pays for.
    view.overlaps = crate::skills::overlaps(&skills, 50);
    view.overlaps.truncate(20);
    if archived_only {
        // The filter narrows the table, not the editor: a skill opened by key is
        // still editable after the filter was switched on.
        skills.retain(|skill| {
            matches!(skill.state, crate::learning::State::Archived)
                || edit.is_some_and(|key| key == skill.key)
        });
    }
    // The named skill, else the first one. `draft` is what a failed save tried to
    // write, so the box keeps the operator's text and not the file they replaced.
    let selected = match draft {
        Some((key, content)) => {
            skills
                .iter()
                .find(|skill| skill.key == key)
                .map(|skill| SkillEditor {
                    key: skill.key.clone(),
                    path: skill.path.clone(),
                    content: content.to_owned(),
                    bytes: content.len() as u64,
                })
        }
        None => edit
            .and_then(|key| skills.iter().find(|skill| skill.key == key))
            .or_else(|| skills.first())
            .and_then(|skill| {
                std::fs::read_to_string(&skill.path)
                    .ok()
                    .map(|content| SkillEditor {
                        key: skill.key.clone(),
                        path: skill.path.clone(),
                        content,
                        bytes: skill.bytes,
                    })
            }),
    };
    view.editing = selected;
    view.skills = skills;
    Ok(view)
}

/// A refusal on the skills page, rendered where the operator already is.
fn fail_skills(
    state: &AppState,
    as_html: bool,
    error: FormError,
    draft: Option<(&str, &str)>,
) -> Response {
    let status = failure_status(&error.code);
    if as_html {
        let edit = draft.map(|(key, _)| key);
        match build_skills_view(state, None, edit, None, draft, false) {
            Ok(mut view) => {
                view.error = Some(error);
                page_with_status(skills_page(&view), status)
            }
            Err(build_error) => refusal(build_error),
        }
    } else {
        refusal(error)
    }
}

/// Map a skill refusal onto the page's form shape, with the code it carries.
fn skill_form_error(error: crate::skills::SkillError) -> FormError {
    let field = match error {
        crate::skills::SkillError::KeyInvalid { .. } => Some("key"),
        crate::skills::SkillError::Empty { .. }
        | crate::skills::SkillError::BodyTooLarge { .. } => Some("content"),
        _ => None,
    };
    FormError::new(field, skill_code(&error), error.to_string())
}

/// The code a page prints for a skill refusal, spelled as the device API spells
/// it so one client-side vocabulary covers both surfaces.
fn skill_code(error: &crate::skills::SkillError) -> &'static str {
    match error {
        crate::skills::SkillError::KeyInvalid { .. } => "skill_key_invalid",
        crate::skills::SkillError::Empty { .. } => "skill_content_empty",
        crate::skills::SkillError::BodyTooLarge { .. } => "skill_content_too_large",
        crate::skills::SkillError::Unknown { .. } => "skill_unknown",
        crate::skills::SkillError::Symlink { .. } => "skill_symlink_refused",
        crate::skills::SkillError::NoLibrary { .. } => "skill_library_missing",
        crate::skills::SkillError::PathInvalid { .. } => "skill_path_invalid",
        crate::skills::SkillError::SupportTooLarge { .. } => "skill_content_too_large",
        crate::skills::SkillError::TooLarge { .. }
        | crate::skills::SkillError::Io { .. }
        | crate::skills::SkillError::Db(_) => "skill_io_failed",
    }
}

/// `GET /dashboard/sessions` - every device session, newest first.
async fn sessions(
    State(state): State<AppState>,
    Extension(request_id): Extension<RequestId>,
    headers: HeaderMap,
) -> Response {
    if !session_valid(&state, &headers) {
        return no_dashboard_session(&headers, &request_id.0);
    }
    match build_sessions_view(&state) {
        Ok(view) => page(sessions_page(&view)),
        Err(error) => ApiError::internal(request_id.0, error.message).into_response(),
    }
}

/// `GET /dashboard/sessions/{id}` - one session, its jobs, and their events.
///
/// An id that names no row is a rendered 404 with the error template, never a
/// 200 with an empty page: a blank page looks like a session with nothing in it,
/// which is a different and wrong answer.
async fn session_detail(
    State(state): State<AppState>,
    Extension(request_id): Extension<RequestId>,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> Response {
    if !session_valid(&state, &headers) {
        return no_dashboard_session(&headers, &request_id.0);
    }
    match build_session_detail_view(&state, &id) {
        Ok(Some(view)) => page(session_page(&view)),
        Ok(None) => missing_page(
            &state,
            &request_id.0,
            &headers,
            "session_not_found",
            &format!("no session with id {id} exists on this host"),
        ),
        Err(error) => ApiError::internal(request_id.0, error.message).into_response(),
    }
}

/// `GET /dashboard/devices` - every device, and the form that mints a code.
async fn devices(
    State(state): State<AppState>,
    Extension(request_id): Extension<RequestId>,
    headers: HeaderMap,
) -> Response {
    if !session_valid(&state, &headers) {
        return no_dashboard_session(&headers, &request_id.0);
    }
    match build_devices_view(&state) {
        Ok(view) => page(devices_page(&view)),
        Err(error) => ApiError::internal(request_id.0, error.message).into_response(),
    }
}

// ---------------------------------------------------------------------------
// Environment
// ---------------------------------------------------------------------------
//
// The file this page writes is the one systemd reads at start (`eris.env`), so a
// line here is a line in the daemon's own environment at the next start. Three
// claims hold the page together:
//
// - the list carries names and never values. Nothing on this surface can read a
//   value back, so a screenshot, a log line or a page cache cannot carry a key;
// - a saved value is sealed at mode 0600 and remembered for this run, so the next
//   provider call resolves it without waiting for a restart;
// - a removed value leaves the file and the overlay together, so it stops
//   authenticating on the next call rather than on the next start.

/// `GET /dashboard/env` - the environment file, and the one form that writes it.
async fn environment(
    State(state): State<AppState>,
    Extension(request_id): Extension<RequestId>,
    headers: HeaderMap,
    uri: Uri,
) -> Response {
    if !session_valid(&state, &headers) {
        return no_dashboard_session(&headers, &request_id.0);
    }
    match build_env_view(&state, &uri) {
        Ok(view) => page(env_page(&view)),
        Err(error) => refusal(error),
    }
}

/// `POST /dashboard/env` - add or replace one variable.
///
/// The name is checked before the value, and both before the file is touched: a
/// refused form must not leave a half written line behind. The value is never
/// echoed, logged or audited; the audit row carries the name.
async fn save_environment(
    State(state): State<AppState>,
    Extension(request_id): Extension<RequestId>,
    headers: HeaderMap,
    body: Body,
) -> Response {
    let as_html = wants_html(&headers);
    if !session_valid(&state, &headers) {
        return no_dashboard_session(&headers, &request_id.0);
    }
    let fields = match read_fields(&headers, body).await {
        Ok(fields) => fields,
        Err(error) => return fail_env(&state, as_html, error),
    };

    let name = field(&fields, "env_name").trim().to_owned();
    let value = field(&fields, "env_value").to_owned();

    if let Some(refusal) = crate::providers::env_name_refusal(&name)
        .or_else(|| crate::providers::env_value_refusal(&value))
    {
        return fail_env(
            &state,
            as_html,
            FormError::new(Some(refusal.field), "env_invalid", refusal.message),
        );
    }

    let env_file = state.engine.paths().env_file.clone();
    if let Err(error) = crate::providers::write_env_secret(&env_file, &name, &value) {
        return ApiError::internal(
            request_id.0,
            format!(
                "the variable could not be written to {}: {error}",
                env_file.display()
            ),
        )
        .into_response();
    }
    // The file is a startup mechanism; the overlay is what makes the value work
    // in the run that wrote it. Both hold the same value, so a restart changes
    // nothing an operator can observe.
    crate::oauth::credential::remember_env(&name, &value);
    if let Err(error) =
        AuthStore::new(state.engine.db().clone()).audit("loopback", "environment.set", Some(&name))
    {
        return ApiError::internal(
            request_id.0,
            format!("the variable is saved but the audit row was not: {error}"),
        )
        .into_response();
    }

    if as_html {
        return see_other_to(format!("{ROUTE_ENV}?saved={name}"));
    }
    axum::Json(serde_json::json!({ "ok": true, "name": name })).into_response()
}

/// `POST /dashboard/env/delete` - remove one variable.
async fn delete_environment(
    State(state): State<AppState>,
    Extension(request_id): Extension<RequestId>,
    headers: HeaderMap,
    body: Body,
) -> Response {
    let as_html = wants_html(&headers);
    if !session_valid(&state, &headers) {
        return no_dashboard_session(&headers, &request_id.0);
    }
    let fields = match read_fields(&headers, body).await {
        Ok(fields) => fields,
        Err(error) => return fail_env(&state, as_html, error),
    };
    let name = field(&fields, "env_name").trim().to_owned();
    if name.is_empty() {
        return fail_env(
            &state,
            as_html,
            FormError::new(Some("env_name"), "env_missing", "no variable was named"),
        );
    }
    let env_file = state.engine.paths().env_file.clone();
    match crate::providers::delete_env_entry(&env_file, &name) {
        Ok(true) => {}
        Ok(false) => {
            return fail_env(
                &state,
                as_html,
                FormError::new(
                    Some("env_name"),
                    "env_unknown",
                    format!("`{name}` is not in the environment file"),
                ),
            );
        }
        Err(error) => {
            return ApiError::internal(
                request_id.0,
                format!(
                    "the variable could not be removed from {}: {error}",
                    env_file.display()
                ),
            )
            .into_response();
        }
    }
    // The overlay is the half that is still live. Dropping it here is what makes
    // a removal mean something before the next restart.
    crate::oauth::credential::forget_env(&name);
    if let Err(error) = AuthStore::new(state.engine.db().clone()).audit(
        "loopback",
        "environment.delete",
        Some(&name),
    ) {
        return ApiError::internal(
            request_id.0,
            format!("the variable is removed but the audit row was not: {error}"),
        )
        .into_response();
    }

    if as_html {
        return see_other_to(format!("{ROUTE_ENV}?deleted={name}"));
    }
    axum::Json(serde_json::json!({ "ok": true, "name": name })).into_response()
}

/// The environment page's view: names in the file, plus the names this process
/// inherited that the file does not carry.
fn build_env_view(state: &AppState, uri: &Uri) -> Result<EnvView, FormError> {
    let mut view = EnvView::new(state.engine.state().map_err(|error| form_error(&error))?);
    view.chrome = state.chrome();

    let env_file = state.engine.paths().env_file.clone();
    let names = crate::providers::env_names(&env_file);

    let raw = store::settings_get(state.engine.db(), crate::providers::SETTING_REGISTRY)
        .map_err(|error| db_error(&error))?;
    let providers = raw
        .as_deref()
        .map(crate::providers::parse)
        .transpose()
        .map_err(|error| FormError::new(None, "registry_unreadable", error.message))?
        .unwrap_or_default();

    for name in names {
        let reference = format!("env:{name}");
        let used_by = providers
            .iter()
            .filter(|provider| provider.key_ref.trim() == reference)
            .map(|provider| provider.id.clone())
            .collect();
        view.rows.push(EnvRow {
            name,
            in_file: true,
            used_by,
        });
    }

    // The daemon's own environment, names only: a key that came from the unit
    // file is real and worth showing, and this page must not claim the file is
    // the only place a variable can live.
    let mut inherited: Vec<String> = std::env::vars()
        .map(|(name, _)| name)
        .filter(|name| {
            let upper = name.to_ascii_uppercase();
            (upper.contains("KEY")
                || upper.contains("TOKEN")
                || upper.contains("SECRET")
                || upper.contains("PASSWORD")
                || upper.contains("USER"))
                && !name.starts_with("KALLISTI_")
                && !view.rows.iter().any(|row| &row.name == name)
        })
        .collect();
    inherited.sort();
    inherited.dedup();
    for name in inherited {
        view.rows.push(EnvRow {
            name,
            in_file: false,
            used_by: Vec::new(),
        });
    }

    if let Some(saved) = query_value(uri, "saved") {
        view.notice = Some(format!("`{saved}` is saved. Its value is not shown again."));
    } else if let Some(deleted) = query_value(uri, "deleted") {
        view.notice = Some(format!("`{deleted}` is removed."));
    }
    Ok(view)
}

/// One refused environment form: the page back with the message, or the JSON body.
fn fail_env(state: &AppState, as_html: bool, error: FormError) -> Response {
    let status = failure_status(&error.code);
    if as_html {
        match build_env_view(state, &Uri::from_static(ROUTE_ENV)) {
            Ok(mut view) => {
                view.error = Some(error);
                page_with_status(env_page(&view), status)
            }
            Err(build_error) => refusal(build_error),
        }
    } else {
        refusal(error)
    }
}

// ---------------------------------------------------------------------------
// Backups
//
// The heavy lifting is `crate::backup`, unchanged. These handlers add three
// things and nothing else: a page over the archive directory, one POST that
// writes an archive, and one POST that restores one behind a filename-twice
// confirmation gate.
// ---------------------------------------------------------------------------

/// `GET /dashboard/backups` - every archive, whether each verifies, and the two
/// forms.
///
/// The query value names what just happened (`created` or `restored`) so the
/// notice survives the 303 that follows a form post. It is a filename in a URL,
/// not a path: it was generated here or validated as a bare name before it got
/// into the redirect.
async fn backups_page_handler(
    State(state): State<AppState>,
    Extension(request_id): Extension<RequestId>,
    headers: HeaderMap,
    uri: Uri,
) -> Response {
    if !session_valid(&state, &headers) {
        return no_dashboard_session(&headers, &request_id.0);
    }
    match build_backups_view(&state) {
        Ok(mut view) => {
            view.notice = backup_notice(&view, &uri);
            page(backups_page(&view))
        }
        Err(error) => ApiError::internal(request_id.0, error.message).into_response(),
    }
}

/// `POST /dashboard/backups/create` - write one archive into the archive
/// directory and audit it.
///
/// The name is generated by the daemon, never supplied by the caller, so this
/// route has no field that could name a path. A failure is never an empty 200:
/// the browser gets the page back with the reason and the CLI's exit class, and
/// an API client gets the code and the class in the body.
async fn create_backup(
    State(state): State<AppState>,
    Extension(request_id): Extension<RequestId>,
    headers: HeaderMap,
) -> Response {
    let as_html = wants_html(&headers);
    if !session_valid(&state, &headers) {
        return no_dashboard_session(&headers, &request_id.0);
    }
    let paths = state.engine.paths().clone();
    match backups::create_archive(&paths) {
        Ok(report) => {
            let name = report
                .archive
                .file_name()
                .map(|name| name.to_string_lossy().into_owned())
                .unwrap_or_default();
            // A digest is not a secret, and it is the one field that lets an
            // operator match the audit row to the file on disk.
            let detail = format!(
                "filename={name} sha256={} bytes={}",
                report.archive_sha256, report.archive_bytes
            );
            match store::audit_write(state.db(), "loopback", "backup.create", Some(&detail)) {
                Ok(()) => see_other_to(format!(
                    "{ROUTE_BACKUPS}?created={}",
                    backups::query_encode(&name)
                )),
                Err(error) => backup_refusal(
                    &state,
                    as_html,
                    &request_id.0,
                    FormError::new(
                        None,
                        "db_error",
                        format!(
                            "the archive {name} was written and verified, but the audit row could not be recorded: {error}"
                        ),
                    ),
                    StatusCode::INTERNAL_SERVER_ERROR,
                ),
            }
        }
        Err(error) => backup_failure(&state, as_html, &request_id.0, &error),
    }
}

/// `POST /dashboard/backups/restore` - replace the live state from one archive.
///
/// Destructive, so the gate is in this order and every step refuses before the
/// one below it can touch the filesystem:
///
/// 1. `archive` must be a bare filename. A `/`, `..`, backslash, leading dot, or
///    absolute path is a `400 bad_archive`, and the refusal never echoes the
///    value back.
/// 2. It must name a regular file in the archive directory.
/// 3. `confirm` must equal that filename exactly, or the request is a `400
///    confirm_mismatch` that says which name it expected.
/// 4. Then, and only then, the existing restore path runs: verify every member
///    into a sink, refuse a newer schema, take a safety copy, place `eris.db`
///    last. Nothing here restarts the service.
///
/// A verification failure is answered 422, an I/O or database failure 500, and a
/// refusal 400, so the CLI's exit classes stay visible over HTTP.
async fn restore_backup(
    State(state): State<AppState>,
    Extension(request_id): Extension<RequestId>,
    headers: HeaderMap,
    body: Body,
) -> Response {
    let as_html = wants_html(&headers);
    if !session_valid(&state, &headers) {
        return no_dashboard_session(&headers, &request_id.0);
    }
    let fields = match read_fields(&headers, body).await {
        Ok(fields) => fields,
        Err(error) => {
            return backup_refusal(
                &state,
                as_html,
                &request_id.0,
                error,
                StatusCode::BAD_REQUEST,
            );
        }
    };

    // 1. A bare filename, checked before any filesystem call.
    let archive = field(&fields, "archive").to_owned();
    if let Err(reason) = backups::validate_archive_name(&archive) {
        return backup_refusal(
            &state,
            as_html,
            &request_id.0,
            FormError::new(
                Some("archive"),
                "bad_archive",
                format!("that is not an archive in the backups directory: {reason}"),
            ),
            StatusCode::BAD_REQUEST,
        );
    }

    // 2. It has to be a regular file in that one directory. `symlink_metadata`
    //    does not follow a link, so a link planted there is not an archive.
    let path = backups::directory(state.engine.paths()).join(&archive);
    let is_file = std::fs::symlink_metadata(&path)
        .map(|metadata| metadata.file_type().is_file())
        .unwrap_or(false);
    if !is_file {
        return backup_refusal(
            &state,
            as_html,
            &request_id.0,
            FormError::new(
                Some("archive"),
                "archive_not_found",
                "no archive with that name is in the backups directory",
            ),
            StatusCode::BAD_REQUEST,
        );
    }

    // 3. The typed confirmation, exactly.
    let confirm = fields.get("confirm").map(String::as_str).unwrap_or("");
    if confirm != archive {
        return backup_refusal(
            &state,
            as_html,
            &request_id.0,
            FormError::new(
                Some("confirm"),
                "confirm_mismatch",
                format!("type the archive filename exactly to confirm: {archive}"),
            ),
            StatusCode::BAD_REQUEST,
        );
    }

    // 4. The verified, safety-copied restore.
    let paths = state.engine.paths().clone();
    match backups::restore_archive(&paths, &archive) {
        Ok(report) => {
            let safety = report
                .safety_copy
                .as_ref()
                .map_or_else(|| "none".to_owned(), |path| path.display().to_string());
            let detail = format!(
                "archive={archive} safety_copy={safety} sha256={} members={}",
                report.archive_sha256, report.members
            );
            match backups::audit_placed_restore(&paths, &detail) {
                Ok(_) => see_other_to(format!(
                    "{ROUTE_BACKUPS}?restored={}",
                    backups::query_encode(&archive)
                )),
                Err(error) => backup_refusal(
                    &state,
                    as_html,
                    &request_id.0,
                    FormError::new(
                        Some("archive"),
                        "audit_write_failed",
                        format!(
                            "the archive {archive} was restored, but recording it in the restored database failed: {error}"
                        ),
                    ),
                    StatusCode::INTERNAL_SERVER_ERROR,
                ),
            }
        }
        Err(error) => backup_failure(&state, as_html, &request_id.0, &error),
    }
}

/// Assemble the backups view: the state, and every archive with its own
/// verification answer.
fn build_backups_view(state: &AppState) -> Result<BackupsView, FormError> {
    let engine = &state.engine;
    let mut view = BackupsView::new(engine.state().map_err(|error| form_error(&error))?);
    view.chrome = state.chrome();
    view.rows = backups::list(engine.paths()).map_err(|error| {
        FormError::new(
            None,
            error.code(),
            format!("cannot read the archive directory: {error}"),
        )
    })?;
    Ok(view)
}

/// The notice a redirect carries, or `None` for a plain visit.
fn backup_notice(view: &BackupsView, uri: &Uri) -> Option<String> {
    if let Some(name) = query_value(uri, "created") {
        let size = view
            .rows
            .iter()
            .find(|row| row.name == name)
            .map(|row| row.bytes);
        return Some(match size {
            Some(bytes) => format!("Created {name} ({bytes} bytes) and verified every member."),
            None => format!("Created {name}."),
        });
    }
    if let Some(name) = query_value(uri, "restored") {
        return Some(format!(
            "Restored {name}. The daemon still holds the replaced database file open, so run \
             systemctl --user restart kallisti-eris for the restored state to take effect."
        ));
    }
    None
}

/// One query value, percent-decoded, or `None`.
fn query_value(uri: &Uri, key: &str) -> Option<String> {
    for pair in uri.query()?.split('&') {
        let (name, value) = match pair.split_once('=') {
            Some((name, value)) => (name, value),
            None => (pair, ""),
        };
        if name == key {
            return Some(backups::query_decode(value));
        }
    }
    None
}

/// The status a backup failure deserves.
///
/// This is the CLI's exit class, kept visible: a tampered archive is a
/// verification failure and its own status, so a script cannot mistake it for
/// the disk being full.
fn backup_status(error: &BackupError) -> StatusCode {
    match error.exit_code() {
        crate::backup::EXIT_VERIFICATION => StatusCode::UNPROCESSABLE_ENTITY,
        crate::backup::EXIT_USAGE => StatusCode::BAD_REQUEST,
        _ => StatusCode::INTERNAL_SERVER_ERROR,
    }
}

/// The CLI exit code that matches an HTTP refusal, for the JSON body and the
/// rendered line.
fn cli_exit(status: StatusCode) -> u8 {
    match status {
        StatusCode::UNPROCESSABLE_ENTITY => crate::backup::EXIT_VERIFICATION,
        StatusCode::BAD_REQUEST => crate::backup::EXIT_USAGE,
        _ => crate::backup::EXIT_FAILURE,
    }
}

/// One backup layer failure, in whichever mode the caller speaks.
fn backup_failure(
    state: &AppState,
    as_html: bool,
    request_id: &str,
    error: &BackupError,
) -> Response {
    backup_refusal(
        state,
        as_html,
        request_id,
        FormError::new(Some("archive"), error.code(), error.to_string()),
        backup_status(error),
    )
}

/// A backups refusal: the page with the reason for a browser, the code and the
/// CLI exit class for an API client.
fn backup_refusal(
    state: &AppState,
    as_html: bool,
    request_id: &str,
    error: FormError,
    status: StatusCode,
) -> Response {
    let exit = cli_exit(status);
    if !as_html {
        let mut body = error.to_json();
        if let Some(object) = body.as_object_mut() {
            object.insert("exit_code".to_owned(), serde_json::json!(exit));
        }
        return (status, axum::Json(body)).into_response();
    }
    // The rendered line carries the class too: the status line is the first
    // thing a browser throws away, and "which kind of failure" is the one thing
    // a person reading the page needs.
    let FormError {
        field,
        code,
        message,
    } = error;
    let shown = FormError::new(
        field.as_deref(),
        code,
        format!("{message} (CLI exit code {exit})"),
    );
    match build_backups_view(state) {
        Ok(mut view) => {
            view.error = Some(shown);
            page_with_status(backups_page(&view), status)
        }
        // A page that cannot be rebuilt cannot describe the failure either; the
        // JSON body is still a complete answer, and a 500 is honest.
        Err(build) => ApiError::internal(request_id.to_owned(), build.message).into_response(),
    }
}

/// `POST /dashboard/devices` - mint one pairing code for a device name.
///
/// The code exists in this response and nowhere else: the pairing service stores
/// only an Argon2id verifier, this handler never writes the value, and the audit
/// row carries the device name. Registering the device it names is deliberate:
/// the row is what the table then shows as `awaiting code` until a phone redeems
/// it.
async fn mint_pairing_code(
    State(state): State<AppState>,
    Extension(request_id): Extension<RequestId>,
    headers: HeaderMap,
    body: Body,
) -> Response {
    let as_html = wants_html(&headers);
    if !session_valid(&state, &headers) {
        return no_dashboard_session(&headers, &request_id.0);
    }
    let fields = match read_fields(&headers, body).await {
        Ok(fields) => fields,
        Err(error) => return mint_refusal(&state, as_html, &request_id.0, error),
    };
    let name = field(&fields, "device_name").trim().to_owned();
    if name.is_empty() {
        return mint_refusal(
            &state,
            as_html,
            &request_id.0,
            FormError::new(
                Some("device_name"),
                "device_required",
                "a device name is required to mint a pairing code",
            ),
        );
    }
    if name.chars().count() > DEVICE_NAME_LIMIT {
        return mint_refusal(
            &state,
            as_html,
            &request_id.0,
            FormError::new(
                Some("device_name"),
                "device_name_too_long",
                format!("a device name must be at most {DEVICE_NAME_LIMIT} characters"),
            ),
        );
    }

    let db = state.engine.db();
    let store = state.engine.auth();
    let device_id = match store::device_id_by_name(db, &name) {
        Ok(Some(id)) => id,
        Ok(None) => match store.register_device(&name, "unknown") {
            Ok(id) => id,
            Err(error) => {
                return mint_refusal(
                    &state,
                    as_html,
                    &request_id.0,
                    FormError::new(Some("device_name"), error.code(), error.to_string()),
                );
            }
        },
        Err(error) => {
            return ApiError::internal(request_id.0, db_error(&error).message).into_response();
        }
    };

    // The one pairing path in the binary: the same service the wizard mints from.
    // The box is read here and nowhere else, and it is stored on the code rather
    // than on the device: the decision belongs to the moment of pairing, and
    // redemption has nobody left to ask.
    let allow_admin = matches!(field(&fields, "allow_admin").trim(), "on" | "true" | "1");
    let pairing = PairingService::new(db.clone());
    let issued = match pairing.issue_for_device_asking(&device_id, allow_admin) {
        Ok(issued) => issued,
        Err(error) => {
            return mint_refusal(
                &state,
                as_html,
                &request_id.0,
                FormError::new(None, error.code(), error.to_string()),
            );
        }
    };

    // The audit row names the device and never the code. An ordinary mint keeps
    // the bare name it always had; a mint that asked for administration says so,
    // because the audit trail is a surface that shows this too.
    let audited = if allow_admin {
        format!("{name}; admin=true")
    } else {
        name.clone()
    };
    if let Err(error) = store.audit("loopback", "device.pairing_code_issued", Some(&audited)) {
        return ApiError::internal(
            request_id.0,
            format!("the code was minted but the audit row could not be written: {error}"),
        )
        .into_response();
    }

    let expires_at = crate::auth::format_timestamp(issued.expires_at());
    if as_html {
        match build_devices_view(&state) {
            Ok(mut view) => {
                // The address the phone should call. A QR carrying 127.0.0.1 is
                // a code that cannot work, so the stored relay or a non-loopback
                // bind wins over the loopback default.
                let relay = pairing_relay(&state);
                let pairing = crate::web::qr::Pairing::new(issued.code(), &relay);
                let qr = crate::web::qr::svg(&pairing.payload(), 6).unwrap_or_default();
                view.issued = Some(IssuedCodeView {
                    code: issued.code().to_owned(),
                    expires_at,
                    relay,
                    qr,
                });
                page(devices_page(&view))
            }
            Err(error) => ApiError::internal(request_id.0, error.message).into_response(),
        }
    } else {
        ok_json(serde_json::json!({
            "ok": true,
            "device_id": device_id,
            "device_name": name,
            "admin": allow_admin,
            "code": issued.code(),
            "relay": pairing_relay(&state),
            "expires_at": expires_at,
        }))
    }
}

/// `GET /dashboard/chat/workspace/{*path}` - one workspace file, read for a page.
///
/// A turn writes pictures into `generated/` and other files wherever it likes
/// under the workspace, and the transcript has to be able to show them. The
/// path is resolved with the same three-layer confinement the tools use, so a
/// link in an answer cannot reach out of the workspace; the bytes decide the
/// media type, so a `.png` full of HTML is downloaded rather than rendered.
async fn chat_workspace_file(
    State(state): State<AppState>,
    Extension(request_id): Extension<RequestId>,
    headers: HeaderMap,
    Path(path): Path<String>,
) -> Response {
    if !session_valid(&state, &headers) {
        return no_dashboard_session(&headers, &request_id.0);
    }
    let workspace = match state.engine.workspace_path() {
        Ok(workspace) => workspace,
        Err(error) => {
            return refusal(FormError::new(
                None,
                "workspace_unreadable",
                error.to_string(),
            ));
        }
    };
    let Ok(root) = std::fs::canonicalize(&workspace) else {
        return ApiError::not_found(&request_id.0, "no workspace directory exists").into_response();
    };
    let Ok(resolved) = crate::tools::resolve(&workspace, &path) else {
        return ApiError::not_found(&request_id.0, "that path is not inside the workspace")
            .into_response();
    };
    let Ok(real) = std::fs::canonicalize(&resolved) else {
        return ApiError::not_found(&request_id.0, "no file exists at that path").into_response();
    };
    if !real.starts_with(&root) {
        return ApiError::not_found(&request_id.0, "that file is not inside the workspace")
            .into_response();
    }
    let Ok(metadata) = std::fs::metadata(&real) else {
        return ApiError::not_found(&request_id.0, "that file cannot be read").into_response();
    };
    if !metadata.is_file() {
        return ApiError::not_found(&request_id.0, "that path is not a file").into_response();
    }
    if metadata.len() > chat::MAX_ATTACHMENT_BYTES as u64 {
        return ApiError::not_found(
            &request_id.0,
            format!(
                "that file is larger than the {} bytes this route serves",
                chat::MAX_ATTACHMENT_BYTES
            ),
        )
        .into_response();
    }
    let Ok(bytes) = std::fs::read(&real) else {
        return ApiError::not_found(&request_id.0, "that file cannot be read").into_response();
    };
    let media_type = chat::sniff_media_type(&bytes);
    let disposition = if media_type.starts_with("image/") {
        "inline"
    } else {
        "attachment"
    };
    let name: String = real
        .file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_else(|| "file".to_owned())
        .chars()
        .map(|character| {
            if character == '"' || character.is_control() {
                '_'
            } else {
                character
            }
        })
        .collect();
    (
        StatusCode::OK,
        [
            (header::CONTENT_TYPE, media_type.to_owned()),
            (
                header::CONTENT_DISPOSITION,
                format!("{disposition}; filename=\"{name}\""),
            ),
            (header::CACHE_CONTROL, "private, max-age=300".to_owned()),
            (header::X_CONTENT_TYPE_OPTIONS, "nosniff".to_owned()),
        ],
        bytes,
    )
        .into_response()
}

/// The origin a phone should use for this daemon.
///
/// The operator's stored relay wins, because only they know which address a
/// phone can route to. Without one, the first non-loopback bind is the honest
/// answer; then `admin.public_url`, which is what a reverse proxy publishes; and
/// only then loopback, which at least states the truth rather than inventing a
/// hostname.
fn pairing_relay(state: &AppState) -> String {
    if let Some(raw) = state
        .engine
        .setting(crate::device::SETTING_RELAY)
        .ok()
        .flatten()
        .and_then(|raw| crate::device::validate_relay(&raw).ok())
    {
        return raw;
    }
    let bind = state.device.bind();
    if let Some(address) = bind.iter().find(|address| !address.ip().is_loopback()) {
        return format!("http://{address}");
    }
    if let Some(origin) = state.access.public_url.as_deref().and_then(url_origin) {
        return origin;
    }
    let address = bind.first().copied().unwrap_or_else(|| {
        crate::device::DEVICE_ADDR
            .parse()
            .expect("a literal ip:port")
    });
    format!("http://{address}")
}

/// The scheme and authority of an absolute URL, with no path or query.
fn url_origin(raw: &str) -> Option<String> {
    let (scheme, rest) = raw.trim().split_once("://")?;
    if !matches!(scheme, "http" | "https") {
        return None;
    }
    let authority = rest.split(['/', '?', '#']).next()?;
    if authority.is_empty() {
        return None;
    }
    Some(format!("{scheme}://{authority}"))
}

/// `POST /dashboard/jobs/{id}/cancel` - cancel a queued or running job.
///
/// A job that is already terminal is a 400 with the reason a person needs, and
/// the response writes nothing: a refusal that half-applies is worse than no
/// button.
async fn cancel_job(
    State(state): State<AppState>,
    Extension(request_id): Extension<RequestId>,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> Response {
    let as_html = wants_html(&headers);
    if !session_valid(&state, &headers) {
        return no_dashboard_session(&headers, &request_id.0);
    }
    let db = state.engine.db();
    let job = match store::job_get(db, &id) {
        Ok(Some(job)) => job,
        Ok(None) => {
            return missing_page(
                &state,
                &request_id.0,
                &headers,
                "job_not_found",
                &format!("no job with id {id} exists on this host"),
            );
        }
        Err(error) => {
            return ApiError::internal(request_id.0, db_error(&error).message).into_response();
        }
    };

    if !job.is_cancellable() {
        let error = FormError::new(
            None,
            "job_not_cancellable",
            format!(
                "job {id} is already {}: only a queued or running job can be cancelled",
                job.status
            ),
        );
        return cancel_refusal(
            &state,
            as_html,
            &request_id.0,
            job.session_id.as_deref(),
            error,
        );
    }

    let at = crate::auth::format_timestamp(crate::auth::now());
    match store::cancel_job(db, &id, &at) {
        Ok(true) => {
            if let Err(error) = state
                .engine
                .auth()
                .audit("loopback", "job.cancel", Some(&id))
            {
                return ApiError::internal(
                    request_id.0,
                    format!("the job was cancelled but the audit row failed: {error}"),
                )
                .into_response();
            }
            if as_html {
                let target = job
                    .session_id
                    .as_deref()
                    .map(session_path)
                    .unwrap_or_else(|| ROUTE_SESSIONS.to_owned());
                see_other_to(target)
            } else {
                ok_json(serde_json::json!({
                    "ok": true,
                    "job_id": id,
                    "status": "cancelled",
                }))
            }
        }
        // The row changed between the read and the update. The conditional
        // update is why this branch exists at all.
        Ok(false) => cancel_refusal(
            &state,
            as_html,
            &request_id.0,
            job.session_id.as_deref(),
            FormError::new(
                None,
                "job_not_cancellable",
                format!(
                    "job {id} reached a terminal status while this request was in flight: only a                      queued or running job can be cancelled"
                ),
            ),
        ),
        Err(error) => ApiError::internal(request_id.0, db_error(&error).message).into_response(),
    }
}

/// Assemble the sessions list.
fn build_sessions_view(state: &AppState) -> Result<SessionsView, FormError> {
    let engine = &state.engine;
    let mut view = SessionsView::new(engine.state().map_err(|error| form_error(&error))?);
    view.chrome = state.chrome();
    view.rows = store::sessions_list(engine.db()).map_err(|error| db_error(&error))?;
    Ok(view)
}

/// Assemble one session's page, or `None` when the id names no row.
fn build_session_detail_view(
    state: &AppState,
    id: &str,
) -> Result<Option<SessionDetailView>, FormError> {
    let db = state.engine.db();
    let Some(session) = store::session_get(db, id).map_err(|error| db_error(&error))? else {
        return Ok(None);
    };
    let mut view = SessionDetailView::new(
        state.engine.state().map_err(|error| form_error(&error))?,
        session,
    );
    view.chrome = state.chrome();
    view.jobs = store::jobs_for_session(db, id).map_err(|error| db_error(&error))?;
    Ok(Some(view))
}

/// Assemble the devices page.
fn build_devices_view(state: &AppState) -> Result<DevicesView, FormError> {
    let engine = &state.engine;
    let mut view = DevicesView::new(engine.state().map_err(|error| form_error(&error))?);
    view.chrome = state.chrome();
    view.rows = store::devices_list(engine.db()).map_err(|error| db_error(&error))?;
    Ok(view)
}

/// A rendered 404 for a browser, the documented JSON refusal for an API client.
fn missing_page(
    state: &AppState,
    request_id: &str,
    headers: &HeaderMap,
    code: &str,
    message: &str,
) -> Response {
    if !wants_html(headers) {
        return ApiError::new(StatusCode::NOT_FOUND, code, message, request_id).into_response();
    }
    match state.engine.state() {
        Ok(state_now) => page_with_status(
            error_page(state_now, code, message, &state.chrome()),
            StatusCode::NOT_FOUND,
        ),
        Err(error) => {
            ApiError::internal(request_id, format!("cannot read the setup state: {error}"))
                .into_response()
        }
    }
}

/// A refused cancel. The browser gets the session page back with the reason in
/// its live region, so the button is not a dead end; an API client gets JSON.
fn cancel_refusal(
    state: &AppState,
    as_html: bool,
    request_id: &str,
    session_id: Option<&str>,
    error: FormError,
) -> Response {
    if !as_html {
        return refusal(error);
    }
    if let Some(session_id) = session_id
        && let Ok(Some(mut view)) = build_session_detail_view(state, session_id)
    {
        view.error = Some(error);
        return page_with_status(session_page(&view), StatusCode::BAD_REQUEST);
    }
    match state.engine.state() {
        Ok(state_now) => page_with_status(
            error_page(state_now, &error.code, &error.message, &state.chrome()),
            StatusCode::BAD_REQUEST,
        ),
        Err(engine_error) => ApiError::internal(
            request_id,
            format!("cannot read the setup state: {engine_error}"),
        )
        .into_response(),
    }
}

/// A refused mint: the devices page again, with the reason in its live region.
fn mint_refusal(state: &AppState, as_html: bool, request_id: &str, error: FormError) -> Response {
    let status = failure_status(&error.code);
    if !as_html {
        return refusal(error);
    }
    match build_devices_view(state) {
        Ok(mut view) => {
            view.error = Some(error);
            page_with_status(devices_page(&view), status)
        }
        Err(build_error) => ApiError::internal(request_id, build_error.message).into_response(),
    }
}

/// `GET /login` - the sign-in form, or a shortcut past it.
async fn login_form(
    State(state): State<AppState>,
    Extension(request_id): Extension<RequestId>,
    headers: HeaderMap,
) -> Response {
    if session_valid(&state, &headers) {
        // Already signed in: straight to the conversation, which is what this
        // daemon is for. The dashboard is a place to check on it, not to start.
        return see_other(ROUTE_CHAT);
    }
    match state.engine.state() {
        Ok(state_now) => page(login_page(state_now, None, &state.chrome())),
        Err(error) => ApiError::internal(
            request_id.0,
            format!("cannot read the setup state: {error}"),
        )
        .into_response(),
    }
}

/// `POST /login` - verify the admin passphrase and mint the session cookie.
///
/// This is the route the daemon was missing: after onboarding finished, nothing
/// could turn the operator's passphrase into a session, so the dashboard was
/// unreachable from a browser. It writes nothing on the way in, and a refusal
/// never mints a cookie.
///
/// A successful post is always a 303 to the dashboard, whatever `Accept` says:
/// the cookie is the answer, and the destination is the page the caller asked
/// for by signing in.
async fn login(
    State(state): State<AppState>,
    Extension(request_id): Extension<RequestId>,
    context: Option<Extension<ClientContext>>,
    headers: HeaderMap,
    body: Body,
) -> Response {
    let as_html = wants_html(&headers);
    let context = context_of(context);

    // Rate limit before parsing, exactly as the claim form does, so a malformed
    // flood costs an attempt too and the budget cannot be reset by garbage. The
    // budget is per effective client.
    if !state.limiter.allow_for(context.client_ip) {
        let error = FormError::new(
            None,
            "rate_limited",
            format!(
                "too many sign-in attempts: {} per {} seconds, then the window has to pass",
                state.limiter.limit(),
                crate::onboarding::CLAIM_WINDOW.as_secs()
            ),
        );
        return login_refusal(&state, as_html, error);
    }

    let fields = match read_fields(&headers, body).await {
        Ok(fields) => fields,
        Err(error) => return login_refusal(&state, as_html, error),
    };
    let passphrase = field(&fields, "passphrase");
    if passphrase.is_empty() {
        let error = FormError::new(
            Some("passphrase"),
            "passphrase_required",
            "the admin passphrase is required",
        );
        return login_refusal(&state, as_html, error);
    }

    if let Err(error) = state.engine.login(passphrase) {
        return login_refusal(&state, as_html, login_error(&error));
    }

    // "Keep me signed in" mints the thirty-day session; the default stays the
    // short one. Both go through the same mint, only the lifetime differs.
    let remember = matches!(field(&fields, "remember").trim(), "on" | "true" | "1");
    let minted = match if remember {
        state.sessions.mint_persistent()
    } else {
        state.sessions.mint()
    } {
        Ok(minted) => minted,
        Err(error) => {
            return ApiError::internal(
                request_id.0,
                format!("cannot mint the admin session: {error}"),
            )
            .into_response();
        }
    };
    if let Err(error) = store::audit_write(
        state.db(),
        &context.actor(),
        "admin.signed_in",
        Some(if remember {
            "login direct (remember this device)"
        } else {
            "login direct"
        }),
    ) {
        return ApiError::internal(
            request_id.0,
            format!("cannot write the sign-in audit row: {error}"),
        )
        .into_response();
    }
    let max_age_secs = if remember {
        session::PERSISTENT_TTL.as_secs()
    } else {
        session::SESSION_TTL.as_secs()
    };
    let cookie = session::set_cookie_header(
        &minted.cookie_value,
        state.access.cookie_secure(&context),
        max_age_secs,
    );
    // Signing in lands on the conversation. A control panel as the landing page
    // made chat reachable only through a menu, which is a dead end for the one
    // thing an operator came to do.
    let mut response = see_other(ROUTE_CHAT);
    if let Ok(value) = HeaderValue::from_str(&cookie) {
        response.headers_mut().insert(header::SET_COOKIE, value);
    }
    response
}

/// `POST /logout` - clear the session cookie and return to the sign-in form.
///
/// The only route that revokes the operator's own session. It needs no session
/// to run: clearing an already-expired cookie is harmless, and the point is to
/// land back on the form where the passphrase and the "keep me signed in" box
/// live.
async fn logout(
    State(state): State<AppState>,
    context: Option<Extension<ClientContext>>,
    headers: HeaderMap,
) -> Response {
    let context = context_of(context);
    // Revoke the server row, not just the cookie: a signed-out browser must stop
    // working server-side even if the cookie value leaked somewhere.
    if let Some(cookie) = session::cookie_from_headers(&headers) {
        let _ = state.sessions.revoke(&cookie);
    }
    let _ = store::audit_write(
        state.db(),
        &context.actor(),
        "admin.signed_out",
        Some("logout"),
    );
    let mut response = see_other(ROUTE_LOGIN);
    if let Ok(value) = HeaderValue::from_str(&session::clear_cookie_header()) {
        response.headers_mut().insert(header::SET_COOKIE, value);
    }
    response
}

/// The status a failed sign-in deserves.
///
/// A credential that did not verify, or a host with none stored, is a 401: the
/// caller is not authenticated. Everything else keeps the shared map, so a rate
/// limit is still a 429 and an empty field is still a 400.
fn login_status(code: &str) -> StatusCode {
    match code {
        "admin_passphrase_rejected" | "admin_passphrase_required" => StatusCode::UNAUTHORIZED,
        other => failure_status(other),
    }
}

/// One sign-in failure in whichever mode the caller speaks.
fn login_refusal(state: &AppState, as_html: bool, error: FormError) -> Response {
    let status = login_status(&error.code);
    if !as_html {
        return (status, axum::Json(error.to_json())).into_response();
    }
    match state.engine.state() {
        Ok(state_now) => {
            page_with_status(login_page(state_now, Some(&error), &state.chrome()), status)
        }
        // The page needs the state badge; without it the JSON body still tells
        // the truth, so the refusal is never a 200 with a hole in it.
        Err(_) => (status, axum::Json(error.to_json())).into_response(),
    }
}

/// The wire shape of a sign-in refusal, in plain English.
///
/// The codes are the engine's, unchanged, so a script can branch on them. The
/// prose is written here because the engine's variants are named for the
/// `eris setup --reset` path they were added for.
fn login_error(error: &OnboardingError) -> FormError {
    match error {
        OnboardingError::AdminPassphraseRejected => FormError::new(
            Some("passphrase"),
            "admin_passphrase_rejected",
            "that passphrase does not match the admin credential on this host",
        ),
        OnboardingError::AdminPassphraseRequired => FormError::new(
            Some("passphrase"),
            "admin_passphrase_required",
            "this host has no admin credential stored yet",
        ),
        other => form_error(other),
    }
}

// ---------------------------------------------------------------------------
// Wizard POST handlers
// ---------------------------------------------------------------------------

/// `POST /setup/claim`.
async fn claim(
    State(state): State<AppState>,
    Extension(request_id): Extension<RequestId>,
    context: Option<Extension<ClientContext>>,
    headers: HeaderMap,
    body: Body,
) -> Response {
    let as_html = wants_html(&headers);
    let context = context_of(context);

    // The wizard is locked once the daemon is ready, before anything is read.
    if let Err(error) = state.engine.ensure_wizard_open() {
        return fail(&state, as_html, form_error(&error));
    }

    // Rate limit before parsing, so a malformed flood costs an attempt too. The
    // budget is per effective client, so a proxy in front of this daemon cannot
    // pool every client into one budget.
    if !state.limiter.allow_for(context.client_ip) {
        let error = FormError::new(
            None,
            "rate_limited",
            format!(
                "too many claim attempts: {} per {} seconds, then the window has to pass",
                state.limiter.limit(),
                crate::onboarding::CLAIM_WINDOW.as_secs()
            ),
        );
        return refusal(error);
    }

    let fields = match read_fields(&headers, body).await {
        Ok(fields) => fields,
        Err(error) => return refusal(error),
    };
    let passphrase = field(&fields, "passphrase");
    if passphrase.is_empty() {
        let error = FormError::new(
            Some("passphrase"),
            "passphrase_required",
            "the six-word setup passphrase is required",
        );
        return fail(&state, as_html, error);
    }

    if let Err(error) = state.engine.accept_claim(passphrase) {
        return fail(&state, as_html, form_error(&error));
    }

    // The session is minted once, here, and the secret exists only in this
    // response.
    let minted = match state.sessions.mint() {
        Ok(minted) => minted,
        Err(error) => {
            return ApiError::internal(
                request_id.0,
                format!("cannot mint the admin session: {error}"),
            )
            .into_response();
        }
    };
    // The sign-in is audited against the real client, not the proxy in front of
    // it. The detail names the route, never a credential.
    if let Err(error) = store::audit_write(
        state.db(),
        &context.actor(),
        "admin.signed_in",
        Some(if context.trusted {
            "setup/claim via trusted proxy"
        } else {
            "setup/claim direct"
        }),
    ) {
        return ApiError::internal(
            request_id.0,
            format!("cannot write the sign-in audit row: {error}"),
        )
        .into_response();
    }
    let cookie = session::set_cookie_header(
        &minted.cookie_value,
        state.access.cookie_secure(&context),
        session::SESSION_TTL.as_secs(),
    );
    let mut response = if as_html {
        see_other("/setup")
    } else {
        ok_json(serde_json::json!({
            "ok": true,
            "state": "setup",
            "next_step": "provider",
            "session_expires_at": crate::auth::format_timestamp(minted.expires_at),
        }))
    };
    if let Ok(value) = HeaderValue::from_str(&cookie) {
        response.headers_mut().insert(header::SET_COOKIE, value);
    }
    response
}

/// `POST /setup/provider` - probe the endpoint, store the reference and the list.
async fn provider(
    State(state): State<AppState>,
    Extension(request_id): Extension<RequestId>,
    headers: HeaderMap,
    body: Body,
) -> Response {
    let as_html = wants_html(&headers);
    if !session_valid(&state, &headers) {
        return no_session(&headers, &request_id.0);
    }
    if let Err(error) = state.engine.ensure_wizard_open() {
        return fail(&state, as_html, form_error(&error));
    }
    if let Err(error) = state.engine.require_step(Step::Provider) {
        return fail(&state, as_html, form_error(&error));
    }
    let fields = match read_fields(&headers, body).await {
        Ok(fields) => fields,
        Err(error) => return refusal(error),
    };

    let base_url = field(&fields, "base_url").to_owned();
    let key_ref = field(&fields, "api_key_ref").to_owned();
    if base_url.is_empty() {
        return fail(
            &state,
            as_html,
            FormError::new(
                Some("base_url"),
                "provider_endpoint_invalid",
                "an endpoint is required",
            ),
        );
    }

    // A pasted key is what an operator with a fresh vendor account actually has,
    // and step 2 used to refuse one by name, which left the step unfinishable.
    // Adopt it the way the provider registry form does: sealed into `eris.env` at
    // mode 0600, held in the late-environment overlay so the probe below resolves
    // it at once, and only `env:KALLISTI_PRIMARY_API_KEY` kept in the settings row.
    let env_file = state.engine.paths().env_file.clone();
    let reference = match crate::providers::adopt_onboarding_key(&key_ref, &env_file) {
        Ok(reference) => reference,
        Err(problem) => {
            return fail(
                &state,
                as_html,
                FormError::new(
                    Some(problem.field),
                    "provider_key_ref_invalid",
                    problem.message,
                ),
            );
        }
    };
    let key = match crate::oauth::credential::resolve_key_now(&reference) {
        Ok(key) => key,
        Err(error) => {
            return fail(
                &state,
                as_html,
                FormError::new(
                    Some("api_key_ref"),
                    "provider_key_unresolved",
                    format!("{error}. The daemon resolves env:NAME from its own environment."),
                ),
            );
        }
    };
    let profile = match core_domain::ProviderProfile::new(
        "onboarding-probe",
        base_url.clone(),
        reference.clone(),
    ) {
        Ok(profile) => profile,
        Err(error) => {
            return fail(
                &state,
                as_html,
                FormError::new(
                    Some("base_url"),
                    "provider_endpoint_invalid",
                    format!("{error}"),
                ),
            );
        }
    };

    // The probe is the point: one real call to the endpoint the operator typed,
    // before anything is stored.
    let catalog = match core_runtime::provider::list_models(&profile, &key).await {
        Ok(catalog) => catalog,
        Err(error) => {
            return fail(
                &state,
                as_html,
                FormError::new(
                    Some("base_url"),
                    "provider_probe_failed",
                    format!("the probe against {base_url} failed: {error}"),
                ),
            );
        }
    };

    if let Err(error) = state
        .engine
        .set_provider(&base_url, &reference.wire(), &catalog.models)
    {
        return fail(&state, as_html, form_error(&error));
    }
    let _ = state.engine.set_provider_contexts(&catalog.context_lengths);
    // The measured request shape of every listed model, and the ones the endpoint
    // refused. Both are per provider, and both come from this one call.
    let owner = state
        .engine
        .probe_owner()
        .unwrap_or_else(|_| crate::providers::DEFAULT_ID.to_owned());
    let _ = state
        .engine
        .set_provider_probe_detail(&owner, &catalog.dialects, &catalog.unreachable);
    // And the same list under the provider it was taken against, so a second
    // provider's probe cannot make this one's catalogue disappear.
    let owner = state
        .engine
        .probe_owner()
        .unwrap_or_else(|_| crate::providers::DEFAULT_ID.to_owned());
    if let Err(error) =
        state
            .engine
            .set_provider_catalog(&owner, &catalog.models, &catalog.context_lengths)
    {
        return fail(&state, as_html, form_error(&error));
    }

    if as_html {
        see_other("/setup")
    } else {
        ok_json(serde_json::json!({
            "ok": true,
            "base_url": base_url,
            "api_key_ref": reference.wire(),
            "model_count": catalog.models.len(),
            "models": catalog.models,
            "next_step": "models",
        }))
    }
}

/// `POST /setup/models`.
async fn models(
    State(state): State<AppState>,
    Extension(request_id): Extension<RequestId>,
    headers: HeaderMap,
    body: Body,
) -> Response {
    let as_html = wants_html(&headers);
    if !session_valid(&state, &headers) {
        return no_session(&headers, &request_id.0);
    }
    if let Err(error) = state.engine.ensure_wizard_open() {
        return fail(&state, as_html, form_error(&error));
    }
    if let Err(error) = state.engine.require_step(Step::Models) {
        return fail(&state, as_html, form_error(&error));
    }
    let fields = match read_fields(&headers, body).await {
        Ok(fields) => fields,
        Err(error) => return refusal(error),
    };
    let model = field(&fields, "model");
    match state.engine.set_model(model) {
        Ok(()) => {
            if as_html {
                see_other("/setup")
            } else {
                ok_json(serde_json::json!({
                    "ok": true,
                    "model": model,
                    "next_step": "permissions",
                }))
            }
        }
        Err(error) => fail(&state, as_html, form_error(&error)),
    }
}

/// `POST /setup/permissions`.
async fn permissions(
    State(state): State<AppState>,
    Extension(request_id): Extension<RequestId>,
    headers: HeaderMap,
    body: Body,
) -> Response {
    let as_html = wants_html(&headers);
    if !session_valid(&state, &headers) {
        return no_session(&headers, &request_id.0);
    }
    if let Err(error) = state.engine.ensure_wizard_open() {
        return fail(&state, as_html, form_error(&error));
    }
    if let Err(error) = state.engine.require_step(Step::Permissions) {
        return fail(&state, as_html, form_error(&error));
    }
    let fields = match read_fields(&headers, body).await {
        Ok(fields) => fields,
        Err(error) => return refusal(error),
    };

    // Onboarding passes `ready = false`, so `never` is refused here by design,
    // and `full` is refused because `validate` never allows it.
    let parsed = Permissions::validate(
        field(&fields, "sandbox_mode"),
        field(&fields, "approval_policy"),
        field(&fields, "autopilot_ceiling"),
        field(&fields, "telemetry"),
        state.engine.paired_device_count().unwrap_or(0) > 0,
        false,
    );
    let permissions = match parsed {
        Ok(permissions) => permissions,
        Err(error) => {
            return fail(
                &state,
                as_html,
                FormError::new(Some(error.field()), error.code(), error.to_string()),
            );
        }
    };

    match state.engine.set_permissions(permissions) {
        Ok(()) => {
            if as_html {
                see_other("/setup")
            } else {
                ok_json(serde_json::json!({
                    "ok": true,
                    "permissions": permissions_json(permissions),
                    "next_step": "workspace",
                }))
            }
        }
        Err(error) => fail(&state, as_html, form_error(&error)),
    }
}

/// `POST /setup/workspace`.
async fn workspace(
    State(state): State<AppState>,
    Extension(request_id): Extension<RequestId>,
    headers: HeaderMap,
    body: Body,
) -> Response {
    let as_html = wants_html(&headers);
    if !session_valid(&state, &headers) {
        return no_session(&headers, &request_id.0);
    }
    if let Err(error) = state.engine.ensure_wizard_open() {
        return fail(&state, as_html, form_error(&error));
    }
    if let Err(error) = state.engine.require_step(Step::Workspace) {
        return fail(&state, as_html, form_error(&error));
    }
    let fields = match read_fields(&headers, body).await {
        Ok(fields) => fields,
        Err(error) => return refusal(error),
    };
    match state.engine.set_workspace(field(&fields, "workspace_path")) {
        Ok(prepared) => {
            if as_html {
                see_other("/setup")
            } else {
                ok_json(serde_json::json!({
                    "ok": true,
                    "workspace": prepared.path.display().to_string(),
                    "created": prepared.created,
                    "next_step": "device",
                }))
            }
        }
        Err(error) => fail(&state, as_html, form_error(&error)),
    }
}

/// `POST /setup/device` - mint one pairing code, the optional step.
async fn device(
    State(state): State<AppState>,
    Extension(request_id): Extension<RequestId>,
    headers: HeaderMap,
    body: Body,
) -> Response {
    let as_html = wants_html(&headers);
    if !session_valid(&state, &headers) {
        return no_session(&headers, &request_id.0);
    }
    if let Err(error) = state.engine.ensure_wizard_open() {
        return fail(&state, as_html, form_error(&error));
    }
    if let Err(error) = state.engine.require_step(Step::Device) {
        return fail(&state, as_html, form_error(&error));
    }
    let fields = match read_fields(&headers, body).await {
        Ok(fields) => fields,
        Err(error) => return refusal(error),
    };
    let submitted = field(&fields, "device_name");
    let name = if submitted.is_empty() {
        "iPhone".to_owned()
    } else {
        submitted.to_owned()
    };

    let store = state.engine.auth();
    let device_id = match store.register_device(&name, "ios") {
        Ok(id) => id,
        Err(error) => {
            return fail(
                &state,
                as_html,
                FormError::new(Some("device_name"), error.code(), error.to_string()),
            );
        }
    };
    let issued = match PairingService::new(state.db().clone()).issue_for_device(&device_id) {
        Ok(issued) => issued,
        Err(error) => {
            return fail(
                &state,
                as_html,
                FormError::new(None, error.code(), error.to_string()),
            );
        }
    };
    let expires_at = crate::auth::format_timestamp(issued.expires_at());
    let code = issued.code().to_owned();
    if let Err(error) = state.engine.complete_step(Step::Device) {
        return fail(&state, as_html, form_error(&error));
    }

    // The address the phone should call, drawn into the same QR the devices page
    // draws. The wizard is where a phone is most often paired, so a code with no
    // camera-readable form here is a code that sends the operator hunting.
    let relay = pairing_relay(&state);
    let pairing = crate::web::qr::Pairing::new(&code, &relay);
    let qr = crate::web::qr::svg(&pairing.payload(), 6).unwrap_or_default();

    if as_html {
        // The code is shown once, on the page that just minted it.
        match build_setup_view(&state) {
            Ok(mut view) => {
                view.pairing_code = Some(code);
                view.pairing_expires = Some(expires_at);
                view.pairing_relay = Some(relay);
                view.pairing_qr = Some(qr);
                page(setup_page(&view))
            }
            Err(build_error) => refusal(build_error),
        }
    } else {
        ok_json(serde_json::json!({
            "ok": true,
            "device_id": device_id,
            "device_name": name,
            "pairing_code": code,
            "relay": relay,
            "qr_svg": qr,
            "expires_at": expires_at,
            "next_step": "finish",
        }))
    }
}

/// `POST /setup/finish` - lock the wizard and move to `ready`.
async fn finish(
    State(state): State<AppState>,
    Extension(request_id): Extension<RequestId>,
    headers: HeaderMap,
) -> Response {
    let as_html = wants_html(&headers);
    if !session_valid(&state, &headers) {
        return no_session(&headers, &request_id.0);
    }
    match state.engine.finish() {
        Ok(()) => {
            if as_html {
                see_other("/dashboard")
            } else {
                ok_json(serde_json::json!({
                    "ok": true,
                    "state": "ready",
                    "next_step": serde_json::Value::Null,
                }))
            }
        }
        Err(error) => fail(&state, as_html, form_error(&error)),
    }
}

// ---------------------------------------------------------------------------
// Dashboard POST handlers
// ---------------------------------------------------------------------------

/// `POST /dashboard/provider/rotate` - re-read the key reference and re-probe.
///
/// Rotation is about the environment, not the database: what is stored is a
/// reference (`env:NAME`), so replacing the key in the daemon's environment and
/// rotating here is the whole operation. Nothing is ever written back as a key.
async fn rotate_provider(
    State(state): State<AppState>,
    Extension(request_id): Extension<RequestId>,
    headers: HeaderMap,
) -> Response {
    let as_html = wants_html(&headers);
    if !session_valid(&state, &headers) {
        return no_session(&headers, &request_id.0);
    }
    let base_url = match state.engine.provider_base_url() {
        Ok(Some(base_url)) => base_url,
        Ok(None) => {
            return fail_dashboard(
                &state,
                as_html,
                FormError::new(
                    Some("base_url"),
                    "provider_endpoint_invalid",
                    "no endpoint is stored",
                ),
            );
        }
        Err(error) => return refusal(form_error(&error)),
    };
    let key_ref = match state.engine.provider_key_ref() {
        Ok(Some(key_ref)) => key_ref,
        Ok(None) => {
            return fail_dashboard(
                &state,
                as_html,
                FormError::new(
                    Some("api_key_ref"),
                    "provider_key_ref_invalid",
                    "no key reference is stored",
                ),
            );
        }
        Err(error) => return refusal(form_error(&error)),
    };
    let reference = match core_domain::SecretRef::try_from(key_ref.as_str()) {
        Ok(reference) => reference,
        Err(source) => {
            return fail_dashboard(
                &state,
                as_html,
                FormError::new(
                    Some("api_key_ref"),
                    "provider_key_ref_invalid",
                    format!("{source}"),
                ),
            );
        }
    };
    let key = match crate::oauth::credential::resolve_key_now(&reference) {
        Ok(key) => key,
        Err(error) => {
            return fail_dashboard(
                &state,
                as_html,
                FormError::new(
                    Some("api_key_ref"),
                    "provider_key_unresolved",
                    format!("{error}"),
                ),
            );
        }
    };
    let profile = match core_domain::ProviderProfile::new(
        "dashboard-probe",
        base_url.clone(),
        reference.clone(),
    ) {
        Ok(profile) => profile,
        Err(error) => {
            return fail_dashboard(
                &state,
                as_html,
                FormError::new(
                    Some("base_url"),
                    "provider_endpoint_invalid",
                    format!("{error}"),
                ),
            );
        }
    };

    match core_runtime::provider::list_models(&profile, &key).await {
        Ok(catalog) => {
            // A model that the provider no longer lists is cleared, so a stale
            // default cannot outlive the endpoint that served it.
            if let Ok(Some(model)) = state.engine.model()
                && !catalog.models.iter().any(|known| known == &model)
            {
                let _ = state.engine.clear_setting(SETTING_MODEL);
            }
            if let Err(error) =
                state
                    .engine
                    .set_provider(&base_url, &reference.wire(), &catalog.models)
            {
                return refusal(form_error(&error));
            }
            let _ = state.engine.set_provider_contexts(&catalog.context_lengths);
            let owner = state
                .engine
                .probe_owner()
                .unwrap_or_else(|_| crate::providers::DEFAULT_ID.to_owned());
            if let Err(error) =
                state
                    .engine
                    .set_provider_catalog(&owner, &catalog.models, &catalog.context_lengths)
            {
                return refusal(form_error(&error));
            }
            let _ = state.engine.set_provider_probe_detail(
                &owner,
                &catalog.dialects,
                &catalog.unreachable,
            );
            if as_html {
                render_dashboard_ok(&state, format!("probe ok: {} models", catalog.models.len()))
            } else {
                ok_json(serde_json::json!({
                    "ok": true,
                    "base_url": base_url,
                    "model_count": catalog.models.len(),
                    "models": catalog.models,
                    "context_lengths": catalog.context_lengths,
                }))
            }
        }
        Err(error) => fail_dashboard(
            &state,
            as_html,
            FormError::new(
                Some("base_url"),
                "provider_probe_failed",
                format!("the probe against {base_url} failed: {error}"),
            ),
        ),
    }
}

/// A dashboard render with a success line.
fn render_dashboard_ok(state: &AppState, notice: String) -> Response {
    match build_dashboard_view(state) {
        Ok(mut view) => {
            view.notice = Some(notice);
            page(dashboard_page(&view))
        }
        Err(error) => refusal(error),
    }
}

/// A 200 settings page with one group's notice, used by the provider probe so a
/// successful probe reads like a successful save rather than a bare redirect.
fn render_settings_ok(state: &AppState, group: SettingsGroup, notice: String) -> Response {
    match build_settings_view(state) {
        Ok(mut view) => {
            view.notice = Some((group, notice));
            page(settings_page(&view))
        }
        Err(error) => refusal(error),
    }
}

/// `POST /dashboard/device/revoke`.
async fn revoke_device(
    State(state): State<AppState>,
    Extension(request_id): Extension<RequestId>,
    headers: HeaderMap,
    body: Body,
) -> Response {
    let as_html = wants_html(&headers);
    if !session_valid(&state, &headers) {
        return no_session(&headers, &request_id.0);
    }
    let fields = match read_fields(&headers, body).await {
        Ok(fields) => fields,
        Err(error) => return refusal(error),
    };
    let device_id = field(&fields, "device_id");
    if device_id.is_empty() {
        return fail_dashboard(
            &state,
            as_html,
            FormError::new(
                Some("device_id"),
                "device_required",
                "a device id is required",
            ),
        );
    }
    let store = state.engine.auth();
    match store.revoke_device(device_id) {
        Ok(revoked) => {
            let _ = store.audit("loopback", "dashboard.device_revoked", Some(device_id));
            if as_html {
                render_dashboard_ok(&state, format!("revoked {revoked} token(s) for the device"))
            } else {
                ok_json(serde_json::json!({
                    "ok": true,
                    "device_id": device_id,
                    "tokens_revoked": revoked,
                }))
            }
        }
        Err(error) => fail_dashboard(
            &state,
            as_html,
            FormError::new(Some("device_id"), error.code(), error.to_string()),
        ),
    }
}

/// The form field a ticked device row arrives in.
///
/// One key per device (`device:<id>=1`) rather than a repeated `device_id`,
/// because the form-body parser keeps one value per name and a repeated name
/// would silently drop every row but the last. A prefix keeps the selection
/// lossless without a second parser.
const DEVICE_TICK: &str = "device:";

/// `POST /dashboard/device/remove` - the bulk action on the device table.
///
/// Three verbs on one route, because they are three answers to the same
/// question ("what should happen to these rows"):
///
/// - `revoke` retires the tokens of every ticked row and marks it revoked,
///   which is what the single-row button does, several rows at a time;
/// - `delete` removes every ticked row and its tokens for good;
/// - `delete_revoked` ignores the ticks and removes every row that is already
///   revoked, which is the whole list of probes in one press.
///
/// Deleting is never implied: an active row only goes when it was ticked and the
/// operator chose the deleting verb.
async fn remove_devices(
    State(state): State<AppState>,
    Extension(request_id): Extension<RequestId>,
    headers: HeaderMap,
    body: Body,
) -> Response {
    let as_html = wants_html(&headers);
    if !session_valid(&state, &headers) {
        return no_session(&headers, &request_id.0);
    }
    let fields = match read_fields(&headers, body).await {
        Ok(fields) => fields,
        Err(error) => return refusal(error),
    };

    let action = field(&fields, "action");
    let selected: Vec<String> = fields
        .iter()
        .filter(|(name, value)| {
            name.starts_with(DEVICE_TICK) && !value.is_empty() && *value != "0" && *value != "false"
        })
        .map(|(name, _)| name[DEVICE_TICK.len()..].to_owned())
        .collect();

    let store = state.engine.auth();
    match action {
        "revoke" | "delete" => {
            if selected.is_empty() {
                return fail_dashboard(
                    &state,
                    as_html,
                    FormError::new(
                        Some("device_id"),
                        "device_required",
                        "tick at least one device, or use the revoke button on its row",
                    ),
                );
            }
            let mut changed = 0_usize;
            for device_id in &selected {
                let outcome = if action == "delete" {
                    store.delete_device(device_id).map(|()| 1)
                } else {
                    store.revoke_device(device_id)
                };
                match outcome {
                    Ok(count) => changed += count,
                    Err(error) => {
                        return fail_dashboard(
                            &state,
                            as_html,
                            FormError::new(
                                Some("device_id"),
                                error.code(),
                                format!("{device_id}: {error}"),
                            ),
                        );
                    }
                }
            }
            let verb = if action == "delete" {
                "deleted"
            } else {
                "revoked"
            };
            let detail = format!("{verb} {} device(s), {changed} token(s)", selected.len());
            let _ = store.audit("loopback", "dashboard.devices_bulk", Some(&detail));
            if as_html {
                render_dashboard_ok(&state, detail)
            } else {
                ok_json(serde_json::json!({
                    "ok": true,
                    "action": action,
                    "devices": selected.len(),
                    "changed": changed,
                }))
            }
        }
        "delete_revoked" => match store.delete_revoked_devices() {
            Ok(deleted) => {
                let detail = format!("deleted {deleted} revoked device(s)");
                let _ = store.audit("loopback", "dashboard.devices_bulk", Some(&detail));
                if as_html {
                    render_dashboard_ok(&state, detail)
                } else {
                    ok_json(serde_json::json!({
                        "ok": true,
                        "action": action,
                        "devices": deleted,
                    }))
                }
            }
            Err(error) => fail_dashboard(
                &state,
                as_html,
                FormError::new(None, error.code(), error.to_string()),
            ),
        },
        _ => fail_dashboard(
            &state,
            as_html,
            FormError::new(
                Some("action"),
                "action_required",
                "choose revoke, delete or delete_revoked",
            ),
        ),
    }
}

/// `POST /dashboard/mode` - the kill switches.
async fn mode(
    State(state): State<AppState>,
    Extension(request_id): Extension<RequestId>,
    headers: HeaderMap,
    body: Body,
) -> Response {
    let as_html = wants_html(&headers);
    if !session_valid(&state, &headers) {
        return no_session(&headers, &request_id.0);
    }
    let fields = match read_fields(&headers, body).await {
        Ok(fields) => fields,
        Err(error) => return refusal(error),
    };

    let paired = state.engine.paired_device_count().unwrap_or(0) > 0;
    let parsed = Permissions::validate_with(
        field(&fields, "sandbox_mode"),
        field(&fields, "approval_policy"),
        field(&fields, "autopilot_ceiling"),
        field(&fields, "telemetry"),
        paired,
        true,
        state.allow_full(),
    );
    let permissions = match parsed {
        Ok(permissions) => permissions,
        Err(error) => {
            return fail_dashboard(
                &state,
                as_html,
                FormError::new(Some(error.field()), error.code(), error.to_string()),
            );
        }
    };
    if let Err(error) = state.engine.set_permissions(permissions) {
        return refusal(form_error(&error));
    }
    let listener = flag(&fields, "device_listener_enabled");
    if let Err(error) = state.engine.set_device_listener(listener) {
        return refusal(form_error(&error));
    }

    // The switch is not only a row. Enabling binds 127.0.0.1:7341 now, in this
    // process, with the same `DeviceService` the daemon built at start-up;
    // disabling stops new turns immediately and leaves the socket bound, so the
    // SSE streams of running turns are not cut off by a kill switch.
    state.device.set_accepting(listener);
    if listener {
        state.device.start();
    }

    if as_html {
        render_dashboard_ok(&state, "kill switches saved".to_owned())
    } else {
        ok_json(serde_json::json!({
            "ok": true,
            "permissions": permissions_json(permissions),
            "device_listener_enabled": listener,
            "device_listener_bound": state.device.is_bound(),
        }))
    }
}

// ---------------------------------------------------------------------------
// Settings POST handlers
// ---------------------------------------------------------------------------

/// The redirect after a successful save, one per group.
///
/// The query value is the notice: the page reads it and renders the sentence in
/// that group's own live region, so success is never silent and never a banner
/// the reader has to match to a form.
const SAVED_PROVIDER: &str = "/dashboard/settings?saved=provider";
const SAVED_WORKSPACE: &str = "/dashboard/settings?saved=workspace";

/// Where the reasoning toggle returns to.
const SAVED_REASONING: &str = "/dashboard/settings?saved=reasoning";
/// Where the streaming toggle returns to.
const SAVED_STREAMING: &str = "/dashboard/settings?saved=streaming";
/// Where the quota toggle returns to.
const SAVED_QUOTA: &str = "/dashboard/settings?saved=quota";

/// Where the provider registry returns to.
const SAVED_PROVIDERS: &str = "/dashboard/settings?saved=providers";

/// Where the tools settings return to.
const SAVED_TOOLS: &str = "/dashboard/settings?saved=tools";

/// Where the auxiliary roles return to.
const SAVED_AUX: &str = "/dashboard/settings?saved=aux";

/// Where the MCP list returns to.
const SAVED_MCP: &str = "/dashboard/settings?saved=mcp";

/// Where the clock setting returns to.
const SAVED_TIMEZONE: &str = "/dashboard/settings?saved=timezone";

/// Where the memory form returns to.
const SAVED_MEMORY: &str = "/dashboard/settings?saved=memory";

/// Where the schedules form returns to.
const SAVED_SCHEDULES: &str = "/dashboard/settings?saved=schedules";

/// Where the skills form returns to.
const SAVED_SKILLS: &str = "/dashboard/settings?saved=skills";

/// The shortest sign-in credential this build accepts.
///
/// The six-word passphrase exists because a fresh host has to be claimable by
/// something long and unguessable. Once it is yours, a shorter credential you will
/// actually type is the better trade - provided it is not four digits, and provided
/// the current credential has to be presented to change it.
pub const MIN_SIGN_IN_CHARS: usize = 8;

/// `GET /dashboard/security` - where a secret may be typed.
///
/// This is the only page allowed to render a password input. The settings page is
/// tested to contain none, because nothing stored there is a secret value.
async fn security(
    State(state): State<AppState>,
    Extension(request_id): Extension<RequestId>,
    headers: HeaderMap,
) -> Response {
    if !session_valid(&state, &headers) {
        return no_dashboard_session(&headers, &request_id.0);
    }
    match build_settings_view(&state) {
        Ok(view) => page(crate::web::templates::security_page(&view)),
        Err(error) => ApiError::internal(request_id.0, error.message).into_response(),
    }
}

/// A refusal on the security page renders that page, not the settings one.
fn fail_security(state: &AppState, error: FormError) -> Response {
    match build_settings_view(state) {
        Ok(mut view) => {
            view.error = Some(error);
            page(crate::web::templates::security_page(&view))
        }
        Err(inner) => ApiError::internal("security", inner.message).into_response(),
    }
}

/// `POST /dashboard/security` - rotate the sign-in credential.
///
/// The current credential is required even though the request already carries an
/// admin session: a borrowed browser should not be able to lock the owner out.
async fn save_credential(
    State(state): State<AppState>,
    Extension(request_id): Extension<RequestId>,
    headers: HeaderMap,
    body: Body,
) -> Response {
    let as_html = wants_html(&headers);
    if !session_valid(&state, &headers) {
        return no_dashboard_session(&headers, &request_id.0);
    }
    let fields = match read_fields(&headers, body).await {
        Ok(fields) => fields,
        Err(error) => return fail_settings(&state, as_html, error),
    };

    let current = field(&fields, "current_password");
    let new_password = field(&fields, "new_password");
    let confirm = field(&fields, "confirm_password");

    if state.engine.auth().verify_admin_password(current).is_err() {
        return fail_security(
            &state,
            FormError::new(
                Some("current_password"),
                "credential_rejected",
                "that is not the current credential, so nothing changed".to_owned(),
            ),
        );
    }
    if new_password != confirm {
        return fail_security(
            &state,
            FormError::new(
                Some("confirm_password"),
                "credential_mismatch",
                "the two entries do not match".to_owned(),
            ),
        );
    }
    if new_password.trim().chars().count() < MIN_SIGN_IN_CHARS {
        return fail_security(
            &state,
            FormError::new(
                Some("new_password"),
                "credential_weak",
                format!("use at least {MIN_SIGN_IN_CHARS} characters"),
            ),
        );
    }

    if let Err(error) = state.engine.auth().set_admin_password(new_password) {
        return fail_security(
            &state,
            FormError::new(
                Some("new_password"),
                "credential_store_failed",
                format!("the credential could not be stored: {error}"),
            ),
        );
    }

    // Sessions minted under the old credential do not survive the rotation: a
    // change that leaves old cookies working is not a change.
    let dropped = state
        .engine
        .db()
        .with_conn(|conn| conn.execute("DELETE FROM admin_sessions", []))
        .unwrap_or(0);
    let _ = state.engine.auth().audit(
        "loopback",
        "settings.credential",
        Some(&format!("rotated; sessions_cleared={dropped}")),
    );

    see_other(SAVED_LOGIN)
}

/// Where a successful rotation sends the operator: back to sign in.
const SAVED_LOGIN: &str = "/login?saved=credential";

/// `POST /dashboard/settings/device` - where the device listener binds.
///
/// A bind cannot be moved under a live phone, so the change is stored and applied
/// at the next start. The page says so rather than pretending it is instant.
async fn save_device_listen(
    State(state): State<AppState>,
    Extension(request_id): Extension<RequestId>,
    headers: HeaderMap,
    body: Body,
) -> Response {
    let as_html = wants_html(&headers);
    if !session_valid(&state, &headers) {
        return no_dashboard_session(&headers, &request_id.0);
    }
    let fields = match read_fields(&headers, body).await {
        Ok(fields) => fields,
        Err(error) => return fail_settings(&state, as_html, error),
    };

    // The relay is read first: a bad one is refused before anything is stored,
    // so the form cannot half-save a bind and a URL that contradicts it. A body
    // with no relay field at all is an older page that only knew about binds, so
    // it leaves the stored origin alone; an empty field is a deliberate clear.
    let relay = match fields.get("device_relay") {
        None => state
            .engine
            .setting(crate::device::SETTING_RELAY)
            .ok()
            .flatten()
            .and_then(|raw| crate::device::validate_relay(&raw).ok())
            .unwrap_or_default(),
        Some(raw) => {
            let raw = raw.trim();
            if raw.is_empty() {
                String::new()
            } else {
                match crate::device::validate_relay(raw) {
                    Ok(relay) => relay,
                    Err(message) => {
                        return fail_settings(
                            &state,
                            as_html,
                            FormError::new(Some("device_relay"), "device_relay_invalid", message),
                        );
                    }
                }
            }
        }
    };

    let raw = field(&fields, "device_listen");
    let list: Vec<String> = raw
        .split(',')
        .map(str::trim)
        .filter(|part| !part.is_empty())
        .map(str::to_owned)
        .collect();
    let addresses = match crate::admin::listen::parse_listen_list(&list) {
        Ok(addresses) => addresses,
        Err(error) => {
            return fail_settings(
                &state,
                as_html,
                FormError::new(
                    Some("device_listen"),
                    "device_listen_invalid",
                    error.to_string(),
                ),
            );
        }
    };
    let encoded = serde_json::to_string(
        &addresses
            .iter()
            .map(std::string::ToString::to_string)
            .collect::<Vec<_>>(),
    )
    .unwrap_or_else(|_| "[]".to_owned());
    if let Err(error) =
        store::settings_put(state.engine.db(), crate::device::SETTING_LISTEN, &encoded)
    {
        return store_failure(&request_id.0, crate::device::SETTING_LISTEN, error);
    }
    if let Err(error) = store::settings_put(state.engine.db(), crate::device::SETTING_RELAY, &relay)
    {
        return store_failure(&request_id.0, crate::device::SETTING_RELAY, error);
    }
    // The relay is not a secret: it is the address printed in a QR. The bind is
    // recorded too, because "which addresses does this daemon answer on" is the
    // question the next session starts with.
    let _ = state.engine.auth().audit(
        "loopback",
        "settings.device_listen",
        Some(&format!("binds={encoded}; relay={relay}")),
    );
    see_other(SAVED_DEVICE)
}

/// Where the device-bind form returns to.
const SAVED_DEVICE: &str = "/dashboard/settings?saved=device";
const SAVED_PERMISSIONS: &str = "/dashboard/settings?saved=permissions";
const SAVED_PERSONA: &str = "/dashboard/settings?saved=persona";

/// The group named by `?saved=`, when it names one this build knows.
fn saved_group(uri: &Uri) -> Option<SettingsGroup> {
    let query = uri.query()?;
    for pair in query.split('&') {
        let (name, value) = pair.split_once('=').unwrap_or((pair, ""));
        if name != "saved" {
            continue;
        }
        return match value {
            "provider" => Some(SettingsGroup::Provider),
            "workspace" => Some(SettingsGroup::Workspace),
            "permissions" => Some(SettingsGroup::Permissions),
            "persona" => Some(SettingsGroup::Persona),
            "greeting" => Some(SettingsGroup::Greeting),
            "schedules" => Some(SettingsGroup::Schedules),
            "skills" => Some(SettingsGroup::Skills),
            // The Software card's install request. It is a write like any other
            // save, so it redirects with a notice on the card that produced it.
            "update" => Some(SettingsGroup::Update),
            // The clock and the notification form save into the settings the
            // greeting and provider groups also own, and there is no group that
            // names them: a notice filed under the wrong card is worse than no
            // notice, so these two save and redirect without one.
            _ => None,
        };
    }
    None
}

/// One failure on the settings page: the same page back with the message in the
/// failed group's live region.
///
/// The status is the shared map's, which is 400 for a field error, 429 for a rate
/// limit and 500 for a database failure. A refusal is never a redirect and never
/// an empty body.
fn fail_settings(state: &AppState, as_html: bool, error: FormError) -> Response {
    let status = failure_status(&error.code);
    if as_html {
        match build_settings_view(state) {
            Ok(mut view) => {
                // A refusal has to land on the tab that holds the field, or the
                // reason is on a page the operator is not looking at.
                view.tab = crate::web::templates::SettingsTab::for_field(error.field.as_deref());
                view.error = Some(error);
                page_with_status(settings_page(&view), status)
            }
            Err(build_error) => refusal(build_error),
        }
    } else {
        refusal(error)
    }
}

/// One update failure, rendered on the tab that holds the Update card.
///
/// `fail_settings` derives the tab from the refused field, and an update refusal
/// has no field: left to that default the operator would be sent to Models and
/// shown a page with no reason on it. The card lives on System, so a refusal from
/// it lands there. The status is the same `failure_status` every other form uses,
/// which is what keeps `not_ready` behaving exactly as it does on the restart card.
fn fail_update(state: &AppState, as_html: bool, error: FormError) -> Response {
    let status = failure_status(&error.code);
    if !as_html {
        return refusal(error);
    }
    match build_settings_view(state) {
        Ok(mut view) => {
            view.tab = crate::web::templates::SettingsTab::System;
            view.error = Some(error);
            page_with_status(settings_page(&view), status)
        }
        Err(build_error) => refusal(build_error),
    }
}

/// A database write failure, as a 500 with a body rather than a silent redirect.
fn store_failure(request_id: &str, what: &str, error: crate::db::DbError) -> Response {
    ApiError::internal(
        request_id.to_owned(),
        format!("cannot store {what}: {error}"),
    )
    .into_response()
}

/// One failure on the chat surface: the page back, with the message in the live
/// region the page already has.
///
/// The rail's project forms live on the chat page, so that is the page that has
/// to report a refused name or a refused assignment. `requested` is the
/// conversation the caller was looking at, when it named one, so a refusal does
/// not silently move the operator to a different transcript.
fn fail_chat(
    state: &AppState,
    as_html: bool,
    requested: Option<&str>,
    error: FormError,
) -> Response {
    let status = failure_status(&error.code);
    if as_html {
        match build_chat_view(state, requested) {
            Ok(mut view) => {
                view.error = Some(error);
                page_with_status(chat_page(&view), status)
            }
            Err(build_error) => refusal(build_error),
        }
    } else {
        refusal(error)
    }
}

/// An audit write failure, which is a 500 for the same reason: a settings change
/// that was not recorded did not happen as far as the product is concerned.
fn audit_failure(request_id: &str, action: &str, error: crate::auth::AuthError) -> Response {
    ApiError::internal(
        request_id.to_owned(),
        format!("cannot append the {action} audit row: {error}"),
    )
    .into_response()
}

/// `POST /dashboard/settings/provider` - the default model every new chat starts on.
///
/// One choice, not three fields. The endpoint and the key reference are the
/// providers registry's rows, edited on the same tab under Providers, and this
/// form no longer asks for them: a second copy of the endpoint was the copy that
/// could disagree with the registry the turn actually resolved through.
///
/// What is stored is the picker's `provider/model` value, the primary provider
/// that owns it, and the legacy endpoint and reference rows kept in step so the
/// dashboard's provider card and the wizard's view cannot describe a different
/// endpoint. No key value is accepted, stored, echoed, or logged.
async fn save_provider(
    State(state): State<AppState>,
    Extension(request_id): Extension<RequestId>,
    headers: HeaderMap,
    body: Body,
) -> Response {
    let as_html = wants_html(&headers);
    if !session_valid(&state, &headers) {
        return no_dashboard_session(&headers, &request_id.0);
    }
    let fields = match read_fields(&headers, body).await {
        Ok(fields) => fields,
        Err(error) => return fail_settings(&state, as_html, error),
    };
    // The picker is the only control this form renders, so an empty value is a
    // missing choice rather than an instruction to fall back to a typed id.
    let picked = field(&fields, "model_selection").trim().to_owned();
    let model = match check_model_choice(&state, &picked) {
        Ok(model) => model,
        Err(error) => return fail_settings(&state, as_html, error),
    };
    // The provider half of the choice is the endpoint every new chat starts on.
    let registry = chat::provider_registry(&state.engine).unwrap_or_default();
    let primary = state
        .engine
        .setting(crate::providers::SETTING_PRIMARY)
        .ok()
        .flatten()
        .unwrap_or_default();
    let choice = chat::split_model_value(&model, &registry, &primary);
    let Some(provider) = registry
        .iter()
        .find(|provider| provider.id == choice.provider_id)
        .or_else(|| crate::providers::resolve(&registry, &primary))
        .cloned()
    else {
        let error = FormError::new(
            Some("model_selection"),
            "provider_not_configured",
            "no provider is configured: add one under Providers below, then pick its model here",
        );
        return fail_settings(&state, as_html, error);
    };

    let db = state.engine.db();
    for (key, value) in [
        (SETTING_MODEL, model.as_str()),
        (crate::providers::SETTING_PRIMARY, provider.id.as_str()),
        (SETTING_PROVIDER_BASE_URL, provider.base_url.as_str()),
        (SETTING_PROVIDER_KEY_REF, provider.key_ref.as_str()),
    ] {
        if let Err(error) = store::settings_put(db, key, value) {
            return store_failure(&request_id.0, key, error);
        }
    }
    // A model the phone picked for one chat is a pin for that chat. It must not
    // outlive a change to the default, or the next brand-new chat would answer on
    // the model the previous session happened to pick.
    clear_pending_model(&state);

    let detail = format!(
        "model={model}; provider={}; base_url={}; api_key_ref={}",
        provider.id, provider.base_url, provider.key_ref
    );
    if let Err(error) = state
        .engine
        .auth()
        .audit("loopback", "settings.provider", Some(&detail))
    {
        return audit_failure(&request_id.0, "settings.provider", error);
    }

    // Success is always a redirect, whatever `Accept` says: these three routes
    // exist for a form, the page behind the redirect carries the notice, and a
    // second success body would be a third way to read one answer. A refusal
    // still answers an API client in JSON, because a script needs the field and
    // the code.
    see_other(SAVED_PROVIDER)
}

/// Forget the model a phone pinned for its next turn.
///
/// The pin exists so a picker press applies to the chat the operator is in
/// rather than moving every conversation. It has no conversation on it, though,
/// so a pin left behind is the one way a brand-new chat can open on a model
/// nobody chose for it. Anything that changes what a new chat should start on
/// clears it.
fn clear_pending_model(state: &AppState) {
    let _ = state
        .engine
        .clear_setting(crate::device::turns::SETTING_PENDING_MODEL);
}

/// `POST /dashboard/settings/workspace` - the one directory a turn may write to.
///
/// The validation is [`workspace::prepare`], which is the same function the
/// onboarding step calls: one rule, one implementation, so the dashboard cannot
/// drift into accepting a path the wizard refuses.
async fn save_workspace(
    State(state): State<AppState>,
    Extension(request_id): Extension<RequestId>,
    headers: HeaderMap,
    body: Body,
) -> Response {
    let as_html = wants_html(&headers);
    if !session_valid(&state, &headers) {
        return no_dashboard_session(&headers, &request_id.0);
    }
    let fields = match read_fields(&headers, body).await {
        Ok(fields) => fields,
        Err(error) => return fail_settings(&state, as_html, error),
    };
    let prepared = match workspace::prepare(field(&fields, "workspace_path")) {
        Ok(prepared) => prepared,
        Err(error) => {
            return fail_settings(
                &state,
                as_html,
                FormError::new(Some("workspace_path"), error.code(), error.to_string()),
            );
        }
    };
    let path = prepared.path.display().to_string();
    if let Err(error) = store::settings_put(state.engine.db(), SETTING_WORKSPACE, &path) {
        return store_failure(&request_id.0, SETTING_WORKSPACE, error);
    }
    if let Err(error) = state
        .engine
        .auth()
        .audit("loopback", "settings.workspace", Some(&path))
    {
        return audit_failure(&request_id.0, "settings.workspace", error);
    }

    see_other(SAVED_WORKSPACE)
}

/// `POST /dashboard/settings/reasoning` - the thinking bubble on or off.
///
/// Purely presentational. It decides whether the model's reasoning is rendered
/// and whether it is streamed to the browser at all; it never changes what a turn
/// is allowed to do.
async fn save_reasoning(
    State(state): State<AppState>,
    Extension(request_id): Extension<RequestId>,
    headers: HeaderMap,
    body: Body,
) -> Response {
    let as_html = wants_html(&headers);
    if !session_valid(&state, &headers) {
        return no_dashboard_session(&headers, &request_id.0);
    }
    let fields = match read_fields(&headers, body).await {
        Ok(fields) => fields,
        Err(error) => return fail_settings(&state, as_html, error),
    };
    // An unchecked box sends nothing at all, so absence is the off signal here.
    let enabled = matches!(field(&fields, "show_reasoning").trim(), "on" | "true" | "1");
    let stored = if enabled { "true" } else { "false" };
    if let Err(error) = store::settings_put(state.engine.db(), chat::SETTING_SHOW_REASONING, stored)
    {
        return store_failure(&request_id.0, chat::SETTING_SHOW_REASONING, error);
    }
    if let Err(error) = state
        .engine
        .auth()
        .audit("loopback", "settings.reasoning", Some(stored))
    {
        return audit_failure(&request_id.0, "settings.reasoning", error);
    }

    // S1: the reply bubble's default size, in the same form as the thinking
    // bubble it sits beside. It is stored from the same post because the two are
    // one card on the settings page; a select whose value the handler threw away
    // is the swallowed-setting failure this page exists to avoid. An
    // unrecognised value stores `expanded`, which is what every earlier build
    // drew, so a bad post cannot hide an answer.
    let reply = chat::reply_state(Some(field(&fields, "reply_state"))).as_str();
    if let Err(error) = store::settings_put(state.engine.db(), chat::SETTING_REPLY_STATE, reply) {
        return store_failure(&request_id.0, chat::SETTING_REPLY_STATE, error);
    }
    if let Err(error) = state
        .engine
        .auth()
        .audit("loopback", "settings.reply_state", Some(reply))
    {
        return audit_failure(&request_id.0, "settings.reply_state", error);
    }

    see_other(SAVED_REASONING)
}

/// `POST /dashboard/settings/streaming` - stream answers or render one page.
///
/// The switch the composer reads. Off means the browser hands the turn to the
/// plain form and the finished transcript comes back in one response, which is
/// the same path a browser with no script uses; it changes nothing about the
/// turn itself.
async fn save_streaming(
    State(state): State<AppState>,
    Extension(request_id): Extension<RequestId>,
    headers: HeaderMap,
    body: Body,
) -> Response {
    let as_html = wants_html(&headers);
    if !session_valid(&state, &headers) {
        return no_dashboard_session(&headers, &request_id.0);
    }
    let fields = match read_fields(&headers, body).await {
        Ok(fields) => fields,
        Err(error) => return fail_settings(&state, as_html, error),
    };
    // An unchecked box sends nothing at all, so absence is the off signal here.
    let enabled = matches!(
        field(&fields, "stream_responses").trim(),
        "on" | "true" | "1"
    );
    let stored = if enabled { "true" } else { "false" };
    if let Err(error) = store::settings_put(state.engine.db(), chat::SETTING_STREAMING, stored) {
        return store_failure(&request_id.0, chat::SETTING_STREAMING, error);
    }
    if let Err(error) = state
        .engine
        .auth()
        .audit("loopback", "settings.streaming", Some(stored))
    {
        return audit_failure(&request_id.0, "settings.streaming", error);
    }

    see_other(SAVED_STREAMING)
}

/// `POST /dashboard/settings/quota` - name the provider's quota under answers.
async fn save_quota(
    State(state): State<AppState>,
    Extension(request_id): Extension<RequestId>,
    headers: HeaderMap,
    body: Body,
) -> Response {
    let as_html = wants_html(&headers);
    if !session_valid(&state, &headers) {
        return no_dashboard_session(&headers, &request_id.0);
    }
    let fields = match read_fields(&headers, body).await {
        Ok(fields) => fields,
        Err(error) => return fail_settings(&state, as_html, error),
    };
    // An unchecked box sends nothing at all, so absence is the off signal here.
    let enabled = matches!(field(&fields, "show_quota").trim(), "on" | "true" | "1");
    let stored = if enabled { "true" } else { "false" };
    // The soft cap is validated before either write, so a bad number cannot leave
    // the switch saved and the ceiling not.
    let cap = match crate::budget::validate_soft_cap(field(&fields, "soft_cap_tokens")) {
        Ok(cap) => cap,
        Err(message) => {
            return fail_settings(
                &state,
                as_html,
                FormError::new(Some("soft_cap_tokens"), "quota_cap_invalid", message),
            );
        }
    };
    let key = crate::web::quota::SETTING_SHOW_QUOTA;
    if let Err(error) = store::settings_put(state.engine.db(), key, stored) {
        return store_failure(&request_id.0, key, error);
    }
    if let Err(error) = store::settings_put(
        state.engine.db(),
        crate::budget::SETTING_SOFT_CAP,
        &cap.to_string(),
    ) {
        return store_failure(&request_id.0, crate::budget::SETTING_SOFT_CAP, error);
    }
    if let Err(error) = state
        .engine
        .auth()
        .audit("loopback", "settings.quota", Some(stored))
    {
        return audit_failure(&request_id.0, "settings.quota", error);
    }
    see_other(SAVED_QUOTA)
}

/// `POST /dashboard/settings/timezone` - the clock every stamp is shown in.
///
/// A typo is refused next to the field rather than silently replaced with the
/// host zone, because a clock that quietly ignores what was typed is worse than
/// one that says it did not understand.
/// `POST /dashboard/settings/memory` - which brain a turn recalls from.
///
/// The vault directory is only meaningful for the vault backend, but it is stored
/// whichever is chosen: an operator switching back should not have to re-type a
/// path they already gave once.
async fn save_memory(
    State(state): State<AppState>,
    Extension(request_id): Extension<RequestId>,
    headers: HeaderMap,
    body: Body,
) -> Response {
    let as_html = wants_html(&headers);
    if !session_valid(&state, &headers) {
        return no_dashboard_session(&headers, &request_id.0);
    }
    let fields = match read_fields(&headers, body).await {
        Ok(fields) => fields,
        Err(error) => return fail_settings(&state, as_html, error),
    };

    let backend = match field(&fields, "memory_backend").trim() {
        "vault" => "vault",
        "openviking" => "openviking",
        "off" => "off",
        _ => "gbrain",
    };
    let nightly = matches!(
        field(&fields, "consolidate_nightly").trim(),
        "true" | "on" | "1"
    );
    if let Err(error) = store::settings_put(
        state.engine.db(),
        crate::memconsolidate::SETTING_NIGHTLY,
        if nightly { "true" } else { "false" },
    ) {
        return store_failure(&request_id.0, "the consolidation switch", error);
    }
    let cap = field(&fields, "memory_cap_chars").trim().to_owned();
    let cap: u32 = match cap.parse::<u32>() {
        Ok(number)
            if (crate::selfmemory::MIN_CAP_CHARS..=crate::selfmemory::MAX_CAP_CHARS)
                .contains(&number) =>
        {
            number
        }
        _ => {
            return fail_settings(
                &state,
                as_html,
                FormError::new(
                    Some("memory_cap_chars"),
                    "memory_cap_invalid",
                    format!(
                        "a whole number from {} to {} characters",
                        crate::selfmemory::MIN_CAP_CHARS,
                        crate::selfmemory::MAX_CAP_CHARS
                    ),
                ),
            );
        }
    };
    if let Err(error) = store::settings_put(
        state.engine.db(),
        crate::selfmemory::SETTING_CAP_CHARS,
        &cap.to_string(),
    ) {
        return store_failure(&request_id.0, "the memory cap", error);
    }
    let vault = field(&fields, "memory_vault").trim().to_owned();
    // A path that does not exist is refused here rather than at recall time: a
    // backend that silently returns nothing looks exactly like a brain that is
    // empty.
    if backend == "vault" {
        if vault.is_empty() {
            return fail_settings(
                &state,
                as_html,
                FormError::new(
                    Some("memory_vault"),
                    "memory_vault_missing",
                    "the vault backend needs a directory of markdown".to_owned(),
                ),
            );
        }
        if !std::path::Path::new(&vault).is_dir() {
            return fail_settings(
                &state,
                as_html,
                FormError::new(
                    Some("memory_vault"),
                    "memory_vault_missing",
                    format!("`{vault}` is not a directory on this host"),
                ),
            );
        }
    }

    if let Err(error) =
        store::settings_put(state.engine.db(), crate::memory::SETTING_BACKEND, backend)
    {
        return store_failure(&request_id.0, crate::memory::SETTING_BACKEND, error);
    }
    if let Err(error) = store::settings_put(state.engine.db(), crate::memory::SETTING_VAULT, &vault)
    {
        return store_failure(&request_id.0, crate::memory::SETTING_VAULT, error);
    }
    if let Err(error) = state.engine.auth().audit(
        "loopback",
        "settings.memory",
        Some(&format!("backend={backend}; vault={vault}")),
    ) {
        return audit_failure(&request_id.0, "settings.memory", error);
    }

    see_other(SAVED_MEMORY)
}

/// `POST /dashboard/settings/steward` - the steward's charter, cadence and notes.
///
/// Its own form, so a submit here can never reach the security route. Each
/// `steward_*` field goes through the device settings table's checks.
async fn save_steward(
    State(state): State<AppState>,
    Extension(request_id): Extension<RequestId>,
    headers: HeaderMap,
    body: Body,
) -> Response {
    let as_html = wants_html(&headers);
    if !session_valid(&state, &headers) {
        return no_dashboard_session(&headers, &request_id.0);
    }
    let fields = match read_fields(&headers, body).await {
        Ok(fields) => fields,
        Err(error) => return fail_settings(&state, as_html, error),
    };
    let saved = match crate::device::handlers::save_steward_fields(&state.engine, &fields) {
        Ok(saved) => saved,
        Err((key, error)) => {
            return fail_settings(
                &state,
                as_html,
                FormError::new(Some(key), error.code(), error.message()),
            );
        }
    };
    let detail = if saved.is_empty() {
        "unchanged".to_owned()
    } else {
        saved
            .iter()
            .map(|(key, value)| format!("{key}={value}"))
            .collect::<Vec<_>>()
            .join("; ")
    };
    if let Err(error) = state
        .engine
        .auth()
        .audit("loopback", "settings.steward", Some(&detail))
    {
        return audit_failure(&request_id.0, "settings.steward", error);
    }
    // The tab that holds the first changed field stays open, so the notice is
    // seen where the operator saved it.
    match build_settings_view(&state) {
        Ok(mut view) => {
            view.tab = saved
                .first()
                .map_or(crate::web::templates::SettingsTab::Assistant, |(key, _)| {
                    crate::web::templates::SettingsTab::for_field(Some(key))
                });
            view.notice = Some((
                SettingsGroup::Steward,
                SettingsGroup::Steward.saved_notice().to_owned(),
            ));
            page(settings_page(&view))
        }
        Err(error) => refusal(error),
    }
}

async fn save_timezone(
    State(state): State<AppState>,
    Extension(request_id): Extension<RequestId>,
    headers: HeaderMap,
    body: Body,
) -> Response {
    let as_html = wants_html(&headers);
    if !session_valid(&state, &headers) {
        return no_dashboard_session(&headers, &request_id.0);
    }
    let fields = match read_fields(&headers, body).await {
        Ok(fields) => fields,
        Err(error) => return fail_settings(&state, as_html, error),
    };
    let zone = match crate::zone::validate(field(&fields, "timezone")) {
        Ok(zone) => zone,
        Err(message) => {
            return fail_settings(
                &state,
                as_html,
                FormError::new(Some("timezone"), "timezone_invalid", message),
            );
        }
    };
    let stored = zone.as_str();
    if let Err(error) =
        store::settings_put(state.engine.db(), crate::zone::SETTING_TIMEZONE, &stored)
    {
        return store_failure(&request_id.0, crate::zone::SETTING_TIMEZONE, error);
    }
    // The metrics window rides the same form for the same reason: how far back a
    // read looks is the same question as which clock it reads. Also only read when
    // present, so an older client keeps working.
    if let Some(raw) = fields.get("metrics_window_hours") {
        let hours: u32 = match raw.trim().parse::<u32>() {
            Ok(number)
                if (crate::metrics::MIN_WINDOW_HOURS..=crate::metrics::MAX_WINDOW_HOURS)
                    .contains(&number) =>
            {
                number
            }
            _ => {
                return fail_settings(
                    &state,
                    as_html,
                    FormError::new(
                        Some("metrics_window_hours"),
                        "metrics_window_invalid",
                        format!(
                            "a whole number from {} to {} hours",
                            crate::metrics::MIN_WINDOW_HOURS,
                            crate::metrics::MAX_WINDOW_HOURS
                        ),
                    ),
                );
            }
        };
        if let Err(error) = store::settings_put(
            state.engine.db(),
            crate::metrics::SETTING_WINDOW_HOURS,
            &hours.to_string(),
        ) {
            return store_failure(&request_id.0, "the metrics window", error);
        }
    }
    // The clock shape rides the same form and the same route, because the two are
    // one question to the operator. It is read only when the field is present, so
    // a client that only knows about time zones keeps working unchanged.
    if let Some(raw) = fields.get("clock_format") {
        let wanted = crate::zone::ClockFormat::parse(Some(raw));
        // The parser is lenient on purpose, because a stored row has to read
        // back as something. A submitted value is not a stored row: it has to be
        // one of the two spellings this form offers, or the operator is told so.
        // Reading `swatch-beats` as 24 hour and answering 303 would be a form
        // that silently ignored what was typed.
        if wanted.as_str() != raw.trim() {
            return fail_settings(
                &state,
                as_html,
                FormError::new(
                    Some("clock_format"),
                    "clock_format_invalid",
                    format!(
                        "{} is not a clock shape; accepted: {}",
                        raw.trim(),
                        // Spelled here rather than read off the enum: `zone.rs`
                        // is S3's file and this card does not change it. Two
                        // values is not a list worth a constant, and the parser
                        // above is the one that decides what is accepted.
                        "12h, 24h"
                    ),
                ),
            );
        }
        let shape = wanted.as_str();
        if let Err(error) =
            store::settings_put(state.engine.db(), crate::zone::SETTING_CLOCK_FORMAT, shape)
        {
            return store_failure(&request_id.0, crate::zone::SETTING_CLOCK_FORMAT, error);
        }
        if let Err(error) =
            state
                .engine
                .auth()
                .audit("loopback", "settings.clock_format", Some(shape))
        {
            return audit_failure(&request_id.0, "settings.clock_format", error);
        }
    }
    if let Err(error) = state
        .engine
        .auth()
        .audit("loopback", "settings.timezone", Some(&stored))
    {
        return audit_failure(&request_id.0, "settings.timezone", error);
    }

    see_other(SAVED_TIMEZONE)
}

/// Where the notification form returns to.
const SAVED_PUSH: &str = "/dashboard/settings?saved=devices";

/// `POST /dashboard/settings/push` - which devices a finished turn reaches.
///
/// The scope is validated against the three the daemon knows, and the chosen ids
/// are checked against the devices that are actually paired: a row naming a
/// device that has been revoked or never finished pairing would be a scope that
/// silently reaches nobody, which is the failure mode this setting exists to
/// avoid.
async fn save_push(
    State(state): State<AppState>,
    Extension(request_id): Extension<RequestId>,
    headers: HeaderMap,
    body: Body,
) -> Response {
    let as_html = wants_html(&headers);
    if !session_valid(&state, &headers) {
        return no_dashboard_session(&headers, &request_id.0);
    }
    let pairs = match read_fields_all(&headers, body, MAX_BODY_BYTES).await {
        Ok(pairs) => pairs,
        Err(error) => return fail_settings(&state, as_html, error),
    };
    let fields: BTreeMap<String, String> = pairs.iter().cloned().collect();
    // The master switch. A body with neither the switch nor a scope is an
    // older page that only knew about one of them; it leaves the stored value
    // alone rather than reading "no field" as "off".
    let master: Option<bool> = match fields.get("notify_on_reply") {
        Some(raw) => {
            let wanted = matches!(raw.trim(), "on" | "true" | "yes" | "1");
            if !matches!(
                raw.trim(),
                "on" | "off" | "true" | "false" | "yes" | "no" | "1" | "0"
            ) {
                return fail_settings(
                    &state,
                    as_html,
                    FormError::new(
                        Some("notify_on_reply"),
                        "notify_on_reply_invalid",
                        format!("{} is not on or off; accepted: on, off", raw.trim()),
                    ),
                );
            }
            Some(wanted)
        }
        // A body with no switch at all is a page that does not know about it,
        // or one mid-upgrade: the stored value is left alone rather than read
        // as "off".
        None => None,
    };
    let raw = field(&fields, "notify_scope");
    let scope = crate::push::NotifyScope::ALL
        .into_iter()
        .find(|option| option.as_str() == raw.trim())
        .or_else(|| {
            // A body with no scope at all is an older page that only knew about
            // the master switch: it leaves the stored scope alone.
            (!fields.contains_key("notify_scope")).then(|| {
                crate::push::notify_scope(
                    state
                        .engine
                        .setting(crate::push::SETTING_NOTIFY_SCOPE)
                        .ok()
                        .flatten()
                        .as_deref(),
                )
            })
        });
    let Some(scope) = scope else {
        return fail_settings(
            &state,
            as_html,
            FormError::new(
                Some("notify_scope"),
                "notify_scope_invalid",
                format!(
                    "{} is not a notification scope; accepted: origin, all, targeted",
                    raw.trim()
                ),
            ),
        );
    };

    // Speech rides this form: it is the same "what a phone does with an answer"
    // question, and only read when present so an older page keeps working.
    if let Some(raw) = fields.get("tts_voice") {
        let chosen = raw.trim().to_ascii_lowercase();
        if !crate::speech::valid_voice(&chosen) {
            return fail_settings(
                &state,
                as_html,
                FormError::new(
                    Some("tts_voice"),
                    "tts_voice_invalid",
                    format!("`{}` is not a voice this daemon knows", chosen),
                ),
            );
        }
        if let Err(error) =
            store::settings_put(state.engine.db(), crate::speech::SETTING_VOICE, &chosen)
        {
            return store_failure(&request_id.0, "the speech voice", error);
        }
    }
    // An engine base URL is a URL or it is refused: a value that does not parse
    // would fail at request time with a message nobody could act on, and the
    // settings page is where an operator can see the field.
    if let Some(raw) = fields.get("tts_base_url") {
        let value = raw.trim();
        let parsed = !value.is_empty()
            && (value.starts_with("http://") || value.starts_with("https://"))
            && !value.chars().any(char::is_whitespace)
            && value.len() > "https://".len();
        if !parsed && !value.is_empty() {
            return fail_settings(
                &state,
                as_html,
                FormError::new(
                    Some("tts_base_url"),
                    "tts_base_url_invalid",
                    format!("`{value}` is not an http:// or https:// base URL"),
                ),
            );
        }
        if let Err(error) =
            store::settings_put(state.engine.db(), crate::speech::SETTING_BASE_URL, value)
        {
            return store_failure(&request_id.0, "the speech base URL", error);
        }
    }
    if let Some(raw) = fields.get("tts_keyless") {
        let on = matches!(raw.trim(), "true" | "on" | "1");
        if let Err(error) = store::settings_put(
            state.engine.db(),
            crate::speech::SETTING_KEYLESS,
            if on { "true" } else { "false" },
        ) {
            return store_failure(&request_id.0, "the keyless switch", error);
        }
    }
    if let Some(raw) = fields.get("tts_enabled") {
        let on = matches!(raw.trim(), "true" | "on" | "1");
        if let Err(error) = store::settings_put(
            state.engine.db(),
            crate::speech::SETTING_ENABLED,
            if on { "true" } else { "false" },
        ) {
            return store_failure(&request_id.0, "the speech switch", error);
        }
    }

    // The ticked boxes, in the order the form posted them, tidied by the same
    // reader the router uses so what is stored is what will be read.
    let picked: Vec<String> = pairs
        .iter()
        .filter(|(name, _)| name == "notify_devices")
        .map(|(_, value)| value.trim().to_owned())
        .filter(|value| !value.is_empty())
        .collect();
    let known: Vec<String> = store::devices_list(state.engine.db())
        .map_err(|error| db_error(&error))
        .map(|rows| {
            rows.into_iter()
                .filter(|device| device.paired && device.revoked_at.is_none())
                .map(|device| device.id)
                .collect()
        })
        .unwrap_or_default();
    if let Some(unknown) = picked.iter().find(|id| !known.contains(id)) {
        return fail_settings(
            &state,
            as_html,
            FormError::new(
                Some("notify_devices"),
                "notify_devices_unknown",
                format!(
                    "{unknown} is not a paired device; accepted: {}",
                    if known.is_empty() {
                        "no device is paired".to_owned()
                    } else {
                        known.join(", ")
                    }
                ),
            ),
        );
    }
    let devices = crate::push::notify_devices(Some(&picked.join(","))).join(",");

    if let Some(master) = master
        && let Err(error) = store::settings_put(
            state.engine.db(),
            crate::push::SETTING_NOTIFY_ON_REPLY,
            if master { "true" } else { "false" },
        )
    {
        return store_failure(&request_id.0, crate::push::SETTING_NOTIFY_ON_REPLY, error);
    }
    if let Err(error) = store::settings_put(
        state.engine.db(),
        crate::push::SETTING_NOTIFY_SCOPE,
        scope.as_str(),
    ) {
        return store_failure(&request_id.0, crate::push::SETTING_NOTIFY_SCOPE, error);
    }
    if let Err(error) = store::settings_put(
        state.engine.db(),
        crate::push::SETTING_NOTIFY_DEVICES,
        &devices,
    ) {
        return store_failure(&request_id.0, crate::push::SETTING_NOTIFY_DEVICES, error);
    }
    // Device ids are not secrets: they are printed on the Devices page and on
    // every push receipt. The scope and the count are what a later session needs
    // to answer "why did that not ring".
    // The switch is named first because it is the first question a later
    // session asks of a silent phone.
    let enabled = master.unwrap_or_else(|| {
        crate::push::notify_on_reply_enabled(
            state
                .engine
                .setting(crate::push::SETTING_NOTIFY_ON_REPLY)
                .ok()
                .flatten()
                .as_deref(),
        )
    });
    if let Err(error) = state.engine.auth().audit(
        "loopback",
        "settings.push",
        Some(&format!(
            "enabled={}; scope={}; devices={devices}",
            if enabled { "true" } else { "false" },
            scope.as_str()
        )),
    ) {
        return audit_failure(&request_id.0, "settings.push", error);
    }

    see_other(SAVED_PUSH)
}

/// `POST /dashboard/sidebar` - show or hide the conversation rail.
///
/// Server-rendered and stored, so the choice survives a reload and applies to
/// every page rather than to one tab's memory.
async fn toggle_sidebar(
    State(state): State<AppState>,
    Extension(request_id): Extension<RequestId>,
    headers: HeaderMap,
    body: Body,
) -> Response {
    if !session_valid(&state, &headers) {
        return no_dashboard_session(&headers, &request_id.0);
    }
    let fields = match read_fields(&headers, body).await {
        Ok(fields) => fields,
        Err(error) => return refusal(error),
    };
    let stored = if matches!(field(&fields, "rail"), "hidden") {
        "true"
    } else {
        "false"
    };
    if let Err(error) =
        store::settings_put(state.engine.db(), crate::admin::SETTING_RAIL_HIDDEN, stored)
    {
        return store_failure(&request_id.0, crate::admin::SETTING_RAIL_HIDDEN, error);
    }
    if let Err(error) = state
        .engine
        .auth()
        .audit("loopback", "sidebar.toggle", Some(stored))
    {
        return audit_failure(&request_id.0, "sidebar.toggle", error);
    }

    // Back where the button was. Only a local path is honoured, so a crafted
    // Referer cannot turn this into a redirect anywhere else.
    let back = headers
        .get(header::REFERER)
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.split_once("://").map(|(_scheme, rest)| rest))
        .and_then(|rest| rest.find('/').map(|at| rest[at..].to_owned()))
        .filter(|path| path.starts_with('/') && !path.starts_with("//"))
        .unwrap_or_else(|| crate::admin::ROUTE_CHAT.to_owned());
    see_other_to(back)
}

/// The local path the browser came from, or `None`.
///
/// Only a same-origin path is honoured, so a crafted `Referer` cannot turn a
/// redirect into a bounce anywhere else. The scheme and host are dropped and the/// `POST /dashboard/settings/harness/start` - open one harness's OAuth sign-in.
///
/// The dashboard's own session is the authority here, the same as every other
/// settings write: the device routes want a bearer token, and the dashboard has a
/// cookie. Both are administration, so both are allowed, and this one is the
/// dashboard's.
async fn harness_signin_start(
    State(state): State<AppState>,
    Extension(request_id): Extension<RequestId>,
    headers: HeaderMap,
    body: Body,
) -> Response {
    if !session_valid(&state, &headers) {
        return no_dashboard_session(&headers, &request_id.0);
    }
    let fields = match read_fields(&headers, body).await {
        Ok(fields) => fields,
        Err(error) => return fail_settings(&state, wants_html(&headers), error),
    };
    let harness = field(&fields, "harness").trim().to_owned();
    let Some(provider) = crate::harness_tools::login_provider(&harness) else {
        return fail_settings(
            &state,
            wants_html(&headers),
            FormError::new(
                Some("harness"),
                "harness_login_unsupported",
                format!(
                    "`{harness}` does not sign in with OAuth, so there is no browser flow to open"
                ),
            ),
        );
    };
    let env = crate::harness_tools::detect_env();
    let started = tokio::task::spawn_blocking(move || provider.start(&env))
        .await
        .unwrap_or_else(|error| Err(format!("the sign-in could not start: {error}")));
    match started {
        Ok(started) => {
            // Everything the page needs to finish the sign-in, carried back in the
            // query so the page can be a plain form with no script.
            let mut target = format!(
                "{}?harness_signin={}&harness_id={}&harness_url={}&harness_flow={}",
                crate::admin::ROUTE_SETTINGS,
                percent_encode(&started.id),
                percent_encode(&harness),
                percent_encode(&started.url),
                percent_encode(started.flow),
            );
            if let Some(code) = &started.browser_code {
                target.push_str(&format!("&harness_browser_code={}", percent_encode(code)));
            }
            if !started.prompt.is_empty() {
                target.push_str(&format!(
                    "&harness_prompt={}",
                    percent_encode(started.prompt)
                ));
            }
            axum::response::Redirect::to(&target).into_response()
        }
        Err(reason) => fail_settings(
            &state,
            wants_html(&headers),
            FormError::new(Some("harness"), "harness_login_unavailable", reason),
        ),
    }
}

/// `POST /dashboard/settings/harness/complete` - finish one harness's sign-in.
async fn harness_signin_complete(
    State(state): State<AppState>,
    Extension(request_id): Extension<RequestId>,
    headers: HeaderMap,
    body: Body,
) -> Response {
    if !session_valid(&state, &headers) {
        return no_dashboard_session(&headers, &request_id.0);
    }
    let fields = match read_fields(&headers, body).await {
        Ok(fields) => fields,
        Err(error) => return fail_settings(&state, wants_html(&headers), error),
    };
    let harness = field(&fields, "harness").trim().to_owned();
    let id = field(&fields, "id").trim().to_owned();
    let code = field(&fields, "code").trim().to_owned();
    let Some(provider) = crate::harness_tools::login_provider(&harness) else {
        return fail_settings(
            &state,
            wants_html(&headers),
            FormError::new(
                Some("harness"),
                "harness_login_unsupported",
                format!("`{harness}` has no OAuth sign-in to finish"),
            ),
        );
    };
    let finished = tokio::task::spawn_blocking(move || {
        let env = crate::harness_tools::detect_env();
        provider.complete(&env, &id, &code)
    })
    .await
    .unwrap_or_else(|error| Err(format!("the sign-in could not finish: {error}")));
    match finished {
        Ok(()) => axum::response::Redirect::to(crate::admin::ROUTE_SETTINGS).into_response(),
        Err(reason) => fail_settings(
            &state,
            wants_html(&headers),
            FormError::new(Some("harness"), "harness_login_failed", reason),
        ),
    }
}

/// `POST /dashboard/settings/harness/logout` - drop one harness's credential.
async fn harness_signin_logout(
    State(state): State<AppState>,
    Extension(request_id): Extension<RequestId>,
    headers: HeaderMap,
    body: Body,
) -> Response {
    if !session_valid(&state, &headers) {
        return no_dashboard_session(&headers, &request_id.0);
    }
    let fields = match read_fields(&headers, body).await {
        Ok(fields) => fields,
        Err(error) => return fail_settings(&state, wants_html(&headers), error),
    };
    let harness = field(&fields, "harness").trim().to_owned();
    let Some(provider) = crate::harness_tools::login_provider(&harness) else {
        return fail_settings(
            &state,
            wants_html(&headers),
            FormError::new(
                Some("harness"),
                "harness_login_unsupported",
                format!("`{harness}` has no OAuth sign-in to end"),
            ),
        );
    };
    let env = crate::harness_tools::detect_env();
    let ended = tokio::task::spawn_blocking(move || provider.logout(&env))
        .await
        .unwrap_or_else(|error| Err(format!("the sign-out could not run: {error}")));
    // `spawn_blocking` already flattened the inner Result: the join's error is the
    // only outer failure left, and a refusal from the provider is the inner one.
    match ended {
        Ok(()) => axum::response::Redirect::to(crate::admin::ROUTE_SETTINGS).into_response(),
        Err(reason) => fail_settings(
            &state,
            wants_html(&headers),
            FormError::new(Some("harness"), "harness_logout_failed", reason),
        ),
    }
}

/// path kept, which is what a form post's referer always is.
fn local_path_from(headers: &HeaderMap) -> Option<String> {
    headers
        .get(header::REFERER)
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.split_once("://").map(|(_scheme, rest)| rest))
        .and_then(|rest| rest.find('/').map(|at| rest[at..].to_owned()))
        .filter(|path| path.starts_with('/') && !path.starts_with("//"))
}

/// `POST /dashboard/settings/tools` - tool calling and its round budget.
async fn save_tools(
    State(state): State<AppState>,
    Extension(request_id): Extension<RequestId>,
    headers: HeaderMap,
    body: Body,
) -> Response {
    let as_html = wants_html(&headers);
    if !session_valid(&state, &headers) {
        return no_dashboard_session(&headers, &request_id.0);
    }
    let fields = match read_fields(&headers, body).await {
        Ok(fields) => fields,
        Err(error) => return fail_settings(&state, as_html, error),
    };

    let enabled = flag(&fields, "tools_enabled");
    let mode = match field(&fields, "tool_log").trim() {
        "off" => "off",
        "summary" => "summary",
        _ => "full",
    };
    let raw = field(&fields, "tool_rounds").trim().to_owned();
    let rounds: u32 = match raw.parse::<u32>() {
        Ok(rounds) if (1..=crate::tools::MAX_TOOL_ROUNDS_CEILING).contains(&rounds) => rounds,
        _ => {
            return fail_settings(
                &state,
                as_html,
                FormError::new(
                    Some("tool_rounds"),
                    "tool_rounds_invalid",
                    format!(
                        "tool rounds must be a whole number from 1 to {}",
                        crate::tools::MAX_TOOL_ROUNDS_CEILING
                    ),
                ),
            );
        }
    };
    let raw_ceiling = field(&fields, "goal_rounds_ceiling").trim().to_owned();
    let goal_ceiling: u32 = match raw_ceiling.parse::<u32>() {
        Ok(ceiling) if (1..=crate::tools::MAX_GOAL_ROUNDS_CEILING).contains(&ceiling) => ceiling,
        _ => {
            return fail_settings(
                &state,
                as_html,
                FormError::new(
                    Some("goal_rounds_ceiling"),
                    "goal_rounds_ceiling_invalid",
                    format!(
                        "the long-job ceiling must be a whole number from 1 to {}",
                        crate::tools::MAX_GOAL_ROUNDS_CEILING
                    ),
                ),
            );
        }
    };

    if let Err(error) = store::settings_put(
        state.engine.db(),
        crate::tools::SETTING_TOOLS_ENABLED,
        if enabled { "true" } else { "false" },
    ) {
        return store_failure(&request_id.0, crate::tools::SETTING_TOOLS_ENABLED, error);
    }
    if let Err(error) = store::settings_put(
        state.engine.db(),
        crate::tools::SETTING_TOOL_ROUNDS,
        &rounds.to_string(),
    ) {
        return store_failure(&request_id.0, crate::tools::SETTING_TOOL_ROUNDS, error);
    }
    if let Err(error) = store::settings_put(
        state.engine.db(),
        crate::tools::SETTING_GOAL_ROUNDS_CEILING,
        &goal_ceiling.to_string(),
    ) {
        return store_failure(
            &request_id.0,
            crate::tools::SETTING_GOAL_ROUNDS_CEILING,
            error,
        );
    }
    // Absent means "leave it alone", not "reject the save".
    //
    // Every field on this form is a capability the page renders, but a caller that predates
    // a field - an older client, a form posted by a test, a saved page - must not lose its
    // whole save because one control is missing. An empty value keeps the stored row.
    let raw_auto = field(&fields, "auto_rounds").trim().to_owned();
    if !raw_auto.is_empty() {
        let auto_rounds: u32 = match raw_auto.parse::<u32>() {
            Ok(rounds) if (1..=crate::queue::MAX_AUTO_ROUNDS_U32).contains(&rounds) => rounds,
            _ => {
                return fail_settings(
                    &state,
                    as_html,
                    FormError::new(
                        Some("auto_rounds"),
                        "auto_rounds_invalid",
                        format!(
                            "long-job continuations must be a whole number from 1 to {}",
                            crate::queue::MAX_AUTO_ROUNDS_U32
                        ),
                    ),
                );
            }
        };
        if let Err(error) = store::settings_put(
            state.engine.db(),
            crate::queue::SETTING_AUTO_ROUNDS,
            &auto_rounds.to_string(),
        ) {
            return store_failure(&request_id.0, crate::queue::SETTING_AUTO_ROUNDS, error);
        }
    }
    if let Err(error) = store::settings_put(state.engine.db(), chat::SETTING_SHOW_TOOL_LOG, mode) {
        return store_failure(&request_id.0, chat::SETTING_SHOW_TOOL_LOG, error);
    }
    // Dispatching lives in this form because it is a tool switch: it decides what
    // the model is offered, and the page group that owns "what a turn may call" is
    // the only place an operator would look for it.
    let agents = flag(&fields, "agents_enabled");
    if let Err(error) = store::settings_put(
        state.engine.db(),
        crate::subagents::SETTING_AGENTS_ENABLED,
        if agents { "true" } else { "false" },
    ) {
        return store_failure(
            &request_id.0,
            crate::subagents::SETTING_AGENTS_ENABLED,
            error,
        );
    }
    // The index is the third tool-list decision: it changes what the model is
    // handed, so it belongs on the form that owns exactly that.
    let index = flag(&fields, "tool_index_enabled");
    if let Err(error) = store::settings_put(
        state.engine.db(),
        crate::tools::SETTING_TOOL_INDEX_ENABLED,
        if index { "true" } else { "false" },
    ) {
        return store_failure(
            &request_id.0,
            crate::tools::SETTING_TOOL_INDEX_ENABLED,
            error,
        );
    }
    if let Err(error) = state.engine.auth().audit(
        "loopback",
        "settings.tools",
        Some(&format!(
            "enabled={enabled}; max_rounds={rounds}; goal_ceiling={goal_ceiling}; \
             run_log={mode}; agents={agents}; tool_index={index}"
        )),
    ) {
        return audit_failure(&request_id.0, "settings.tools", error);
    }

    see_other(SAVED_TOOLS)
}

/// `POST /dashboard/settings/providers` - the registry and its primary.
///
/// An empty registry is only allowed while no model is configured: once a turn
/// can run, it needs somewhere to run, and a save that quietly removed the last
/// endpoint would be a save that stopped the product answering.
async fn save_providers(
    State(state): State<AppState>,
    Extension(request_id): Extension<RequestId>,
    headers: HeaderMap,
    body: Body,
) -> Response {
    let as_html = wants_html(&headers);
    if !session_valid(&state, &headers) {
        return no_dashboard_session(&headers, &request_id.0);
    }
    let fields = match read_fields(&headers, body).await {
        Ok(fields) => fields,
        Err(error) => return fail_settings(&state, as_html, error),
    };
    let providers = match crate::providers::parse(field(&fields, "providers_registry")) {
        Ok(providers) => providers,
        Err(error) => {
            return fail_settings(
                &state,
                as_html,
                FormError::new(
                    Some("providers_registry"),
                    "providers_invalid",
                    error.message,
                ),
            );
        }
    };
    let model_configured = state
        .engine
        .setting(crate::onboarding::SETTING_MODEL)
        .ok()
        .flatten()
        .is_some_and(|model| !model.trim().is_empty());
    if providers.is_empty() && model_configured {
        return fail_settings(
            &state,
            as_html,
            FormError::new(
                Some("providers_registry"),
                "providers_empty",
                "a model is configured, so at least one provider is needed for a turn to answer",
            ),
        );
    }

    let requested_primary = field(&fields, "providers_primary").trim().to_owned();
    let primary = if providers.iter().any(|p| p.id == requested_primary) {
        requested_primary
    } else {
        providers
            .first()
            .map_or_else(|| crate::providers::DEFAULT_ID.to_owned(), |p| p.id.clone())
    };

    if let Err(error) = store::settings_put(
        state.engine.db(),
        crate::providers::SETTING_REGISTRY,
        &crate::providers::to_json(&providers),
    ) {
        return store_failure(&request_id.0, crate::providers::SETTING_REGISTRY, error);
    }
    if let Err(error) = store::settings_put(
        state.engine.db(),
        crate::providers::SETTING_PRIMARY,
        &primary,
    ) {
        return store_failure(&request_id.0, crate::providers::SETTING_PRIMARY, error);
    }
    if let Err(error) = state.engine.auth().audit(
        "loopback",
        "settings.providers",
        Some(&format!("providers={}; primary={primary}", providers.len())),
    ) {
        return audit_failure(&request_id.0, "settings.providers", error);
    }

    // Ask every provider what it serves, right here. An entry that was just
    // added has an endpoint and no catalogue, and a catalogue is the only thing
    // that puts its models in a picker: without this the save stores the row and
    // the operator sees the same short list the next page loads, which reads as
    // the save having failed. It is bounded work - one `/models` call per entry,
    // with its own timeout - and a provider that will not answer leaves the
    // others' catalogues exactly as they were.
    let (probed, failed) = probe_registry(&state.engine, &providers).await;
    let _ = state.engine.auth().audit(
        "loopback",
        "settings.providers.probe",
        Some(&format!(
            "after_save=1; probed={probed}; failed={}",
            failed.len()
        )),
    );

    see_other(SAVED_PROVIDERS)
}

/// The provider a `POST /dashboard/settings/providers/{add,edit}` body describes.
///
/// One reader for both routes, because an add and an edit describe the same
/// entry: validating one and not the other would store an entry the registry
/// refuses, or refuse one it would have taken.
fn provider_from_fields(fields: &BTreeMap<String, String>) -> crate::providers::Provider {
    let dialect = field(fields, "provider_dialect").trim();
    let project = field(fields, "provider_project").trim();
    let session_header = field(fields, "provider_session_header").trim();
    crate::providers::Provider {
        id: field(fields, "provider_id").trim().to_owned(),
        name: field(fields, "provider_name").trim().to_owned(),
        base_url: field(fields, "provider_base_url").trim().to_owned(),
        key_ref: field(fields, "provider_key_ref").trim().to_owned(),
        dialect: (!dialect.is_empty()).then(|| dialect.to_owned()),
        // An unticked checkbox posts nothing at all, so absent means off. There
        // is no third state here, and inventing one would let a page that forgot
        // the field silently switch a flag off.
        reasoning_split: Some(flag(fields, "provider_reasoning_split")),
        direct: Some(flag(fields, "provider_direct")),
        project: (!project.is_empty()).then(|| project.to_owned()),
        session_header: (!session_header.is_empty()).then(|| session_header.to_owned()),
    }
}

/// Write a whole registry and its primary, reporting the row that failed.
///
/// The registry is one row, so a failure here is a database failure rather than a
/// half-applied registry: either the document is stored or it is not.
///
/// The failure is boxed because a `Response` is a large value and this returns one
/// by value: a `Result` that carries a large error is a cost on every call, and
/// the three call sites here are the only ones that pay it.
fn store_registry(
    state: &AppState,
    request_id: &str,
    registry: &[crate::providers::Provider],
    primary: &str,
) -> Result<(), Box<Response>> {
    if let Err(error) = store::settings_put(
        state.engine.db(),
        crate::providers::SETTING_REGISTRY,
        &crate::providers::to_json(registry),
    ) {
        return Err(Box::new(store_failure(
            request_id,
            crate::providers::SETTING_REGISTRY,
            error,
        )));
    }
    // The primary row is only written when it actually changes. An add, an edit
    // and a delete all leave it alone, and a write that failed *after* the
    // registry landed would leave the two rows disagreeing about which entry a
    // turn goes to. Writing it only when it differs keeps the write to the one
    // row that changed.
    let stored = state
        .engine
        .setting(crate::providers::SETTING_PRIMARY)
        .ok()
        .flatten();
    if stored.as_deref() != Some(primary)
        && let Err(error) = store::settings_put(
            state.engine.db(),
            crate::providers::SETTING_PRIMARY,
            primary,
        )
    {
        return Err(Box::new(store_failure(
            request_id,
            crate::providers::SETTING_PRIMARY,
            error,
        )));
    }
    Ok(())
}

/// The entry a turn would actually go to, as the registry resolves it.
///
/// The stored `providers.primary` row is a *name*, and a name that is not in
/// the registry falls back to the first entry. Protecting the row's spelling
/// rather than the resolved entry would let a delete remove the endpoint every
/// turn is sent to, which is the one thing this route refuses to do.
fn effective_primary(registry: &[crate::providers::Provider], stored: &str) -> String {
    crate::providers::resolve(registry, stored)
        .map(|provider| provider.id.clone())
        .unwrap_or_else(|| stored.to_owned())
}

/// The registry as stored, or the reason it could not be read.
///
/// An unreadable registry is refused rather than treated as empty: an add that
/// started from an empty list would overwrite every existing endpoint with the one
/// that was being typed.
fn stored_registry(state: &AppState) -> Result<Vec<crate::providers::Provider>, FormError> {
    chat::provider_registry(&state.engine).map_err(|error| form_error(&error))
}

/// The stored primary, or the documented default when the row is absent.
fn stored_primary(state: &AppState) -> Result<String, FormError> {
    state
        .engine
        .setting(crate::providers::SETTING_PRIMARY)
        .map_err(|error| form_error(&error))
        .map(|stored| stored.unwrap_or_else(|| crate::providers::DEFAULT_ID.to_owned()))
}

/// The id a body names, trimmed.
fn named_provider(fields: &BTreeMap<String, String>) -> &str {
    field(fields, "provider_id")
}

/// `POST /dashboard/settings/providers/add` - add one provider to the registry.
///
/// The registry is validated as a whole before anything is written, so a duplicate
/// id or a seventeenth entry is refused with the registry exactly as it was. The
/// new endpoint is then probed, for the same reason the JSON save probes: an entry
/// with no catalogue offers no model in any picker, which reads as a save that did
/// not take.
async fn add_provider(
    State(state): State<AppState>,
    Extension(request_id): Extension<RequestId>,
    headers: HeaderMap,
    body: Body,
) -> Response {
    let as_html = wants_html(&headers);
    if !session_valid(&state, &headers) {
        return no_dashboard_session(&headers, &request_id.0);
    }
    let fields = match read_fields(&headers, body).await {
        Ok(fields) => fields,
        Err(error) => return fail_settings(&state, as_html, error),
    };
    let mut candidate = provider_from_fields(&fields);
    // A key pasted into the form is sealed into `eris.env` here, before the entry
    // is validated: the registry still holds only a reference, so `check_entry`
    // sees `env:NAME` whether the operator wrote one or pasted the key itself.
    if let Err(problem) =
        crate::providers::adopt_submitted_key(&mut candidate, &state.engine.paths().env_file)
    {
        return fail_settings(
            &state,
            as_html,
            FormError::new(Some(problem.field), "providers_invalid", problem.message),
        );
    }
    if let Err(problem) = crate::providers::check_entry(&candidate) {
        return fail_settings(
            &state,
            as_html,
            FormError::new(Some(problem.field), "providers_invalid", problem.message),
        );
    }
    let mut registry = match stored_registry(&state) {
        Ok(registry) => registry,
        Err(error) => return fail_settings(&state, as_html, error),
    };
    if registry.iter().any(|entry| entry.id == candidate.id) {
        return fail_settings(
            &state,
            as_html,
            FormError::new(
                Some("provider_id"),
                "providers_duplicate",
                format!(
                    "the registry already has a provider with the id `{}`; pick another id, or edit the existing one",
                    candidate.id
                ),
            ),
        );
    }
    let id = candidate.id.clone();
    registry.push(candidate);
    if let Err(error) = crate::providers::validate(&registry) {
        return fail_settings(
            &state,
            as_html,
            FormError::new(Some("provider_id"), "providers_invalid", error.message),
        );
    }
    let primary = match stored_primary(&state) {
        Ok(primary) => primary,
        Err(error) => return fail_settings(&state, as_html, error),
    };
    if let Err(response) = store_registry(&state, &request_id.0, &registry, &primary) {
        return *response;
    }
    if let Err(error) = state.engine.auth().audit(
        "loopback",
        "settings.providers.add",
        Some(&format!("id={id}")),
    ) {
        return audit_failure(&request_id.0, "settings.providers.add", error);
    }
    probe_one(&state, &registry, &id).await;
    see_other(SAVED_PROVIDERS)
}

/// `POST /dashboard/settings/providers/edit` - change one provider in place.
///
/// The id identifies the entry and is not editable: every auxiliary role and every
/// stored model choice points at it by name, and a rename would orphan all of
/// them. A body that names no existing id is refused by field rather than quietly
/// adding a new entry, because that is what a typo in an id looks like.
async fn edit_provider(
    State(state): State<AppState>,
    Extension(request_id): Extension<RequestId>,
    headers: HeaderMap,
    body: Body,
) -> Response {
    let as_html = wants_html(&headers);
    if !session_valid(&state, &headers) {
        return no_dashboard_session(&headers, &request_id.0);
    }
    let fields = match read_fields(&headers, body).await {
        Ok(fields) => fields,
        Err(error) => return fail_settings(&state, as_html, error),
    };
    let mut candidate = provider_from_fields(&fields);
    // A key pasted into the form is sealed into `eris.env` here, before the entry
    // is validated: the registry still holds only a reference, so `check_entry`
    // sees `env:NAME` whether the operator wrote one or pasted the key itself.
    if let Err(problem) =
        crate::providers::adopt_submitted_key(&mut candidate, &state.engine.paths().env_file)
    {
        return fail_settings(
            &state,
            as_html,
            FormError::new(Some(problem.field), "providers_invalid", problem.message),
        );
    }
    if let Err(problem) = crate::providers::check_entry(&candidate) {
        return fail_settings(
            &state,
            as_html,
            FormError::new(Some(problem.field), "providers_invalid", problem.message),
        );
    }
    let id = candidate.id.clone();
    let mut registry = match stored_registry(&state) {
        Ok(registry) => registry,
        Err(error) => return fail_settings(&state, as_html, error),
    };
    let Some(existing) = registry.iter_mut().find(|entry| entry.id == id) else {
        return fail_settings(
            &state,
            as_html,
            FormError::new(
                Some("provider_id"),
                "providers_unknown",
                format!(
                    "there is no provider with the id `{id}`; to add one under that id, use the add form"
                ),
            ),
        );
    };
    *existing = candidate;
    if let Err(error) = crate::providers::validate(&registry) {
        return fail_settings(
            &state,
            as_html,
            FormError::new(Some("provider_id"), "providers_invalid", error.message),
        );
    }
    let primary = match stored_primary(&state) {
        Ok(primary) => primary,
        Err(error) => return fail_settings(&state, as_html, error),
    };
    if let Err(response) = store_registry(&state, &request_id.0, &registry, &primary) {
        return *response;
    }
    if let Err(error) = state.engine.auth().audit(
        "loopback",
        "settings.providers.edit",
        Some(&format!("id={id}")),
    ) {
        return audit_failure(&request_id.0, "settings.providers.edit", error);
    }
    probe_one(&state, &registry, &id).await;
    see_other(SAVED_PROVIDERS)
}

/// `POST /dashboard/settings/providers/delete` - remove one provider.
///
/// **The primary cannot be deleted.** Moving the primary is a decision about which
/// endpoint every turn is sent to, and a delete button does not get to make that
/// decision silently. The refusal names the provider and says what to do instead.
async fn delete_provider(
    State(state): State<AppState>,
    Extension(request_id): Extension<RequestId>,
    headers: HeaderMap,
    body: Body,
) -> Response {
    let as_html = wants_html(&headers);
    if !session_valid(&state, &headers) {
        return no_dashboard_session(&headers, &request_id.0);
    }
    let fields = match read_fields(&headers, body).await {
        Ok(fields) => fields,
        Err(error) => return fail_settings(&state, as_html, error),
    };
    let id = named_provider(&fields).trim().to_owned();
    if id.is_empty() {
        return fail_settings(
            &state,
            as_html,
            FormError::new(
                Some("provider_id"),
                "providers_unknown",
                "a delete has to name the provider it removes",
            ),
        );
    }
    let registry = match stored_registry(&state) {
        Ok(registry) => registry,
        Err(error) => return fail_settings(&state, as_html, error),
    };
    if !registry.iter().any(|entry| entry.id == id) {
        return fail_settings(
            &state,
            as_html,
            FormError::new(
                Some("provider_id"),
                "providers_unknown",
                format!("there is no provider with the id `{id}`"),
            ),
        );
    }
    let primary = match stored_primary(&state) {
        Ok(primary) => primary,
        Err(error) => return fail_settings(&state, as_html, error),
    };
    let primary = effective_primary(&registry, &primary);
    if id == primary {
        return fail_settings(
            &state,
            as_html,
            FormError::new(
                Some("provider_id"),
                "providers_primary_locked",
                format!(
                    "`{id}` is the primary provider; move the primary to another entry first, then delete this one"
                ),
            ),
        );
    }
    let kept: Vec<crate::providers::Provider> = registry
        .into_iter()
        .filter(|entry| entry.id != id)
        .collect();
    if let Err(error) = crate::providers::validate(&kept) {
        return fail_settings(
            &state,
            as_html,
            FormError::new(Some("provider_id"), "providers_invalid", error.message),
        );
    }
    if let Err(response) = store_registry(&state, &request_id.0, &kept, &primary) {
        return *response;
    }
    if let Err(error) = state.engine.auth().audit(
        "loopback",
        "settings.providers.delete",
        Some(&format!("id={id}")),
    ) {
        return audit_failure(&request_id.0, "settings.providers.delete", error);
    }
    // The removed entry's keyed rows go with it, so a later provider that reuses
    // the id cannot inherit a catalogue nobody probed for it.
    let _ = state
        .engine
        .set_provider_catalog(&id, &[], &std::collections::BTreeMap::new());
    see_other(SAVED_PROVIDERS)
}

/// Probe one entry of a registry that was just written.
///
/// Bounded work: one `/models` call with its own timeout. An endpoint that will not
/// answer leaves every other catalogue alone and the save still lands, because the
/// endpoint is configured whether or not it is reachable right now.
async fn probe_one(state: &AppState, registry: &[crate::providers::Provider], id: &str) {
    let Some(provider) = registry.iter().find(|entry| entry.id == id) else {
        return;
    };
    let (probed, failed) = probe_registry(&state.engine, std::slice::from_ref(provider)).await;
    let _ = state.engine.auth().audit(
        "loopback",
        "settings.providers.probe",
        Some(&format!(
            "after_change=1; id={id}; probed={probed}; failed={}",
            failed.len()
        )),
    );
}

/// `POST /dashboard/settings/providers/probe` - probe every configured provider
/// now, and write each one's catalogue under its own id.
///
/// The registry save above only stores the endpoints; this is what turns a new
/// provider from a name into a source of model options. Each entry is called in
/// order, and one entry that fails does not stop the rest: a provider that will
/// not answer leaves its neighbours' catalogues alone, and the page states which
/// one failed.
/// Call every provider in the registry and publish each one's catalogue.
///
/// Shared by the explicit button and by the registry save, because a provider
/// that was just added has an endpoint and no catalogue: nothing has asked it
/// what it serves, so every picker offers nothing from it and the save looks
/// like it did not take. One entry that will not answer does not stop the rest.
/// `POST /dashboard/settings/providers/probe` - probe every configured provider
/// now, and write each one's catalogue under its own id.
///
/// The registry save above only stores the endpoints; this is what turns a new
/// provider from a name into a source of model options. Each entry is called in
/// order, and one entry that fails does not stop the rest: a provider that will
/// not answer leaves its neighbours' catalogues alone, and the page states which
/// one failed.
/// Call every provider in the registry and publish each one's catalogue.
///
/// Shared by the explicit button and by the registry save, because a provider
/// that was just added has an endpoint and no catalogue: nothing has asked it
/// what it serves, so every picker offers nothing from it and the save looks
/// like it did not take. One entry that will not answer does not stop the rest.
pub async fn probe_registry(
    engine: &crate::onboarding::SetupEngine,
    registry: &[crate::providers::Provider],
) -> (usize, Vec<String>) {
    let mut probed = 0usize;
    let mut failed: Vec<String> = Vec::new();
    for provider in registry {
        let reference = match core_domain::SecretRef::try_from(provider.key_ref.as_str()) {
            Ok(reference) => reference,
            Err(source) => {
                failed.push(format!("{}: {source}", provider.id));
                continue;
            }
        };
        let key = match crate::oauth::credential::resolve_key_now(&reference) {
            Ok(key) => key,
            Err(error) => {
                failed.push(format!("{}: {error}", provider.id));
                continue;
            }
        };
        let profile = match core_domain::ProviderProfile::new(
            format!("registry-probe:{}", provider.id),
            provider.base_url.clone(),
            reference.clone(),
        )
        .map(|profile| {
            profile
                .with_dialect(crate::providers::dialect_of(provider))
                .with_reasoning_split(crate::providers::reasoning_split_of(provider))
                .with_direct(crate::providers::direct_of(provider))
                .with_project(crate::providers::project_of(provider))
                .with_session_header(crate::providers::session_header_of(provider))
        }) {
            Ok(profile) => profile,
            Err(error) => {
                failed.push(format!("{}: {error}", provider.id));
                continue;
            }
        };
        match core_runtime::provider::list_models(&profile, &key).await {
            Ok(catalog) => {
                if let Err(error) = engine.set_provider_catalog(
                    &provider.id,
                    &catalog.models,
                    &catalog.context_lengths,
                ) {
                    failed.push(format!("{}: {error}", provider.id));
                    continue;
                }
                let _ = engine.set_provider_probe_detail(
                    &provider.id,
                    &catalog.dialects,
                    &catalog.unreachable,
                );
                probed += 1;
            }
            Err(error) => {
                failed.push(format!("{}: {error}", provider.id));
            }
        }
    }
    (probed, failed)
}

/// `POST /dashboard/settings/providers/probe` - probe every configured provider
/// now, and write each one's catalogue under its own id.
async fn probe_providers(
    State(state): State<AppState>,
    Extension(request_id): Extension<RequestId>,
    headers: HeaderMap,
    body: Body,
) -> Response {
    let as_html = wants_html(&headers);
    if !session_valid(&state, &headers) {
        return no_dashboard_session(&headers, &request_id.0);
    }
    let _ = read_fields(&headers, body).await;

    let registry = match chat::provider_registry(&state.engine) {
        Ok(registry) => registry,
        Err(error) => return fail_settings(&state, as_html, form_error(&error)),
    };
    if registry.is_empty() {
        return fail_settings(
            &state,
            as_html,
            FormError::new(
                Some("providers_registry"),
                "providers_empty",
                "no provider is configured, so there is nothing to probe",
            ),
        );
    }

    let (probed, failed) = probe_registry(&state.engine, &registry).await;

    if let Err(error) = state.engine.auth().audit(
        "loopback",
        "settings.providers.probe",
        Some(&format!("probed={probed}; failed={}", failed.len())),
    ) {
        return audit_failure(&request_id.0, "settings.providers.probe", error);
    }

    if failed.is_empty() {
        if as_html {
            render_settings_ok(
                &state,
                SettingsGroup::Provider,
                format!("probed {probed} provider(s)"),
            )
        } else {
            ok_json(serde_json::json!({ "ok": true, "probed": probed }))
        }
    } else {
        fail_settings(
            &state,
            as_html,
            FormError::new(
                Some("providers_registry"),
                "providers_probe_failed",
                format!("probed {probed}, failed: {}", failed.join("; ")),
            ),
        )
    }
}

/// `POST /dashboard/settings/restart` - restart this daemon, from settings.
///
/// The device gateway already owns the self-restart; this is the same unit and
/// the same delayed spawn, surfaced on the admin side so the operator does not
/// have to reach for a shell when a config or environment change needs a fresh
/// process.
async fn restart_daemon(
    State(state): State<AppState>,
    Extension(request_id): Extension<RequestId>,
    headers: HeaderMap,
    body: Body,
) -> Response {
    let as_html = wants_html(&headers);
    if !session_valid(&state, &headers) {
        return no_dashboard_session(&headers, &request_id.0);
    }
    let _ = read_fields(&headers, body).await;

    if !state.engine.is_ready().unwrap_or(false) {
        return fail_settings(
            &state,
            as_html,
            FormError::new(
                None,
                "not_ready",
                "the daemon is not ready: it will not restart itself before setup completes",
            ),
        );
    }

    if let Err(error) = state.engine.auth().audit(
        "loopback",
        "settings.restart",
        Some("restart scheduled from settings"),
    ) {
        return audit_failure(&request_id.0, "settings.restart", error);
    }

    tokio::spawn(async move {
        tokio::time::sleep(crate::device::gateway::restart_delay()).await;
        match std::process::Command::new("systemctl")
            .args(["--user", "restart", crate::device::gateway::ERIS_UNIT])
            .status()
        {
            Ok(status) => tracing::info!(%status, "settings restart command issued"),
            Err(error) => tracing::error!(%error, "settings restart command could not run"),
        }
    });

    if as_html {
        // A restart lands before the browser's redirect, so answer with a page
        // that says so rather than a 303 the new process might never serve.
        let body = crate::web::templates::restart_page();
        page(body)
    } else {
        ok_json(serde_json::json!({ "ok": true, "restarting": true }))
    }
}

/// Where "Check now" returns to. The tab is named because the notice lands on the
/// System card and the operator should not have to find it.
const SAVED_UPDATE_CHECKED: &str = "/dashboard/settings?saved=update_checked";
/// Where "Install staged update" returns to.
const SAVED_UPDATE: &str = "/dashboard/settings?saved=update";
/// Where the JSON "Install" route returns to for a browser.
const SAVED_UPDATE_QUEUED: &str = "/dashboard/settings?saved=update_queued";

/// The System tab's Update card, composed from what is stored on disk.
///
/// No network here on purpose. The page reads the cached manifest and the helper's
/// state file; a fresh read of the release server is the "Check now" button's job,
/// and a settings page that phoned GitHub on every render would be a settings page
/// that stalls on a host with no route out.
fn build_update_card(state: &AppState) -> UpdateCard {
    let engine = &state.engine;
    let cached = crate::release::cached_release(engine.db());
    let checked_at = crate::release::cached_checked_at(engine.db());
    // The newest published release, whether or not it is newer than this build:
    // the card says "this is what you run" when the two are the same, which reads
    // better than an empty row on a host that is already current.
    let latest = cached.as_ref();
    let update_available = latest.is_some_and(|release| {
        crate::release::is_newer(
            &release.version,
            release.build,
            VERSION,
            crate::admin::BUILD,
        )
    });
    let (progress_state, progress_output, progress_error) =
        crate::device::gateway::progress_snapshot(engine);
    let blocker = crate::device::gateway::host_blocker(engine, latest);
    let staged = crate::device::gateway::staged_names();
    UpdateCard {
        current: crate::admin::version_line(),
        latest_tag: latest.map(|release| release.tag.clone()),
        latest_version: latest
            .map(|release| release.version.clone())
            .unwrap_or_default(),
        latest_build: latest.map_or(0, |release| release.build),
        latest_published: latest
            .map(|release| release.published_at.clone())
            .unwrap_or_default(),
        latest_notes: latest
            .map(|release| release.notes.clone())
            .unwrap_or_default(),
        update_available,
        // Running a build that was never published is the normal state on a host that
        // deploys from source. Say so instead of claiming the old release is current.
        //
        // `is_newer` asked the other way round answers "is what I run newer than what is
        // published", which is the question the card was failing to ask.
        ahead: latest.is_some_and(|release| {
            crate::release::is_newer(
                crate::admin::VERSION,
                crate::admin::BUILD,
                &release.version,
                release.build,
            )
        }),
        // A card rendered from the stored manifest is a cache read, never a live
        // confirmation, so `checked` is false until the button says otherwise.
        checked: false,
        source: if cached.is_some() {
            "cache".to_owned()
        } else {
            "none".to_owned()
        },
        checked_at,
        can_install: update_available && blocker.is_none(),
        blocker,
        note: None,
        progress_state,
        progress_output,
        progress_error,
        staged,
    }
}

/// `POST /dashboard/settings/update/check` - ask the release server now.
///
/// One network read, cached for six hours, and a redirect back to the card that
/// shows the answer. A browser that posts this twice in a minute makes one request
/// to GitHub, not two.
async fn update_check(
    State(state): State<AppState>,
    Extension(request_id): Extension<RequestId>,
    headers: HeaderMap,
) -> Response {
    let as_html = wants_html(&headers);
    if !session_valid(&state, &headers) {
        return no_dashboard_session(&headers, &request_id.0);
    }
    let Ok(client) = crate::release::client() else {
        return fail_update(
            &state,
            as_html,
            FormError::new(
                None,
                "update_unavailable",
                "this build has no HTTP client, so the release server cannot be read",
            ),
        );
    };
    let answer = crate::release::check(state.engine.db(), &client).await;
    if let Err(error) = state.engine.auth().audit(
        "loopback",
        "settings.update_check",
        Some(&format!(
            "source={} checked={} latest={}",
            answer.source.as_str(),
            answer.checked,
            answer
                .release
                .as_ref()
                .map_or("none", |release| release.tag.as_str())
        )),
    ) {
        return audit_failure(&request_id.0, "settings.update_check", error);
    }
    if as_html {
        see_other(SAVED_UPDATE_CHECKED)
    } else {
        ok_json(serde_json::json!({
            "ok": true,
            "checked": answer.checked,
            "source": answer.source.as_str(),
            "checked_at": answer.checked_at,
            "update_available": answer.release.as_ref().is_some_and(|release| {
                crate::release::is_newer(&release.version, release.build, VERSION, crate::admin::BUILD)
            }),
            "latest": answer.release.map(|release| serde_json::json!({
                "tag": release.tag,
                "version": release.version,
                "build": release.build,
                "published_at": release.published_at,
                "download_url": release.asset_url,
                "has_checksum": release.has_checksum,
            })),
            "note": answer.note,
        }))
    }
}

/// `POST /dashboard/settings/update/apply` - start the install.
///
/// The same refusal matrix as the device route, in the daemon's own words, with the
/// stable codes the card renders: `not_ready`, `update_unavailable`,
/// `update_running`. The request is a file plus a unit start, never a shell line.
async fn update_apply(
    State(state): State<AppState>,
    Extension(request_id): Extension<RequestId>,
    headers: HeaderMap,
    body: Body,
) -> Response {
    let as_html = wants_html(&headers);
    if !session_valid(&state, &headers) {
        return no_dashboard_session(&headers, &request_id.0);
    }
    let _ = read_fields(&headers, body).await;

    if !state.engine.is_ready().unwrap_or(false) {
        return fail_update(
            &state,
            as_html,
            FormError::new(
                None,
                "not_ready",
                "the daemon is not ready: finish setup before asking for an update",
            ),
        );
    }

    let Ok(client) = crate::release::client() else {
        return fail_update(
            &state,
            as_html,
            FormError::new(
                None,
                "update_unavailable",
                "this build has no HTTP client, so the release server cannot be read",
            ),
        );
    };
    let answer = crate::release::check(state.engine.db(), &client).await;
    let newest_known = answer
        .release
        .as_ref()
        .map_or_else(|| "unknown".to_owned(), |release| release.tag.clone());
    let Some(latest) = answer.release.filter(|release| {
        crate::release::is_newer(
            &release.version,
            release.build,
            VERSION,
            crate::admin::BUILD,
        )
    }) else {
        return fail_update(
            &state,
            as_html,
            FormError::new(
                None,
                "update_unavailable",
                format!(
                    "there is no newer release: this daemon is {}, and the newest known is {newest_known}",
                    crate::admin::version_line()
                ),
            ),
        );
    };
    if let Some(blocker) = crate::device::gateway::host_blocker(&state.engine, Some(&latest)) {
        let code = if blocker.contains("already running") {
            "update_running"
        } else {
            "update_unavailable"
        };
        return fail_update(&state, as_html, FormError::new(None, code, &blocker));
    }

    let directory = state.engine.paths().state_dir.join("update");
    if let Err(error) = std::fs::create_dir_all(&directory) {
        return fail_update(
            &state,
            as_html,
            FormError::new(
                None,
                "update_unavailable",
                format!("the update directory could not be created: {error}"),
            ),
        );
    }
    let request = serde_json::json!({
        "tag": latest.tag,
        "version": latest.version,
        "build": latest.build,
        "asset_url": latest.asset_url,
        "checksum_url": latest.checksum_url,
        "requested_at": crate::auth::format_timestamp(crate::auth::now()),
        "requested_by": "loopback",
    });
    let path = directory.join("request.json");
    let temporary = directory.join("request.json.tmp");
    let written = std::fs::write(&temporary, serde_json::to_vec(&request).unwrap_or_default())
        .and_then(|()| std::fs::rename(&temporary, &path));
    if let Err(error) = written {
        return fail_update(
            &state,
            as_html,
            FormError::new(
                None,
                "update_unavailable",
                format!("the update request could not be written: {error}"),
            ),
        );
    }

    if let Err(error) = state.engine.auth().audit(
        "loopback",
        "settings.update_apply",
        Some(&format!("{} requested from settings", latest.tag)),
    ) {
        return audit_failure(&request_id.0, "settings.update_apply", error);
    }

    match std::process::Command::new("systemctl")
        .args([
            "--user",
            "start",
            "--no-block",
            &format!("{}.service", crate::device::gateway::UPDATE_UNIT),
        ])
        .output()
    {
        Ok(output) if output.status.success() => {}
        Ok(output) => {
            let _ = std::fs::remove_file(&path);
            return fail_update(
                &state,
                as_html,
                FormError::new(
                    None,
                    "update_unavailable",
                    format!(
                        "the update unit could not be started: {}",
                        String::from_utf8_lossy(&output.stderr).trim()
                    ),
                ),
            );
        }
        Err(error) => {
            let _ = std::fs::remove_file(&path);
            return fail_update(
                &state,
                as_html,
                FormError::new(
                    None,
                    "update_unavailable",
                    format!("systemctl could not be run: {error}"),
                ),
            );
        }
    }

    if as_html {
        see_other(SAVED_UPDATE_QUEUED)
    } else {
        ok_json(serde_json::json!({
            "ok": true,
            "state": "queued",
            "target": "eris",
            "to": latest.tag,
        }))
    }
}

/// `POST /dashboard/settings/update` - the Software card's one write.
///
/// The same apply path the device route runs, so a browser and a phone can never
/// disagree about what pressing the button does. A refusal renders the card that
/// produced it with the daemon's own sentence; a success redirects, because a page
/// that reposts on refresh is a page that queues an install every time the operator
/// presses reload.
async fn update_install(
    State(state): State<AppState>,
    Extension(request_id): Extension<RequestId>,
    headers: HeaderMap,
    body: Body,
) -> Response {
    let as_html = wants_html(&headers);
    if !session_valid(&state, &headers) {
        return no_dashboard_session(&headers, &request_id.0);
    }
    let _ = read_fields(&headers, body).await;

    // The same readiness guard the restart card carries: a daemon that has not
    // finished setup has no unit to install over.
    if !state.engine.is_ready().unwrap_or(false) {
        return fail_update(
            &state,
            as_html,
            FormError::new(
                None,
                "not_ready",
                "the daemon is not ready: finish setup before asking for an update",
            ),
        );
    }

    let start = match crate::device::gateway::start_install(&state.engine, "loopback") {
        Ok(start) => start,
        Err(reason) => {
            return fail_update(
                &state,
                as_html,
                FormError::new(None, "update_unavailable", &reason),
            );
        }
    };

    if let Err(error) = state.engine.auth().audit(
        "loopback",
        "settings.update",
        Some(&format!(
            "{} from {} to {}",
            if start.already_running {
                "already running"
            } else {
                "install requested"
            },
            start.from,
            start.to
        )),
    ) {
        return audit_failure(&request_id.0, "settings.update", error);
    }

    if as_html {
        see_other(SAVED_UPDATE)
    } else {
        ok_json(serde_json::json!({
            "ok": true,
            "state": start.state,
            "already_running": start.already_running,
            "unit": start.unit,
            "from": start.from,
            "to": start.to,
        }))
    }
}

/// `GET /dashboard/settings/update/progress` - the helper's state as JSON.
///
/// The same document the phone polls, so one reader serves both surfaces. A browser
/// that lands here gets the JSON rather than a page: it is the endpoint a script
/// calls, and the card reads the file directly on load.
async fn update_progress(
    State(state): State<AppState>,
    Extension(request_id): Extension<RequestId>,
    headers: HeaderMap,
) -> Response {
    if !session_valid(&state, &headers) {
        return no_dashboard_session(&headers, &request_id.0);
    }
    let (progress_state, progress_output, progress_error) =
        crate::device::gateway::progress_snapshot(&state.engine);
    ok_json(serde_json::json!({
        "ok": true,
        "data": {
            "state": progress_state,
            "output": progress_output,
            "error": progress_error,
        },
    }))
}

/// `POST /dashboard/settings/aux` - one model per auxiliary role.
///
/// A pinned model is checked against the probe when the probe has anything to
/// say: storing an id the gateway does not serve would be a setting that looks
/// configured and fails at the first use.
async fn save_aux(
    State(state): State<AppState>,
    Extension(request_id): Extension<RequestId>,
    headers: HeaderMap,
    body: Body,
) -> Response {
    let as_html = wants_html(&headers);
    if !session_valid(&state, &headers) {
        return no_dashboard_session(&headers, &request_id.0);
    }
    let fields = match read_fields(&headers, body).await {
        Ok(fields) => fields,
        Err(error) => return fail_settings(&state, as_html, error),
    };
    let providers = chat::provider_registry(&state.engine).unwrap_or_default();
    let stored_primary = state
        .engine
        .setting(crate::providers::SETTING_PRIMARY)
        .ok()
        .flatten()
        .unwrap_or_default();
    let primary_id = crate::providers::resolve(&providers, &stored_primary)
        .map(|provider| provider.id.clone())
        .unwrap_or_else(|| crate::providers::DEFAULT_ID.to_owned());

    let mut stored_any = 0usize;
    for role in crate::aux::ROLES {
        let field_name = format!("aux_{}", role.key);
        let submitted = crate::aux::store_value(field(&fields, &field_name));
        // A pinned model carries its own provider in front of it, so the pin and
        // the endpoint cannot disagree. The provider select stays as the fallback
        // for a model typed from the composer that names no provider.
        let choice = chat::split_model_value(&submitted, &providers, &primary_id);
        let named_provider = submitted != crate::aux::INHERIT
            && providers
                .iter()
                .any(|candidate| submitted.starts_with(&format!("{}/", candidate.id)));
        let value = choice.model.clone();
        let provider_field = format!("aux_provider_{}", role.key);
        let provider = if named_provider {
            choice.provider_id.clone()
        } else {
            crate::aux::store_value(field(&fields, &provider_field))
        };
        // The catalogue that decides whether this pin would answer belongs to
        // the provider the role runs on, not to the primary: a model published
        // by the second provider is a valid pin on the second provider alone.
        let role_provider = crate::aux::provider_for(Some(&provider), &providers, &primary_id)
            .map(|candidate| candidate.id.clone())
            .unwrap_or_else(|| primary_id.clone());
        let known = state
            .engine
            .provider_catalog(&role_provider)
            .unwrap_or_default();
        // Only chat roles are checked against the chat-model probe. A role that
        // posts to an image endpoint would be refused for appearing in the wrong
        // catalogue, which is a check of the wrong thing.
        if role.probe_validated
            && value != crate::aux::INHERIT
            && !known.is_empty()
            && !known.iter().any(|m| m == &value)
        {
            return fail_settings(
                &state,
                as_html,
                FormError::new(
                    Some(&field_name),
                    "aux_model_unknown",
                    format!(
                        "`{value}` is not a model the last probe returned, so it would never answer"
                    ),
                ),
            );
        }
        if provider != crate::aux::INHERIT
            && !providers.iter().any(|candidate| candidate.id == provider)
        {
            return fail_settings(
                &state,
                as_html,
                FormError::new(
                    Some(&provider_field),
                    "aux_provider_unknown",
                    format!(
                        "`{provider}` is not in the provider registry, so the role could not run"
                    ),
                ),
            );
        }
        if let Err(error) = store::settings_put(
            state.engine.db(),
            &crate::aux::setting_key(role.key),
            &value,
        ) {
            return store_failure(&request_id.0, &crate::aux::setting_key(role.key), error);
        }
        if let Err(error) = store::settings_put(
            state.engine.db(),
            &crate::aux::provider_key(role.key),
            &provider,
        ) {
            return store_failure(&request_id.0, &crate::aux::provider_key(role.key), error);
        }
        stored_any += 1;
    }

    if let Err(error) = state.engine.auth().audit(
        "loopback",
        "settings.aux",
        Some(&format!("roles={stored_any}")),
    ) {
        return audit_failure(&request_id.0, "settings.aux", error);
    }

    see_other(SAVED_AUX)
}

/// Where the greeting form returns to.
const SAVED_GREETING: &str = "/dashboard/settings?saved=greeting";

/// `POST /dashboard/settings/greeting` - the generated line on an empty page.
///
/// Three rows, one form. A model the last probe did not return is refused next to
/// the picker, for the same reason the auxiliary roles refuse it: a model that is
/// not in the catalogue would never write anything. A refresh value outside the
/// closed set is stored as the default rather than refused, because the select
/// cannot produce one and a hand-edited row is not worth a failed save.
async fn save_greeting(
    State(state): State<AppState>,
    Extension(request_id): Extension<RequestId>,
    headers: HeaderMap,
    body: Body,
) -> Response {
    let as_html = wants_html(&headers);
    if !session_valid(&state, &headers) {
        return no_dashboard_session(&headers, &request_id.0);
    }
    let fields = match read_fields(&headers, body).await {
        Ok(fields) => fields,
        Err(error) => return fail_settings(&state, as_html, error),
    };

    // An unchecked box sends nothing at all, so absence is the off signal.
    let enabled = crate::greeting::enabled(Some(field(&fields, "greeting_enabled")));
    let model = crate::greeting::store_model(field(&fields, "greeting_model"));
    let registry = chat::provider_registry(&state.engine).unwrap_or_default();
    let primary = state
        .engine
        .setting(crate::providers::SETTING_PRIMARY)
        .ok()
        .flatten()
        .unwrap_or_default();
    let choice = chat::split_model_value(&model, &registry, &primary);
    let known = state
        .engine
        .provider_catalog(&choice.provider_id)
        .unwrap_or_default();
    if model != crate::greeting::INHERIT
        && !known.is_empty()
        && !known.iter().any(|candidate| candidate == &choice.model)
    {
        return fail_settings(
            &state,
            as_html,
            FormError::new(
                Some("greeting_model"),
                "greeting_model_unknown",
                format!(
                    "`{}` is not in the list `{}` returned, so no line would be written",
                    choice.model, choice.provider_id
                ),
            ),
        );
    }
    let refresh = crate::greeting::Refresh::parse(Some(field(&fields, "greeting_refresh")));
    let stored_enabled = if enabled { "true" } else { "false" };

    let hint = field(&fields, "chat_hint").trim().to_owned();
    if hint.chars().count() > crate::greeting::MAX_HINT_CHARS {
        return fail_settings(
            &state,
            as_html,
            FormError::new(
                Some("chat_hint"),
                "greeting_hint_too_long",
                format!(
                    "keep it under {} characters",
                    crate::greeting::MAX_HINT_CHARS
                ),
            ),
        );
    }
    for (key, value) in [
        (crate::greeting::SETTING_HINT, hint.as_str()),
        (crate::greeting::SETTING_GREETING_ENABLED, stored_enabled),
        (crate::greeting::SETTING_GREETING_MODEL, model.as_str()),
        (crate::greeting::SETTING_GREETING_REFRESH, refresh.as_str()),
    ] {
        if let Err(error) = store::settings_put(state.engine.db(), key, value) {
            return store_failure(&request_id.0, key, error);
        }
    }

    if let Err(error) = state.engine.auth().audit(
        "loopback",
        "settings.greeting",
        Some(&format!(
            "enabled={stored_enabled}; model={model}; refresh={}",
            refresh.as_str()
        )),
    ) {
        return audit_failure(&request_id.0, "settings.greeting", error);
    }

    see_other(SAVED_GREETING)
}

const SAVED_SEARCH: &str = "/dashboard/settings?saved=search";

/// `POST /dashboard/settings/search` - the transcript search defaults.
///
/// Both values are the reader's own: the limit is clamped to the same window
/// [`crate::search::MAX_SETTING_LIMIT`] publishes and the scope is one of the two
/// [`crate::search::SCOPE_VALUES`] holds, so a saved value is a value the query
/// honours.
async fn save_search(
    State(state): State<AppState>,
    Extension(request_id): Extension<RequestId>,
    headers: HeaderMap,
    body: Body,
) -> Response {
    let as_html = wants_html(&headers);
    if !session_valid(&state, &headers) {
        return no_dashboard_session(&headers, &request_id.0);
    }
    let fields = match read_fields(&headers, body).await {
        Ok(fields) => fields,
        Err(error) => return fail_settings(&state, as_html, error),
    };

    let limit = field(&fields, "search_limit").trim();
    let limit: u32 = match limit.parse::<u32>() {
        Ok(number)
            if (crate::search::MIN_SETTING_LIMIT..=crate::search::MAX_SETTING_LIMIT)
                .contains(&number) =>
        {
            number
        }
        _ => {
            return fail_settings(
                &state,
                as_html,
                FormError::new(
                    Some("search_limit"),
                    "search_limit_invalid",
                    format!(
                        "a whole number from {} to {}",
                        crate::search::MIN_SETTING_LIMIT,
                        crate::search::MAX_SETTING_LIMIT
                    ),
                ),
            );
        }
    };
    let scope = field(&fields, "search_scope_default")
        .trim()
        .to_ascii_lowercase();
    if !crate::search::SCOPE_VALUES.contains(&scope.as_str()) {
        return fail_settings(
            &state,
            as_html,
            FormError::new(
                Some("search_scope_default"),
                "search_scope_invalid",
                format!("one of: {}", crate::search::SCOPE_VALUES.join(", ")),
            ),
        );
    }

    if let Some(project) = fields.get("workboard_default_project")
        && let Err(error) = store::settings_put(
            state.engine.db(),
            crate::workboard::SETTING_DEFAULT_PROJECT,
            project.trim(),
        )
    {
        return store_failure(&request_id.0, "the default board project", error);
    }
    for (key, value) in [
        (crate::search::SETTING_SEARCH_LIMIT, limit.to_string()),
        (crate::search::SETTING_SEARCH_SCOPE_DEFAULT, scope.clone()),
    ] {
        if let Err(error) = store::settings_put(state.engine.db(), key, &value) {
            return store_failure(&request_id.0, key, error);
        }
    }
    if let Err(error) = state.engine.auth().audit(
        "loopback",
        "settings.search",
        Some(&format!("limit={limit}; scope={scope}")),
    ) {
        return audit_failure(&request_id.0, "settings.search", error);
    }
    see_other(SAVED_SEARCH)
}

const SAVED_LEARNING_REPAIR: &str = "/dashboard/settings?saved=learning";

/// `POST /dashboard/settings/learning` - repair a refused review, or drop it.
///
/// Writes the same row the worker reads, so the switch and the behaviour cannot
/// drift apart.
async fn save_learning_repair(
    State(state): State<AppState>,
    Extension(request_id): Extension<RequestId>,
    headers: HeaderMap,
    body: Body,
) -> Response {
    let as_html = wants_html(&headers);
    if !session_valid(&state, &headers) {
        return no_dashboard_session(&headers, &request_id.0);
    }
    let fields = match read_fields(&headers, body).await {
        Ok(fields) => fields,
        Err(error) => return fail_settings(&state, as_html, error),
    };
    let on = matches!(
        field(&fields, "learning_repair").trim(),
        "true" | "on" | "1"
    );
    let stored = if on { "true" } else { "false" };
    let days = field(&fields, "curator_archive_days").trim().to_owned();
    let days: u32 = match days.parse::<u32>() {
        Ok(number)
            if (crate::learning::MIN_UNUSED_DAYS..=crate::learning::MAX_UNUSED_DAYS)
                .contains(&number) =>
        {
            number
        }
        _ => {
            return fail_settings(
                &state,
                as_html,
                FormError::new(
                    Some("curator_archive_days"),
                    "curator_archive_days_invalid",
                    format!(
                        "a whole number from {} to {} days",
                        crate::learning::MIN_UNUSED_DAYS,
                        crate::learning::MAX_UNUSED_DAYS
                    ),
                ),
            );
        }
    };
    let stale = field(&fields, "curator_stale_days").trim().to_owned();
    let stale: u32 = match stale.parse::<u32>() {
        Ok(number)
            if (crate::learning::MIN_STALE_DAYS..=crate::learning::MAX_STALE_DAYS)
                .contains(&number) =>
        {
            number
        }
        _ => {
            return fail_settings(
                &state,
                as_html,
                FormError::new(
                    Some("curator_stale_days"),
                    "curator_stale_days_invalid",
                    format!(
                        "a whole number from {} to {} days",
                        crate::learning::MIN_STALE_DAYS,
                        crate::learning::MAX_STALE_DAYS
                    ),
                ),
            );
        }
    };
    let idle_archive = field(&fields, "curator_idle_archive_days")
        .trim()
        .to_owned();
    let idle_archive: u32 = match idle_archive.parse::<u32>() {
        Ok(number)
            if (crate::learning::MIN_ARCHIVE_DAYS..=crate::learning::MAX_ARCHIVE_DAYS)
                .contains(&number) =>
        {
            number
        }
        _ => {
            return fail_settings(
                &state,
                as_html,
                FormError::new(
                    Some("curator_idle_archive_days"),
                    "curator_idle_archive_days_invalid",
                    format!(
                        "a whole number from {} to {} days",
                        crate::learning::MIN_ARCHIVE_DAYS,
                        crate::learning::MAX_ARCHIVE_DAYS
                    ),
                ),
            );
        }
    };
    if idle_archive <= stale {
        return fail_settings(
            &state,
            as_html,
            FormError::new(
                Some("curator_idle_archive_days"),
                "curator_idle_archive_days_invalid",
                "the archive window must be longer than the stale window".to_owned(),
            ),
        );
    }
    for (key, value) in [
        (crate::learning::SETTING_REVIEW_REPAIR, stored.to_owned()),
        (crate::learning::SETTING_UNUSED_DAYS, days.to_string()),
        (crate::learning::SETTING_STALE_DAYS, stale.to_string()),
        (
            crate::learning::SETTING_ARCHIVE_DAYS,
            idle_archive.to_string(),
        ),
    ] {
        if let Err(error) = store::settings_put(state.engine.db(), key, &value) {
            return store_failure(&request_id.0, "the learning switch", error);
        }
    }
    if let Err(error) = state.engine.auth().audit(
        "loopback",
        "settings.learning",
        Some(&format!(
            "repair={stored}; curator_unused_days={days}; curator_stale_days={stale}; \
             curator_idle_archive_days={idle_archive}"
        )),
    ) {
        return audit_failure(&request_id.0, "settings.learning", error);
    }
    see_other(SAVED_LEARNING_REPAIR)
}

const SAVED_JOBS: &str = "/dashboard/settings?saved=jobs";

/// `POST /dashboard/settings/jobs` - finish notices and receipt retention.
async fn save_jobs(
    State(state): State<AppState>,
    Extension(request_id): Extension<RequestId>,
    headers: HeaderMap,
    body: Body,
) -> Response {
    let as_html = wants_html(&headers);
    if !session_valid(&state, &headers) {
        return no_dashboard_session(&headers, &request_id.0);
    }
    let fields = match read_fields(&headers, body).await {
        Ok(fields) => fields,
        Err(error) => return fail_settings(&state, as_html, error),
    };
    let notify = matches!(
        field(&fields, "jobs_notify_on_complete").trim(),
        "true" | "on" | "1"
    );
    let days = field(&fields, "jobs_receipt_days").trim().to_owned();
    let days: u32 = match days.parse::<u32>() {
        Ok(number)
            if (crate::process::MIN_RECEIPT_DAYS..=crate::process::MAX_RECEIPT_DAYS)
                .contains(&number) =>
        {
            number
        }
        _ => {
            return fail_settings(
                &state,
                as_html,
                FormError::new(
                    Some("jobs_receipt_days"),
                    "jobs_receipt_days_invalid",
                    format!(
                        "a whole number from {} to {} days",
                        crate::process::MIN_RECEIPT_DAYS,
                        crate::process::MAX_RECEIPT_DAYS
                    ),
                ),
            );
        }
    };
    for (key, value) in [
        (
            crate::process::SETTING_NOTIFY_ON_COMPLETE,
            if notify { "true" } else { "false" }.to_owned(),
        ),
        (crate::process::SETTING_RECEIPT_DAYS, days.to_string()),
    ] {
        if let Err(error) = store::settings_put(state.engine.db(), key, &value) {
            return store_failure(&request_id.0, "a job setting", error);
        }
    }
    if let Err(error) = state.engine.auth().audit(
        "loopback",
        "settings.jobs",
        Some(&format!("notify_on_complete={notify}; receipt_days={days}")),
    ) {
        return audit_failure(&request_id.0, "settings.jobs", error);
    }
    see_other(SAVED_JOBS)
}

const SAVED_DELIVERY: &str = "/dashboard/settings?saved=delivery";

/// `POST /dashboard/settings/delivery` - the default channel and the mail gate.
async fn save_delivery(
    State(state): State<AppState>,
    Extension(request_id): Extension<RequestId>,
    headers: HeaderMap,
    body: Body,
) -> Response {
    let as_html = wants_html(&headers);
    if !session_valid(&state, &headers) {
        return no_dashboard_session(&headers, &request_id.0);
    }
    let fields = match read_fields(&headers, body).await {
        Ok(fields) => fields,
        Err(error) => return fail_settings(&state, as_html, error),
    };
    let channel = field(&fields, "schedule_delivery_default")
        .trim()
        .to_ascii_lowercase();
    if !crate::delivery::DEFAULT_VALUES.contains(&channel.as_str()) {
        return fail_settings(
            &state,
            as_html,
            FormError::new(
                Some("schedule_delivery_default"),
                "delivery_channel_invalid",
                format!("one of: {}", crate::delivery::DEFAULT_VALUES.join(", ")),
            ),
        );
    }
    let mail = matches!(
        field(&fields, "schedule_email_enabled").trim(),
        "true" | "on" | "1"
    );
    for (key, value) in [
        (crate::delivery::SETTING_DELIVERY_DEFAULT, channel.clone()),
        (
            crate::delivery::SETTING_EMAIL_ENABLED,
            if mail { "true" } else { "false" }.to_owned(),
        ),
    ] {
        if let Err(error) = store::settings_put(state.engine.db(), key, &value) {
            return store_failure(&request_id.0, "a delivery setting", error);
        }
    }
    if let Err(error) = state.engine.auth().audit(
        "loopback",
        "settings.delivery",
        Some(&format!("default={channel}; mail_enabled={mail}")),
    ) {
        return audit_failure(&request_id.0, "settings.delivery", error);
    }
    see_other(SAVED_DELIVERY)
}

const SAVED_STANDING: &str = "/dashboard/settings?saved=standing";

/// `POST /dashboard/settings/standing` - the proactive-cadence switch.
async fn save_standing(
    State(state): State<AppState>,
    Extension(request_id): Extension<RequestId>,
    headers: HeaderMap,
    body: Body,
) -> Response {
    let as_html = wants_html(&headers);
    if !session_valid(&state, &headers) {
        return no_dashboard_session(&headers, &request_id.0);
    }
    let fields = match read_fields(&headers, body).await {
        Ok(fields) => fields,
        Err(error) => return fail_settings(&state, as_html, error),
    };
    let on = matches!(
        field(&fields, "standing_orders_enabled").trim(),
        "true" | "on" | "1"
    );
    let stored = if on { "true" } else { "false" };
    if let Err(error) =
        store::settings_put(state.engine.db(), crate::standing::SETTING_ENABLED, stored)
    {
        return store_failure(&request_id.0, "the standing orders switch", error);
    }
    if let Err(error) = state.engine.auth().audit(
        "loopback",
        "settings.standing",
        Some(&format!("enabled={stored}")),
    ) {
        return audit_failure(&request_id.0, "settings.standing", error);
    }
    see_other(SAVED_STANDING)
}

/// `POST /dashboard/settings/mcp` - the configured MCP server list.
async fn save_mcp(
    State(state): State<AppState>,
    Extension(request_id): Extension<RequestId>,
    headers: HeaderMap,
    body: Body,
) -> Response {
    let as_html = wants_html(&headers);
    if !session_valid(&state, &headers) {
        return no_dashboard_session(&headers, &request_id.0);
    }
    let fields = match read_fields(&headers, body).await {
        Ok(fields) => fields,
        Err(error) => return fail_settings(&state, as_html, error),
    };
    let servers = match crate::mcp::parse(field(&fields, "mcp_servers")) {
        Ok(servers) => servers,
        Err(error) => {
            return fail_settings(
                &state,
                as_html,
                FormError::new(Some("mcp_servers"), "mcp_invalid", error.message),
            );
        }
    };
    let stored = crate::mcp::to_json(&servers);
    if let Err(error) = store::settings_put(state.engine.db(), crate::mcp::SETTING_SERVERS, &stored)
    {
        return store_failure(&request_id.0, crate::mcp::SETTING_SERVERS, error);
    }
    if let Err(error) = state.engine.auth().audit(
        "loopback",
        "settings.mcp",
        Some(&format!("servers={}", servers.len())),
    ) {
        return audit_failure(&request_id.0, "settings.mcp", error);
    }

    see_other(SAVED_MCP)
}

/// `POST /dashboard/settings/permissions` - the closed permission tuple.
///
/// Three facts decide it, and none of them come from the form: whether this
/// process was started with `--allow-full`, whether a device is genuinely paired,
/// and whether the daemon is ready. A crafted post cannot supply any of them.
/// The audit detail carries both sides of every value, because "who turned
/// approvals off" is the question this row exists to answer.
async fn save_permissions(
    State(state): State<AppState>,
    Extension(request_id): Extension<RequestId>,
    headers: HeaderMap,
    body: Body,
) -> Response {
    let as_html = wants_html(&headers);
    if !session_valid(&state, &headers) {
        return no_dashboard_session(&headers, &request_id.0);
    }
    let fields = match read_fields(&headers, body).await {
        Ok(fields) => fields,
        Err(error) => return fail_settings(&state, as_html, error),
    };

    let old = match state.engine.permissions() {
        Ok(permissions) => permissions,
        Err(error) => return refusal(form_error(&error)),
    };
    let paired = match state.engine.paired_device_count() {
        Ok(count) => count > 0,
        Err(error) => return refusal(form_error(&error)),
    };
    let ready = match state.engine.is_ready() {
        Ok(ready) => ready,
        Err(error) => return refusal(form_error(&error)),
    };

    let parsed = Permissions::validate_with(
        field(&fields, "sandbox_mode"),
        field(&fields, "approval_policy"),
        field(&fields, "autopilot_ceiling"),
        field(&fields, "telemetry"),
        paired,
        ready,
        state.allow_full(),
    );
    let permissions = match parsed {
        Ok(permissions) => permissions,
        Err(error) => return fail_settings(&state, as_html, permission_error(&error)),
    };

    if let Err(error) = state.engine.set_permissions(permissions) {
        return refusal(form_error(&error));
    }
    let detail = format!(
        "sandbox_mode {} -> {}; approval_policy {} -> {}; autopilot_ceiling {} -> {}; telemetry {} -> {}",
        old.sandbox_mode.as_str(),
        permissions.sandbox_mode.as_str(),
        old.approval_policy.as_str(),
        permissions.approval_policy.as_str(),
        old.autopilot_ceiling.as_str(),
        permissions.autopilot_ceiling.as_str(),
        old.telemetry.as_str(),
        permissions.telemetry.as_str(),
    );
    if let Err(error) = state
        .engine
        .auth()
        .audit("loopback", "settings.permissions", Some(&detail))
    {
        return audit_failure(&request_id.0, "settings.permissions", error);
    }

    see_other(SAVED_PERMISSIONS)
}

/// The largest form body the persona route will read.
///
/// The decoded text is capped at [`MAX_PERSONA_BYTES`]; form encoding can spend
/// three bytes per character, so the wire ceiling is four times the cap and no
/// legitimate save is refused for size before the person-sized check runs.
const PERSONA_BODY_BYTES: usize = MAX_PERSONA_BYTES * 4;

/// `POST /dashboard/settings/persona` - the assistant's identity.
///
/// Two facts decide this save and neither is negotiable:
///
/// - over [`MAX_PERSONA_BYTES`] is refused with the count and the cap, because a
///   truncated persona is a persona the operator did not write;
/// - an enabled persona with no text is refused too. "On, with nothing in it" is
///   a setting that silently does nothing, so the page says which way to go
///   instead of storing a switch that has no effect.
///
/// The audit row carries the count and the flag. The text is the operator's own
/// words: it is written to a 0644 file and never to the audit log or a log line.
async fn save_persona(
    State(state): State<AppState>,
    Extension(request_id): Extension<RequestId>,
    headers: HeaderMap,
    body: Body,
) -> Response {
    let as_html = wants_html(&headers);
    if !session_valid(&state, &headers) {
        return no_dashboard_session(&headers, &request_id.0);
    }
    let fields = match read_fields_within(&headers, body, PERSONA_BODY_BYTES).await {
        Ok(fields) => fields,
        Err(error) => return fail_settings(&state, as_html, error),
    };

    let enabled = match fields.get("persona_enabled") {
        Some(_) => flag(&fields, "persona_enabled"),
        // An unchecked checkbox sends nothing. The form always renders the
        // checkbox, so "absent" is "off" here rather than "leave it alone".
        None => false,
    };
    let text = fields.get("persona_text").cloned().unwrap_or_default();

    // The name is a label, not persona text: it is stored even when the persona
    // is off, and an empty box means "the documented default" rather than "".
    let name = field(&fields, "assistant_name").trim().to_owned();
    let name = if name.is_empty() {
        crate::persona::DEFAULT_ASSISTANT_NAME.to_owned()
    } else {
        name
    };
    if name.chars().count() > 40 {
        return fail_settings(
            &state,
            as_html,
            FormError::new(
                Some("assistant_name"),
                "name_too_long",
                "the assistant name must be 40 characters or fewer",
            ),
        );
    }
    if let Err(error) = state
        .engine
        .set_setting(crate::persona::SETTING_ASSISTANT_NAME, &name)
    {
        return fail_settings(
            &state,
            as_html,
            FormError::new(None, "settings_unwritable", error.to_string()),
        );
    }

    if text.len() > MAX_PERSONA_BYTES {
        return fail_settings(
            &state,
            as_html,
            FormError::new(
                Some("persona_text"),
                "persona_too_large",
                format!(
                    "the persona is {} bytes and the limit is {MAX_PERSONA_BYTES} bytes. \
                     Shorten it, or disable the persona",
                    text.len()
                ),
            ),
        );
    }
    if enabled && text.trim().is_empty() {
        return fail_settings(
            &state,
            as_html,
            FormError::new(
                Some("persona_text"),
                "persona_empty",
                "the persona is enabled but the text is empty. Write something, or clear the \
                 checkbox to disable the persona instead",
            ),
        );
    }

    if let Err(error) = state.persona.write(&text) {
        return ApiError::internal(request_id.0.clone(), error.to_string()).into_response();
    }
    let stored = if enabled { "true" } else { "false" };
    if let Err(error) = store::settings_put(state.engine.db(), SETTING_PERSONA_ENABLED, stored) {
        return store_failure(&request_id.0, SETTING_PERSONA_ENABLED, error);
    }
    let detail = format!("enabled={stored}; characters={}", character_count(&text));
    if let Err(error) = state
        .engine
        .auth()
        .audit("loopback", "settings.persona", Some(&detail))
    {
        return audit_failure(&request_id.0, "settings.persona", error);
    }

    see_other(SAVED_PERSONA)
}

/// A permission refusal in the words of the dashboard, not the wizard.
///
/// The engine's `full` message says "onboarding cannot select", which is the
/// wrong sentence on a page that is not onboarding. The code is unchanged, so a
/// script still branches on `sandbox_full_not_available`.
fn permission_error(error: &PermissionError) -> FormError {
    match error {
        PermissionError::FullNotAvailableInOnboarding => FormError::new(
            Some("sandbox_mode"),
            error.code(),
            "full sandbox mode is not available on this process: it needs a restart of eris with --allow-full",
        ),
        PermissionError::NeverRequiresPairedDevice => FormError::new(
            Some("approval_policy"),
            error.code(),
            "never ask needs a paired device and a finished setup: pair a phone first, so there is something that can answer an approval",
        ),
        other => FormError::new(Some(other.field()), other.code(), other.to_string()),
    }
}

/// Refuse a default model that no configured provider publishes.
///
/// The check is per provider rather than global, because that is now the shape
/// of the data: a picker value names its provider, and the list it is checked
/// against is the one that provider's own probe published. A provider that has
/// never been probed has an empty list, and an empty list means no check rather
/// than a refusal: the endpoint is the authority until it has said otherwise.
///
/// # Errors
///
/// A [`FormError`] naming `model_selection` and the provider that would not
/// serve the model.
fn check_model_choice(state: &AppState, value: &str) -> Result<String, FormError> {
    if value.trim().is_empty() {
        return Err(FormError::new(
            Some("model_selection"),
            "provider_model_required",
            "pick the model every new chat should start on",
        ));
    }
    let registry = chat::provider_registry(&state.engine).unwrap_or_default();
    let primary = state
        .engine
        .setting(crate::providers::SETTING_PRIMARY)
        .ok()
        .flatten()
        .unwrap_or_default();
    let choice = chat::split_model_value(value, &registry, &primary);
    let known = state
        .engine
        .provider_catalog(&choice.provider_id)
        .unwrap_or_default();
    if !known.is_empty() && !known.iter().any(|candidate| candidate == &choice.model) {
        return Err(FormError::new(
            Some("model_selection"),
            "model_not_in_probe",
            format!(
                "`{}` is not in the list {} returned, so no turn would answer",
                choice.model, choice.provider_id
            ),
        ));
    }
    Ok(value.trim().to_owned())
}

// ---------------------------------------------------------------------------
// Chat
// ---------------------------------------------------------------------------

/// The wallpaper the operator chose, and whether an uploaded image backs it.
fn wallpaper_choice(state: &AppState) -> Result<(String, bool), FormError> {
    let stored = state
        .engine
        .setting(wallpaper::SETTING_WALLPAPER)
        .map_err(|error| FormError::new(None, "settings_unreadable", error.to_string()))?;
    let selected = wallpaper::current(stored.as_deref());
    let custom = wallpaper::custom_file(state.engine.paths()).is_file();
    Ok((selected, custom))
}

/// Whether a provider is stored, which decides whether the composer renders.
fn provider_ready(state: &AppState) -> bool {
    chat::turn_config(&state.engine).ok().flatten().is_some()
}

/// Everything the chat page states, in one place, so the page and every refusal
/// that re-renders it agree.
fn build_chat_view(state: &AppState, requested: Option<&str>) -> Result<ChatView, FormError> {
    let db = state.engine.db();
    // One offset for the whole page: every stamp in a transcript has to agree,
    // or a reply can appear to precede its own question.
    let zone = crate::zone::Zone::parse(
        state
            .engine
            .setting(crate::zone::SETTING_TIMEZONE)
            .ok()
            .flatten()
            .as_deref(),
    );
    let offset = crate::zone::offset_minutes(db, zone);
    // The clock shape is resolved once per page, beside the offset, never inside
    // the per-message loop: a transcript of forty turns costs one settings read.
    let clock_format = crate::zone::ClockFormat::parse(
        state
            .engine
            .setting(crate::zone::SETTING_CLOCK_FORMAT)
            .ok()
            .flatten()
            .as_deref(),
    );
    let conversation = chat::resolve_conversation(db, requested)
        .map_err(|error| FormError::new(None, "chat_unreadable", error.to_string()))?;
    let transcript = chat::load(db, &conversation)
        .map_err(|error| FormError::new(None, "chat_unreadable", error.to_string()))?;
    // Which model the composer starts on. A returning conversation restores the
    // model it actually last ran on, so coming back to a session does not quietly
    // re-point it at the global default: a conversation that has been building one
    // model's prompt cache for ten turns must not pay to re-read its whole history
    // on a cache that has never seen it. A conversation with nothing recorded falls
    // back to the configured default, which is what every conversation did before
    // the column existed.
    let restored = chat::conversation(db, &conversation)
        .ok()
        .flatten()
        .and_then(|row| row.model)
        .map(|model| model.trim().to_owned())
        .filter(|model| !model.is_empty());
    let assistant_name = state
        .engine
        .setting(crate::persona::SETTING_ASSISTANT_NAME)
        .ok()
        .flatten()
        .map(|value| value.trim().to_owned())
        .filter(|value| !value.is_empty())
        .unwrap_or_else(|| crate::persona::DEFAULT_ASSISTANT_NAME.to_owned());
    // One query for every file the conversation carries, then each line takes
    // its own: a page with forty turns costs two queries, not forty-one.
    let carried = chat::attachments_by_message(db, &conversation).unwrap_or_default();
    let show_quota = crate::web::quota::show_quota(
        state
            .engine
            .setting(crate::web::quota::SETTING_SHOW_QUOTA)
            .ok()
            .flatten()
            .as_deref(),
    );
    // The reply's ordinal, counting answers only. It is written into each line
    // rather than counted in the template, because the template renders one line
    // at a time and a number it had to keep for itself would drift from the
    // transcript the moment a row was filtered out.
    let mut answers = 0u64;
    let messages = transcript
        .iter()
        .map(|message| {
            let user = message.role == chat::Role::User;
            if !user {
                answers += 1;
            }
            let turn = (!user).then_some(answers);
            let files = carried
                .get(&message.id)
                .map(|rows| {
                    rows.iter()
                        .map(|file| ChatAttachment {
                            name: file.name.clone(),
                            size: file.size,
                            is_image: chat::is_image(file),
                            badge: crate::web::templates::type_badge(file.media_type.as_deref()),
                            url: Some(format!("/dashboard/chat/file/{}", file.id)),
                        })
                        .collect()
                })
                .unwrap_or_default();
            ChatLine {
                files,
                user,
                who: if user {
                    "You".to_owned()
                } else {
                    assistant_name.clone()
                },
                body: message.body.clone(),
                stamp: crate::zone::clock_in_format(&message.created_at, offset, clock_format),
                failed: message.state == chat::State::Failed,
                error_code: message.error_code.clone(),
                pending: message.state == chat::State::Streaming,
                model: message.model.clone(),
                prompt_tokens: message.prompt_tokens,
                completion_tokens: message.completion_tokens,
                cached_tokens: message.cached_tokens,
                duration_ms: message.duration_ms,
                context_window: message.context_window,
                reasoning: message.reasoning.clone(),
                tools: message.tools.clone(),
                turn,
                rounds: message.rounds,
                capped: message.capped.unwrap_or(false),
                wrapped_up: message.wrapped_up.unwrap_or(false),
                quota: show_quota
                    .then(|| message.quota.as_ref().map(crate::web::quota::Quota::line))
                    .flatten(),
            }
        })
        .collect();

    // The composer's picker offers every configured provider's models, qualified
    // by provider id, so choosing a model on the second provider is one click
    // rather than a settings change.
    let mut models = chat::model_options(&state.engine);
    // The default, qualified with the provider that would actually serve it. The
    // stored row is whatever the settings page wrote, and the option values are
    // `provider/model`, so comparing the two unqualified values never matches and
    // the browser falls back to the first option in the DOM - which is a picker
    // that reports a model no turn will use.
    let default_model = chat::model_value(&state.engine);
    let selected_model = restored
        .filter(|model| !model.is_empty())
        .unwrap_or(default_model);
    // A choice the catalogue does not list is still what a turn would run on, so it
    // is shown rather than dropped: an option that is missing would leave the
    // select on the first entry, which is the one thing the picker must never do.
    if !selected_model.is_empty() && !models.iter().any(|(value, _)| value == &selected_model) {
        models.insert(0, (selected_model.clone(), selected_model.clone()));
    }
    let bare = chat::split_model_value(
        &selected_model,
        &chat::provider_registry(&state.engine).unwrap_or_default(),
        &state
            .engine
            .setting(crate::providers::SETTING_PRIMARY)
            .ok()
            .flatten()
            .unwrap_or_default(),
    );
    let context_window = state
        .engine
        .provider_contexts_for(&bare.provider_id)
        .ok()
        .and_then(|contexts| contexts.get(&bare.model).copied());
    let mut chrome = state.chrome();
    chrome.current_conversation = Some(conversation.clone());
    let title = chat::conversations(db, chat::SESSION_LIMIT)
        .ok()
        .and_then(|rows| {
            rows.into_iter()
                .find(|row| row.id == conversation)
                .map(|row| row.title)
        })
        .unwrap_or_else(|| chat::NEW_CONVERSATION_TITLE.to_owned());

    // Read live, so the page a steer redirects to says a message is waiting for
    // the turn that is still running in it.
    let queued = state.steering.queued(&conversation);

    // Where compaction stands, from the same planner a turn uses so the line on the
    // page cannot disagree with what the turn will do.
    let compaction = {
        let share_pct = crate::web::context::share(
            state
                .engine
                .setting(crate::web::context::SETTING_SHARE)
                .ok()
                .flatten()
                .as_deref(),
        );
        let plan = crate::web::context::plan(
            &transcript,
            "",
            context_window,
            share_pct,
            crate::web::context::overhead_reserve(db),
        );
        let dropping = transcript.len().saturating_sub(plan.keep);
        let covered = crate::web::context::stored(db, &conversation)
            .ok()
            .flatten()
            .map(|summary| summary.rows);
        crate::web::context::status(
            plan,
            dropping,
            covered,
            share_pct,
            &crate::web::context::health(db, crate::auth::now()),
        )
    };
    let compaction = crate::web::templates::compaction_phrase(&compaction);
    Ok(ChatView {
        chrome,
        conversation,
        conversation_title: title,
        state: state.engine.state().unwrap_or(crate::db::SetupState::Ready),
        version: VERSION.to_owned(),
        model: selected_model.clone(),
        messages,
        provider_ready: provider_ready(state),
        error: None,
        stats: chat::stats(&transcript),
        compaction: compaction.clone(),
        models,
        selected_model,
        assistant_name,
        streaming: chat::streaming_enabled(
            state
                .engine
                .setting(chat::SETTING_STREAMING)
                .ok()
                .flatten()
                .as_deref(),
        ),
        show_reasoning: chat::show_reasoning(
            state
                .engine
                .setting(chat::SETTING_SHOW_REASONING)
                .ok()
                .flatten()
                .as_deref(),
        ),
        // S1: the size a settled reply is drawn at, read off the settings row so
        // a reload and a live stream paint it the same way. `data-reply` on the
        // chat shell carries it; a per-message key overrides it for one reply.
        reply_state: chat::reply_state(
            state
                .engine
                .setting(chat::SETTING_REPLY_STATE)
                .ok()
                .flatten()
                .as_deref(),
        )
        .as_str()
        .to_owned(),
        show_tool_log: chat::show_tool_log(
            state
                .engine
                .setting(chat::SETTING_SHOW_TOOL_LOG)
                .ok()
                .flatten()
                .as_deref(),
        ),
        tool_log_mode: chat::tool_log(
            state
                .engine
                .setting(chat::SETTING_SHOW_TOOL_LOG)
                .ok()
                .flatten()
                .as_deref(),
        )
        .as_str()
        .to_owned(),
        greeting: crate::web::templates::greeting_for(crate::zone::hour_in(offset)).to_owned(),
        hint: crate::greeting::hint(
            state
                .engine
                .setting(crate::greeting::SETTING_HINT)
                .ok()
                .flatten()
                .as_deref(),
        ),
        // Filled by the handlers, which are the only place a refresh can be
        // awaited. A view built anywhere else renders the salutation alone.
        line: None,
        sandbox_mode: state
            .engine
            .permissions()
            .map(|permissions| permissions.sandbox_mode.as_str().to_owned())
            .unwrap_or_else(|_| crate::onboarding::SandboxMode::DEFAULT.as_str().to_owned()),
        allow_full: state.allow_full(),
        context_window,
        queued,
    })
}

/// How long a page will wait for a new line before serving the stored one.
///
/// A greeting is a decoration, so it is the first thing to drop. The stored line,
/// or the bare salutation, is always an answer.
const GREETING_WAIT: std::time::Duration = std::time::Duration::from_secs(6);

/// The line under the salutation, refreshing it when it is due.
///
/// Three rules, in order: off means nothing is rendered, a line inside its
/// refresh window is served from the database, and only a due one reaches a
/// provider. The provider call blocks, so it is moved onto a blocking thread
/// whenever there is an executor to move it to, and the page falls back to the
/// stored line when the call fails or the deadline passes. A page never waits on
/// a model with no ceiling.
async fn greeting_line(state: &AppState) -> Option<String> {
    let engine = &state.engine;
    let read = |key: &str| engine.setting(key).ok().flatten();
    if !crate::greeting::enabled(read(crate::greeting::SETTING_GREETING_ENABLED).as_deref()) {
        return None;
    }
    let refresh =
        crate::greeting::Refresh::parse(read(crate::greeting::SETTING_GREETING_REFRESH).as_deref());
    let cached = crate::greeting::stored(engine.db());
    let now = crate::auth::now().unix_timestamp();
    if let Some(cached) = &cached
        && !crate::greeting::is_due(cached.made_at, refresh, now)
    {
        return Some(cached.text.clone());
    }
    let Some(config) = greeting_config(state) else {
        return cached.map(|cached| cached.text);
    };
    let db = engine.db().clone();
    let Ok(handle) = tokio::runtime::Handle::try_current() else {
        // No executor: this is the synchronous path, and the call runs here.
        return crate::greeting::regenerate(&db, &config, now).or_else(|| cached.map(|c| c.text));
    };
    let task = handle.spawn_blocking(move || crate::greeting::regenerate(&db, &config, now));
    // A cancelled blocking task cannot be stopped, so the timeout is about the
    // page and not about the call: what is dropped is the wait, not the thread.
    match tokio::time::timeout(GREETING_WAIT, task).await {
        Ok(Ok(Some(line))) => Some(line),
        _ => cached.map(|cached| cached.text),
    }
}

/// Where a line is written: the greeting model, or the chat model.
fn greeting_config(state: &AppState) -> Option<chat::TurnConfig> {
    let primary = chat::turn_config(&state.engine).ok().flatten()?;
    let stored = state
        .engine
        .setting(crate::greeting::SETTING_GREETING_MODEL)
        .ok()
        .flatten();
    let mut config = primary;
    let model = crate::greeting::model_for(stored.as_deref(), &config.model);
    // The line follows the chat model when nothing is pinned, and a pinned model
    // carries its own provider in front of it. Either way the endpoint and the
    // request shape resolve together with the model, so a greeting written by a
    // pinned model goes to the provider that model belongs to.
    let _ = chat::apply_model(&mut config, &state.engine, &model);
    Some(config)
}

/// `GET /dashboard/chat` - the newest conversation.
async fn chat_page_handler(
    State(state): State<AppState>,
    Extension(request_id): Extension<RequestId>,
    headers: HeaderMap,
) -> Response {
    if !session_valid(&state, &headers) {
        return no_dashboard_session(&headers, &request_id.0);
    }
    match build_chat_view(&state, None) {
        Ok(mut view) => {
            if view.messages.is_empty() {
                view.line = greeting_line(&state).await;
            }
            page(chat_page(&view))
        }
        Err(error) => refusal(error),
    }
}

/// `GET /dashboard/chat/{id}` - one named conversation.
async fn chat_conversation_handler(
    State(state): State<AppState>,
    Extension(request_id): Extension<RequestId>,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> Response {
    if !session_valid(&state, &headers) {
        return no_dashboard_session(&headers, &request_id.0);
    }
    match build_chat_view(&state, Some(&id)) {
        Ok(mut view) => {
            if view.messages.is_empty() {
                view.line = greeting_line(&state).await;
            }
            page(chat_page(&view))
        }
        Err(error) => refusal(error),
    }
}

/// `GET /dashboard/chat/attachments/{id}` - the files one answer carried.
///
/// The block the transcript draws, and nothing else, so a live turn can put the
/// same thing under its bubble that a reload would have drawn.
async fn chat_attachments(
    State(state): State<AppState>,
    Extension(request_id): Extension<RequestId>,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> Response {
    if !session_valid(&state, &headers) {
        return no_dashboard_session(&headers, &request_id.0);
    }
    let db = state.engine.db();
    let rows = match chat::attachments_for_message(db, &id) {
        Ok(rows) => rows,
        Err(error) => {
            return refusal(FormError::new(None, "chat_unreadable", error.to_string()));
        }
    };
    let files: Vec<crate::web::templates::Attachment> = rows
        .into_iter()
        .map(|file| crate::web::templates::Attachment {
            name: file.name.clone(),
            size: file.size,
            is_image: chat::is_image(&file),
            badge: type_badge(file.media_type.as_deref()),
            url: Some(format!("/dashboard/chat/file/{}", file.id)),
        })
        .collect();
    let markup = crate::web::templates::attached_block(&files);
    axum::response::Html(markup.into_string()).into_response()
}

/// `GET /dashboard/chat/file/{id}` - one file that came with a message.
///
/// Behind the same admin session as the transcript it appears in, because an
/// uploaded screenshot is the operator's own material. Four rules, in this order:
///
/// 1. The row comes from the attachment table. An id that is not in it is a 404,
///    so the route cannot be used to read a file by guessing its name.
/// 2. The path is resolved with symlinks followed and must still land inside the
///    attachment directory, so a row that was tampered with, or a link planted
///    in the uploads tree, is a refusal rather than a read of `/etc/passwd`.
/// 3. The read is bounded by the ceiling the upload route enforces. The bytes
///    were bounded on the way in; a row is not a promise about what is on disk
///    now, so the read is bounded again on the way out.
/// 4. The type is sniffed from the bytes. Neither the filename nor the stored
///    `media_type` column decides it: a browser renders `text/html` in this
///    origin, and an upload named `.png` is not evidence of a PNG.
async fn chat_file(
    State(state): State<AppState>,
    Extension(request_id): Extension<RequestId>,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> Response {
    if !session_valid(&state, &headers) {
        return no_dashboard_session(&headers, &request_id.0);
    }
    let row = match chat::attachment(state.engine.db(), &id) {
        Ok(Some(row)) => row,
        Ok(None) => {
            return ApiError::not_found(&request_id.0, "no attachment with that id is recorded")
                .into_response();
        }
        Err(error) => {
            return refusal(FormError::new(None, "chat_unreadable", error.to_string()));
        }
    };
    // The directory the upload route writes into, resolved once. Every attachment
    // this daemon accepted is under it, so anything else is not one.
    let root = match state.engine.workspace_path() {
        Ok(workspace) => workspace.join("uploads"),
        Err(error) => {
            return refusal(FormError::new(
                None,
                "workspace_unreadable",
                error.to_string(),
            ));
        }
    };
    let Ok(root) = std::fs::canonicalize(root) else {
        return ApiError::not_found(&request_id.0, "no attachment directory exists")
            .into_response();
    };
    let Ok(real) = std::fs::canonicalize(&row.path) else {
        // A row whose bytes have been cleaned off disk is not a 500: the honest
        // answer to a direct request is that the file is gone.
        return ApiError::not_found(
            &request_id.0,
            "that attachment is recorded but its bytes are not on disk",
        )
        .into_response();
    };
    if !real.starts_with(&root) {
        return ApiError::not_found(
            &request_id.0,
            "that attachment is not inside the attachment directory",
        )
        .into_response();
    }
    let Ok(file) = std::fs::File::open(&real) else {
        return ApiError::not_found(
            &request_id.0,
            "that attachment is recorded but cannot be opened",
        )
        .into_response();
    };
    let mut bytes: Vec<u8> = Vec::new();
    let budget = (chat::MAX_ATTACHMENT_BYTES as u64) + 1;
    if file.take(budget).read_to_end(&mut bytes).is_err() {
        return ApiError::not_found(
            &request_id.0,
            "that attachment is recorded but cannot be read",
        )
        .into_response();
    }
    if bytes.len() > chat::MAX_ATTACHMENT_BYTES {
        return ApiError::not_found(
            &request_id.0,
            format!(
                "that attachment is larger than the {} bytes this route serves",
                chat::MAX_ATTACHMENT_BYTES
            ),
        )
        .into_response();
    }
    let media_type = chat::sniff_media_type(&bytes);
    // An image is inline, because the transcript shows it. Anything else is an
    // attachment, so a browser downloads an upload rather than executing it in
    // this origin. The name is stripped of the two characters that could end the
    // header, because a row is data and a header is not.
    let disposition = if media_type.starts_with("image/") {
        "inline"
    } else {
        "attachment"
    };
    let name: String = row
        .name
        .chars()
        .map(|character| {
            if character == '"' || character.is_control() {
                '_'
            } else {
                character
            }
        })
        .collect();
    (
        StatusCode::OK,
        [
            (header::CONTENT_TYPE, media_type.to_owned()),
            (
                header::CONTENT_DISPOSITION,
                format!("{disposition}; filename=\"{name}\""),
            ),
            (header::CACHE_CONTROL, "private, max-age=300".to_owned()),
            (header::X_CONTENT_TYPE_OPTIONS, "nosniff".to_owned()),
        ],
        bytes,
    )
        .into_response()
}

/// `GET /dashboard/chat/live` - watch the turn that is running in a conversation.
///
/// The page that sent the message is reading the response it posted, and that is
/// the only page that ever could. A tablet that suspends the browser mid-answer
/// drops that response, and what the operator came back to was a transcript row
/// still marked `streaming` with nothing arriving: a page that was told a turn
/// was writing it, and no way to see any of it. Reloading redrew the same page
/// from the same row and said the same nothing.
///
/// This is the second way in. One frame establishes where the turn is - the row,
/// its partial text, the calls already run and the round it is on - and every
/// frame after that is the same one the original page was receiving, because the
/// turn publishes to both. A page that arrives after the turn ended gets the
/// finished row and closes, so a reload is answered immediately rather than
/// waiting for a stream that will never carry anything again.
async fn chat_live(
    State(state): State<AppState>,
    Extension(request_id): Extension<RequestId>,
    headers: HeaderMap,
    axum::extract::Query(query): axum::extract::Query<BTreeMap<String, String>>,
) -> Response {
    if !session_valid(&state, &headers) {
        return no_dashboard_session(&headers, &request_id.0);
    }
    let db = state.engine.db().clone();
    let conversation =
        match chat::resolve_conversation(&db, query.get("conversation").map(String::as_str)) {
            Ok(conversation) => conversation,
            Err(error) => {
                return refusal(FormError::new(None, "chat_unreadable", error.to_string()));
            }
        };
    let transcript = match chat::load(&db, &conversation) {
        Ok(transcript) => transcript,
        Err(error) => {
            return refusal(FormError::new(None, "chat_unreadable", error.to_string()));
        }
    };
    // The newest answer, not the newest row: the operator's own message is the
    // last row until the turn writes something, and it is never the thing that is
    // streaming.
    let Some(answer) = transcript
        .iter()
        .rev()
        .find(|row| row.role == chat::Role::Assistant)
    else {
        return live_stream(vec![live_snapshot_frame(None)], None);
    };

    if answer.state == chat::State::Streaming {
        match state.live.running(&conversation) {
            // A row that no turn in this process is writing. It survived a task
            // that ended without settling it - a panic, or a provider call that
            // took the thread with it. Nothing will ever fill it in, so it is
            // failed here rather than left to render as a turn that never ends.
            // This is the same reading `fail_orphaned` takes at boot, taken at the
            // moment somebody asks instead of a process restart later.
            None => {
                let detail = "this turn stopped without finishing: nothing is running it, so \
                              reload to ask again";
                let _ = chat::fail(&db, &answer.id, "interrupted", detail);
                let settled = chat::load(&db, &conversation).ok();
                return live_stream(
                    vec![live_snapshot_frame(
                        settled.as_ref().and_then(|rows| rows.last()),
                    )],
                    None,
                );
            }
            Some(running) if running != answer.id => {
                // A newer turn own the conversation, so this older row is left
                // behind the same way. The page is told about the newer turn by
                // the next frame it asks for.
                let detail = "a later turn replaced this one before it finished";
                let _ = chat::fail(&db, &answer.id, "interrupted", detail);
            }
            Some(_) => {}
        }
    }

    // Where the page got to, when it is the browser reconnecting by itself after
    // a dropped socket: `EventSource` resends the last `id:` line this route gave
    // it. A page that was away long enough to fall past the ring is not handed a
    // partial replay - its own text is short by an unknown amount - so it is told
    // to re-read the row, which is the state a reload leaves it in.
    let after = match headers.get("last-event-id") {
        Some(value) => value.to_str().unwrap_or("").trim().parse::<u64>().ok(),
        None => None,
    };

    let watching = state.live.watch_after(&conversation, after);
    let Some(watch) = watching else {
        // Nothing is running: say what the row is and stop. A page that attached
        // late has the answer, and a stream that stays open to say nothing is how
        // the page learned to wait forever in the first place.
        return live_stream(vec![live_snapshot_frame(Some(answer))], None);
    };
    if after.is_some() {
        if watch.missed {
            // One frame, and the stream closes. The page's own text is short by an
            // unknown amount, so patching it would be guessing; it is told to ask
            // again instead, and the request it makes next carries no
            // `Last-Event-ID` - a fresh `EventSource` never does - so that one is
            // answered with the row.
            return live_stream(vec![SseEvent::default().event("resync").data("{}")], None);
        }
        // A page that named the frame it saw is caught up by the frames it missed
        // and nothing else. It is deliberately NOT given the snapshot: the page's
        // own text is the row as of its last frame plus every delta since, and
        // applying the row's body on top of a replay would count the tail twice.
        let first: Vec<SseEvent> = watch.replay.iter().map(live_frame).collect();
        return live_stream(first, Some(watch.frames));
    }
    live_stream(vec![live_snapshot_frame(Some(answer))], Some(watch.frames))
}

/// One published frame, as the page receives it.
///
/// The `id:` line is the frame's sequence. It is what makes a reconnecting page
/// able to say where it got to, and it is the only thing the daemon sends that
/// the browser remembers for it.
fn live_frame(frame: &std::sync::Arc<crate::web::live::Frame>) -> SseEvent {
    SseEvent::default()
        .id(frame.seq.to_string())
        .event(frame.event)
        .data(frame.data.to_string())
}

/// The frame that establishes where a turn is.
///
/// Deliberately the whole of what the page draws and nothing else: the partial
/// reply, the calls already run with the same rendering the live `tool` frame
/// carries, and the round count. A page that paints this is correct as of now,
/// and every frame after it is a change to that state.
fn live_snapshot_frame(answer: Option<&chat::Message>) -> SseEvent {
    let Some(answer) = answer else {
        return SseEvent::default()
            .event("snapshot")
            .data(serde_json::json!({ "id": null, "state": "idle" }).to_string());
    };
    let tools: Vec<serde_json::Value> = answer
        .tools
        .iter()
        .map(|record| {
            serde_json::json!({
                "name": record.name,
                "arguments": record.arguments,
                "output": record.output,
                "is_error": record.is_error,
                "term": crate::web::term::render(
                    &record.name,
                    &record.arguments,
                    &record.output,
                    record.is_error,
                ),
            })
        })
        .collect();
    SseEvent::default().event("snapshot").data(
        serde_json::json!({
            "id": answer.id,
            "state": answer.state.as_str(),
            "body": answer.body,
            "rounds": answer.rounds,
            "model": answer.model,
            "error_code": answer.error_code,
            "tools": tools,
        })
        .to_string(),
    )
}

/// One SSE response: the frames given now, then the turn's frames as they happen.
///
/// The same shape the streaming POST uses - an unbounded channel and a stream over
/// it - because it is the same problem: frames are produced by a task that is not
/// this request. The forwarding task ends when the page goes away or when the turn
/// does, and that is what closes the stream rather than leaving it open to say
/// nothing for as long as the tab lives.
fn live_stream(
    first: Vec<SseEvent>,
    frames: Option<tokio::sync::broadcast::Receiver<std::sync::Arc<crate::web::live::Frame>>>,
) -> Response {
    let (tx, rx) = tokio::sync::mpsc::unbounded_channel::<Result<SseEvent, Infallible>>();
    for event in first {
        let _ = tx.send(Ok(event));
    }
    if let Some(mut receiver) = frames {
        tokio::spawn(async move {
            loop {
                let event = match receiver.recv().await {
                    Ok(frame) => Some(live_frame(&frame)),
                    // A page that fell behind is not quietly missing frames: it
                    // is told to ask for the row again, which is the state a
                    // reload leaves it in.
                    Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => {
                        Some(SseEvent::default().event("resync").data("{}"))
                    }
                    // The turn ended and dropped the last sender, so there is
                    // nothing left to wait for. Closing here is what lets the page
                    // stop saying "streaming".
                    Err(tokio::sync::broadcast::error::RecvError::Closed) => None,
                };
                let Some(event) = event else { break };
                if tx.send(Ok(event)).is_err() {
                    // The page is gone. The turn carries on writing to the row.
                    break;
                }
            }
        });
    }
    Sse::new(UnboundedReceiverStream::new(rx))
        .keep_alive(SseKeepAlive::default())
        .into_response()
}

/// `GET /dashboard/chat/sessions.json`.
///
/// The rail is server-rendered, which means a conversation that gains its name
/// while the page is open has no way to appear until a reload. The streaming
/// script calls this after every turn and re-renders the list in place.
async fn chat_sessions(
    State(state): State<AppState>,
    Extension(request_id): Extension<RequestId>,
    headers: HeaderMap,
) -> Response {
    if !session_valid(&state, &headers) {
        return no_dashboard_session(&headers, &request_id.0);
    }
    // The rail is refreshed by the page's own script, so it resolves the offset
    // the same way the page did rather than carrying a second clock.
    let offset = crate::zone::offset_minutes(
        state.engine.db(),
        crate::zone::Zone::parse(
            state
                .engine
                .setting(crate::zone::SETTING_TIMEZONE)
                .ok()
                .flatten()
                .as_deref(),
        ),
    );
    // The order is stored, not passed: the page's own refresh fetches this route
    // with no parameters, and a chart that had to remember to send the mode would
    // re-sort itself back to the default after every turn.
    let sort = state.chrome().conversation_sort;
    let format = crate::zone::ClockFormat::parse(
        state
            .engine
            .setting(crate::zone::SETTING_CLOCK_FORMAT)
            .ok()
            .flatten()
            .as_deref(),
    );
    match chat::conversations_sorted(state.engine.db(), chat::SESSION_LIMIT, sort) {
        Ok(rows) => {
            // The rail draws the same headings the server does, so the payload
            // carries the grouping, not only the rows: a script that was handed a
            // flat list could only ever paint a flat rail.
            let projects: Vec<serde_json::Value> = crate::projects::list(state.engine.db())
                .unwrap_or_default()
                .into_iter()
                .map(|project| serde_json::json!({ "id": project.id, "name": project.name }))
                .collect();
            // `day` carries its headings, because the script draws the same rail
            // the server does: a flat list handed to a script could only ever
            // paint a flat rail.
            let days: Vec<serde_json::Value> = if sort == chat::ConversationSort::Day {
                chat::group_by_day(rows.clone(), offset, chat::today_on(offset))
                    .into_iter()
                    .map(|day| {
                        serde_json::json!({
                            "key": day.key,
                            "label": day.label,
                            "sessions": day
                                .conversations
                                .into_iter()
                                .map(|row| serde_json::json!({
                                    "id": row.id,
                                    "title": row.title,
                                    "stamp": crate::zone::clock_in_format(
                                        &row.updated_at,
                                        offset,
                                        format,
                                    ),
                                    "project_id": row.project_id,
                                }))
                                .collect::<Vec<_>>(),
                        })
                    })
                    .collect()
            } else {
                Vec::new()
            };
            let sessions: Vec<serde_json::Value> = rows
                .into_iter()
                .map(|row| {
                    serde_json::json!({
                        "id": row.id,
                        "title": row.title,
                        "stamp": crate::zone::clock_in_format(&row.updated_at, offset, format),
                        "project_id": row.project_id,
                    })
                })
                .collect();
            ok_json(serde_json::json!({
                "ok": true,
                "sort": sort.as_str(),
                "projects": projects,
                "sessions": sessions,
                "days": days,
            }))
        }
        Err(error) => ApiError::internal(
            request_id.0,
            format!("cannot read the conversation list: {error}"),
        )
        .into_response(),
    }
}

/// `POST /dashboard/chat/sort` - the rail's order, chosen from the rail.
///
/// One field, one stored row, then back to the page the select was on. The order
/// is a setting rather than a query parameter so the page's own live refresh -
/// which fetches `sessions.json` with no parameters at all - comes back in the
/// order the operator picked instead of re-sorting itself after every turn.
async fn chat_sort(
    State(state): State<AppState>,
    Extension(request_id): Extension<RequestId>,
    headers: HeaderMap,
    body: Body,
) -> Response {
    if !session_valid(&state, &headers) {
        return no_dashboard_session(&headers, &request_id.0);
    }
    let fields = match read_fields(&headers, body).await {
        Ok(fields) => fields,
        Err(error) => return refusal(error),
    };
    // An unknown value is refused rather than silently written: the reader falls
    // back to the default, so a typo that were stored would show up as the rail
    // quietly ignoring a choice the operator made twice.
    let raw = field(&fields, "sort");
    let sort = match chat::ConversationSort::ALL
        .into_iter()
        .find(|option| option.as_str() == raw)
    {
        Some(sort) => sort,
        None => {
            return refusal(FormError::new(
                Some("sort"),
                "sort_invalid",
                format!(
                    "{raw} is not a conversation order; accepted: {}",
                    chat::ConversationSort::ALL
                        .iter()
                        .map(|option| option.as_str())
                        .collect::<Vec<_>>()
                        .join(", ")
                ),
            ));
        }
    };
    let stored = sort.as_str();
    if let Err(error) =
        store::settings_put(state.engine.db(), chat::SETTING_CONVERSATION_SORT, stored)
    {
        return store_failure(&request_id.0, chat::SETTING_CONVERSATION_SORT, error);
    }
    if let Err(error) = state
        .engine
        .auth()
        .audit("loopback", "chat.sort", Some(stored))
    {
        return audit_failure(&request_id.0, "chat.sort", error);
    }
    // Back where the control was, with the order in the query so a reload of the
    // address bar states the same thing the rail just did.
    let back = local_path_from(&headers).unwrap_or_else(|| crate::admin::ROUTE_CHAT.to_owned());
    let sep = if back.contains('?') { '&' } else { '?' };
    see_other_to(format!("{back}{sep}sorted={stored}"))
}

/// `POST /dashboard/chat/new` - start a conversation and go to it.
async fn chat_new(
    State(state): State<AppState>,
    Extension(request_id): Extension<RequestId>,
    headers: HeaderMap,
) -> Response {
    if !session_valid(&state, &headers) {
        return no_dashboard_session(&headers, &request_id.0);
    }
    match chat::create_conversation(state.engine.db()) {
        Ok(id) => {
            // A new conversation is a new empty page, so the line under the
            // salutation is written again rather than carried over.
            let _ = crate::greeting::forget(state.engine.db());
            // And it starts on the default model. A model the phone pinned while
            // working in another chat belongs to that chat; letting it survive
            // into this one is how a new session used to open on the model the
            // old one happened to be running.
            clear_pending_model(&state);
            see_other_owned(conversation_path(&id))
        }
        Err(error) => refusal(FormError::new(None, "chat_write_failed", error.to_string())),
    }
}

/// `POST /dashboard/chat/{id}/delete` - drop a conversation and its transcript.
async fn chat_delete(
    State(state): State<AppState>,
    Extension(request_id): Extension<RequestId>,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> Response {
    if !session_valid(&state, &headers) {
        return no_dashboard_session(&headers, &request_id.0);
    }
    match chat::delete_conversation(state.engine.db(), &id) {
        Ok(removed) => {
            let _ = state.engine.auth().audit(
                "loopback",
                "chat.conversation_deleted",
                Some(&format!("{removed} messages")),
            );
            see_other(ROUTE_CHAT)
        }
        Err(error) => refusal(FormError::new(None, "chat_write_failed", error.to_string())),
    }
}

/// `POST /dashboard/projects` - name a project, then go back to the rail it
/// appears in.
///
/// The control that posts this is in the rail, and the rail is on the chat
/// surface, so that is where the browser returns: the form stays a form rather
/// than a JSON endpoint that happens to be rendered as one. A refusal is the chat
/// page back, with the message in the page's own live region, because the field
/// that failed is on that page.
async fn save_project(
    State(state): State<AppState>,
    Extension(request_id): Extension<RequestId>,
    headers: HeaderMap,
    body: Body,
) -> Response {
    let as_html = wants_html(&headers);
    if !session_valid(&state, &headers) {
        return no_dashboard_session(&headers, &request_id.0);
    }
    let fields = match read_fields(&headers, body).await {
        Ok(fields) => fields,
        Err(error) => return fail_chat(&state, as_html, None, error),
    };

    let name = field(&fields, "project_name").trim().to_owned();
    match crate::projects::create(state.engine.db(), &name) {
        Ok(id) => {
            if let Err(error) = state.engine.auth().audit(
                "loopback",
                "projects.created",
                Some(&format!("{name}; id={id}")),
            ) {
                return audit_failure(&request_id.0, "projects.created", error);
            }
            see_other(ROUTE_CHAT)
        }
        // A name that is blank, too long, or taken is the operator's to fix, so
        // it is a field error on the page that offered the field - not a 500 and
        // not a silent redirect that looks like it worked.
        Err(crate::db::DbError::InvalidProjectName { max }) => fail_chat(
            &state,
            as_html,
            None,
            FormError::new(
                Some("project_name"),
                "project_name_invalid",
                format!("a project name is 1 to {max} characters"),
            ),
        ),
        Err(crate::db::DbError::DuplicateProjectName { name }) => fail_chat(
            &state,
            as_html,
            None,
            FormError::new(
                Some("project_name"),
                "project_name_duplicate",
                format!("a project named `{name}` already exists"),
            ),
        ),
        Err(error) => store_failure(&request_id.0, "the project", error),
    }
}

/// `POST /dashboard/projects/assign` - file one conversation under a project, or
/// take it out of one.
///
/// An empty `project` field is the select's "No project" entry, which is a clear
/// rather than a missing value: a form that could only ever file conversations
/// would make a mistake permanent.
async fn save_project_assignment(
    State(state): State<AppState>,
    Extension(request_id): Extension<RequestId>,
    headers: HeaderMap,
    body: Body,
) -> Response {
    let as_html = wants_html(&headers);
    if !session_valid(&state, &headers) {
        return no_dashboard_session(&headers, &request_id.0);
    }
    let fields = match read_fields(&headers, body).await {
        Ok(fields) => fields,
        Err(error) => return fail_chat(&state, as_html, None, error),
    };

    let conversation = field(&fields, "conversation").trim().to_owned();
    if conversation.is_empty() {
        return fail_chat(
            &state,
            as_html,
            None,
            FormError::new(
                Some("conversation"),
                "conversation_missing",
                "the form did not name a conversation",
            ),
        );
    }
    let requested = field(&fields, "project").trim().to_owned();
    let project = if requested.is_empty() {
        None
    } else {
        Some(requested.as_str())
    };

    match crate::projects::assign(state.engine.db(), &conversation, project) {
        // One row was updated, or none was: nothing changed is not a success, and
        // saying so is the difference between a working form and one that lies.
        Ok(0) => fail_chat(
            &state,
            as_html,
            Some(&conversation),
            FormError::new(
                Some("project"),
                "project_assign_refused",
                "that conversation or that project is not one this daemon knows",
            ),
        ),
        Ok(_) => {
            let detail = match project {
                Some(id) => format!("{conversation}; project={id}"),
                None => format!("{conversation}; project=none"),
            };
            if let Err(error) =
                state
                    .engine
                    .auth()
                    .audit("loopback", "projects.assigned", Some(&detail))
            {
                return audit_failure(&request_id.0, "projects.assigned", error);
            }
            see_other(ROUTE_CHAT)
        }
        Err(error) => store_failure(&request_id.0, "the assignment", error),
    }
}

/// `POST /dashboard/settings/full-access`.
///
/// Turning it on requires the operator to type the word, because it is the one
/// switch that can hand a turn the whole host. Turning it off requires nothing:
/// a refusal should cost one click, not a ritual.
async fn save_full_access(
    State(state): State<AppState>,
    Extension(request_id): Extension<RequestId>,
    headers: HeaderMap,
    body: Body,
) -> Response {
    if !session_valid(&state, &headers) {
        return no_dashboard_session(&headers, &request_id.0);
    }
    let fields = match read_fields(&headers, body).await {
        Ok(fields) => fields,
        Err(error) => return refusal(error),
    };
    let stored_now = matches!(
        state.engine.setting(crate::onboarding::SETTING_ALLOW_FULL),
        Ok(Some(ref value)) if value.trim().eq_ignore_ascii_case("true")
    );

    if !stored_now {
        // Enabling: the typed word is the whole guard.
        if !field(&fields, "confirm")
            .trim()
            .eq_ignore_ascii_case("full")
        {
            return fail_settings(
                &state,
                wants_html(&headers),
                FormError::new(
                    Some("confirm"),
                    "confirm_required",
                    "type full to enable full host access; nothing was changed",
                ),
            );
        }
        if let Err(error) = state
            .engine
            .set_setting(crate::onboarding::SETTING_ALLOW_FULL, "true")
        {
            return fail_settings(
                &state,
                wants_html(&headers),
                FormError::new(None, "settings_unwritable", error.to_string()),
            );
        }
    } else if let Err(error) = state
        .engine
        .set_setting(crate::onboarding::SETTING_ALLOW_FULL, "false")
    {
        return fail_settings(
            &state,
            wants_html(&headers),
            FormError::new(None, "settings_unwritable", error.to_string()),
        );
    }

    // Revoking the switch also revokes the mode it enabled: leaving `full`
    // selected while the switch is off would mean the stored tuple disagrees with
    // the rule the next save enforces.
    if stored_now
        && let Ok(mut permissions) = state.engine.permissions()
        && permissions.sandbox_mode == crate::onboarding::SandboxMode::Full
    {
        permissions.sandbox_mode = crate::onboarding::SandboxMode::DEFAULT;
        let _ = state.engine.set_permissions(permissions);
    }

    let detail = if stored_now {
        "full host off"
    } else {
        "full host on"
    };
    if let Err(error) = state
        .engine
        .auth()
        .audit("loopback", "settings.full_access", Some(detail))
    {
        return audit_failure(&request_id.0, "settings.full_access", error);
    }
    see_other(ROUTE_SETTINGS)
}

/// The path of one conversation, built in one place.
fn conversation_path(id: &str) -> String {
    format!("/dashboard/chat/{id}")
}

/// A 303 to a path that was built at run time.
fn see_other_owned(location: String) -> Response {
    (
        StatusCode::SEE_OTHER,
        [(header::LOCATION, location.as_str())],
        Body::empty(),
    )
        .into_response()
}

// ---------------------------------------------------------------------------
// Slash commands
// ---------------------------------------------------------------------------

/// Answer a message that is a slash command.
///
/// The caller reaches this before a turn exists, so no provider is called and no
/// context is built: there is no turn for a command to spend a token on.
///
/// The answer is written as an assistant transcript row and the operator is
/// redirected to the conversation it belongs in. That is the same mechanism a
/// settled turn uses, so a command's result is read exactly like an answer: it
/// survives a refresh, it appears in the rail's transcript, and nothing had to
/// invent a second place to put it. `append` with [`chat::State::Complete`] says
/// the text is whole already, which it is.
///
/// When the request asked for the event stream the answer is framed as one
/// `command` event instead of a redirect, because a page that posted with `fetch`
/// never sees a 303: it would follow it internally and leave the operator looking
/// at the conversation the command has just left. `/new` is exactly that case, and
/// the frame carries the conversation the answer landed in so the page can move
/// to it without a second request.
///
/// A refusal is answered the same way rather than as a failed request. The command
/// was handled, and "that model id is not in the list" is the answer to it, not an
/// error in the form: the operator typed a command, and the transcript is where
/// the daemon speaks.
fn run_command(
    state: &AppState,
    requested: &str,
    command: &crate::commands::Command,
    request_id: &str,
    streamed: bool,
) -> Response {
    let db = state.engine.db().clone();
    // Resolved before the match: every command but `/new` answers into the
    // conversation the operator is looking at, and `/new` answers into the one it
    // has just created.
    let current = match chat::resolve_conversation(&db, Some(requested)) {
        Ok(conversation) => conversation,
        Err(error) => {
            return refusal(FormError::new(None, "chat_unreadable", error.to_string()));
        }
    };

    let answered = match crate::commands::immediate(command) {
        Some(crate::commands::Outcome::Reply(text)) => Ok((current.clone(), text)),
        Some(crate::commands::Outcome::Unsupported(name)) => {
            Ok((current.clone(), crate::commands::unsupported(&name)))
        }
        None => command_effect(state, &current, command),
    };
    let (conversation, text) = match answered {
        Ok(pair) => pair,
        Err(error) => return refusal(error),
    };

    // Recorded before the row is written, because a command that changed a
    // setting and was not recorded did not happen as far as this product is
    // concerned. The detail is the command itself, never the answer, so the audit
    // log stays a log of actions rather than a second transcript.
    if let Err(error) =
        state
            .engine
            .auth()
            .audit("loopback", "chat.command", Some(&command_detail(command)))
    {
        return audit_failure(request_id, "chat.command", error);
    }

    let _ = chat::touch_conversation(&db, &conversation);
    match chat::append(
        &db,
        &conversation,
        chat::Role::Assistant,
        &text,
        chat::State::Complete,
    ) {
        Ok(_) if streamed => command_frame(&conversation, &text),
        Ok(_) => see_other_owned(conversation_path(&conversation)),
        Err(error) => refusal(FormError::new(None, "chat_write_failed", error.to_string())),
    }
}

/// The one frame a command answers with on the event stream.
///
/// It carries the conversation and the text, which is everything the page needs
/// to say what happened and, for `/new`, to carry on in the conversation the
/// command created. `url` is the same path the plain form's redirect would have
/// gone to, so the script has one value to follow and the page has one shape.
fn command_frame(conversation: &str, text: &str) -> Response {
    let event = SseEvent::default().event("command").data(
        serde_json::json!({
            "conversation": conversation,
            "url": conversation_path(conversation),
            "text": text,
        })
        .to_string(),
    );
    let stream = tokio_stream::iter(vec![Ok::<SseEvent, Infallible>(event)]);
    Sse::new(stream)
        .keep_alive(SseKeepAlive::default())
        .into_response()
}

/// The audit detail for one command: the name and the argument it carried.
///
/// Bounded, because the argument is operator text and an audit row is not the
/// place for a paragraph.
fn command_detail(command: &crate::commands::Command) -> String {
    let argument: String = command.argument.chars().take(120).collect();
    if argument.is_empty() {
        format!("/{}", command.name)
    } else {
        format!("/{} {}", command.name, argument)
    }
}

/// The commands that read or write the store.
///
/// Each returns the conversation the answer belongs to and the text to write into
/// it. `Err` is reserved for a store that could not be read or written: a command
/// that refuses on its own terms ("that id is not in the list") is still an
/// answer, and it carries the reason in its own words.
fn command_effect(
    state: &AppState,
    current: &str,
    command: &crate::commands::Command,
) -> Result<(String, String), FormError> {
    match command.name.as_str() {
        // Same effect as the new-chat route: one new conversation, and the answer
        // lands in it, so the operator is looking at the empty transcript the
        // command promised.
        "new" => match chat::create_conversation(state.engine.db()) {
            Ok(id) => {
                let _ = crate::greeting::forget(state.engine.db());
                // The same rule as the rail's New chat button: a new
                // conversation starts on the default, not on a pin the phone
                // left behind for the chat it was in.
                clear_pending_model(state);
                Ok((
                    id,
                    "Started a new conversation, and this is it. The last one is untouched and \
                 still in the session list."
                        .to_owned(),
                ))
            }
            Err(error) => Err(FormError::new(None, "chat_write_failed", error.to_string())),
        },
        // The same clear the clear button runs, so there is one behaviour and not
        // two that drift.
        "clear" => match chat::clear(state.engine.db(), current) {
            Ok(removed) => Ok((
                current.to_owned(),
                format!(
                    "Cleared this conversation: {} removed. This line is the only one left in it.",
                    message_count(removed)
                ),
            )),
            Err(error) => Err(FormError::new(None, "chat_write_failed", error.to_string())),
        },
        "stop" => stop_turn(state, current),
        "model" => set_model(state, current, &command.argument),
        "memory" => set_memory(state, current, &command.argument),
        "goal" => set_goal(state, current, &command.argument),
        // Unreachable while `immediate` handles every name outside the list, and
        // answered honestly rather than with a panic if that ever changes.
        other => Ok((current.to_owned(), crate::commands::unsupported(other))),
    }
}

/// A count of transcript rows, for copy that has to read like a sentence.
fn message_count(count: usize) -> String {
    if count == 1 {
        "1 message".to_owned()
    } else {
        format!("{count} messages")
    }
}

/// Cancel a turn that is running in this conversation.
///
/// Two halves, and both are needed now.
///
/// The row half: a running turn is a row still marked `streaming`, read from the
/// database, and it is what the streaming task checks before it settles. Marking
/// it `cancelled` means the answer that is being written stops landing.
///
/// The turn half: the row being failed does not, on its own, stop a turn that is
/// in the middle of a provider round trip, so the running turn is also asked to
/// stop at its next boundary. That is the honest limit and this copy states it -
/// the provider request already streaming is not aborted mid-flight, because
/// `stream_chat` is one blocking call with no seam inside it to interrupt. What
/// stops, promptly, is everything after it: no further round trips, no further
/// tool calls, and no answer written.
fn stop_turn(state: &AppState, conversation: &str) -> Result<(String, String), FormError> {
    // Asked first, so a turn that finishes while this is running still sees it.
    let signalled = state.steering.stop(conversation);
    let db = state.engine.db();
    let running = match chat::streaming(db, conversation) {
        Ok(ids) => ids,
        Err(error) => return Err(FormError::new(None, "chat_unreadable", error.to_string())),
    };
    if running.is_empty() && !signalled {
        return Ok((
            conversation.to_owned(),
            "Nothing was running in this conversation, so there was nothing to stop.".to_owned(),
        ));
    }
    for id in &running {
        if let Err(error) = chat::fail(
            db,
            id,
            "cancelled",
            "Stopped by the operator before it finished.",
        ) {
            return Err(FormError::new(None, "chat_write_failed", error.to_string()));
        }
    }
    let stopped = match running.len() {
        // A signalled turn whose row is already gone is still the turn that was
        // running: the row is what the answer writes to, not what runs.
        0 | 1 => "the turn that was running".to_owned(),
        count => format!("the {} that were running", message_count(count)),
    };
    let limit = if signalled {
        " It stops at its next boundary: no further provider round trips, and no answer \
         written. The request already streaming is not interrupted."
    } else {
        " Its answer will not be written into the transcript."
    };
    Ok((
        conversation.to_owned(),
        format!("Stopped {stopped}.{limit}"),
    ))
}

/// Set the stored default model, if the id is one the endpoint published.
///
/// An id outside the list is refused by name and the stored model is left alone:
/// a default that silently changed to something the endpoint never offered would
/// fail on the next turn, which is the worst place to discover a typo.
fn set_model(
    state: &AppState,
    current: &str,
    argument: &str,
) -> Result<(String, String), FormError> {
    let id = argument.trim();
    if id.is_empty() {
        return Ok((
            current.to_owned(),
            "That needs a model id: /model <id>. The stored default was not changed.".to_owned(),
        ));
    }
    if id.len() > 200 {
        return Ok((
            current.to_owned(),
            "That model id is longer than any endpoint serves, so the stored default was not \
             changed."
                .to_owned(),
        ));
    }
    // A picker submits `provider/model`, so the prefix is split off before the
    // list is consulted: comparing the whole value against a catalogue keyed by
    // bare ids refused every correctly qualified pin from a provider other than
    // the one whose probe wrote the legacy list.
    let registry = chat::provider_registry(&state.engine).unwrap_or_default();
    let primary = state
        .engine
        .setting(crate::providers::SETTING_PRIMARY)
        .ok()
        .flatten()
        .unwrap_or_default();
    let choice = chat::split_model_value(id, &registry, &primary);
    let known = match state.engine.provider_catalog(&choice.provider_id) {
        Ok(known) => known,
        Err(error) => {
            return Err(FormError::new(
                None,
                "settings_unreadable",
                error.to_string(),
            ));
        }
    };
    // An unprobed provider publishes nothing, and an empty list means no check
    // rather than a refusal: the endpoint is the authority until it has spoken.
    if !known.is_empty() && !known.iter().any(|known| known == &choice.model) {
        return Ok((
            current.to_owned(),
            format!(
                "{id} is not in the model list {} returned, so the stored default was not \
                 changed. /model takes an id from that list.",
                choice.provider_id
            ),
        ));
    }
    match store::settings_put(state.engine.db(), SETTING_MODEL, id) {
        Ok(()) => Ok((
            current.to_owned(),
            format!("The stored default model is now {id}."),
        )),
        Err(error) => Err(FormError::new(
            None,
            "settings_write_failed",
            error.to_string(),
        )),
    }
}

/// Set the memory backend, refusing anything outside the four that exist.
///
/// Choosing `vault` without a directory is allowed and then reported: the setting
/// is the backend, not the path, and a host that has not given a path yet should
/// hear that from the answer rather than be told its command was invalid.
fn set_memory(
    state: &AppState,
    current: &str,
    argument: &str,
) -> Result<(String, String), FormError> {
    let backend = match crate::commands::memory_backend(argument) {
        Ok(backend) => backend,
        Err(refusal) => return Ok((current.to_owned(), refusal)),
    };
    if let Err(error) = store::settings_put(
        state.engine.db(),
        crate::memory::SETTING_BACKEND,
        backend.as_str(),
    ) {
        return Err(FormError::new(
            None,
            "settings_write_failed",
            error.to_string(),
        ));
    }
    let mut text = format!("The memory backend is now {}.", backend.as_str());
    if backend == crate::memory::Backend::Vault {
        let stored = state
            .engine
            .setting(crate::memory::SETTING_VAULT)
            .ok()
            .flatten()
            .unwrap_or_default();
        if stored.is_empty() || !std::path::Path::new(&stored).is_dir() {
            text.push_str(
                " No vault directory is set, so a turn will recall nothing until one is: set it \
                 on the settings page.",
            );
        }
    }
    Ok((current.to_owned(), text))
}

/// `/goal <objective>`, `/goal status`, `/goal stop` on the browser lane.
///
/// A goal is a property of the conversation the command was typed in, the way a slash command
/// is in every other harness: it is stored on that conversation's row, carried by that
/// conversation's turns, and invisible to every other one. `current` is that conversation. What
/// differs from the phone is what happens next: the device lane also starts the turn that begins
/// the work, and this lane does not, because a command here is answered before a turn exists. The
/// objective is stored, and the next message in this conversation is the one that carries it.
/// Saying so is better than letting the operator type a goal and watch nothing happen.
fn set_goal(
    state: &AppState,
    current: &str,
    argument: &str,
) -> Result<(String, String), FormError> {
    let argument = argument.trim();
    let write_failed = |error: crate::db::DbError| {
        FormError::new(None, "settings_write_failed", error.to_string())
    };
    match argument {
        "" | "status" => Ok((
            current.to_owned(),
            match crate::goal::stored(state.engine.db(), current) {
                Some(objective) => format!(
                    "Working toward: {objective}
This conversation carries it, except on a \
                     greeting. No other conversation does."
                ),
                None => {
                    "No goal is set in this conversation. `/goal <objective>` sets one.".to_owned()
                }
            },
        )),
        "stop" | "clear" => {
            crate::goal::clear(state.engine.db(), current).map_err(write_failed)?;
            Ok((
                current.to_owned(),
                "Goal cleared. This conversation no longer carries it.".to_owned(),
            ))
        }
        objective => {
            let length = objective.chars().count();
            if length > crate::goal::MAX_OBJECTIVE_CHARS {
                return Err(FormError::new(
                    Some("goal"),
                    "goal_too_long",
                    format!(
                        "the objective is {length} characters; the limit is {}",
                        crate::goal::MAX_OBJECTIVE_CHARS
                    ),
                ));
            }
            let stored =
                crate::goal::set(state.engine.db(), current, objective).map_err(write_failed)?;
            if !stored {
                return Ok((
                    current.to_owned(),
                    "There is no such conversation, so no goal was set.".to_owned(),
                ));
            }
            Ok((
                current.to_owned(),
                format!(
                    "Working toward: {objective}
Every message in this conversation from here \
                     carries it, and the turn is allowed a longer round budget. Other \
                     conversations are not affected. `/goal stop` clears it."
                ),
            ))
        }
    }
}

///
/// `POST /dashboard/chat/send`.
///
/// Two modes, one validation path. A browser that asked for the event stream gets
/// the answer as it arrives; a plain form post waits for the whole turn and comes
/// back to the transcript. The user's message is written before the provider is
/// touched, so a refused turn still shows what was asked and why.
async fn chat_send(
    State(state): State<AppState>,
    Extension(request_id): Extension<RequestId>,
    headers: HeaderMap,
    request: axum::extract::Request,
) -> Response {
    if !session_valid(&state, &headers) {
        return no_dashboard_session(&headers, &request_id.0);
    }
    // One route, two encodings: a plain form post (`curl -d`, a browser with no
    // script) and a multipart post that can carry a file. The browser's composer
    // always sends multipart once a file is chosen.
    let multipart = headers
        .get(header::CONTENT_TYPE)
        .and_then(|value| value.to_str().ok())
        .is_some_and(|value| {
            value
                .to_ascii_lowercase()
                .starts_with("multipart/form-data")
        });

    let (fields, files) = if multipart {
        match read_multipart_chat(state.clone(), request).await {
            Ok(pair) => pair,
            Err(error) => return fail_dashboard(&state, wants_html(&headers), error),
        }
    } else {
        let (parts, body) = request.into_parts();
        match read_fields_within(&parts.headers, body, chat::MAX_MESSAGE_BYTES * 4).await {
            Ok(fields) => (fields, Vec::new()),
            Err(error) => return fail_dashboard(&state, wants_html(&headers), error),
        }
    };
    // A file is a message in its own right, so an empty box is only a refusal
    // when nothing came with it. The row still needs words, and the words are
    // the files' names: that line is also what the conversation is named after.
    let text = match chat::accept_message(field(&fields, "message"), !files.is_empty()) {
        Ok(text) => text,
        Err(message) => {
            let error = FormError::new(Some("message"), "message_invalid", message);
            return fail_dashboard(&state, wants_html(&headers), error);
        }
    };
    let body_text = if text.is_empty() {
        chat::attachments_line(&files)
    } else {
        text.clone()
    };

    // One answer for both halves: the operator's stored switch wins over a
    // request header, because a page that says "do not stream" must not stream
    // just because a script asked nicely.
    let streaming = chat::streaming_enabled(
        state
            .engine
            .setting(chat::SETTING_STREAMING)
            .ok()
            .flatten()
            .as_deref(),
    );
    let wants_stream = wants_stream(&headers) && streaming;

    // A message that begins with a slash is a command, not a prompt. It is
    // dispatched here, before a turn is built and before the provider is even
    // read: a command has no turn to spend a token on, so the guarantee is
    // structural rather than a rule somebody has to remember.
    if let Some(command) = crate::commands::parse(&text) {
        return run_command(
            &state,
            field(&fields, "conversation"),
            &command,
            &request_id.0,
            wants_stream,
        );
    }

    // The provider is checked before anything is written: a daemon with no
    // endpoint has not accepted the message, so the transcript does not gain a
    // question that will never have an answer.
    let Some(config) = chat::turn_config(&state.engine).ok().flatten() else {
        let error = FormError::new(
            None,
            "provider_not_configured",
            "no provider is stored: set the endpoint, the key reference and the model on the settings page",
        );
        return fail_dashboard(&state, wants_html(&headers), error);
    };

    // Which model answers: the composer's choice when it sent one, otherwise the
    // stored default. A choice outside the probe's list is refused by name rather
    // than silently replaced, because a picker that lies about itself is worse
    // than one that is missing.
    let requested = field(&fields, "model").trim().to_owned();
    let model = match resolve_chat_model(
        &state,
        &requested,
        &config.model,
        field(&fields, "conversation"),
    ) {
        Ok(model) => model,
        Err(error) => return fail_dashboard(&state, wants_html(&headers), error),
    };
    // Automatic routing may point this turn at a different model for the kind of
    // work the message is. It refines the model resolved above and never
    // replaces an explicit pick: a model chosen in the composer is a decision,
    // and only the default - the conversation's record, or the stored pin - is
    // open to the routing layer. With nothing pinned for the intent, the route
    // hands back the model it was given, so an install that never touches the
    // routing settings answers exactly as it did before.
    let model = if requested.is_empty() {
        let route = chat::routed_turn(state.engine.db(), &body_text, &model);
        match route.model {
            Some(model) => {
                tracing::debug!(
                    intent = route.intent.as_str(),
                    reason = %route.reason,
                    model = %model,
                    "automatic routing chose this turn's model"
                );
                model
            }
            None => model,
        }
    } else {
        model
    };
    // The window belongs to the provider that serves the chosen model, not to
    // the primary: a `provider/model` pick on a second provider must claim that
    // provider's window, or the context meter lies about what the turn can hold.
    let bare = chat::split_model_value(
        &model,
        &chat::provider_registry(&state.engine).unwrap_or_default(),
        &state
            .engine
            .setting(crate::providers::SETTING_PRIMARY)
            .ok()
            .flatten()
            .unwrap_or_default(),
    );
    let context_window = state
        .engine
        .provider_contexts_for(&bare.provider_id)
        .ok()
        .and_then(|contexts| contexts.get(&bare.model).copied());

    let db = state.engine.db().clone();
    let conversation = match chat::resolve_conversation(&db, Some(field(&fields, "conversation"))) {
        Ok(conversation) => conversation,
        Err(error) => {
            return refusal(FormError::new(None, "chat_unreadable", error.to_string()));
        }
    };

    // One turn at a time, per conversation. The claim below is taken before the
    // first row is written, so two sends that arrive together cannot both start a
    // turn: one owns the conversation and the other is queued for it. That is what
    // a second message during streaming is - a steer, not a second turn.
    let mut steer_text = text.clone();
    // A file rides with a steer exactly the way it rides with a question: the
    // running turn cannot see its bytes, so it is told what came with the message.
    if !files.is_empty() {
        let described = chat::describe_attachments(&files);
        if !described.trim().is_empty() {
            steer_text.push_str("\n\n");
            steer_text.push_str(&described);
        }
    }
    let lease = match state.steering.claim(&conversation, &steer_text) {
        chat::Claim::Turn(lease) => lease,
        chat::Claim::Steered(waiting) => {
            // The operator's words are recorded either way. What changes is who
            // answers them: the turn that is already streaming, at its next
            // boundary, instead of a second turn starting behind it and billing
            // the same conversation twice.
            let steered = match chat::append(
                &db,
                &conversation,
                chat::Role::User,
                &body_text,
                chat::State::Complete,
            ) {
                Ok(id) => id,
                Err(error) => {
                    return refusal(FormError::new(None, "chat_write_failed", error.to_string()));
                }
            };
            let attachment_ids: Vec<String> = files.iter().map(|file| file.id.clone()).collect();
            let _ = chat::claim_attachments(&db, &conversation, &steered, &attachment_ids);
            let _ = chat::touch_conversation(&db, &conversation);
            // Recorded without the words, like every other chat audit row: a steer
            // is an action on a turn, and the transcript is not the audit log.
            let _ = state.engine.auth().audit(
                "loopback",
                "chat.steer",
                Some(&format!("queued={waiting}")),
            );
            // The normal redirect, to the page that now says a message is waiting
            // for the turn that is running in it.
            return see_other(ROUTE_CHAT);
        }
    };

    let question_id = match chat::append(
        &db,
        &conversation,
        chat::Role::User,
        &body_text,
        chat::State::Complete,
    ) {
        Ok(id) => id,
        Err(error) => {
            return refusal(FormError::new(None, "chat_write_failed", error.to_string()));
        }
    };
    // The files landed before the message existed. Now that it does, they are
    // claimed by it, so a reloaded transcript can say what went with the
    // question rather than showing a bare sentence.
    let attachment_ids: Vec<String> = files.iter().map(|file| file.id.clone()).collect();
    let _ = chat::claim_attachments(&db, &conversation, &question_id, &attachment_ids);

    // The assistant row exists before the first token, so a refresh mid-answer
    // shows the partial reply rather than nothing at all, and it carries the
    // model and window now so a half-finished row is still readable.
    let answer_id = match chat::append_answer(&db, &conversation, &model, context_window) {
        Ok(id) => id,
        Err(error) => return refusal(FormError::new(None, "chat_write_failed", error.to_string())),
    };
    // The turn may run on a model other than the stored default, so the turn
    // config is rebuilt with the chosen id.
    let mut config = config;
    if let Err(error) = chat::apply_model(&mut config, &state.engine, &model) {
        return refusal(FormError::new(
            None,
            "provider_unreadable",
            error.to_string(),
        ));
    }

    // The first question names the conversation, the model that answered it is
    // recorded on the conversation, and the rail bumps it to the top. The model is
    // written before the turn runs rather than after, so a page reloaded mid-answer
    // already shows the model this conversation is on.
    let _ = chat::name_from_first_message(&db, &conversation, &body_text);
    let _ = chat::set_conversation_model(&db, &conversation, &model);
    let _ = chat::touch_conversation(&db, &conversation);
    let transcript = match chat::load(&db, &conversation) {
        Ok(transcript) => transcript,
        Err(error) => return refusal(FormError::new(None, "chat_unreadable", error.to_string())),
    };
    // The window is sized against the context length the model actually
    // declared, not against a message count: twenty-four short exchanges leave a
    // million-token window empty, and twenty-four long ones with command output
    // in them overflow a 128K window and come back as a provider failure.
    let share_pct = crate::web::context::share(
        state
            .engine
            .setting(crate::web::context::SETTING_SHARE)
            .ok()
            .flatten()
            .as_deref(),
    );
    let plan = crate::web::context::plan(
        &transcript,
        &answer_id,
        context_window,
        share_pct,
        crate::web::context::overhead_reserve(&db),
    );
    let carried = crate::web::context::stored(&db, &conversation)
        .ok()
        .flatten();
    let mut history = chat::history_keeping(&transcript, &answer_id, plan.keep);
    // Turns the window leaves behind. With a compression role pinned they are
    // summarised into the prompt; without one they are dropped exactly as before.
    let dropped = chat::dropped_keeping(&transcript, &answer_id, plan.keep);
    let mut carried = carried;
    // A summary that covers rows the transcript no longer has is a claim about
    // a conversation nobody can read. Forget it and start again.
    if carried
        .as_ref()
        .is_some_and(|summary| summary.rows > dropped.len())
    {
        let _ = crate::web::context::clear(&db, &conversation);
        carried = None;
    }
    let compression = chat::aux_pinned_config(&state.engine, "compression")
        .ok()
        .flatten();
    let vision = chat::aux_pinned_config(&state.engine, "vision")
        .ok()
        .flatten();
    // Attachments ride after the question, as a second user message built for
    // this turn only: the transcript keeps what the operator typed, and the
    // model still learns what came with it.
    if !files.is_empty() {
        let described = chat::describe_attachments(&files);
        if !described.trim().is_empty() {
            history.push(core_runtime::provider::ChatMessage::text(
                core_runtime::provider::ChatRole::User,
                described,
            ));
        }
    }

    if !wants_stream {
        let task = spawn_turn(
            &state,
            config,
            TurnJob {
                conversation: conversation.clone(),
                question: text,
                answer_id,
                compression,
                vision,
                files: files.clone(),
                dropped,
                carried,
                history,
                context_budget: context_window.map(|window| window * u64::from(share_pct) / 100),
            },
            lease,
            None,
        );
        let _ = task.await;
        return see_other(ROUTE_CHAT);
    }

    let (tx, rx) = tokio::sync::mpsc::unbounded_channel::<Result<SseEvent, Infallible>>();
    spawn_turn(
        &state,
        config,
        TurnJob {
            conversation: conversation.clone(),
            question: text,
            answer_id,
            compression,
            vision,
            files: files.clone(),
            dropped,
            carried,
            history,
            context_budget: context_window.map(|window| window * u64::from(share_pct) / 100),
        },
        lease,
        Some(tx),
    );
    Sse::new(UnboundedReceiverStream::new(rx))
        .keep_alive(SseKeepAlive::default())
        .into_response()
}

/// Which model this turn runs on.
///
/// The picker's value when it sent one, checked against the probe's list so a
/// hand-crafted form cannot send a model the endpoint never offered; the stored
/// default otherwise. An empty value is the default, not an error: the plain form
/// posts no model field at all.
fn resolve_chat_model(
    state: &AppState,
    requested: &str,
    default_model: &str,
    conversation: &str,
) -> Result<String, FormError> {
    if requested.is_empty() {
        // Two chats, two providers. The composer sends nothing when the operator
        // did not touch the picker, and the picker used to be filled from the
        // daemon default, so every conversation answered on whichever model a
        // different tab had chosen last. The conversation's own record is the
        // answer: it is what this chat last ran on, and it falls back to the
        // default only for a chat that has never had a turn.
        // A recorded value goes through the catalogue before it is used: an id
        // like `deepseek/deepseek-v4.1-flash` is one CommandCode model whose
        // publisher happens to share a name with this daemon's `deepseek`
        // provider, and splitting it without asking the catalogues sends the turn
        // to api.deepseek.com asking for a model it does not serve.
        let recorded = crate::web::chat::conversation_model(state.engine.db(), conversation)
            .ok()
            .flatten();
        if let Some(recorded) = recorded {
            let registry = chat::provider_registry(&state.engine).unwrap_or_default();
            let primary = state
                .engine
                .setting(crate::providers::SETTING_PRIMARY)
                .ok()
                .flatten()
                .unwrap_or_default();
            return Ok(chat::qualify_with(
                &recorded,
                &registry,
                &primary,
                |provider, model| {
                    state
                        .engine
                        .provider_catalog(provider)
                        .is_ok_and(|catalogue| catalogue.iter().any(|id| id == model))
                },
            ));
        }
        return Ok(default_model.to_owned());
    }
    if requested.len() > 200 {
        return Err(FormError::new(
            Some("model"),
            "model_invalid",
            "that model id is longer than any endpoint serves",
        ));
    }
    let registry = chat::provider_registry(&state.engine).unwrap_or_default();
    let primary = state
        .engine
        .setting(crate::providers::SETTING_PRIMARY)
        .ok()
        .flatten()
        .unwrap_or_default();
    let choice = chat::split_model_value(requested, &registry, &primary);
    let known = state
        .engine
        .provider_catalog(&choice.provider_id)
        .unwrap_or_default();
    // No probe has run for this provider. The endpoint is the authority, so the
    // request is taken at face value rather than refused for want of a list.
    if known.is_empty() {
        return Ok(requested.to_owned());
    }
    if known.iter().any(|id| id == &choice.model) {
        Ok(requested.to_owned())
    } else {
        Err(FormError::new(
            Some("model"),
            "model_not_in_probe",
            format!(
                "`{}` is not in the model list {} returned, so no turn would answer",
                choice.model, choice.provider_id
            ),
        ))
    }
}

/// Read a chat form that may carry files.
///
/// Everything the composer needs fits in one multipart body, so the no-script
/// path is the same route: the browser posts `message`, `model`, `conversation`
/// and any number of `file` parts, up to the caps in [`chat`]. Each file is
/// written into the workspace before the turn runs, and the row that records it
/// is written here too, so a file on disk always has a row and a row always has
/// a file.
///
/// The part name is `file` whichever way it arrives: a browser picker names its
/// parts itself, and a script that appends several files under `file` is the same
/// shape. `files` is accepted as a spelling too, because a form that collects a
/// multiple picker naturally calls the field by its plural.
/// One multipart failure as the form the page can show.
///
/// Axum's own "length limit exceeded" is the default body ceiling, not a bad
/// form: saying so, with the number the daemon actually accepts, is the
/// difference between "try again" and "attach a smaller file".
fn multipart_failure(context: &str, error: impl std::fmt::Display) -> FormError {
    let text = error.to_string();
    if text.contains("length limit") {
        return FormError::new(
            Some("file"),
            "upload_too_large",
            format!(
                "that message is larger than the {} this daemon accepts in one send;                    attach fewer or smaller files",
                chat::human_bytes(CHAT_BODY_BYTES as u64)
            ),
        );
    }
    FormError::new(None, "upload_unreadable", format!("{context}: {text}"))
}

/// One file part, held in memory until the whole body has been read.
///
/// A part is written to the workspace only once every part in the body has
/// passed its cap. The first version wrote each file as it arrived and refused
/// the oversized one at the end, which left the files before it on disk and in
/// `chat_attachments` with no message to belong to - and left the operator
/// looking at a typed message that was never recorded anywhere. Bytes in memory
/// cost nothing to discard; a row and a file do.
struct PendingFile {
    /// The name it arrived with, before [`chat::safe_file_name`] touches it.
    original: String,
    bytes: Vec<u8>,
}

/// The whole body, read: the text fields and every file part that passed a cap.
///
/// Errors here mean nothing was written: no file, no row, no audit line. The
/// refusal sentences name the file that failed and the size a person reads, so
/// the operator can act on them.
async fn read_multipart_chat(
    state: AppState,
    request: axum::extract::Request,
) -> Result<
    (
        std::collections::BTreeMap<String, String>,
        Vec<chat::Attachment>,
    ),
    FormError,
> {
    let mut multipart = axum::extract::Multipart::from_request(request, &state)
        .await
        .map_err(|error| multipart_failure("the form did not parse as multipart", error))?;

    let mut fields = std::collections::BTreeMap::new();
    let mut pending: Vec<PendingFile> = Vec::new();
    let mut total_bytes = 0usize;
    while let Some(mut field) = multipart
        .next_field()
        .await
        .map_err(|error| multipart_failure("the form did not parse as multipart", error))?
    {
        let name = field.name().unwrap_or_default().to_owned();
        if name != "file" && name != "files" {
            let value = field
                .text()
                .await
                .map_err(|error| multipart_failure(&format!("field {name}"), error))?;
            fields.insert(name, value);
            continue;
        }
        // The cap is checked before the bytes are read, so a ninth file is
        // refused without first being written to memory.
        if pending.len() >= chat::MAX_ATTACHMENTS {
            return Err(FormError::new(
                Some("file"),
                "too_many_attachments",
                format!(
                    "a message may carry at most {} files; this one carries more",
                    chat::MAX_ATTACHMENTS
                ),
            ));
        }
        // A file part. An empty picker sends an empty part with no filename, and
        // that is "no attachment", not an error.
        let Some(original) = field.file_name().map(str::to_owned) else {
            while field
                .chunk()
                .await
                .map_err(|error| multipart_failure("file part", error))?
                .is_some()
            {}
            continue;
        };
        if original.trim().is_empty() {
            continue;
        }
        let mut bytes: Vec<u8> = Vec::new();
        while let Some(chunk) = field
            .chunk()
            .await
            .map_err(|error| multipart_failure("file part", error))?
        {
            if bytes.len() + chunk.len() > chat::MAX_ATTACHMENT_BYTES {
                return Err(FormError::new(
                    Some("file"),
                    "upload_too_large",
                    format!(
                        "{} is larger than the {} one attachment may be; send it in a message of its own or shrink it",
                        original.trim(),
                        chat::human_bytes(chat::MAX_ATTACHMENT_BYTES as u64)
                    ),
                ));
            }
            if total_bytes + bytes.len() + chunk.len() > chat::MAX_ATTACHMENT_TOTAL_BYTES {
                return Err(FormError::new(
                    Some("file"),
                    "upload_too_large",
                    format!(
                        "{} would take this message past the {} all its attachments together may be",
                        original.trim(),
                        chat::human_bytes(chat::MAX_ATTACHMENT_TOTAL_BYTES as u64)
                    ),
                ));
            }
            bytes.extend_from_slice(&chunk);
        }
        if bytes.is_empty() {
            continue;
        }
        total_bytes += bytes.len();
        pending.push(PendingFile { original, bytes });
    }

    // Every part passed. Now, and only now, the files land: a turn that is
    // refused from here on has nothing on disk to clean up, and a file that
    // cannot be written takes its own row with it.
    let mut files: Vec<chat::Attachment> = Vec::new();
    if pending.is_empty() {
        return Ok((fields, files));
    }
    let conversation = chat::resolve_conversation(
        state.engine.db(),
        Some(field_value(&fields, "conversation")),
    )
    .map_err(|error| FormError::new(None, "chat_unreadable", error.to_string()))?;
    let directory = state
        .engine
        .workspace_path()
        .map_err(|error| FormError::new(None, "workspace_unreadable", error.to_string()))?
        .join("uploads")
        .join(&conversation);
    std::fs::create_dir_all(&directory).map_err(|error| {
        FormError::new(
            None,
            "upload_write_failed",
            format!("cannot create {}: {error}", directory.display()),
        )
    })?;
    for PendingFile { original, bytes } in pending {
        let safe = chat::safe_file_name(&original);
        let id = uuid::Uuid::now_v7().to_string();
        let path = directory.join(format!("{id}-{safe}"));
        write_atomically(&path, &bytes).map_err(|error| {
            FormError::new(
                None,
                "upload_write_failed",
                format!("cannot write {}: {error}", path.display()),
            )
        })?;
        let attachment = chat::Attachment {
            id,
            name: safe,
            path: path.display().to_string(),
            size: bytes.len() as u64,
            media_type: Some(chat::sniff_media_type(&bytes).to_owned()),
        };
        chat::record_attachment(state.engine.db(), &conversation, &attachment)
            .map_err(|error| FormError::new(None, "chat_write_failed", error.to_string()))?;
        let _ = state.engine.auth().audit(
            "loopback",
            "chat.attachment",
            Some(&format!(
                "{} bytes, {}",
                attachment.size,
                attachment.media_type.as_deref().unwrap_or("unknown type")
            )),
        );
        files.push(attachment);
    }
    Ok((fields, files))
}

/// A field from a map, as a `&str` that outlives the call.
fn field_value<'a>(fields: &'a std::collections::BTreeMap<String, String>, name: &str) -> &'a str {
    fields.get(name).map(String::as_str).unwrap_or("")
}

/// `POST /dashboard/chat/mode`.
///
/// The composer's picker posts one field. Everything else in the permission
/// tuple is left exactly as it was, the same validator runs, and `full` is still
/// refused unless the switch allows it.
async fn chat_mode(
    State(state): State<AppState>,
    Extension(request_id): Extension<RequestId>,
    headers: HeaderMap,
    body: Body,
) -> Response {
    if !session_valid(&state, &headers) {
        return no_dashboard_session(&headers, &request_id.0);
    }
    let fields = match read_fields(&headers, body).await {
        Ok(fields) => fields,
        Err(error) => return refusal(error),
    };
    let current = match state.engine.permissions() {
        Ok(permissions) => permissions,
        Err(error) => return refusal(form_error(&error)),
    };
    let parsed = Permissions::validate_with(
        field(&fields, "sandbox_mode"),
        current.approval_policy.as_str(),
        current.autopilot_ceiling.as_str(),
        current.telemetry.as_str(),
        state.engine.paired_device_count().unwrap_or(0) > 0,
        state.engine.is_ready().unwrap_or(false),
        state.allow_full(),
    );
    let mut permissions = match parsed {
        Ok(permissions) => permissions,
        Err(error) => {
            return refusal(FormError::new(
                Some(error.field()),
                error.code(),
                error.to_string(),
            ));
        }
    };
    permissions.approval_policy = current.approval_policy;
    permissions.autopilot_ceiling = current.autopilot_ceiling;
    permissions.telemetry = current.telemetry;
    if let Err(error) = state.engine.set_permissions(permissions) {
        return refusal(form_error(&error));
    }
    let detail = format!(
        "{} -> {}",
        current.sandbox_mode.as_str(),
        permissions.sandbox_mode.as_str()
    );
    if let Err(error) = state
        .engine
        .auth()
        .audit("loopback", "chat.mode", Some(&detail))
    {
        return audit_failure(&request_id.0, "chat.mode", error);
    }
    ok_json(serde_json::json!({
        "ok": true,
        "sandbox_mode": permissions.sandbox_mode.as_str(),
    }))
}

/// `POST /dashboard/chat/clear`.
async fn chat_clear(
    State(state): State<AppState>,
    Extension(request_id): Extension<RequestId>,
    headers: HeaderMap,
    body: Body,
) -> Response {
    if !session_valid(&state, &headers) {
        return no_dashboard_session(&headers, &request_id.0);
    }
    let fields = match read_fields(&headers, body).await {
        Ok(fields) => fields,
        Err(error) => return refusal(error),
    };
    let db = state.engine.db();
    let conversation = match chat::resolve_conversation(db, Some(field(&fields, "conversation"))) {
        Ok(conversation) => conversation,
        Err(error) => {
            return refusal(FormError::new(None, "chat_unreadable", error.to_string()));
        }
    };
    match chat::clear(db, &conversation) {
        Ok(removed) => {
            // The summary described rows that no longer exist, so it goes with
            // them: a carried summary of a transcript nobody can read is a claim
            // the model would answer from and the operator cannot check.
            let _ = crate::web::context::clear(db, &conversation);
            if let Err(error) = state.engine.auth().audit(
                "loopback",
                "chat.cleared",
                Some(&format!("{removed} messages")),
            ) {
                return audit_failure(&request_id.0, "chat.cleared", error);
            }
            see_other(ROUTE_CHAT)
        }
        Err(error) => refusal(FormError::new(None, "chat_clear_failed", error.to_string())),
    }
}

/// `POST /dashboard/chat/compress` - summarise the settled history now.
///
/// The automatic trigger is a share of the model's window, so on a large-window model a
/// conversation someone actually types may never reach it. This is the manual path, and
/// it exists because otherwise the only way to compact early was to change the global
/// trigger for every conversation.
async fn chat_compress(
    State(state): State<AppState>,
    Extension(request_id): Extension<RequestId>,
    headers: HeaderMap,
    body: Body,
) -> Response {
    if !session_valid(&state, &headers) {
        return no_dashboard_session(&headers, &request_id.0);
    }
    let fields = match read_fields(&headers, body).await {
        Ok(fields) => fields,
        Err(error) => return refusal(error),
    };
    let db = state.engine.db();
    let conversation = match chat::resolve_conversation(db, Some(field(&fields, "conversation"))) {
        Ok(conversation) => conversation,
        Err(error) => {
            return refusal(FormError::new(None, "chat_unreadable", error.to_string()));
        }
    };
    let now = crate::auth::now();
    let health = crate::web::context::health(db, now);
    if !health.allowed() {
        return refusal(FormError::new(
            None,
            "compression_held",
            health.reason().to_owned(),
        ));
    }
    let compression = match chat::aux_pinned_config(&state.engine, "compression") {
        Ok(Some(config)) => config,
        Ok(None) => {
            return refusal(FormError::new(
                None,
                "compression_unconfigured",
                "no summariser is configured for compression".to_owned(),
            ));
        }
        Err(error) => {
            return refusal(FormError::new(
                None,
                "compression_failed",
                error.to_string(),
            ));
        }
    };
    let transcript = match chat::load(db, &conversation) {
        Ok(transcript) => transcript,
        Err(error) => return refusal(FormError::new(None, "chat_unreadable", error.to_string())),
    };
    // An explicit request summarises the settled history the operator is asking
    // about. The row-count cut left a conversation shorter than twenty-four rows
    // with nothing to summarise, which is the whole of a normal chat.
    let dropped = chat::dropped_keeping(&transcript, "", 0);
    if dropped.is_empty() {
        return refusal(FormError::new(
            None,
            "compression_nothing",
            "there is no settled history to summarise yet".to_owned(),
        ));
    }
    let carried = crate::web::context::stored(db, &conversation)
        .ok()
        .flatten();
    // Blocking call: it builds its own runtime, which panics on a runtime worker.
    let dropped_len = dropped.len();
    let summarised = tokio::task::spawn_blocking(move || {
        crate::web::context::compress(&compression, &dropped, carried.as_ref())
    })
    .await;
    let outcome = match summarised {
        Ok(outcome) => outcome,
        Err(error) => {
            return refusal(FormError::new(
                None,
                "compression_failed",
                format!("the summariser stopped: {error}"),
            ));
        }
    };
    match outcome {
        crate::web::context::Outcome::Fresh(summary) => {
            crate::web::context::record_success(db);
            if let Err(error) = crate::web::context::store(db, &conversation, &summary) {
                return refusal(FormError::new(
                    None,
                    "compression_failed",
                    error.to_string(),
                ));
            }
            if let Err(error) = state.engine.auth().audit(
                "loopback",
                "chat.compression",
                Some(&format!(
                    "explicit; dropped={}; covered={}; summary_chars={}",
                    dropped_len,
                    summary.rows,
                    summary.text.len()
                )),
            ) {
                return audit_failure(&request_id.0, "chat.compression", error);
            }
            see_other(ROUTE_CHAT)
        }
        crate::web::context::Outcome::NothingNew => refusal(FormError::new(
            None,
            "compression_nothing_new",
            "the existing summary already covers this history".to_owned(),
        )),
        crate::web::context::Outcome::Failed => {
            let waited = crate::web::context::record_failure(db, now);
            refusal(FormError::new(
                None,
                "compression_failed",
                format!("the summariser did not answer; cooling down {waited}s"),
            ))
        }
    }
}

/// `POST /dashboard/chat/answer`.
///
/// A `clarify` call leaves its turn blocked on the daemon, waiting on this. Three
/// shapes of answer arrive here: picked labels, picked labels plus a note, and
/// typed words with nothing picked. Anything else is refused by name, because a
/// settled question the turn never heard would leave it waiting until the hour
/// runs out.
async fn chat_answer(
    State(state): State<AppState>,
    Extension(request_id): Extension<RequestId>,
    headers: HeaderMap,
    body: Body,
) -> Response {
    if !session_valid(&state, &headers) {
        return no_dashboard_session(&headers, &request_id.0);
    }
    let fields = match read_fields(&headers, body).await {
        Ok(fields) => fields,
        Err(error) => return refusal(error),
    };
    let conversation = field(&fields, "conversation").trim().to_owned();
    if conversation.is_empty() {
        return refusal(FormError::new(
            Some("conversation"),
            "conversation_required",
            "an answer belongs to a conversation, and this one named none",
        ));
    }
    let question = field(&fields, "question").trim().to_owned();
    let question = if question.is_empty() {
        // The card knows which question it is; a client that did not repeat it
        // still gets a usable sentence rather than an empty quote.
        "the question".to_owned()
    } else {
        question
    };
    let note = field(&fields, "note").trim().to_owned();
    let labels: Vec<String> = field(&fields, "labels")
        .split('\u{1f}')
        .map(str::trim)
        .filter(|label| !label.is_empty())
        .map(str::to_owned)
        .collect();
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
        return refusal(FormError::new(
            Some("text"),
            "answer_empty",
            "an answer needs a picked choice or some words, and this one had neither",
        ));
    };

    let landed = state.clarify.answer(&conversation, answer.clone());
    let detail = format!(
        "conversation={conversation}; {}",
        if landed { "settled" } else { "nothing waiting" }
    );
    if let Err(error) = state
        .engine
        .auth()
        .audit("loopback", "chat.answer", Some(&detail))
    {
        return audit_failure(&request_id.0, "chat.answer", error);
    }
    if !landed {
        return refusal(FormError::new(
            None,
            "nothing_waiting",
            "this conversation is not waiting on a question: it was already answered, \
             timed out, or the turn has ended",
        ));
    }
    ok_json(serde_json::json!({
        "ok": true,
        "rendered": answer.render(),
    }))
}

/// Everything one turn needs that is already decided before it starts.
///
/// Grouped so the signature stays readable: a turn takes nine things, and nine
/// positional arguments is how a call site quietly passes the wrong one.
struct TurnJob {
    conversation: String,
    question: String,
    answer_id: String,
    compression: Option<chat::TurnConfig>,
    vision: Option<chat::TurnConfig>,
    files: Vec<chat::Attachment>,
    dropped: Vec<chat::Message>,
    /// The summary this conversation is already carrying, so a turn only pays for
    /// the rows that arrived since.
    carried: Option<crate::web::context::Summary>,
    history: Vec<core_runtime::provider::ChatMessage>,
    /// How many tokens this turn's prompt may occupy before the loop cuts tool
    /// results to fit, resolved from the window of the model that will answer.
    /// `None` when nobody probed one, which leaves the loop as it was.
    context_budget: Option<u64>,
}

/// Run one chat turn on its own thread, persisting the outcome.
///
/// The sink forwards each fragment to the channel when there is one, and the
/// final row is written before the terminal event is sent, so a browser that
/// reloads right after `done` reads the same text it just saw.
///
/// The lease is the conversation's claim while this turn runs, and the turn's ear
/// while it streams: it is moved into the blocking task so the entry lives exactly
/// as long as the turn does. Dropping it at the end of the task is what makes the
/// next message a turn of its own again.
/// Run one scheduled turn to completion, then settle its run row.
///
/// This is the same turn the composer starts: a fresh conversation named after
/// the schedule, the schedule's prompt as the question, one provider turn, and
/// the answer in the ordinary transcript. The run row records which conversation
/// got the answer and how the turn ended.
pub(crate) async fn run_scheduled(
    state: &AppState,
    schedule: crate::scheduler::Schedule,
    run_id: String,
) {
    let db = state.engine.db().clone();
    let outcome = run_one_turn(state, &schedule.prompt, &schedule.name).await;
    match outcome {
        TurnOutcome::NoProvider => {
            let _ = crate::scheduler::settle_run(
                &db,
                &schedule.id,
                &run_id,
                "refused",
                None,
                None,
                Some("no_provider"),
            );
        }
        TurnOutcome::Conversation {
            conversation,
            status,
            summary,
            error_code,
        } => {
            let _ = crate::scheduler::settle_run(
                &db,
                &schedule.id,
                &run_id,
                status,
                Some(&conversation),
                summary.as_deref(),
                error_code.as_deref(),
            );
            // The answer is written; now it goes somewhere. The result is recorded
            // beside the run rather than folded into its status: a run that
            // finished and failed to notify is both facts, and a page that shows
            // one cannot explain the other.
            let (delivered, note) = crate::delivery::deliver(
                state,
                &schedule,
                &run_id,
                &conversation,
                summary.as_deref(),
            )
            .await;
            let _ = crate::scheduler::record_delivery(&db, &run_id, &delivered, &note);
        }
    }
}

/// How one background turn ended.
pub(crate) enum TurnOutcome {
    /// No provider is configured, so no turn was started.
    NoProvider,
    /// A conversation exists and its answer row has a state.
    Conversation {
        /// The conversation the turn landed in.
        conversation: String,
        /// `ok` or `failed`.
        status: &'static str,
        /// The first line of the answer, when there was one.
        summary: Option<String>,
        /// The failure code, when the answer carries one.
        error_code: Option<String>,
    },
}

/// Run one prompt as one turn in a fresh conversation, and report how it ended.
///
/// This is the one place a background turn is started from: the schedule ticker
/// and the webhook receiver both call it, so neither can drift from the other
/// about what a turn is, what names its conversation, or when its answer counts as
/// settled. It writes no run row and delivers nothing: those are the caller's
/// bookkeeping, because a schedule run and a trigger fire are recorded in
/// different tables.
pub(crate) async fn run_one_turn(state: &AppState, prompt: &str, title: &str) -> TurnOutcome {
    let db = state.engine.db().clone();
    let Some(config) = chat::turn_config(&state.engine).ok().flatten() else {
        return TurnOutcome::NoProvider;
    };
    let model = config.model.clone();
    let context_window = state
        .engine
        .primary_provider_contexts()
        .ok()
        .and_then(|contexts| contexts.get(&model).copied());

    let conversation = match chat::create_conversation(&db) {
        Ok(id) => id,
        Err(_) => return TurnOutcome::NoProvider,
    };
    // The conversation is named after the row that started it, not after a
    // truncation of its prompt: that is what makes a background run findable in
    // the rail.
    let _ = chat::set_title(&db, &conversation, prompt, title);

    let _ = chat::append(
        &db,
        &conversation,
        chat::Role::User,
        prompt,
        chat::State::Complete,
    );
    let answer_id = match chat::append_answer(&db, &conversation, &model, context_window) {
        Ok(id) => id,
        Err(_) => return TurnOutcome::NoProvider,
    };
    let _ = chat::touch_conversation(&db, &conversation);

    let transcript = match chat::load(&db, &conversation) {
        Ok(rows) => rows,
        Err(_) => return TurnOutcome::NoProvider,
    };
    let history = chat::history(&transcript, &answer_id);
    let dropped = chat::dropped(&transcript, &answer_id);

    let lease = match state.steering.claim(&conversation, prompt) {
        chat::Claim::Turn(lease) => lease,
        chat::Claim::Steered(_) => return TurnOutcome::NoProvider,
    };

    let task = spawn_turn(
        state,
        config,
        TurnJob {
            conversation: conversation.clone(),
            question: prompt.to_owned(),
            answer_id: answer_id.clone(),
            compression: None,
            vision: None,
            files: Vec::new(),
            dropped,
            // A scheduled run starts a conversation of its own, so there is never
            // a summary to inherit and never a window to size against one.
            carried: None,
            history,
            // The schedule's own model, resolved the way the composer resolves
            // it, so a scheduled turn protects the same window a typed one does.
            context_budget: chat::context_budget_for(
                &state.engine,
                state
                    .engine
                    .setting(crate::web::context::SETTING_SHARE)
                    .ok()
                    .flatten()
                    .as_deref(),
            ),
        },
        lease,
        None,
    );
    if let Err(join) = task.await {
        let _ = join;
        return TurnOutcome::Conversation {
            conversation,
            status: "failed",
            summary: None,
            error_code: Some("join_error".to_owned()),
        };
    }

    // The turn already settled its answer row, so the outcome is read from what
    // the transcript now says rather than from a return value.
    let transcript = chat::load(&db, &conversation).unwrap_or_default();
    let answer = transcript.iter().find(|message| message.id == answer_id);
    let first_line = |body: &str| {
        let line: String = body
            .split_whitespace()
            .take(24)
            .collect::<Vec<_>>()
            .join(" ");
        if body.split_whitespace().count() > 24 {
            format!("{line}...")
        } else {
            line
        }
    };
    let (status, summary, error_code) = match answer {
        Some(message) if message.state == chat::State::Complete => {
            ("ok", Some(first_line(&message.body)), None)
        }
        Some(message) => (
            "failed",
            Some(first_line(&message.body)).filter(|text| !text.is_empty()),
            message.error_code.clone(),
        ),
        None => ("failed", None, Some("no_answer".to_owned())),
    };
    TurnOutcome::Conversation {
        conversation,
        status,
        summary,
        error_code,
    }
}

fn spawn_turn(
    state: &AppState,
    config: chat::TurnConfig,
    job: TurnJob,
    lease: chat::TurnLease,
    sender: Option<tokio::sync::mpsc::UnboundedSender<Result<SseEvent, Infallible>>>,
) -> tokio::task::JoinHandle<()> {
    let TurnJob {
        conversation,
        question,
        answer_id,
        compression,
        vision,
        files,
        dropped,
        carried,
        history,
        context_budget,
    } = job;
    let db = state.engine.db().clone();
    let persona = state.persona.clone();
    // The operator's stored soft cap, read here rather than inside the loop: the
    // loop serves four callers, and a setting read per round would be a database
    // read per round for a number that cannot change mid-turn.
    let soft_cap = crate::web::store::settings_get(&db, crate::budget::SETTING_SOFT_CAP)
        .ok()
        .flatten();
    // The sandbox is a boundary, so an unreadable workspace or permission row
    // falls back to the narrowest mode rather than to a permissive default.
    let memory: std::sync::Arc<crate::selfmemory::Access>;
    let sandbox = {
        let workspace = state
            .engine
            .workspace_path()
            .unwrap_or_else(|_| std::path::PathBuf::from("."));
        let mode = state
            .engine
            .permissions()
            .map(|permissions| permissions.sandbox_mode)
            .unwrap_or(crate::onboarding::permissions::SandboxMode::ReadOnly);
        // Background work is recorded against the daemon's own database and logs
        // under the workspace, so the desk needs both.
        let desk = std::sync::Arc::new(crate::process::Desk::new(db.clone(), &workspace));
        // The assistant's own notes live under the state directory, not the
        // workspace, so a restore of the workspace cannot lose them.
        memory = std::sync::Arc::new(
            crate::selfmemory::Access::new(&state.engine.paths().state_dir)
                .with_db(state.engine.db().clone())
                .with_turn(Some(&answer_id)),
        );
        crate::tools::Sandbox::new(workspace, mode)
            .with_processes(desk)
            .with_memory(std::sync::Arc::clone(&memory))
            // The coding harness the operator pointed at, when one is set. The
            // tool is offered and callable only when this resolves.
            .with_harness(crate::tools::harness::config(&db))
            // A delegated run is related back to the conversation and turn that
            // asked for it, so the monitor can say whose work it is.
            .with_turn_context(Some(conversation.clone()), Some(answer_id.clone()))
    };
    let mcp = state.mcp.clone();
    let approval_policy = state
        .engine
        .permissions()
        .map(|permissions| permissions.approval_policy)
        .unwrap_or(crate::onboarding::permissions::ApprovalPolicy::Ask);
    let show_tool_log = chat::show_tool_log(
        state
            .engine
            .setting(chat::SETTING_SHOW_TOOL_LOG)
            .ok()
            .flatten()
            .as_deref(),
    );
    let show_reasoning = chat::show_reasoning(
        state
            .engine
            .setting(chat::SETTING_SHOW_REASONING)
            .ok()
            .flatten()
            .as_deref(),
    );
    let tools_enabled = crate::tools::enabled(
        state
            .engine
            .setting(crate::tools::SETTING_TOOLS_ENABLED)
            .ok()
            .flatten()
            .as_deref(),
    );
    // A role on the primary is a no-op, so this is None unless the operator
    // pinned a model for naming conversations.
    let title_config = chat::aux_pinned_config(&state.engine, "title_generation")
        .ok()
        .flatten();
    let title_audit = state.engine.auth().clone();
    // The quota line is read after the turn from the gateway's own database, so
    // the path is resolved now, while the app state is still borrowable.
    let quota_db = crate::web::quota::show_quota(
        state
            .engine
            .setting(crate::web::quota::SETTING_SHOW_QUOTA)
            .ok()
            .flatten()
            .as_deref(),
    )
    .then(|| {
        crate::web::quota::gateway_db(
            state
                .engine
                .setting(crate::web::quota::SETTING_GATEWAY_DB)
                .ok()
                .flatten()
                .as_deref(),
        )
    })
    .flatten();
    let web_extract = chat::aux_pinned_config(&state.engine, "web_extract")
        .ok()
        .flatten();
    let approval_role = chat::aux_pinned_config(&state.engine, "approval")
        .ok()
        .flatten();
    let image = chat::aux_pinned_config(&state.engine, "image")
        .ok()
        .flatten();
    // A fallback is opt-in: unpinned means the role inherits the primary, and
    // `aux_pinned_config` returns None for that, so a turn fails as it always did.
    let fallback = chat::aux_pinned_config(&state.engine, "fallback")
        .ok()
        .flatten();
    // Read before the blocking task: the closure owns strings, not a borrow of
    // the app state.
    let memory_backend = crate::memory::backend(
        state
            .engine
            .setting(crate::memory::SETTING_BACKEND)
            .ok()
            .flatten()
            .as_deref(),
    );
    let memory_vault = state
        .engine
        .setting(crate::memory::SETTING_VAULT)
        .ok()
        .flatten();
    // The unit's PATH does not carry ~/.bun/bin, so the binary is resolved here
    // rather than trusted to the shell.
    let memory_gbrain = state
        .engine
        .setting(crate::memory::SETTING_GBRAIN_BIN)
        .ok()
        .flatten()
        .and_then(|configured| crate::memory::gbrain_binary(Some(&configured)))
        .or_else(|| crate::memory::gbrain_binary(None));
    // The same resolution for the OpenViking CLI: the unit's PATH does not carry
    // ~/.local/bin, where the uv-tool install lives.
    let memory_openviking = state
        .engine
        .setting(crate::memory::SETTING_OPENVIKING_BIN)
        .ok()
        .flatten()
        .and_then(|configured| crate::memory::openviking_binary(Some(&configured)))
        .or_else(|| crate::memory::openviking_binary(None));
    let tool_rounds = crate::tools::max_rounds(
        state
            .engine
            .setting(crate::tools::SETTING_TOOL_ROUNDS)
            .ok()
            .flatten()
            .as_deref(),
    );
    let goal_rounds_ceiling = crate::tools::goal_rounds_ceiling(
        state
            .engine
            .setting(crate::tools::SETTING_GOAL_ROUNDS_CEILING)
            .ok()
            .flatten()
            .as_deref(),
    );
    // The objective this turn carries, when one is set and the message is not
    // only a greeting. Both readings come from `crate::goal`, the same seam the
    // device lane uses, so a gate fixed once is fixed on both surfaces. The goal is the one
    // set on THIS conversation: another chat, a cron turn or a trigger never carries it.
    let goal = crate::goal::for_turn(state.engine.db(), Some(&conversation), &question);
    // The raise is conditional: an ordinary question keeps the operator's budget,
    // and only a message that names a long job is lifted, as far as the ceiling
    // setting allows. The goal block in the prompt is unchanged by this.
    let raise = crate::goal::wants_long_job(&question);
    let tool_rounds = crate::goal::rounds(tool_rounds, raise, goal_rounds_ceiling);
    let stored_enabled = state
        .engine
        .setting(crate::persona::SETTING_PERSONA_ENABLED)
        .ok()
        .flatten();
    // The skill library: the operator's own procedures, offered by name. Both
    // readings are taken before the blocking task, because the catalog is part of
    // the system prompt and the access is what answers a `read_skill` call. A
    // library that cannot be read yields no catalog and no tool: a turn still
    // answers, and the settings page is where the reason is stated.
    let skills_enabled = crate::skills::enabled(
        state
            .engine
            .setting(crate::skills::SETTING_ENABLED)
            .ok()
            .flatten()
            .as_deref(),
    );
    let skills_dir = state
        .engine
        .setting(crate::skills::SETTING_DIR)
        .ok()
        .flatten();
    // Ranked against this turn's message, so the digest is about the task in front
    // of the model rather than the operator's lifetime habits.
    let skills_catalog = crate::skills::catalog_for_query(
        &db,
        skills_enabled,
        skills_dir.as_deref(),
        Some(&question),
    );
    let skills = skills_catalog
        .is_some()
        .then(|| crate::skills::Access::new(db.clone(), skills_dir.clone()));
    // The standing roster: named agents a turn may hand work to, rendered for
    // the prompt as names and roles only. Read before the blocking task, like
    // the catalog; describe_for_prompt is empty when the roster is empty or
    // everything is off, and an empty roster means no prompt block at all.
    let roster_block = crate::roster::describe_for_prompt(&db)
        .ok()
        .filter(|text| !text.is_empty())
        .map(|text| {
            format!(
                "## Standing agents\n\n{text}\n\nDispatch to one with `dispatch_agent` \
                 and the `agent` field."
            )
        });
    // Read before the blocking task, like every other setting: the closure owns
    // strings, not a borrow of the app state.
    let agents_enabled = crate::subagents::enabled(
        state
            .engine
            .setting(crate::subagents::SETTING_AGENTS_ENABLED)
            .ok()
            .flatten()
            .as_deref(),
    );
    let index_enabled = tool_index_enabled(state.engine.db());
    // The parent's stream hears about every status change, so a live page can
    // recount the bar without polling. A plain form post has no channel and needs
    // none: the row in the database is the answer, and the next page load reads
    // it.
    //
    // Registered before the notify hook, because that hook is built to outlive the
    // borrow of the turn and needs a publisher of its own: a subagent that starts
    // while the page is suspended still has to reach the page that comes back.
    // Cloned before the blocking task starts: the registry is what a `clarify`
    // parks on, and the task outlives this borrow of the state.
    let clarify = std::sync::Arc::clone(&state.clarify);
    let live = state.live.begin(&conversation, &answer_id);
    let reporter = live.reporter();
    let notify_sender = sender.clone();
    let notify: crate::subagents::Notify =
        std::sync::Arc::new(move |report: &crate::subagents::Report<'_>| {
            reporter.publish("subagent", subagent_frame(report));
            send_terminal(&notify_sender, "subagent", subagent_frame(report));
        });

    tokio::task::spawn_blocking(move || {
        // Every frame the turn produces goes to the page that asked for it and to
        // every page watching the conversation. Both, always: a page that stayed
        // open is reading the response it posted, and a page that arrived late -
        // or one whose tablet suspended Safari mid-answer - is reading this. A
        // frame that reached one and not the other would make a live page and a
        // reloaded page disagree about the same turn.
        let emit = |event: &'static str, data: serde_json::Value| {
            live.publish(event, data.clone());
            send_terminal(&sender, event, data);
        };
        let system = match persona.load(stored_enabled.as_deref()) {
            Ok(text) => text,
            Err(error) => {
                let message = error.to_string();
                // The row says why. An empty body leaves the bubble with no text
                // in it, and the page that reloads later never saw the frame.
                let _ = chat::fail(&db, &answer_id, error.code(), &message);
                emit(
                    "error",
                    serde_json::json!({
                        "code": error.code(),
                        "message": message,
                    }),
                );
                return;
            }
        };

        // The only place a write can be stopped from reaching the filesystem.
        // `Never` runs in-sandbox work unattended; `Ask` parks every write that a
        // confined sandbox would refuse anyway. A queue that cannot be written
        // refuses the call rather than running it unapproved, because an
        // unrecordable policy is not permission.
        //
        // A full sandbox is the operator's own decision that a write is allowed
        // here, so it is not gated: asking again on every file was the permission
        // prompt nobody wanted, and a turn that needs a decision asks for it in
        // the transcript instead (PersonaConfig::ASKING), not in a parked queue.
        let mut gate = |call: &core_domain::ToolCall| -> chat::GateDecision {
            // A write, or any call into an MCP server: both are code the operator
            // installed acting on their behalf, so both wait under `ask`.
            let gated = call.name == "write_file"
                || crate::mcp::protocol::split_qualified(&call.name).is_some();
            let unconfined = sandbox.mode() == crate::onboarding::permissions::SandboxMode::Full;
            if !gated
                || unconfined
                || approval_policy == crate::onboarding::permissions::ApprovalPolicy::Never
            {
                return chat::GateDecision::Run;
            }
            // Advice before the row: the person deciding sees a reading, and the
            // reading is never what decides.
            let advice = approval_role.as_ref().and_then(|config| {
                chat::advise_approval(
                    config,
                    &call.name,
                    &call.arguments.to_string(),
                    sandbox.mode().as_str(),
                )
            });
            if approval_role.is_some() {
                let detail = match &advice {
                    Some(text) => text.clone(),
                    None => "no advice".to_owned(),
                };
                let _ = title_audit.audit("loopback", "chat.approval", Some(&detail));
            }
            match crate::approvals::queue(
                &db,
                &conversation,
                &call.name,
                &call.arguments,
                advice.as_deref(),
            ) {
                Ok(approval_id) => chat::GateDecision::Park { approval_id },
                Err(error) => chat::GateDecision::Refuse {
                    reason: format!(
                        "the approval queue is unavailable ({error}), so nothing was written"
                    ),
                },
            }
        };

        // The picture has to reach a model that can see, before the turn runs.
        let vision_note = vision
            .as_ref()
            .and_then(|config| chat::describe_images(config, &files));
        let images = files.iter().filter(|file| chat::is_image(file)).count();
        if vision.is_some() {
            let detail = match &vision_note {
                Some(text) => format!("images={}; description_chars={}", files.len(), text.len()),
                None => format!("images={}; no description", files.len()),
            };
            let _ = title_audit.audit("loopback", "chat.vision", Some(&detail));
        }
        // A picture that never reached a model used to vanish: the turn ran blind
        // and nobody was told. Now the operator hears it on the stream and the
        // model is told in the prompt, so neither pretends the image was seen.
        let vision_lost = images > 0 && vision_note.is_none();
        if vision_lost {
            let reason = match &vision {
                Some(config) => format!(
                    "the vision model ({}) did not describe the attached image - it may be rate limited",
                    config.model
                ),
                None => "no vision role is pinned, so the attached image was not read".to_owned(),
            };
            emit(
                "notice",
                serde_json::json!({ "code": "vision_unavailable", "message": reason }),
            );
        }
        let mut history = history;
        if vision_lost {
            history.push(core_runtime::provider::ChatMessage::text(
                core_runtime::provider::ChatRole::User,
                "The attached image could not be read by a vision model this turn. Say so \
                 rather than guessing at its contents."
                    .to_owned(),
            ));
        }
        if let Some(text) = &vision_note {
            history.push(core_runtime::provider::ChatMessage::text(
                core_runtime::provider::ChatRole::User,
                format!("What the vision model sees in the attached image:\n{text}"),
            ));
        }

        // What the daemon already knows, before it is asked to answer.
        //
        // Two lanes: the configured backend, which is the operator's curated store,
        // and the consolidated tier in the database, which no file mirrors. They
        // are merged rather than concatenated so a fact that reached both is one
        // line in the prompt, not two.
        let backend = memory_backend;
        let (external, recall_error) = crate::memory::recall_with(
            backend,
            memory_gbrain.as_deref(),
            memory_vault.as_deref().map(std::path::Path::new),
            memory_openviking.as_deref(),
            &question,
            crate::memory::MAX_RECALLS,
        );
        let lane_a = external.len();
        let consolidated = crate::memory::consolidated(&db, &question, crate::memory::MAX_RECALLS);
        let lane_b = consolidated.len();
        let recalls = crate::memory::merge(external, consolidated, crate::memory::MAX_RECALLS);
        let detail = crate::memory::recall_detail(
            backend.as_str(),
            recalls.len(),
            lane_a,
            lane_b,
            recall_error.as_deref(),
        );
        let _ = title_audit.audit("loopback", "memory.recall", Some(&detail));
        let recalled = crate::memory::render(&recalls);

        // The summary is an update, not a re-reading: what the conversation
        // already carries is sent back with only the rows that arrived since, and
        // a summary that already covers the whole tail costs nothing. That is the
        // bug this path exists to fix - every turn used to re-summarise the same
        // window and throw the result away.
        //
        // The breaker runs first. A summary model that is down used to be paid
        // for on every single turn: two failed calls and a "no summary" audit
        // row each time, forever, with nothing telling the operator that the
        // window was quietly overflowing. A cooldown makes the failure cost one
        // turn instead of every turn, and the reason is written down.
        let health = crate::web::context::health(&db, crate::auth::now());
        let summary = match (&compression, health.allowed()) {
            (Some(config), true) => {
                match crate::web::context::compress(config, &dropped, carried.as_ref()) {
                    crate::web::context::Outcome::Fresh(summary) => {
                        // A compaction that ran at all clears the failure side:
                        // the provider answered, whatever the summary is worth.
                        crate::web::context::record_success(&db);
                        Some(summary)
                    }
                    crate::web::context::Outcome::NothingNew => None,
                    crate::web::context::Outcome::Failed => {
                        let waited = crate::web::context::record_failure(&db, crate::auth::now());
                        let detail = format!(
                            "dropped={}; summary failed; cooling down {waited}s",
                            dropped.len()
                        );
                        let _ =
                            title_audit.audit("loopback", "chat.compression_failed", Some(&detail));
                        None
                    }
                }
            }
            _ => None,
        };
        // Recorded either way: a role that never lands must not look wired, and
        // a breaker that is holding must say so rather than look like a
        // conversation that happened to need no summary.
        if compression.is_some() {
            let detail = match (&summary, health.allowed()) {
                (Some(summary), _) => format!(
                    "dropped={}; covered={}; summary_chars={}",
                    dropped.len(),
                    summary.rows,
                    summary.text.len()
                ),
                (None, false) => format!("dropped={}; held: {}", dropped.len(), health.reason()),
                (None, true) => format!("dropped={}; no summary", dropped.len()),
            };
            let _ = title_audit.audit("loopback", "chat.compression", Some(&detail));
        }
        // Persisted before it is used, so the next turn inherits it. A write that
        // failed leaves this turn carrying the summary it just built and pays for
        // it again next time rather than dropping it silently.
        if let Some(summary) = &summary {
            let _ = crate::web::context::store(&db, &conversation, summary);
        }
        let carried = summary.or(carried);
        let system = match (
            system,
            if recalled.is_empty() {
                None
            } else {
                Some(recalled)
            },
        ) {
            (Some(system), Some(recalled)) => Some(format!("{system}\n\n{recalled}")),
            (None, Some(recalled)) => Some(recalled),
            (system, None) => system,
        };
        let system = match (system, carried) {
            (Some(system), Some(summary)) => Some(format!(
                "{system}\n\n{}",
                crate::web::context::carry(&summary)
            )),
            (None, Some(summary)) => Some(crate::web::context::carry(&summary)),
            (system, None) => system,
        };
        // The same budget line the phone turn gets, in the same words: the loop's
        // own notices only arrive at the end of the budget, and a turn that knows
        // its size can plan inside it.
        let system = match system {
            Some(system) => Some(format!("{system}\n\n{}", chat::budget_notice(tool_rounds))),
            None => Some(chat::budget_notice(tool_rounds)),
        };

        // What the assistant remembers about itself and the operator, rendered
        // once for this turn and never re-rendered: a block that changes mid-turn
        // would break the prompt prefix cache on every round.
        let system = match memory.block() {
            Some(block) => Some(match system {
                Some(system) => format!("{system}\n\n{block}"),
                None => block,
            }),
            None => system,
        };

        // The skill catalog rides at the end of the prompt: names, descriptions
        // and the instruction to read one before following it. Bodies are never
        // injected here - that is the whole point of `read_skill`.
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

        // What the page can draw, said to the model: a workspace path in
        // `![caption](path)` or `[name](path)` becomes a thumbnail or a chip.
        let system = crate::persona::PersonaConfig::with_capabilities(system);

        // The objective, appended last for the same reason the device lane puts it
        // last: a block the model reads first is the one it follows, and a goal set
        // an hour ago should not outrank the sentence the operator just typed.
        // `goal` is already `None` for a greeting, so this is where "Sup" stops
        // meaning "sweep the warehouse".
        let system = crate::goal::with_objective(system, goal.as_deref());
        let system = crate::goal::with_long_job_note(system, &question);

        // The dispatch surface, when this turn may dispatch at all. Both gates
        // are checked here and again in the turn: the operator's switch, and the
        // sandbox mode. A confined turn cannot spawn children, because a child
        // runs with the daemon's own reach and confinement that can be escaped by
        // proxy is not confinement.
        let desk = (agents_enabled
            && sandbox.mode() == crate::onboarding::permissions::SandboxMode::Full)
            .then(|| {
                crate::subagents::Desk::new(
                    db.clone(),
                    config.clone(),
                    system.clone(),
                    sandbox.workspace().to_path_buf(),
                    conversation.clone(),
                    Some(answer_id.clone()),
                )
                .with_notify(notify.clone())
            });

        // What the turn has produced so far, kept for two readers: the row, so a
        // page that reloads mid-answer sees the partial reply it used to see an
        // empty bubble in front of, and the run log, so the calls already run are
        // on screen without waiting for the turn to end.
        let mut streamed = String::new();
        let mut records: Vec<chat::ToolRecord> = Vec::new();
        let mut rounds = 0usize;
        let progress_key = live.answer().to_owned();
        let mut written_at = std::time::Instant::now();
        // Once a second, not once a token. A body write per fragment would put a
        // SQLite transaction between the model and the page for every few words,
        // and the only thing that has to be fresh is "this moved recently".
        const PROGRESS_EVERY: std::time::Duration = std::time::Duration::from_millis(900);
        let mut flush =
            |force: bool, streamed: &str, records: &[chat::ToolRecord], rounds: usize| {
                if !force && written_at.elapsed() < PROGRESS_EVERY {
                    return;
                }
                written_at = std::time::Instant::now();
                let _ = chat::progress(&db, &progress_key, streamed, records, rounds);
            };
        let mut sink = |part: chat::StreamPart<'_>| match part {
            chat::StreamPart::Text(fragment) => {
                streamed.push_str(fragment);
                emit("delta", serde_json::json!({ "text": fragment }));
                flush(false, &streamed, &records, rounds);
            }
            chat::StreamPart::Round {
                round,
                max_rounds,
                tools_allowed,
            } => {
                // The count is the round about to run, so a page can say which
                // one and whether the budget is still there. Stored as the rounds
                // completed, which is what the footer means by rounds.
                rounds = round.saturating_sub(1);
                emit(
                    "round",
                    serde_json::json!({
                        "round": round,
                        "max_rounds": max_rounds,
                        "tools_allowed": tools_allowed,
                    }),
                );
            }
            chat::StreamPart::Reasoning(fragment) => {
                // Switched off means not sent at all, so a disabled setting also
                // stops the reasoning leaving the daemon.
                if show_reasoning {
                    emit("reasoning", serde_json::json!({ "text": fragment }));
                }
            }
            chat::StreamPart::Tool {
                name,
                arguments,
                output,
                is_error,
                asked,
            } => {
                // The record is kept whether or not the log is shown: a page that
                // arrives after the turn needs to know what ran even when this
                // page was told not to draw it.
                records.push(chat::ToolRecord {
                    name: name.to_owned(),
                    arguments: arguments.to_owned(),
                    output: output.to_owned(),
                    is_error,
                    asked: asked.cloned(),
                });
                flush(true, &streamed, &records, rounds);
                // Behind its own switch, not the reasoning one. Off means the run
                // log is neither rendered nor streamed, so a disabled log does not
                // still ship command output to the browser.
                if show_tool_log {
                    // The window's own reading of the result, computed here so the
                    // streaming script and the rendered page cannot disagree about
                    // what a command printed. `output` still rides along: it is what
                    // the transcript stores, and a script that wanted the raw
                    // result should not have to reconstruct it.
                    let term = crate::web::term::render(name, arguments, output, is_error);
                    emit(
                        "tool",
                        serde_json::json!({
                            "name": name,
                            "arguments": arguments,
                            "output": output,
                            "is_error": is_error,
                            "term": term,
                        }),
                    );
                }
            }
            chat::StreamPart::Attached {
                id,
                name,
                size,
                media_type,
            } => {
                // A chip on the live bubble. The page renders chips from the
                // transcript it loads, and this bubble has not been loaded - which
                // is why a file the model attached only appeared after a reload.
                emit(
                    "attachment",
                    serde_json::json!({
                        "id": id,
                        "name": name,
                        "size": size,
                        "media_type": media_type,
                    }),
                );
            }
            chat::StreamPart::ToolStart { name, arguments } => {
                // What the turn is doing right now, said in the operator's own
                // words rather than in the tool's id. A settled call is a receipt
                // and stays in the run log; this frame exists only so the bubble
                // can say "Writing a file" while the file is being written.
                //
                // Behind the same switch as the log's own output, for the same
                // reason: with the run log off, a status line naming every call
                // would be the log by another name.
                if show_tool_log {
                    emit(
                        "working",
                        serde_json::json!({
                            "name": name,
                            "activity": crate::web::term::activity(name, arguments),
                        }),
                    );
                }
            }
            chat::StreamPart::ToolOutput { name, chunk } => {
                // The same switch as the finished call, for the same reason: a
                // log that is off must not stream a command's output either.
                if show_tool_log {
                    emit(
                        "tool_output",
                        serde_json::json!({ "name": name, "chunk": chunk }),
                    );
                }
            }
            chat::StreamPart::Approval {
                approval_id,
                tool,
                arguments,
                reason,
                created_at,
            } => {
                emit(
                    "turn.approval",
                    serde_json::json!({
                        "approval_id": approval_id,
                        "scope": tool,
                        "command": arguments,
                        "cwd": serde_json::Value::Null,
                        "reason": reason,
                        "created_at": created_at,
                        "deadline": serde_json::Value::Null,
                    }),
                );
            }
            chat::StreamPart::Asked { request } => {
                // Not behind the run log's switch: a question is not a tool
                // receipt, it is the turn asking the operator for something and
                // waiting. Hiding it would leave a turn that looks hung.
                emit(
                    "asked",
                    serde_json::json!({
                        "conversation": conversation,
                        "request": request,
                    }),
                );
            }
            chat::StreamPart::Elided { results } => {
                // Not behind the run log's switch, for the reason the question
                // is not: this is not a receipt, it is the turn saying its next
                // answer was produced from less than the tools returned. A
                // truncated answer nobody was told about reads as a wrong one.
                emit("elided", serde_json::json!({ "results": results }));
            }
        };
        // The turn's ear: the same lease that claims the conversation answers
        // what the operator typed while it runs. A `&mut dyn FnMut` closure rather
        // than a second copy of the loop, so the steer lands inside this turn.
        let mut poll = || lease.signal();
        // A turn asked by a page can ask back. The registry lives on the daemon,
        // so the route that answers the question is answering this thread.
        let ask = crate::web::clarify::Ask::new(clarify, conversation.clone());
        // A produced file has somewhere to land: this turn's own answer row.
        let attach = crate::web::attach::Target {
            db: db.clone(),
            conversation: conversation.clone(),
            answer: answer_id.clone(),
        };
        let started = std::time::Instant::now();
        // The transcript is answered inside the turn, so the route hands it the
        // database it already holds. Unlike the skill catalog there is no setting
        // to consult: the index either exists, because the migration ran, or the
        // search reports why it could not read.
        let search = crate::search::Access::new(db.clone());
        let (outcome, note) = chat::run_turn_resilient(
            &config,
            fallback.as_ref(),
            system,
            history,
            &sandbox,
            &mut gate,
            Some(&mcp),
            web_extract.as_ref(),
            image.as_ref(),
            desk.as_ref(),
            Some(&attach),
            skills.as_ref(),
            Some(&search),
            // The browser has no drain: a queued task written here would never
            // run, so the tool is not offered and the queue is absent.
            None,
            chat::TurnSettings {
                tools: tools_enabled,
                max_rounds: tool_rounds,
                wall_clock: std::time::Duration::from_secs(
                    crate::tools::DEFAULT_TURN_WALL_CLOCK_SECS,
                ),
                agents: agents_enabled,
                index: index_enabled,
                // The same window this route already sized the history against,
                // so the loop cuts results at the boundary the transcript was
                // built to. Resolved from the model the composer picked, not the
                // primary, because those are not always the same provider.
                context_budget,
                // The database and the conversation this turn writes into. The
                // browser has no queue sink, and the budget read must not depend
                // on one.
                db: Some(db.clone()),
                conversation: Some(conversation.clone()),
                soft_cap,
            },
            Some(&ask),
            &mut poll,
            &mut sink,
        );
        // Say what the fallback did, in the audit and on the stream. A retry is
        // an operator-visible fact: the answer that follows did not come from the
        // model the composer asked for.
        let answered_model = match &note {
            chat::ResilientNote::Retried {
                primary_model,
                primary_code,
                model,
            } => {
                let _ = title_audit.audit(
                    "loopback",
                    "chat.fallback",
                    Some(&format!(
                        "primary={primary_model}; primary_code={primary_code}; fallback={model}"
                    )),
                );
                emit(
                    "notice",
                    serde_json::json!({
                        "code": "fallback",
                        "message": format!(
                            "the primary model failed ({primary_code}); retrying with {model}"
                        ),
                    }),
                );
                Some(model.clone())
            }
            chat::ResilientNote::FallbackUnusable(reason) => {
                let _ = title_audit.audit(
                    "loopback",
                    "chat.fallback",
                    Some(&format!("unusable; {reason}")),
                );
                None
            }
            chat::ResilientNote::Primary => None,
        };
        let duration_ms = started.elapsed().as_millis().min(u128::from(u64::MAX)) as u64;
        drop(sink);
        // Anything still waiting had no round left to join, and is said out loud
        // rather than dropped. It is a race measured in microseconds, and the row
        // it already wrote stays in the transcript.
        let stranded = lease.drain();

        match outcome {
            Ok(turn) => {
                // The row is the record, so its state decides whether this answer
                // belongs in the transcript. `/stop` marks a running row failed,
                // and settling over that would replace the operator's decision
                // with the answer they already cancelled. Only a definite "no
                // longer streaming" stops the write: a read that failed leaves the
                // answer to land, because losing a finished turn to a transient
                // read error is the worse of the two failures.
                if matches!(chat::still_streaming(&db, &answer_id), Ok(false)) {
                    emit(
                        "error",
                        serde_json::json!({
                            "code": "cancelled",
                            "message": "the operator stopped this turn, so its answer was not written",
                        }),
                    );
                    send_stranded(&sender, &stranded);
                    return;
                }
                let usage = turn.usage;
                let accounting = chat::Accounting {
                    prompt_tokens: usage.input_tokens(),
                    completion_tokens: usage.output_tokens(),
                    cached_tokens: usage.cache_read_tokens(),
                    duration_ms: Some(duration_ms),
                    rounds: Some(turn.rounds as u64),
                    context_tokens: turn.context_tokens,
                    // Recorded, not just announced. The live notice says the
                    // budget ended this reply; without this the fact dies with
                    // the page and a reload shows a six thousand word answer
                    // under "100 rounds" with nothing saying it was cut off.
                    capped: Some(turn.capped),
                    // The other fact, and a different one: the engine stopped
                    // this turn early and the model wrote the answer. A row can
                    // carry neither, one, or the other, never both.
                    wrapped_up: Some(turn.wrapped_up),
                };
                let raw = serde_json::to_value(usage).ok();
                let _ = chat::settle(
                    &db,
                    &answer_id,
                    &turn.text,
                    Some(&turn.reasoning),
                    &turn.tools,
                    raw.as_ref(),
                    accounting,
                );
                // A fallback answer is badged with the model that produced it,
                // not the primary that failed. The transcript is the record.
                let model = answered_model.as_deref().unwrap_or(&config.model);
                let _ = chat::set_model(&db, &answer_id, model);
                let quota = quota_db
                    .as_deref()
                    .and_then(|path| crate::web::quota::read(path, model));
                if let Some(quota) = &quota {
                    let _ = chat::set_quota(&db, &answer_id, quota);
                }
                // A turn the budget ended says so before the done frame. The
                // notice exists because the flag itself is easy to miss: the reply
                // is a real reply, and an operator reading one would not otherwise
                // know that the model was cut off rather than finished.
                if turn.capped {
                    emit(
                        "notice",
                        serde_json::json!({
                            "code": "turn_capped",
                            "message": format!(
                                "This turn hit its tool budget ({} rounds), so the answer above \
                                 was forced rather than finished. Send it again to continue.",
                                accounting.rounds.unwrap_or(0)
                            ),
                        }),
                    );
                }
                // The turn's dollar cost, or nothing when the operator has not
                // declared a price for this model. Resolved before the frame so
                // the `json!` body stays a value, and so the same figure is
                // available to anything else that publishes this turn.
                let (turn_tool_calls, turn_skill_calls) = chat::tool_and_skill_counts(&turn.tools);
                let turn_tool_list = chat::tool_usage(&turn.tools);
                let turn_skill_list = chat::skill_usage(&turn.tools);
                let turn_cost_usd = {
                    let prices = crate::web::pricing::prices_for(
                        &db,
                        crate::web::store::settings_get(&db, crate::web::pricing::SETTING_PRICES)
                            .ok()
                            .flatten()
                            .as_deref(),
                    );
                    match crate::web::pricing::cost_of(
                        model,
                        accounting.prompt_tokens,
                        accounting.completion_tokens,
                        accounting.cached_tokens,
                        &prices,
                    ) {
                        crate::web::pricing::Cost::Amount(amount) => Some(amount),
                        crate::web::pricing::Cost::Unpriced => None,
                    }
                };
                emit(
                    "done",
                    serde_json::json!({
                        "id": answer_id,
                        "text": turn.text,
                        "reasoning": turn.reasoning,
                        "model": model,
                        "prompt_tokens": accounting.prompt_tokens,
                        "completion_tokens": accounting.completion_tokens,
                        "cached_tokens": accounting.cached_tokens,
                        "duration_ms": accounting.duration_ms,
                        "rounds": accounting.rounds,
                        "context_tokens": accounting.context_tokens,
                        "capped": turn.capped,
                        "quota": quota.as_ref().map(crate::web::quota::Quota::line),
                        // The same receipt the phone's `done` frame carries, so
                        // a client that decodes one shape reads every surface.
                        "accounting": {
                            "model": model,
                            "prompt_tokens": accounting.prompt_tokens,
                            "completion_tokens": accounting.completion_tokens,
                            "cached_tokens": accounting.cached_tokens,
                            "duration_ms": accounting.duration_ms,
                            "rounds": accounting.rounds,
                            "context_tokens": accounting.context_tokens,
                            // No `context_window` here: this handler never
                            // resolves one, and the browser's transcript
                            // payload already sends it per row. The phone's
                            // frame carries it because its row read has the
                            // column in hand. Stating it here would mean a
                            // second lookup for a figure this surface does not
                            // draw from the frame.
                            "cost_usd": turn_cost_usd,
                            // Tools that ran, and how many of those were skill
                            // reads. `turn.tools` is in hand here, so this is
                            // the same list the transcript row will store.
                            "tool_calls": turn_tool_calls,
                            "skill_calls": turn_skill_calls,
                            "tool_list": turn_tool_list,
                            "skill_list": turn_skill_list,
                        },
                    }),
                );
                // Rename only after the operator already has the answer: a title
                // is a nicety and must never sit between them and the reply.
                if let Some(config) = &title_config {
                    let suggested = chat::suggest_title(config, &question, &turn.text);
                    let renamed = suggested.as_deref().and_then(|title| {
                        chat::set_title(&db, &conversation, &question, title)
                            .ok()
                            .map(|rows| (title, rows))
                    });
                    // Recorded either way: a role that never lands is exactly the
                    // kind of quiet no-op this platform refuses to ship.
                    let detail = match &renamed {
                        Some((title, rows)) => format!("title=`{title}`; rows={rows}"),
                        None => "no title suggested".to_owned(),
                    };
                    let _ = title_audit.audit("loopback", "chat.title", Some(&detail));
                }
                send_stranded(&sender, &stranded);
            }
            Err((code, message)) => {
                // A limit is the one failure the operator can act on by waiting,
                // so it says how long. The row keeps the reason in its body when
                // nothing streamed, so a reload shows the same sentence instead of
                // an empty failed bubble.
                let wait = (code == "rate_limit")
                    .then(|| core_runtime::provider::classify::reset_after_secs(&message))
                    .flatten();
                let quota = quota_db
                    .as_deref()
                    .and_then(|path| crate::web::quota::read(path, &config.model));
                let resets = wait
                    .or_else(|| quota.as_ref().and_then(|quota| quota.resets_in_secs))
                    .map(crate::web::quota::human_wait);
                let shown = match (&code[..], &resets) {
                    ("rate_limit", Some(wait)) => {
                        format!(
                            "Rate or usage limit on {} - resets in {wait}. {message}",
                            config.model
                        )
                    }
                    ("rate_limit", None) => {
                        format!("Rate or usage limit on {}. {message}", config.model)
                    }
                    _ => message.clone(),
                };
                let body = if streamed.trim().is_empty() {
                    shown.clone()
                } else {
                    format!("{streamed}\n\n[{shown}]")
                };
                let _ = chat::fail(&db, &answer_id, &code, &body);
                if let Some(quota) = &quota {
                    let _ = chat::set_quota(&db, &answer_id, quota);
                }
                let _ = title_audit.audit(
                    "loopback",
                    "chat.failed",
                    Some(&format!("code={code}; model={}", config.model)),
                );
                emit(
                    "error",
                    serde_json::json!({
                        "code": code,
                        "message": shown,
                        "resets_in": resets,
                        "quota": quota.as_ref().map(crate::web::quota::Quota::line),
                    }),
                );
                send_stranded(&sender, &stranded);
            }
        }
    })
}

/// Tell the page about a steer that lost the race with the end of its turn.
///
/// The loop checks for a steer at its last boundary and then writes the answer, so
/// a message sent in between has no round left to join. That is microseconds, and
/// it is still reported: an operator who typed something is owed the fact that it
/// did not land, rather than a message that quietly disappears.
fn send_stranded(
    sender: &Option<tokio::sync::mpsc::UnboundedSender<Result<SseEvent, Infallible>>>,
    stranded: &[String],
) {
    if stranded.is_empty() {
        return;
    }
    let message = if stranded.len() == 1 {
        "A steering message arrived after the turn had finished, so nothing applied it. \
         Send it again and it starts a turn of its own."
            .to_owned()
    } else {
        format!(
            "{} steering messages arrived after the turn had finished, so nothing applied \
             them. Send them again and they start a turn of their own.",
            stranded.len()
        )
    };
    send_terminal(
        sender,
        "notice",
        serde_json::json!({ "code": "steer_not_applied", "message": message }),
    );
}

/// One event, when somebody is listening. A plain form post has no channel and
/// needs none: the row in the database is the answer.
fn send_terminal(
    sender: &Option<tokio::sync::mpsc::UnboundedSender<Result<SseEvent, Infallible>>>,
    event: &str,
    data: serde_json::Value,
) {
    if let Some(sender) = sender {
        let _ = sender.send(Ok(SseEvent::default().event(event).data(data.to_string())));
    }
}

/// The `subagent` frame a live page recounts the bar from.
///
/// Three fields, because three is what the bar needs: the id to match the row,
/// the label to show before a reload, and the status to count. The result is not
/// in the frame: it is in the row, and a live page that wanted it would have to
/// re-render the control anyway, which is what the next page load does.
pub(crate) fn subagent_frame(report: &crate::subagents::Report<'_>) -> serde_json::Value {
    serde_json::json!({
        "id": report.id,
        "label": report.label,
        "status": report.status,
    })
}

// ---------------------------------------------------------------------------
// Wallpaper
// ---------------------------------------------------------------------------

/// `POST /dashboard/settings/wallpaper`.
async fn save_wallpaper(
    State(state): State<AppState>,
    Extension(request_id): Extension<RequestId>,
    headers: HeaderMap,
    body: Body,
) -> Response {
    if !session_valid(&state, &headers) {
        return no_dashboard_session(&headers, &request_id.0);
    }
    let fields = match read_fields(&headers, body).await {
        Ok(fields) => fields,
        Err(error) => return fail_settings(&state, wants_html(&headers), error),
    };
    let choice = field(&fields, "wallpaper");
    if !wallpaper::Preset::is_storable(choice) {
        return fail_settings(
            &state,
            wants_html(&headers),
            FormError::new(
                Some("wallpaper"),
                "wallpaper_unknown",
                format!("`{choice}` is not a wallpaper this build knows"),
            ),
        );
    }
    if choice == wallpaper::CUSTOM && !wallpaper::custom_file(state.engine.paths()).is_file() {
        return fail_settings(
            &state,
            wants_html(&headers),
            FormError::new(
                Some("wallpaper"),
                "wallpaper_not_uploaded",
                "there is no custom image yet: upload one first, then choose it",
            ),
        );
    }
    if let Err(error) = state
        .engine
        .set_setting(wallpaper::SETTING_WALLPAPER, choice)
    {
        return fail_settings(
            &state,
            wants_html(&headers),
            FormError::new(None, "settings_unwritable", error.to_string()),
        );
    }
    if let Err(error) = state
        .engine
        .auth()
        .audit("loopback", "settings.wallpaper", Some(choice))
    {
        return audit_failure(&request_id.0, "settings.wallpaper", error);
    }
    see_other(ROUTE_SETTINGS)
}

/// `POST /dashboard/settings/wallpaper/image`.
///
/// The bytes are checked, not the label: only PNG, JPEG and WebP pass, and the
/// file is written to a temporary name and renamed, so a half-uploaded image is
/// never served.
async fn upload_wallpaper(
    State(state): State<AppState>,
    Extension(request_id): Extension<RequestId>,
    headers: HeaderMap,
    mut multipart: Multipart,
) -> Response {
    if !session_valid(&state, &headers) {
        return no_dashboard_session(&headers, &request_id.0);
    }

    let mut bytes: Vec<u8> = Vec::new();
    let mut declared: Option<String> = None;
    loop {
        let next = match multipart.next_field().await {
            Ok(next) => next,
            Err(error) => {
                return fail_settings(
                    &state,
                    wants_html(&headers),
                    FormError::new(
                        None,
                        "upload_unreadable",
                        format!("the upload did not parse: {error}"),
                    ),
                );
            }
        };
        let Some(mut field) = next else { break };
        if field.name() != Some("image") {
            continue;
        }
        declared = field.file_name().map(str::to_owned);
        while let Some(chunk) = match field.chunk().await {
            Ok(chunk) => chunk,
            Err(error) => {
                return fail_settings(
                    &state,
                    wants_html(&headers),
                    FormError::new(
                        None,
                        "upload_unreadable",
                        format!("the upload did not parse: {error}"),
                    ),
                );
            }
        } {
            if bytes.len() + chunk.len() > wallpaper::MAX_UPLOAD_BYTES {
                return fail_settings(
                    &state,
                    wants_html(&headers),
                    FormError::new(
                        Some("image"),
                        "upload_too_large",
                        format!(
                            "the image must be under {} bytes",
                            wallpaper::MAX_UPLOAD_BYTES
                        ),
                    ),
                );
            }
            bytes.extend_from_slice(&chunk);
        }
    }

    if bytes.is_empty() {
        return fail_settings(
            &state,
            wants_html(&headers),
            FormError::new(Some("image"), "upload_empty", "choose an image first"),
        );
    }
    let Some(media_type) = wallpaper::sniff_image(&bytes) else {
        return fail_settings(
            &state,
            wants_html(&headers),
            FormError::new(
                Some("image"),
                "upload_not_an_image",
                "that is not a PNG, JPEG or WebP image; SVG is refused on purpose",
            ),
        );
    };

    let target = wallpaper::custom_file(state.engine.paths());
    let written = write_atomically(&target, &bytes);
    if let Err(error) = written {
        return fail_settings(
            &state,
            wants_html(&headers),
            FormError::new(None, "upload_write_failed", error.to_string()),
        );
    }
    let _ = state
        .engine
        .set_setting(wallpaper::SETTING_CUSTOM_TYPE, media_type);
    let _ = state
        .engine
        .set_setting(wallpaper::SETTING_WALLPAPER, wallpaper::CUSTOM);
    let detail = format!(
        "{media_type}, {} bytes, {}",
        bytes.len(),
        declared.as_deref().unwrap_or("unnamed")
    );
    if let Err(error) =
        state
            .engine
            .auth()
            .audit("loopback", "settings.wallpaper_image", Some(&detail))
    {
        return audit_failure(&request_id.0, "settings.wallpaper_image", error);
    }
    see_other(ROUTE_SETTINGS)
}

/// Write a file beside its destination and rename it into place.
pub(crate) fn write_atomically(
    target: &std::path::Path,
    bytes: &[u8],
) -> Result<(), std::io::Error> {
    let temporary = target.with_extension("upload");
    std::fs::write(&temporary, bytes)?;
    std::fs::rename(&temporary, target)?;
    Ok(())
}

/// `GET /static/wallpaper/{name}`: the presets, and the uploaded image.
///
/// Served before the ready gate, like the stylesheet, because a backdrop is part
/// of the page rather than part of the dashboard.
pub async fn wallpaper_file(State(state): State<AppState>, Path(name): Path<String>) -> Response {
    if name == wallpaper::CUSTOM {
        let stored = state
            .engine
            .setting(wallpaper::SETTING_CUSTOM_TYPE)
            .ok()
            .flatten()
            .unwrap_or_else(|| "image/png".to_owned());
        let media_type = match stored.as_str() {
            "image/jpeg" | "image/webp" => stored,
            _ => "image/png".to_owned(),
        };
        return match std::fs::read(wallpaper::custom_file(state.engine.paths())) {
            Ok(bytes) => (
                StatusCode::OK,
                [
                    (header::CONTENT_TYPE, media_type),
                    (header::CACHE_CONTROL, "no-cache".to_owned()),
                ],
                bytes,
            )
                .into_response(),
            // A selection with no file behind it is not a 500: the page falls back
            // to the default, and this is the honest answer to a direct request.
            Err(_) => ApiError::not_found(
                "wallpaper".to_owned(),
                "no uploaded wallpaper exists at /static/wallpaper/custom",
            )
            .into_response(),
        };
    }

    if let Some(id) = name
        .strip_suffix(".jpg")
        .or_else(|| name.strip_suffix(".jpeg"))
    {
        return match wallpaper::raster(id) {
            Some(raster) => (
                StatusCode::OK,
                [
                    (header::CONTENT_TYPE, raster.media_type.to_owned()),
                    (header::CACHE_CONTROL, "public, max-age=86400".to_owned()),
                ],
                raster.bytes,
            )
                .into_response(),
            None => ApiError::not_found(
                name.clone(),
                "that wallpaper does not exist; the image presets are served as .jpg",
            )
            .into_response(),
        };
    }

    let id = name.strip_suffix(".svg").unwrap_or(&name);
    match wallpaper::svg(id) {
        Some(svg) => (
            StatusCode::OK,
            [
                (header::CONTENT_TYPE, "image/svg+xml".to_owned()),
                (header::CACHE_CONTROL, "public, max-age=86400".to_owned()),
            ],
            svg,
        )
            .into_response(),
        None => ApiError::not_found(
            name.clone(),
            "that wallpaper does not exist; presets are served as .jpg or .svg",
        )
        .into_response(),
    }
}

/// `POST /dashboard/settings/schedules` - create, toggle and delete schedules.
async fn save_schedules(
    State(state): State<AppState>,
    Extension(request_id): Extension<RequestId>,
    headers: HeaderMap,
    body: Body,
) -> Response {
    let as_html = wants_html(&headers);
    if !session_valid(&state, &headers) {
        return no_dashboard_session(&headers, &request_id.0);
    }
    let fields = match read_fields(&headers, body).await {
        Ok(fields) => fields,
        Err(error) => return fail_settings(&state, as_html, error),
    };
    let db = state.engine.db();
    let offset = crate::zone::Zone::parse(
        state
            .engine
            .setting(crate::zone::SETTING_TIMEZONE)
            .ok()
            .flatten()
            .as_deref(),
    );
    let modifier = offset.modifier();
    let offset = crate::scheduler::local_offset(db, &modifier);

    let action = field(&fields, "schedules_action").trim();
    match action {
        "create" => {
            let name = field(&fields, "schedule_name").trim().to_owned();
            let cron = field(&fields, "schedule_cron").trim().to_owned();
            let prompt = field(&fields, "schedule_prompt").trim().to_owned();
            let id = match crate::scheduler::create(db, &name, &cron, &prompt, offset) {
                Ok(id) => id,
                Err(error) => {
                    return fail_settings(
                        &state,
                        as_html,
                        FormError::new(
                            Some("schedule_name"),
                            "schedule_invalid",
                            error.to_string(),
                        ),
                    );
                }
            };
            // Delivery is part of creating the schedule, not a second trip: a
            // schedule that fires into nowhere is the defect this release fixes.
            let channel = field(&fields, "schedule_deliver").trim().to_owned();
            if !channel.is_empty()
                && let Err(error) = crate::scheduler::set_deliver(db, &id, &channel)
            {
                return fail_settings(
                    &state,
                    as_html,
                    FormError::new(
                        Some("schedule_deliver"),
                        "schedule_invalid",
                        error.to_string(),
                    ),
                );
            }
            let _ = state.engine.auth().audit(
                "loopback",
                "settings.schedules",
                Some(&format!("create id={id}")),
            );
        }
        "toggle" => {
            let id = field(&fields, "schedule_id").trim().to_owned();
            let on = flag(&fields, "schedule_enabled");
            match crate::scheduler::set_enabled(db, &id, on, offset) {
                Ok(()) => {}
                Err(error) => {
                    return fail_settings(
                        &state,
                        as_html,
                        FormError::new(Some("schedule_id"), "schedule_invalid", error.to_string()),
                    );
                }
            }
            let _ = state.engine.auth().audit(
                "loopback",
                "settings.schedules",
                Some(&format!("toggle id={id} on={on}")),
            );
        }
        "retry" => {
            let id = field(&fields, "schedule_id").trim().to_owned();
            let Some(schedule) = crate::scheduler::get(db, &id).ok().flatten() else {
                return fail_settings(
                    &state,
                    as_html,
                    FormError::new(Some("schedule_id"), "schedule_invalid", "no such schedule"),
                );
            };
            let Some((run_id, conversation, summary)) =
                crate::scheduler::last_finished_run(db, &id).ok().flatten()
            else {
                return fail_settings(
                    &state,
                    as_html,
                    FormError::new(
                        Some("schedule_id"),
                        "schedule_invalid",
                        "that schedule has no finished run to deliver",
                    ),
                );
            };
            // The answer is already written and paid for; only the delivery is
            // retried, against the same run row, so the page shows the new outcome.
            let (delivered, note) = crate::delivery::deliver(
                &state,
                &schedule,
                &run_id,
                conversation.as_deref().unwrap_or_default(),
                summary.as_deref(),
            )
            .await;
            let _ = crate::scheduler::record_delivery(db, &run_id, &delivered, &note);
            let _ = state.engine.auth().audit(
                "loopback",
                "settings.schedules",
                Some(&format!("retry id={id} run={run_id} delivered={delivered}")),
            );
        }
        "delete" => {
            let id = field(&fields, "schedule_id").trim().to_owned();
            match crate::scheduler::delete(db, &id) {
                Ok(()) => {}
                Err(error) => {
                    return fail_settings(
                        &state,
                        as_html,
                        FormError::new(Some("schedule_id"), "schedule_invalid", error.to_string()),
                    );
                }
            }
            let _ = state.engine.auth().audit(
                "loopback",
                "settings.schedules",
                Some(&format!("delete id={id}")),
            );
        }
        "switch" => {
            let on = flag(&fields, "schedules_enabled");
            if let Err(error) = store::settings_put(
                db,
                crate::scheduler::SETTING_ENABLED,
                if on { "true" } else { "false" },
            ) {
                return store_failure(&request_id.0, crate::scheduler::SETTING_ENABLED, error);
            }
            let _ = state.engine.auth().audit(
                "loopback",
                "settings.schedules",
                Some(if on { "on" } else { "off" }),
            );
        }
        _ => {
            return fail_settings(
                &state,
                as_html,
                FormError::new(
                    Some("schedules_action"),
                    "schedule_invalid",
                    "unknown schedules action",
                ),
            );
        }
    }
    see_other(SAVED_SCHEDULES)
}

/// `POST /dashboard/settings/skills` - the library switch, directory and per-skill toggles.
async fn save_skills(
    State(state): State<AppState>,
    Extension(request_id): Extension<RequestId>,
    headers: HeaderMap,
    body: Body,
) -> Response {
    let as_html = wants_html(&headers);
    if !session_valid(&state, &headers) {
        return no_dashboard_session(&headers, &request_id.0);
    }
    let fields = match read_fields(&headers, body).await {
        Ok(fields) => fields,
        Err(error) => return fail_settings(&state, as_html, error),
    };
    let db = state.engine.db();
    let enabled = flag(&fields, "skills_enabled");
    if let Err(error) = store::settings_put(
        db,
        crate::skills::SETTING_ENABLED,
        if enabled { "true" } else { "false" },
    ) {
        return store_failure(&request_id.0, crate::skills::SETTING_ENABLED, error);
    }
    let dir = field(&fields, "skills_dir").trim().to_owned();
    if let Err(error) = store::settings_put(db, crate::skills::SETTING_DIR, &dir) {
        return store_failure(&request_id.0, crate::skills::SETTING_DIR, error);
    }
    // A per-skill toggle carries `skills.<key>` as its field name, so every
    // submission writes the switches the library actually lists.
    let stored_dir = if dir.is_empty() {
        None
    } else {
        Some(dir.as_str())
    };
    if let Ok((skills, _)) = crate::skills::list(db, stored_dir) {
        for skill in &skills {
            let key = crate::skills::setting_key(&skill.key);
            if fields.contains_key(&key) {
                let on = flag(&fields, &key);
                if let Err(error) = store::settings_put(db, &key, if on { "true" } else { "false" })
                {
                    return store_failure(&request_id.0, &key, error);
                }
            }
        }
    }
    if let Err(error) = state.engine.auth().audit(
        "loopback",
        "settings.skills",
        Some(if enabled { "on" } else { "off" }),
    ) {
        return audit_failure(&request_id.0, "settings.skills", error);
    }
    see_other(SAVED_SKILLS)
}

// ---------------------------------------------------------------------------
// Accounts: the two presses
// ---------------------------------------------------------------------------

/// `POST /dashboard/settings/accounts/connect` - start a browser login.
///
/// A session is required, and so is a form post: starting a login is a state
/// change, so it is not something a link can do on a page load and not something
/// an unauthenticated caller can do at all.
///
/// The answer is a 303 back to Settings in both cases, with the panel stating what
/// happened. On success the row carries the authorize URL as a link, because the
/// daemon cannot know whether a browser is on this host: a headless box has none,
/// and the operator is already looking at this page through one.
async fn connect_account(
    State(state): State<AppState>,
    Extension(request_id): Extension<RequestId>,
    headers: HeaderMap,
    body: Body,
) -> Response {
    let as_html = wants_html(&headers);
    if !session_valid(&state, &headers) {
        return no_dashboard_session(&headers, &request_id.0);
    }
    let fields = match read_fields(&headers, body).await {
        Ok(fields) => fields,
        Err(error) => return fail_settings(&state, as_html, error),
    };
    let provider = match crate::web::accounts::provider_from(field(&fields, "account_provider")) {
        Ok(provider) => provider,
        Err(reason) => {
            return fail_settings(
                &state,
                as_html,
                FormError::new(Some("account_provider"), "account_provider_invalid", reason),
            );
        }
    };
    match crate::web::accounts::start(&state.oauth, provider).await {
        crate::web::accounts::Started::Ready { url, .. } => {
            let notice = format!(
                "{} login started: open the link, approve, then paste the address the browser lands on and press Verify",
                provider.label()
            );
            if as_html {
                render_settings_ok(&state, SettingsGroup::Accounts, notice)
            } else {
                ok_json(serde_json::json!({
                    "ok": true,
                    "provider": provider.id(),
                    "authorize_url": url,
                }))
            }
        }
        crate::web::accounts::Started::Refused(reason) => {
            // Recorded as well as shown: the listener's failure outlives the page
            // it was reported on, and the next render states it beside the row.
            state
                .oauth
                .note(crate::oauth::Outcome::failed(provider, reason.clone()));
            if as_html {
                fail_settings(
                    &state,
                    as_html,
                    FormError::new(Some("account_provider"), "account_login_refused", reason),
                )
            } else {
                (
                    StatusCode::BAD_REQUEST,
                    axum::Json(serde_json::json!({
                        "ok": false,
                        "provider": provider.id(),
                        "error": reason,
                    })),
                )
                    .into_response()
            }
        }
    }
}

/// Put one connected account into the registry and publish its catalogue.
///
/// Called by a successful Verify and by the Add to providers press, so both ends
/// in the same state: a registry entry naming `token:<id>` and a catalogue under
/// that id. The catalogue is the point - the pickers read it, and an entry with
/// no catalogue contributes no options anywhere.
///
/// Returns the sentence the row states, which is never a failure the operator has
/// to guess at: a registry refusal and a probe refusal are both reported, and
/// both name what to do next.
async fn wire_account(
    state: &AppState,
    provider: crate::oauth::flow::Provider,
) -> Result<String, String> {
    let project = crate::web::accounts::project_of(&state.oauth, provider);
    let outcome =
        crate::web::accounts::register(&state.engine, provider, project).map_err(|error| {
            format!(
                "{} is connected, but adding it as a provider failed: {error}",
                provider.label()
            )
        })?;
    let registry = chat::provider_registry(&state.engine).unwrap_or_default();
    let ours: Vec<_> = registry
        .into_iter()
        .filter(|entry| {
            entry.key_ref.trim() == format!("{}{}", core_domain::TOKEN_REF_PREFIX, provider.id())
        })
        .collect();
    let (probed, failed) = probe_registry(&state.engine, &ours).await;
    let wired = match outcome {
        crate::providers::Upserted::Added => format!("{} added to providers", provider.label()),
        crate::providers::Upserted::Updated => {
            format!("{} updated in providers", provider.label())
        }
        crate::providers::Upserted::Unchanged => {
            format!("{} was already a provider", provider.label())
        }
    };
    if probed == 0 {
        let why = failed
            .first()
            .cloned()
            .unwrap_or_else(|| "the catalogue probe returned nothing".to_owned());
        return Err(format!(
            "{wired}, but its model list could not be read: {why}"
        ));
    }
    Ok(format!("{wired} with {probed} model catalogue(s)"))
}

/// `POST /dashboard/settings/accounts/register` - add a connected account to the
/// provider registry.
///
/// The same work a successful Verify does, offered on its own so an account that
/// was connected before this build existed can be wired without a re-login.
async fn register_account(
    State(state): State<AppState>,
    Extension(request_id): Extension<RequestId>,
    headers: HeaderMap,
    body: Body,
) -> Response {
    let as_html = wants_html(&headers);
    if !session_valid(&state, &headers) {
        return no_dashboard_session(&headers, &request_id.0);
    }
    let fields = match read_fields(&headers, body).await {
        Ok(fields) => fields,
        Err(error) => return fail_settings(&state, as_html, error),
    };
    let provider = match crate::web::accounts::provider_from(field(&fields, "account_provider")) {
        Ok(provider) => provider,
        Err(reason) => {
            return fail_settings(
                &state,
                as_html,
                FormError::new(Some("account_provider"), "account_provider_invalid", reason),
            );
        }
    };
    match wire_account(&state, provider).await {
        Ok(message) => {
            let _ = state.engine.auth().audit(
                "loopback",
                "settings.accounts.register",
                Some(&format!("provider={}", provider.id())),
            );
            state.oauth.note(crate::oauth::Outcome {
                provider,
                ok: true,
                account: None,
                project: None,
                message: message.clone(),
                at: crate::oauth::now_secs(),
            });
            if as_html {
                render_settings_ok(&state, SettingsGroup::Accounts, message)
            } else {
                ok_json(serde_json::json!({"ok": true, "provider": provider.id()}))
            }
        }
        Err(reason) => {
            state
                .oauth
                .note(crate::oauth::Outcome::failed(provider, reason.clone()));
            if as_html {
                fail_settings(
                    &state,
                    as_html,
                    FormError::new(Some("account_provider"), "account_register_refused", reason),
                )
            } else {
                (
                    StatusCode::BAD_REQUEST,
                    axum::Json(serde_json::json!({
                        "ok": false,
                        "provider": provider.id(),
                        "error": reason,
                    })),
                )
                    .into_response()
            }
        }
    }
}

/// `POST /dashboard/settings/accounts/verify` - finish a login from the address
/// the operator pasted back.
///
/// Works from any device: the browser that approved the login only has to show
/// its address bar, and the operator copies it here. The exchange is blocking
/// network I/O, so it runs on the blocking pool.
async fn verify_account(
    State(state): State<AppState>,
    Extension(request_id): Extension<RequestId>,
    headers: HeaderMap,
    body: Body,
) -> Response {
    let as_html = wants_html(&headers);
    if !session_valid(&state, &headers) {
        return no_dashboard_session(&headers, &request_id.0);
    }
    let fields = match read_fields(&headers, body).await {
        Ok(fields) => fields,
        Err(error) => return fail_settings(&state, as_html, error),
    };
    let provider = match crate::web::accounts::provider_from(field(&fields, "account_provider")) {
        Ok(provider) => provider,
        Err(reason) => {
            return fail_settings(
                &state,
                as_html,
                FormError::new(Some("account_provider"), "account_provider_invalid", reason),
            );
        }
    };
    let pasted = field(&fields, "account_paste").to_owned();
    let callbacks = std::sync::Arc::clone(&state.oauth);
    let outcome = tokio::task::spawn_blocking(move || callbacks.handle_paste(provider, &pasted))
        .await
        .unwrap_or_else(|_| {
            crate::oauth::Outcome::failed(provider, "the login exchange stopped unexpectedly")
        });
    if outcome.ok {
        // A sealed grant is not a provider yet. Wiring it here is what makes a
        // successful Verify end with the account's models in every picker,
        // instead of with a second press the operator has to know about.
        let message = match wire_account(&state, provider).await {
            Ok(detail) => format!("{}; {detail}", outcome.message),
            Err(detail) => format!("{}; {detail}", outcome.message),
        };
        if as_html {
            render_settings_ok(&state, SettingsGroup::Accounts, message)
        } else {
            ok_json(serde_json::json!({"ok": true, "provider": provider.id()}))
        }
    } else if as_html {
        fail_settings(
            &state,
            as_html,
            FormError::new(
                Some("account_paste"),
                "account_verify_refused",
                outcome.message,
            ),
        )
    } else {
        (
            StatusCode::BAD_REQUEST,
            axum::Json(serde_json::json!({
                "ok": false,
                "provider": provider.id(),
                "error": outcome.message,
            })),
        )
            .into_response()
    }
}

/// `POST /dashboard/settings/accounts/disconnect` - delete one sealed grant.
///
/// Local only. It removes the record this daemon wrote, so the next turn that
/// names `token:NAME` says the account is not connected rather than presenting a
/// grant the operator believes they revoked.
async fn disconnect_account(
    State(state): State<AppState>,
    Extension(request_id): Extension<RequestId>,
    headers: HeaderMap,
    body: Body,
) -> Response {
    let as_html = wants_html(&headers);
    if !session_valid(&state, &headers) {
        return no_dashboard_session(&headers, &request_id.0);
    }
    let fields = match read_fields(&headers, body).await {
        Ok(fields) => fields,
        Err(error) => return fail_settings(&state, as_html, error),
    };
    let provider = match crate::web::accounts::provider_from(field(&fields, "account_provider")) {
        Ok(provider) => provider,
        Err(reason) => {
            return fail_settings(
                &state,
                as_html,
                FormError::new(Some("account_provider"), "account_provider_invalid", reason),
            );
        }
    };
    match crate::web::accounts::disconnect(state.oauth.store.as_ref(), provider) {
        crate::web::accounts::Deleted::Removed => {
            let notice = format!("{} is disconnected; no grant is stored", provider.label());
            state.oauth.note(crate::oauth::Outcome {
                provider,
                ok: true,
                account: None,
                project: None,
                message: notice.clone(),
                at: crate::oauth::now_secs(),
            });
            if as_html {
                render_settings_ok(&state, SettingsGroup::Accounts, notice)
            } else {
                ok_json(serde_json::json!({"ok": true, "provider": provider.id()}))
            }
        }
        crate::web::accounts::Deleted::Refused(reason) => {
            state
                .oauth
                .note(crate::oauth::Outcome::failed(provider, reason.clone()));
            if as_html {
                fail_settings(
                    &state,
                    as_html,
                    FormError::new(
                        Some("account_provider"),
                        "account_disconnect_refused",
                        reason,
                    ),
                )
            } else {
                (
                    StatusCode::INTERNAL_SERVER_ERROR,
                    axum::Json(serde_json::json!({
                        "ok": false,
                        "provider": provider.id(),
                        "error": reason,
                    })),
                )
                    .into_response()
            }
        }
    }
}

// ---------------------------------------------------------------------------
// The Steward page
// ---------------------------------------------------------------------------

/// The page's view of one store refusal: the code the form renders and the
/// sentence that says what to do next.
fn steward_form_error(error: crate::steward::DutyError) -> FormError {
    use crate::steward::DutyError;
    let code = match &error {
        DutyError::NotFound(_) => "steward_not_found",
        DutyError::Closed(_) => "steward_closed",
        DutyError::StaleRevision { .. } => "steward_stale_revision",
        DutyError::NeedsYouRequiresCall | DutyError::CloseRequiresCloseDuty => {
            "steward_phase_refused"
        }
        DutyError::InvalidPhase(_) | DutyError::Invalid(_) => "steward_invalid",
        DutyError::Corrupt(_) | DutyError::Db(_) | DutyError::Sqlite(_) => "steward_store",
    };
    let message = match &error {
        crate::steward::DutyError::StaleRevision { current } => format!(
            "The duty changed since this page was drawn. It is at revision {current}: reload, \
             check it, and retry."
        ),
        other => other.to_string(),
    };
    FormError::new(None, code, message)
}

fn build_steward_view(
    state: &AppState,
) -> Result<crate::web::steward_page::StewardView, FormError> {
    let engine = &state.engine;
    let db = engine.db();
    let mut view = crate::web::steward_page::StewardView::new(
        engine.state().map_err(|error| form_error(&error))?,
    );
    view.chrome = state.chrome();
    view.duties = crate::steward::list_duties(db, None).map_err(steward_form_error)?;
    view.notes = crate::steward::list_notes(db, 20, None).map_err(steward_form_error)?;
    view.watch_seconds = crate::steward::watch_seconds(db);
    view.charter_lines = crate::steward::charter_lines(&crate::steward::charter(db)).len();
    Ok(view)
}

fn fail_steward(state: &AppState, as_html: bool, error: FormError) -> Response {
    let status = failure_status(&error.code);
    if as_html {
        match build_steward_view(state) {
            Ok(mut view) => {
                view.error = Some(error);
                page_with_status(crate::web::steward_page::steward_page(&view), status)
            }
            Err(build_error) => refusal(build_error),
        }
    } else {
        refusal(error)
    }
}

/// `GET /dashboard/steward` - the duty board.
async fn steward_page_get(
    State(state): State<AppState>,
    Extension(request_id): Extension<RequestId>,
    headers: HeaderMap,
    axum::extract::Query(query): axum::extract::Query<BTreeMap<String, String>>,
) -> Response {
    if !session_valid(&state, &headers) {
        return no_dashboard_session(&headers, &request_id.0);
    }
    let mut view = match build_steward_view(&state) {
        Ok(view) => view,
        Err(error) => return refusal(error),
    };
    view.notice = match query.get("saved").map(String::as_str) {
        Some("add") => Some("The duty is on the board.".to_owned()),
        Some("change") => Some("The duty changed.".to_owned()),
        Some("close") => Some("The duty is closed.".to_owned()),
        Some("answer") => Some("The call is answered, and the duty is watching again.".to_owned()),
        Some("seed") => Some(format!(
            "Seeded {} duty(ies); {} already on the board.",
            query.get("created").map_or("0", String::as_str),
            query.get("skipped").map_or("0", String::as_str),
        )),
        _ => None,
    };
    page(crate::web::steward_page::steward_page(&view))
}

/// `POST /dashboard/steward/duties` - one new duty, through the same store call the
/// device route and the tool use.
async fn steward_duty_add(
    State(state): State<AppState>,
    Extension(request_id): Extension<RequestId>,
    headers: HeaderMap,
    body: Body,
) -> Response {
    let as_html = wants_html(&headers);
    if !session_valid(&state, &headers) {
        return no_dashboard_session(&headers, &request_id.0);
    }
    let fields = match read_fields(&headers, body).await {
        Ok(fields) => fields,
        Err(error) => return fail_steward(&state, as_html, error),
    };
    let every = match field(&fields, "every_seconds").trim() {
        "" => None,
        raw => match raw.parse::<i64>() {
            Ok(seconds) => Some(seconds),
            Err(_) => {
                return fail_steward(
                    &state,
                    as_html,
                    FormError::new(
                        Some("every_seconds"),
                        "steward_invalid",
                        "every_seconds is a whole number",
                    ),
                );
            }
        },
    };
    match crate::steward::create_duty(state.engine.db(), field(&fields, "statement"), every) {
        Ok(duty) => {
            let _ = state.engine.auth().audit(
                "loopback",
                "steward.duty",
                Some(&format!("duty={} kind=create (dashboard)", duty.id)),
            );
            see_other_owned(format!("{}?saved=add", crate::admin::ROUTE_STEWARD))
        }
        Err(error) => fail_steward(&state, as_html, steward_form_error(error)),
    }
}

/// `POST /dashboard/steward/duty` - one change from a row: phase, cadence, close
/// or answer. The form names the revision the row was drawn at.
async fn steward_duty_change(
    State(state): State<AppState>,
    Extension(request_id): Extension<RequestId>,
    headers: HeaderMap,
    body: Body,
) -> Response {
    let as_html = wants_html(&headers);
    if !session_valid(&state, &headers) {
        return no_dashboard_session(&headers, &request_id.0);
    }
    let fields = match read_fields(&headers, body).await {
        Ok(fields) => fields,
        Err(error) => return fail_steward(&state, as_html, error),
    };
    let id = field(&fields, "id").trim().to_owned();
    let Ok(revision) = field(&fields, "revision").trim().parse::<i64>() else {
        return fail_steward(
            &state,
            as_html,
            FormError::new(
                None,
                "steward_revision_required",
                "the form lost the revision it was drawn at; reload and retry",
            ),
        );
    };
    let db = state.engine.db();
    let outcome: Result<&'static str, crate::steward::DutyError> =
        match field(&fields, "action").trim() {
            "phase" => field(&fields, "phase")
                .trim()
                .parse::<crate::steward::Phase>()
                .and_then(|phase| {
                    crate::steward::update_duty(
                        db,
                        &id,
                        revision,
                        &crate::steward::DutyPatch {
                            phase: Some(phase),
                            ..crate::steward::DutyPatch::default()
                        },
                    )
                })
                .map(|_| "change"),
            "cadence" => crate::steward::get_duty(db, &id).and_then(|duty| {
                let base = duty
                    .every_seconds
                    .unwrap_or(i64::from(crate::steward::watch_seconds(db)));
                let next = match field(&fields, "delta").trim() {
                    "default" => None,
                    raw => Some((base + raw.parse::<i64>().unwrap_or(0)).clamp(
                        i64::from(crate::steward::MIN_WATCH_SECONDS),
                        i64::from(crate::steward::MAX_WATCH_SECONDS),
                    )),
                };
                crate::steward::update_duty(
                    db,
                    &id,
                    revision,
                    &crate::steward::DutyPatch {
                        every_seconds: Some(next),
                        ..crate::steward::DutyPatch::default()
                    },
                )
                .map(|_| "change")
            }),
            "close" => crate::steward::close_duty(db, &id, revision, field(&fields, "outcome"))
                .map(|_| "close"),
            "answer" => crate::steward::answer_call(db, &id, revision).map(|_| "answer"),
            other => Err(crate::steward::DutyError::Invalid(format!(
                "`{other}` is not a steward action"
            ))),
        };
    match outcome {
        Ok(saved) => {
            let _ = state.engine.auth().audit(
                "loopback",
                "steward.duty",
                Some(&format!("duty={id} kind={saved} (dashboard)")),
            );
            see_other_owned(format!("{}?saved={saved}", crate::admin::ROUTE_STEWARD))
        }
        Err(error) => fail_steward(&state, as_html, steward_form_error(error)),
    }
}

/// `POST /dashboard/steward/seed` - one duty per charter line, then back to the board
/// with the counts.
async fn steward_seed_charter(
    State(state): State<AppState>,
    Extension(request_id): Extension<RequestId>,
    headers: HeaderMap,
) -> Response {
    let as_html = wants_html(&headers);
    if !session_valid(&state, &headers) {
        return no_dashboard_session(&headers, &request_id.0);
    }
    let db = state.engine.db();
    let charter = crate::steward::charter(db);
    match crate::steward::seed_from_text(db, &charter) {
        Ok(seeded) => {
            let _ = state.engine.auth().audit(
                "loopback",
                "steward.duty",
                Some(&format!(
                    "kind=seed created={} skipped={} (dashboard)",
                    seeded.created.len(),
                    seeded.skipped.len()
                )),
            );
            see_other_owned(format!(
                "{}?saved=seed&created={}&skipped={}",
                crate::admin::ROUTE_STEWARD,
                seeded.created.len(),
                seeded.skipped.len()
            ))
        }
        Err(error) => fail_steward(&state, as_html, steward_form_error(error)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db::SetupState;
    use crate::onboarding::StepStatus;

    #[test]
    fn percent_decoding_handles_spaces_and_escapes() {
        assert_eq!(
            percent_decode("six+words+here").expect("decode"),
            "six words here"
        );
        assert_eq!(
            percent_decode("env%3ANINEROUTER_API_KEY").expect("decode"),
            "env:NINEROUTER_API_KEY"
        );
        assert_eq!(
            percent_decode("~%2Fkallisti").expect("decode"),
            "~/kallisti"
        );
        assert!(percent_decode("%zz").is_err());
        assert!(percent_decode("%4").is_err());
    }

    #[test]
    fn a_browser_is_recognised_by_its_accept_header() {
        let mut headers = HeaderMap::new();
        headers.insert(
            header::ACCEPT,
            "text/html,application/xhtml+xml".parse().expect("value"),
        );
        assert!(wants_html(&headers));
        let mut api = HeaderMap::new();
        api.insert(header::ACCEPT, "*/*".parse().expect("value"));
        assert!(!wants_html(&api));
        assert!(!wants_html(&HeaderMap::new()));
    }

    #[test]
    fn the_status_mapping_is_the_documented_one() {
        assert_eq!(
            failure_status("rate_limited"),
            StatusCode::TOO_MANY_REQUESTS
        );
        assert_eq!(failure_status("wizard_locked"), StatusCode::CONFLICT);
        assert_eq!(failure_status("step_out_of_order"), StatusCode::CONFLICT);
        assert_eq!(failure_status("no_session"), StatusCode::FORBIDDEN);
        assert_eq!(
            failure_status("db_error"),
            StatusCode::INTERNAL_SERVER_ERROR
        );
        assert_eq!(
            failure_status("passphrase_rejected"),
            StatusCode::BAD_REQUEST
        );
    }

    #[test]
    fn the_wizard_json_shape_is_stable() {
        let wizard = Wizard {
            state: SetupState::Setup,
            steps: Step::ALL
                .iter()
                .map(|step| StepStatus {
                    step: *step,
                    completed_at: None,
                    optional: step.is_optional(),
                })
                .collect(),
            next_step: Some(Step::Claim),
        };
        let json = wizard_json(&wizard);
        assert_eq!(json["ok"], true);
        assert_eq!(json["state"], "setup");
        assert_eq!(json["next_step"], "claim");
        assert_eq!(json["steps"].as_array().map(Vec::len), Some(7));
        assert_eq!(json["steps"][5]["optional"], true);
        assert_eq!(json["steps"][5]["id"], "device");
    }

    #[test]
    fn a_checkbox_field_reads_the_browser_spellings() {
        let mut fields = BTreeMap::new();
        fields.insert("device_listener_enabled".to_owned(), "on".to_owned());
        assert!(flag(&fields, "device_listener_enabled"));
        fields.insert("device_listener_enabled".to_owned(), "false".to_owned());
        assert!(!flag(&fields, "device_listener_enabled"));
        assert!(!flag(&fields, "absent"));
    }
}
