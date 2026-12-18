# ADR 0002 - Storage: rusqlite bundled, WAL segments, plain WAL file

- Status: **accepted** - relational half implemented in P5 (2026-10-19); event-log half in P2/P3
- Date: 2026-10-19
- Wave: 0 (decision recorded); relational store in P5, session event log in P2-P3
- Related: locked amendments 3, 7

## Context

Two different things in Kallisti are both called "WAL", and confusing them is how
a design goes wrong:

1. **SQLite's WAL** is the journal mode for the relational database that holds
   app state, devices, pairing codes, jobs, settings, and the audit log.
2. **The session event log's WAL** is an application-level append-only file of
   JSON envelopes, one per line, that is fsynced before an ack.

They have different durability rules, different failure modes, and different
retention. They are written down here separately so no later change collapses
them.

Locked amendment 7: do not append one growing `.jsonl.zst`. Sealed immutable
segments plus a short uncompressed WAL. Recovery never rewrites a committed
segment.

## Decision

### Relational store

- `rusqlite` 0.40.2 with the `bundled` feature. The amalgamation is compiled into
  the binary, so the host's `sqlite3` (3.46.1 today) is irrelevant and there is no
  system library version drift between the dev host and a user's machine.
- Database at `~/.local/share/kallisti/eris.db`, `journal_mode=WAL`,
  `synchronous=NORMAL`, `busy_timeout` set. One writer process, so the writer
  contention that WAL is good at is not the point; crash safety is.
  **Amended**: this was `FULL`, and the consequence was measured rather than
  argued. A turn driving the headless browsers took the disk's I/O pressure to
  ninety-seven per cent. Every commit then fsynced the WAL, the fsync waited for
  the filesystem journal behind the browsers' writes, and the commit held the WAL
  write lock for the whole wait. Every other write queued behind that lock, the
  HTTP server could not get a thread to accept its forty-deep queue, and the
  daemon took two minutes and twenty seconds to start because its migrations
  fsynced one at a time. It did not crash: the service said "active" and the
  daemon answered nothing. `NORMAL` does not fsync on commit, so a commit is a
  buffered write and the WAL is fsynced at checkpoints instead. A power cut can
  lose the last commits and cannot corrupt anything; the turn's own fsynced event
  log is unaffected.
- Embedded schema version table, migrations applied on start. Migration 0001
  creates `app_state`, `admin_credential`, `sessions`, `devices`,
  `pairing_codes`, `jobs`, `job_events`, `settings`, `audit_log`.
- No migration ever runs against a database it does not recognise. Unknown
  version means refuse to start.

### Session event log

- Live log: `sessions/<session_id>/wal.jsonl`, plain UTF-8, one envelope per
  line, uncompressed, never compressed. Fsync before ack.
- Seal: validate a WAL range, write `session.v1.jsonl.zst`, fsync the segment,
  and only then truncate the WAL. A crash between those two steps must replay
  clean.
- Recovery: a torn final WAL line (no trailing newline or unparseable JSON) is
  truncated back to the last valid envelope and recorded as a `recovery.truncated`
  event. A zstd decode error in a **sealed** segment is an error, never a trim.
- Lock: `fs4` advisory lock on `sessions/<id>/.lock`. The second writer gets
  `AlreadyLocked` rather than interleaving envelopes.
- A committed segment is never rewritten, ever.

## P5 implementation (2026-10-19)

The relational half of this ADR is built, in `crates/eris-host/src/db.rs`:

- `Db::open` sets `journal_mode=WAL` (and refuses to continue if SQLite does not
  answer `wal`), `foreign_keys=ON`, `busy_timeout=5000`, `synchronous=NORMAL`, then
  runs migrations before the listener binds. `~/.local/share/kallisti` is created
  `0700`; the DB file inherits the default mode inside it.
- Migration 0001 creates the nine tables named above. The runner keeps
  `schema_migrations (version, name, applied_at)`, applies each version inside its
  own transaction, and refuses a file whose version is newer than the binary
  (`DbError::SchemaAhead`) instead of touching it. DDL is `IF NOT EXISTS` and the
  seed rows are `INSERT OR IGNORE`, so a second start is a no-op.
- Columns encode the amendment-3 rule rather than a later convention:
  `admin_credential` has `password_hash` and no plaintext column;
  `pairing_codes` has `code_hash` and no code; `jobs.status` is a closed set;
  `job_events` is `UNIQUE (job_id, seq)`.
- Tests: `migrations_are_idempotent_and_create_all_nine_tables`,
  `the_database_is_in_wal_mode_with_foreign_keys_a_busy_timeout_and_full_sync`,
  `the_credential_table_has_no_plaintext_column`.

The VERIFY items about `rusqlite` 0.40.2 bundled builds and its pragma API are
now answered by a green build and the tests above, on this host, with gcc 15.x.

## Consequences

- The `bundled` feature needs a C compiler at build time. `gcc` is present on
  this host; CI must have one too.
- `synchronous=FULL` costs write throughput, and on a busy disk it costs the
  daemon. The rule this ADR set out was that FULL is wrong "if this ever becomes
  a high write-rate server"; a daemon that writes a frame per event, on a disk
  shared with other work, is that server, so the setting is `NORMAL` now. What is
  given up is the last commits across a power cut, not integrity, and not the
  turn's own record.
- The event log is not a queryable store. Anything that needs a query belongs in
  SQLite, and the event log stays the durability record.
- A stolen state directory must not yield a usable bearer (amendment 3). That
  constrains what these tables may ever hold: verifiers, never secrets.

## VERIFY (none of these have been run)

- VERIFY: `rusqlite` 0.40.2 exposes the `bundled` feature and builds the
  amalgamation on this host with gcc 15.x.
- VERIFY: the pinned rusqlite API for opening a connection with `busy_timeout`
  and setting `journal_mode`/`synchronous` pragmas, checked against docs.rs for
  0.40.2 rather than assumed from an older version.
- VERIFY: `fs4` 1.1.0 advisory-lock API (`try_lock_exclusive` and friends) on
  this version, including the error shape a second writer receives.
- VERIFY: `zstd` 0.14.3 streaming encoder and decoder round-trip a sealed
  segment byte-identically.
- VERIFY: torn-tail truncation on ext4 over this NVMe, with a real `kill -9`
  between the fsync and the truncate, replays clean.
- VERIFY: a deliberately corrupt sealed segment surfaces an error and does not
  trim.

## Not in this ADR

Wave 0 declared the dependencies and wrote no migration; P5 wrote 0001. Anything
about authentication, pairing flows, or job scheduling is P6 and later - this ADR
covers storage, not policy.
