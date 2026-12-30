//! Kallisti 1.0 daemon internals.
//!
//! The binary is thin; everything testable lives here so the acceptance tests
//! can drive the same router the process serves.
//!
//! P5 surfaces: config (`eris.env` + `config.toml`), the SQLite state store, the
//! admin listener on loopback, the typed error body, and doctor.
//!
//! P6 adds `auth`: pairing codes, opaque access and refresh tokens, the scope
//! set, and the storage that holds only Argon2id verifiers.
//!
//! P7 adds `onboarding` (the first-run state machine, the six-word passphrase,
//! the permission matrix, the workspace rule, admin sessions and the claim rate
//! limiter) and `web` (maud templates, the one stylesheet, and the wizard and
//! dashboard routes).
//!
//! P7b adds `backup`: the archive format, the `VACUUM INTO` database snapshot,
//! verification, and the restore ordering that keeps a crash from leaving a
//! database that refers to session files that are not there.
//!
//! P8 adds `device`: the `/v1` listener on 127.0.0.1:7341, pairing, the turn
//! worker and its lease, the SSE stream with resume and a bounded retention
//! window, cancellation, and idempotency. The listener binds only when asked to,
//! and there is still no service unit, because that is P9.
//!
//! P9 also adds `commands`: the slash commands a message may be instead of a
//! prompt. They are parsed and answered inside the chat send handler, before a
//! turn is built, so a command cannot reach a provider by any path.
//!
//! The subagent lane adds `subagents`: one row per dispatched child turn, the
//! caps that bound it, and the rows the top bar renders.
//!
//! The learning lane adds `learning` (the ledger, the review contract, the
//! writer, and the prompt a review runs under) and `learning_worker` (the sweep,
//! the one-review-per-tick claim, and the time-based curator). It writes only
//! skills the loop itself created, and only inside the operator's own library.

pub mod admin;
pub mod apns;
pub mod approvals;
pub mod auth;
pub mod aux;
pub mod backup;
pub mod budget;
pub mod commands;
pub mod comms;
pub mod config;
pub mod db;
pub mod delivery;
pub mod device;
pub mod diagnostics;
pub mod diff;
pub mod doctor;
pub mod error;
pub mod goal;
pub mod greeting;
pub mod harness_runs;
pub mod harness_tools;
pub mod harness_view;
pub mod inbox;
pub mod learning;
pub mod learning_worker;
pub mod mcp;
pub mod mcp_server;
pub mod mem;
pub mod memconsolidate;
pub mod memintent;
pub mod memory;
pub mod metrics;
pub mod notes;
pub mod notes_worker;
pub mod oauth;
pub mod onboarding;
pub mod persona;
pub mod probe;
pub mod process;
pub mod projects;
pub mod providers;
pub mod push;
pub mod queue;
pub mod reach;
pub mod release;
pub mod room_tools;
pub mod rooms;
pub mod roster;
pub mod routing;
pub mod scheduler;
pub mod scheduler_tools;
pub mod search;
pub mod selfmemory;
pub mod sensitivity;
pub mod sensor_tools;
pub mod sensors;
pub mod skill_audit;
pub mod skills;
pub mod speech;
pub mod standing;
pub mod steward;
pub mod steward_prompt;
pub mod steward_tools;
pub mod subagents;
pub mod talk;
pub mod tools;
pub mod trigger;
pub mod web;
pub mod workboard;
pub mod zone;
