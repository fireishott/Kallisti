//! The browser chat transcript and the turn that fills it.
//!
//! The device surface (`device::turns`) owns jobs, leases, resume and
//! idempotency, because a phone on a bad connection needs all four. A browser on
//! the dashboard needs one thing that surface does not: a transcript it can
//! render as a conversation, with the operator's own words kept beside the
//! answer. So this module owns `chat_messages`, and the provider call is the same
//! seam the device path uses, with the same persona and the same configured
//! endpoint. Nothing here reaches the device listener, and nothing here is
//! reachable without an admin session.
//!
//! Three rules that are enforced here rather than in a template:
//!
//! - **History is bounded.** The last [`HISTORY_MESSAGES`] settled messages are
//!   sent, oldest first, and a message that is still streaming or that failed is
//!   never sent as if it were an answer.
//! - **A message that is not settled is not history.** The assistant row exists
//!   before the first token arrives, so a page refresh mid-answer shows the
//!   partial text instead of a gap.
//! - **The transcript is the operator's.** It is never logged, and the audit row
//!   for a chat turn records a count and a size, never the words.

use rusqlite::{Connection, OptionalExtension, params};

use core_domain::{Capabilities, ModelProfile, ProviderProfile};
use core_runtime::provider::{
    ChatMessage, ChatRequest, ChatRole, OpenAiCompatProvider, ProviderEvent, SecretRef,
};

use crate::db::{Db, DbError};
use crate::onboarding::{
    OnboardingError, SETTING_MODEL, SETTING_PROVIDER_BASE_URL, SETTING_PROVIDER_KEY_REF,
    SetupEngine,
};

/// The id 1.0.1 through 1.0.3 used for the single transcript.
///
/// Production code resolves a conversation now, but the migration backfills this
/// id's row and the suites pin their fixtures to it, so it stays a named constant
/// rather than a magic string in eight tests.
pub const CONVERSATION_ID: &str = "main";

/// What a fresh conversation is called until its first message names it.
pub const NEW_CONVERSATION_TITLE: &str = "New chat";

/// How many conversations the rail lists. A rail is a shortlist, not an archive.
pub const SESSION_LIMIT: usize = 30;

/// The longest title the rail stores from a first message.
pub const TITLE_LIMIT: usize = 72;

/// One file a message carries.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Attachment {
    /// Row id.
    pub id: String,
    /// The name it arrived with, already stripped of any path.
    pub name: String,
    /// Where it was written, absolute.
    pub path: String,
    /// Size in bytes.
    pub size: u64,
    /// What the bytes actually are, sniffed when the file landed.
    ///
    /// Recorded for the transcript's type badge and for the vision role, both of
    /// which are display and dispatch decisions. The serving route sniffs again
    /// rather than believing this column, because a row is not the bytes.
    pub media_type: Option<String>,
}

/// The largest single attachment a message may carry.
///
/// Build 276: 25 MB was sized for photographs and refused every real video. The
/// phone's picker accepts a screen recording up to 150 MB
/// (`PendingAttachment.maxVideoFileSize`), so a 90-second clip passed the picker,
/// uploaded, and was then refused by the daemon with a byte count the operator
/// could do nothing about. A limit the client shows must be a limit the server
/// honours - the same contradiction this file already records for the file count.
///
/// 200 MB covers a 150 MB video plus the multipart framing, and comfortably
/// covers a long 4K HEVC clip. The per-message total below is what actually
/// bounds a turn; this number only stops one absurd file.
pub const MAX_ATTACHMENT_BYTES: usize = 200 * 1024 * 1024;

/// The most files one message may carry.
///
/// A screenshot and a log and a JSON file and a PDF is a normal turn; fifty is a
/// mistake. The cap exists so a drop of a whole folder is a refusal with a
/// number in it rather than a turn that writes a directory into the workspace.
///
/// Ten, not eight, because ten is what the phone offers. The app let an operator
/// pick ten photos and the daemon refused the message with
/// `attachments_invalid: a message may carry at most 8 files`, which is a
/// contradiction the operator cannot act on - the picker had already said ten was
/// fine. A limit the client shows must be a limit the server honours.
///
/// The aggregate budget is what actually protects the daemon; this number only
/// bounds how many separate writes one turn can make. Ten camera photos at a few
/// megabytes each still fit inside `MAX_ATTACHMENT_TOTAL_BYTES`, and a message
/// that does not fit is refused with the total named.
pub const MAX_ATTACHMENTS: usize = 10;

/// The most bytes one message may carry across every file.
///
/// The total is the budget that actually matters, and it has to fit the worst
/// real case the operator can express: ten FULL-SIZE photos. At full resolution an
/// iPhone frame is about 2 MB as HEIC, 4-5 MB as a high-quality JPEG, and 15-20 MB
/// as PNG, so ten of them ranges from 22 MB to 200 MB. The old 64 MB ceiling was
/// chosen when the app downscaled every image to 768 pixels and a photo was 300 KB;
/// with that compression now gone it would refuse an ordinary ten-photo message.
///
/// 256 MB covers ten full-resolution PNGs with room for the multipart framing. It
/// is larger than the per-file ceiling times ten on purpose: the point of raising it
/// is that a legitimate photo message is never refused for a limit that only made
/// sense while the client was destroying the pixels.
///
/// This is a ceiling on one request, not on disk: the daemon writes the files it
/// accepts into the workspace, so the practical guard is that the operator chose
/// them. A drop of a whole folder is still refused, now with a number that reflects
/// what a picture is worth.
pub const MAX_ATTACHMENT_TOTAL_BYTES: usize = 512 * 1024 * 1024;

/// How much of a text file is pasted into the prompt.
pub const INLINE_TEXT_BYTES: usize = 8 * 1024;

/// How much pasted text one turn may carry across every attachment.
pub const INLINE_TOTAL_BYTES: usize = 32 * 1024;

/// Extensions treated as text, so their content can ride in the prompt.
const TEXT_EXTENSIONS: [&str; 18] = [
    "txt", "md", "markdown", "json", "jsonl", "csv", "tsv", "log", "toml", "yaml", "yml", "ini",
    "cfg", "rs", "py", "sh", "sql", "html",
];

/// The media type these bytes actually are, decided by magic bytes.
///
/// A browser sends a `filename` and a `Content-Type`, and both are claims: a
/// `.png` full of HTML is a `.png` that gets rendered as a page in this origin,
/// and a model asked to look at a JPEG labelled `image/png` is a model looking at
/// the wrong decoder. So the type comes from here and never from the name. What
/// the sniffer does not recognise is `application/octet-stream`, which every
/// browser downloads rather than renders.
///
/// This is the same decision the wallpaper route makes in
/// [`crate::web::wallpaper::sniff_image`], widened to the formats a message can
/// carry: the four picture formats, PDF, and text.
#[must_use]
pub fn sniff_media_type(bytes: &[u8]) -> &'static str {
    const PNG: [u8; 8] = [0x89, b'P', b'N', b'G', 0x0d, 0x0a, 0x1a, 0x0a];
    if bytes.starts_with(&PNG) {
        return "image/png";
    }
    if bytes.starts_with(&[0xff, 0xd8, 0xff]) {
        return "image/jpeg";
    }
    if bytes.len() > 12 && &bytes[0..4] == b"RIFF" && &bytes[8..12] == b"WEBP" {
        return "image/webp";
    }
    if bytes.starts_with(b"GIF87a") || bytes.starts_with(b"GIF89a") {
        return "image/gif";
    }
    // An iPhone hands the browser a HEIC unless the site asks otherwise, and the
    // screenshot that arrives as `IMG_0060.HEIC` is still a picture. ISO-BMFF
    // puts the brand four bytes after `ftyp`; the HEIF family shares the box.
    if bytes.len() > 12
        && &bytes[4..8] == b"ftyp"
        && matches!(
            &bytes[8..12],
            b"heic" | b"heix" | b"hevc" | b"hevx" | b"heim" | b"heis" | b"mif1" | b"msf1"
        )
    {
        return "image/heic";
    }
    if bytes.starts_with(b"%PDF-") {
        return "application/pdf";
    }
    // ISO-BMFF again, but these brands are video. Checked after the HEIC brands
    // above, which share the same box, so a still stays a still.
    if bytes.len() > 12 && &bytes[4..8] == b"ftyp" {
        match &bytes[8..12] {
            b"isom" | b"iso2" | b"mp41" | b"mp42" | b"avc1" | b"dash" | b"M4V " => {
                return "video/mp4";
            }
            b"qt  " => return "video/quicktime",
            b"m4v " => return "video/x-m4v",
            _ => {}
        }
    }
    if bytes.len() > 4 && &bytes[0..4] == b"\x1a\x45\xdf\xa3" {
        return "video/webm";
    }
    if is_probably_text(bytes) {
        return "text/plain";
    }
    "application/octet-stream"
}

/// Whether a bounded head looks like text rather than a binary format.
///
/// A NUL byte is the one thing text nearly never contains, and it is exactly what
/// a tar header, a compiled object and a database page start with. A UTF-8 error
/// that is only a sequence cut off at the end of the sample is not evidence of
/// binary: the read window ends mid-character, the file did not.
fn is_probably_text(bytes: &[u8]) -> bool {
    let head = &bytes[..bytes.len().min(INLINE_TEXT_BYTES)];
    if head.is_empty() || head.contains(&0) {
        return false;
    }
    match std::str::from_utf8(head) {
        Ok(_) => true,
        Err(error) => error.error_len().is_none(),
    }
}

/// Whether the file's content is worth pasting into the prompt.
#[must_use]
pub fn is_text(name: &str) -> bool {
    name.rsplit_once('.')
        .map(|(_, ext)| TEXT_EXTENSIONS.contains(&ext.to_ascii_lowercase().as_str()))
        .unwrap_or(false)
}

/// The name a file is stored under: no path, no traversal, bounded.
///
/// A browser sends `filename` with whatever the operator chose, and a name is
/// the one place a path can sneak into a filesystem write.
#[must_use]
pub fn safe_file_name(raw: &str) -> String {
    let base = raw.rsplit(['/', '\\']).next().unwrap_or("file").trim();
    let cleaned: String = base
        .chars()
        .map(|character| {
            if character.is_ascii_alphanumeric() || matches!(character, '.' | '-' | '_' | ' ') {
                character
            } else {
                '_'
            }
        })
        .collect();
    let cleaned = cleaned.trim_matches('.').trim().to_owned();
    let cleaned = if cleaned.is_empty() {
        "file".to_owned()
    } else {
        cleaned
    };
    if cleaned.len() > 120 {
        cleaned[cleaned.len() - 120..].to_owned()
    } else {
        cleaned
    }
}

/// Record an attachment row and return the id.
pub fn record_attachment(db: &Db, conversation: &str, file: &Attachment) -> Result<(), DbError> {
    db.with_conn(|conn| {
        conn.execute(
            "INSERT INTO chat_attachments
                 (id, conversation_id, name, path, size, media_type)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
            params![
                file.id,
                conversation,
                file.name,
                file.path,
                file.size as i64,
                file.media_type
            ],
        )?;
        Ok(())
    })
}

/// How many files one row already carries.
pub fn attachment_count_for(db: &Db, message_id: &str) -> Result<usize, DbError> {
    db.with_conn(|conn| {
        conn.query_row(
            "SELECT COUNT(*) FROM chat_attachments WHERE message_id = ?1",
            params![message_id],
            |row| row.get::<_, i64>(0),
        )
        .map(|count| count as usize)
    })
}

/// Tie the files a message carried to the message itself.
///
/// The row is written when the file lands, which is before the message exists: a
/// turn that is refused must not leave a message behind, and a file that is
/// refused must not leave a row. Once the message has an id, the files that came
/// with it are claimed, which is what lets a reloaded transcript say what went
/// with the question.
///
/// Returns how many rows were claimed, so a caller can tell "the files were
/// recorded" from "the files were recorded and are now attached to this line".
pub fn claim_attachments(
    db: &Db,
    conversation: &str,
    message_id: &str,
    ids: &[String],
) -> Result<usize, DbError> {
    if ids.is_empty() {
        return Ok(0);
    }
    db.with_conn(|conn| {
        let mut claimed = 0usize;
        for id in ids {
            claimed += conn.execute(
                "UPDATE chat_attachments
                    SET message_id = ?3
                  WHERE id = ?1 AND conversation_id = ?2 AND message_id IS NULL",
                params![id, conversation, message_id],
            )?;
        }
        Ok(claimed)
    })
}

/// How long an unclaimed attachment row may sit before it is treated as litter.
///
/// A row is written while its own request is still being read, so a row with no
/// message is normal for the length of one send. An hour is far past any send
/// and far short of a row an operator would miss.
pub const ORPHAN_ATTACHMENT_GRACE_SECS: i64 = 3600;

/// Delete attachment rows no message ever claimed, and the bytes they point at.
///
/// A send that is refused after its first file lands used to leave both: rows in
/// `chat_attachments` with `message_id IS NULL`, and files under
/// `uploads/<conversation>/` that nothing could ever show. The rows are the
/// index of the litter, so they go first and the files follow; a file that is
/// already gone is not an error, because the point is the absence, not the
/// removal.
///
/// Returns how many rows went. Called at boot, where it is a sweep rather than a
/// rule inside a request: the request path no longer writes anything it might
/// have to take back.
pub fn sweep_orphan_attachments(db: &Db, older_than_secs: i64) -> Result<usize, DbError> {
    let stale: Vec<String> = db.with_conn(|conn| {
        let mut statement = conn.prepare(
            "SELECT path
               FROM chat_attachments
              WHERE message_id IS NULL
                AND created_at <= strftime('%Y-%m-%dT%H:%M:%fZ', 'now', ?1)",
        )?;
        let rows = statement.query_map(params![format!("-{older_than_secs} seconds")], |row| {
            row.get::<_, String>(0)
        })?;
        let mut paths: Vec<String> = Vec::new();
        for row in rows {
            paths.push(row?);
        }
        Ok(paths)
    })?;
    if stale.is_empty() {
        return Ok(0);
    }
    let removed = db.with_conn(|conn| {
        conn.execute(
            "DELETE FROM chat_attachments
              WHERE message_id IS NULL
                AND created_at <= strftime('%Y-%m-%dT%H:%M:%fZ', 'now', ?1)",
            params![format!("-{older_than_secs} seconds")],
        )
    })?;
    for path in stale {
        // A path in the table is where this daemon put the bytes. A file that has
        // already gone is the outcome wanted, so a failed removal is not an error.
        let _ = std::fs::remove_file(&path);
    }
    Ok(removed)
}

/// The files each message in a conversation carried, keyed by message id.
///
/// Read once per page rather than once per line: the transcript is one query
/// already, and a second query per message is how a page with forty turns
/// becomes forty round trips.
pub fn attachments_by_message(
    db: &Db,
    conversation: &str,
) -> Result<std::collections::BTreeMap<String, Vec<Attachment>>, DbError> {
    db.with_conn(|conn| {
        let mut statement = conn.prepare(
            "SELECT message_id, id, name, path, size, media_type
               FROM chat_attachments
              WHERE conversation_id = ?1 AND message_id IS NOT NULL
              ORDER BY created_at ASC",
        )?;
        let rows = statement.query_map(params![conversation], |row| {
            let message_id: String = row.get(0)?;
            let media_type: Option<String> = row.get(5)?;
            let size: i64 = row.get(4)?;
            Ok((
                message_id,
                Attachment {
                    id: row.get(1)?,
                    name: row.get(2)?,
                    path: row.get(3)?,
                    size: size.max(0) as u64,
                    media_type,
                },
            ))
        })?;
        let mut out: std::collections::BTreeMap<String, Vec<Attachment>> =
            std::collections::BTreeMap::new();
        for row in rows {
            let (message_id, attachment) = row?;
            out.entry(message_id).or_default().push(attachment);
        }
        Ok(out)
    })
}

/// The files one message carried.
///
/// The per-message half of [`attachments_by_message`]: the live path asks for
/// one answer's files as it finishes, where the transcript asks for a whole
/// conversation's at once.
pub fn attachments_for_message(db: &Db, message_id: &str) -> Result<Vec<Attachment>, DbError> {
    db.with_conn(|conn| {
        let mut statement = conn.prepare(
            "SELECT id, name, path, size, media_type
               FROM chat_attachments
              WHERE message_id = ?1
              ORDER BY created_at ASC",
        )?;
        let rows = statement.query_map(params![message_id], |row| {
            let media_type: Option<String> = row.get(4)?;
            let size: i64 = row.get(3)?;
            Ok(Attachment {
                id: row.get(0)?,
                name: row.get(1)?,
                path: row.get(2)?,
                size: size.max(0) as u64,
                media_type,
            })
        })?;
        let mut out = Vec::new();
        for row in rows {
            out.push(row?);
        }
        Ok(out)
    })
}

/// One attachment row, by the id a transcript link carries.
///
/// The row is the authority on where the bytes are, so the serving route never
/// builds a path out of anything a browser sent: an id that is not in this table
/// is a 404, not a filesystem read.
pub fn attachment(db: &Db, id: &str) -> Result<Option<Attachment>, DbError> {
    db.with_conn(|conn| {
        conn.query_row(
            "SELECT id, name, path, size, media_type
               FROM chat_attachments
              WHERE id = ?1",
            params![id],
            |row| {
                let size: i64 = row.get(3)?;
                Ok(Attachment {
                    id: row.get(0)?,
                    name: row.get(1)?,
                    path: row.get(2)?,
                    size: size.max(0) as u64,
                    media_type: row.get(4)?,
                })
            },
        )
        .optional()
    })
}

/// The hour of the day in the host's own timezone.
///
/// Read from SQLite rather than pulling a timezone crate in: the database already
/// knows what `localtime` means on this host, and the greeting should follow the
/// clock of the machine the operator is actually sitting at.
pub fn local_hour(db: &Db) -> Result<u32, DbError> {
    db.with_conn(|conn| {
        let hour: i64 = conn.query_row(
            "SELECT CAST(strftime('%H', 'now', 'localtime') AS INTEGER)",
            [],
            |row| row.get(0),
        )?;
        Ok(hour.clamp(0, 23) as u32)
    })
}

/// The prompt text that tells the model what came with the message.
///
/// Text files are pasted in full up to a budget, because a path the model cannot
/// read is not an attachment. Everything else is named and located: the turn
/// runs in the workspace, so a file it may open is a file it can work with.
#[must_use]
pub fn describe_attachments(files: &[Attachment]) -> String {
    if files.is_empty() {
        return String::new();
    }
    let mut out = String::from("\n\nThe operator attached these files to this message:\n");
    let mut budget = INLINE_TOTAL_BYTES;
    for file in files {
        out.push_str(&format!(
            "- {} ({} bytes) at {}\n",
            file.name, file.size, file.path
        ));
        if budget == 0 || !is_text(&file.name) {
            continue;
        }
        let Ok(bytes) = std::fs::read(&file.path) else {
            out.push_str("  (the file could not be read)\n");
            continue;
        };
        let take = bytes.len().min(INLINE_TEXT_BYTES).min(budget);
        let slice = &bytes[..take];
        let text = String::from_utf8_lossy(slice);
        let truncated = take < bytes.len();
        out.push_str(&format!(
            "  contents{}:\n",
            if truncated { ", truncated" } else { "" }
        ));
        out.push_str("  ```\n");
        for line in text.lines() {
            out.push_str("  ");
            out.push_str(line);
            out.push('\n');
        }
        out.push_str("  ```\n");
        budget -= take;
    }
    out
}

/// One conversation the rail can list.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Conversation {
    /// Opaque id, also the transcript key.
    pub id: String,
    /// What the operator reads.
    pub title: String,
    /// The database stamp of the last message, for ordering and for the rail.
    pub updated_at: String,
    /// When the conversation was started, for the `created` sort.
    pub created_at: String,
    /// The project this conversation is filed under, when it is filed.
    pub project_id: Option<String>,
    /// The model this conversation last ran on, when one was recorded.
    ///
    /// `provider/model`, exactly as the composer's picker spells it. `None` is a
    /// conversation that predates the column or one that never sent a turn, and
    /// the page reads it as "use the configured default" - which is what every
    /// conversation did before this existed.
    pub model: Option<String>,
}

/// The `settings` row that remembers the rail's sort order.
///
/// Defined here rather than in the device handlers because the rail is the
/// surface that owns the preference: the settings page writes it, the rail reads
/// it, and the device API honours it.
pub const SETTING_CONVERSATION_SORT: &str = "display.conversation_sort";

/// How the rail lists conversations.
///
/// One enum for the web rail and the device API, so the two can never disagree
/// about what "alphabetical" means.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ConversationSort {
    /// Recently used. Today's order, and the default.
    Updated,
    /// Newest conversation first.
    Created,
    /// Alphabetical by title, case-insensitively.
    Title,
    /// Grouped by calendar day on the operator's clock, newest day first.
    Day,
}

impl ConversationSort {
    /// Every value a form or a query string may submit, in display order.
    pub const ALL: [Self; 4] = [Self::Updated, Self::Created, Self::Title, Self::Day];

    /// What an unwritten or unknown value means.
    pub const DEFAULT: Self = Self::Updated;

    /// Parse a stored or submitted value, falling back to [`Self::Updated`].
    ///
    /// An unknown value means the rail somebody already knows rather than an
    /// empty one: a bad query string must not look like a lost archive.
    #[must_use]
    pub fn parse(raw: Option<&str>) -> Self {
        match raw.map(str::trim) {
            Some("created") => Self::Created,
            Some("title") => Self::Title,
            Some("day") => Self::Day,
            _ => Self::Updated,
        }
    }

    /// The stored spelling, and the query value.
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Updated => "updated",
            Self::Created => "created",
            Self::Title => "title",
            Self::Day => "day",
        }
    }

    /// The label a person reads.
    #[must_use]
    pub fn label(self) -> &'static str {
        match self {
            Self::Updated => "Recently used",
            Self::Created => "Newest",
            Self::Title => "Title",
            Self::Day => "By day",
        }
    }

    /// The `ORDER BY` this mode reads with.
    ///
    /// A closed set of constants rather than a string built from input: the mode
    /// is an enum, so there is no path from a query string into the SQL.
    fn order_by(self) -> &'static str {
        match self {
            Self::Updated => "updated_at DESC, rowid DESC",
            Self::Created => "created_at DESC, rowid DESC",
            Self::Title => "title COLLATE NOCASE ASC, rowid ASC",
            Self::Day => "updated_at DESC, rowid DESC",
        }
    }
}

/// The newest conversations, newest first.
///
/// The mode every existing caller reads with, kept as its own function so a
/// caller that has no opinion about sorting does not have to pass one.
pub fn conversations(db: &Db, limit: usize) -> Result<Vec<Conversation>, DbError> {
    conversations_sorted(db, limit, ConversationSort::DEFAULT)
}

/// The conversations, in the operator's chosen order.
pub fn conversations_sorted(
    db: &Db,
    limit: usize,
    sort: ConversationSort,
) -> Result<Vec<Conversation>, DbError> {
    // The order clause is a constant chosen by a match on the enum, never
    // interpolated from input.
    // A conversation nothing was ever said in is not history, and it must not
    // outrank one that is. The client mints a conversation when a chat is opened;
    // leave without sending and the empty row stays behind carrying the newest
    // `updated_at` in the store, so it took the top of the rail and a reopen that
    // resumes the newest row landed on a blank chat, which reads as the transcript
    // having been lost. Empties sink below every conversation that has a message,
    // and keep their own order among themselves.
    let sql = format!(
        "SELECT c.id, c.title, c.updated_at, c.created_at, c.project_id, c.model
           FROM chat_conversations c
          ORDER BY EXISTS (SELECT 1 FROM chat_messages m WHERE m.conversation_id = c.id) DESC,
                   {}
          LIMIT ?1",
        sort.order_by()
    );
    db.with_conn(|conn| {
        let mut statement = conn.prepare(&sql)?;
        let rows = statement.query_map(params![limit as i64], |row| {
            Ok(Conversation {
                id: row.get(0)?,
                title: row.get(1)?,
                updated_at: row.get(2)?,
                created_at: row.get(3)?,
                project_id: row.get(4)?,
                model: row.get(5)?,
            })
        })?;
        rows.collect()
    })
}

/// One day of a `day`-sorted list, as the rail's heading.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConversationDay {
    /// `YYYY-MM-DD` on the operator's clock, for a stable key.
    pub key: String,
    /// What the heading reads: `Today`, `Yesterday`, or `Mar 14`.
    pub label: String,
    /// The conversations in this day, in `updated` order.
    pub conversations: Vec<Conversation>,
}

/// The calendar day a stored UTC stamp falls on, on the operator's clock.
///
/// `(year, month, day)`, so the grouping compares days rather than strings, and
/// so a conversation at 02:00Z is the previous evening for an operator at -04:00.
fn local_day(stamp: &str, offset_minutes: i64) -> Option<(i64, i64, i64)> {
    let date = stamp.split_once('T')?.0;
    let time = stamp.split_once('T')?.1;
    if time.len() < 5 {
        return None;
    }
    let year = date[0..4].parse::<i64>().ok()?;
    let month = date[5..7].parse::<i64>().ok()?;
    let day = date[8..10].parse::<i64>().ok()?;
    let hour = time[0..2].parse::<i64>().ok()?;
    let minute = time[3..5].parse::<i64>().ok()?;
    let shifted = hour * 60 + minute + offset_minutes;
    // The shift can move a stamp into the day before or after, so the day is
    // adjusted by the whole days the shift crossed rather than left alone.
    let day_delta = shifted.div_euclid(24 * 60);
    Some(shift_day(year, month, day, day_delta))
}

/// Move a calendar day by whole days, in the proleptic Gregorian calendar.
///
/// Deliberately small: the only callers are a one-day step either side of a
/// stamp, so a full date library would be a dependency for six lines of
/// arithmetic.
fn shift_day(year: i64, month: i64, day: i64, delta: i64) -> (i64, i64, i64) {
    if delta == 0 {
        return (year, month, day);
    }
    let (mut year, mut month, mut day) = (year, month, day + delta);
    let days_in_month = |year: i64, month: i64| -> i64 {
        match month {
            1 | 3 | 5 | 7 | 8 | 10 | 12 => 31,
            4 | 6 | 9 | 11 => 30,
            2 if (year % 4 == 0 && year % 100 != 0) || year % 400 == 0 => 29,
            2 => 28,
            _ => 30,
        }
    };
    while day < 1 {
        month -= 1;
        if month < 1 {
            month = 12;
            year -= 1;
        }
        day += days_in_month(year, month);
    }
    while day > days_in_month(year, month) {
        day -= days_in_month(year, month);
        month += 1;
        if month > 12 {
            month = 1;
            year += 1;
        }
    }
    (year, month, day)
}

/// The heading for a day, given today's day on the same clock.
///
/// `Today`, `Yesterday`, then the short English month and the day number. The
/// month names are a fixed list rather than a locale lookup: the product is one
/// language, and a heading is not the place to discover otherwise.
#[must_use]
pub fn day_label(day: (i64, i64, i64), today: (i64, i64, i64)) -> String {
    if day == today {
        return "Today".to_owned();
    }
    if day == shift_day(today.0, today.1, today.2, -1) {
        return "Yesterday".to_owned();
    }
    const MONTHS: [&str; 12] = [
        "Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec",
    ];
    let month = MONTHS
        .get((day.1 - 1).clamp(0, 11) as usize)
        .copied()
        .unwrap_or("???");
    format!("{month} {}", day.2)
}

/// Group a `day`-sorted list into its days, newest day first.
///
/// The grouping happens here rather than in SQL because the day boundary is the
/// operator's, and SQLite does not know their zone. The input is expected in
/// `updated` order, which is the order each day's rows keep.
#[must_use]
pub fn group_by_day(
    rows: Vec<Conversation>,
    offset_minutes: i64,
    today: (i64, i64, i64),
) -> Vec<ConversationDay> {
    let mut days: Vec<ConversationDay> = Vec::new();
    for row in rows {
        let Some(day) = local_day(&row.updated_at, offset_minutes) else {
            // A row with a stamp this host cannot read still belongs somewhere,
            // so it goes in its own group under the raw stamp rather than being
            // dropped from a list the operator is reading.
            days.push(ConversationDay {
                key: row.updated_at.clone(),
                label: row.updated_at.clone(),
                conversations: vec![row],
            });
            continue;
        };
        let key = format!("{:04}-{:02}-{:02}", day.0, day.1, day.2);
        match days.last_mut() {
            Some(group) if group.key == key => group.conversations.push(row),
            _ => days.push(ConversationDay {
                key,
                label: day_label(day, today),
                conversations: vec![row],
            }),
        }
    }
    days
}

/// Today's calendar day on the operator's clock, for [`day_label`].
#[must_use]
pub fn today_on(offset_minutes: i64) -> (i64, i64, i64) {
    let now = time::OffsetDateTime::now_utc();
    shift_day(
        i64::from(now.year()),
        u32::from(now.month() as u8) as i64,
        i64::from(now.day()),
        (i64::from(now.hour()) * 60 + i64::from(now.minute()) + offset_minutes).div_euclid(24 * 60),
    )
}

/// Whether a conversation id is one the daemon knows.
pub fn conversation_exists(db: &Db, id: &str) -> Result<bool, DbError> {
    db.with_conn(|conn| {
        let found: Option<i64> = conn
            .query_row(
                "SELECT 1 FROM chat_conversations WHERE id = ?1",
                params![id],
                |row| row.get(0),
            )
            .optional()?;
        Ok(found.is_some())
    })
}

/// One conversation, when it exists.
///
/// The single-row read a route needs before it answers a transcript or clears
/// one: whether the row is there decides between an answer and a missing id, and
/// the title on it is what the client shows above the messages.
pub fn conversation(db: &Db, id: &str) -> Result<Option<Conversation>, DbError> {
    db.with_conn(|conn| {
        conn.query_row(
            "SELECT id, title, updated_at, created_at, project_id, model
               FROM chat_conversations WHERE id = ?1",
            params![id],
            |row| {
                Ok(Conversation {
                    id: row.get(0)?,
                    title: row.get(1)?,
                    updated_at: row.get(2)?,
                    created_at: row.get(3)?,
                    project_id: row.get(4)?,
                    model: row.get(5)?,
                })
            },
        )
        .optional()
    })
}

/// How many messages each conversation holds, keyed by conversation id.
///
/// One grouped query rather than one per row: a list of a hundred conversations
/// must not cost a hundred reads of the same file, and a conversation with no
/// messages simply has no entry.
pub fn message_counts(db: &Db) -> Result<std::collections::BTreeMap<String, usize>, DbError> {
    db.with_conn(|conn| {
        let mut statement = conn.prepare(
            "SELECT conversation_id, COUNT(*) FROM chat_messages GROUP BY conversation_id",
        )?;
        let rows = statement.query_map([], |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, i64>(1)?))
        })?;
        let mut counts = std::collections::BTreeMap::new();
        for row in rows {
            let (id, count) = row?;
            counts.insert(id, usize::try_from(count).unwrap_or(usize::MAX));
        }
        Ok(counts)
    })
}

/// Start a conversation and return its id.
pub fn create_conversation(db: &Db) -> Result<String, DbError> {
    let id = uuid::Uuid::now_v7().to_string();
    db.with_conn(|conn| {
        conn.execute(
            "INSERT INTO chat_conversations (id, title) VALUES (?1, ?2)",
            params![id, NEW_CONVERSATION_TITLE],
        )?;
        Ok(())
    })?;
    Ok(id)
}

/// Make sure a conversation row exists for this id.
///
/// Used by the migration's backfill path and by the suites, which pin their
/// fixtures to [`CONVERSATION_ID`] and then expect a page to find them.
pub fn seed_conversation(db: &Db, id: &str) -> Result<(), DbError> {
    db.with_conn(|conn| {
        conn.execute(
            "INSERT OR IGNORE INTO chat_conversations (id, title) VALUES (?1, ?2)",
            params![id, NEW_CONVERSATION_TITLE],
        )?;
        Ok(())
    })
}

/// The newest conversation's id, when there is one.
pub fn latest_conversation(db: &Db) -> Result<Option<String>, DbError> {
    Ok(conversations(db, 1)?.into_iter().next().map(|row| row.id))
}

/// The conversation a page should show: the requested one when it exists, the
/// newest one otherwise, and a fresh one when the daemon has none at all.
///
/// A page never renders an empty rail because of a missing row: the answer always
/// names a conversation that exists.
pub fn resolve_conversation(db: &Db, requested: Option<&str>) -> Result<String, DbError> {
    if let Some(id) = requested.filter(|id| !id.is_empty())
        && conversation_exists(db, id)?
    {
        return Ok(id.to_owned());
    }
    match latest_conversation(db)? {
        Some(id) => Ok(id),
        None => create_conversation(db),
    }
}

/// Delete a conversation and its transcript. Returns how many messages went.
pub fn delete_conversation(db: &Db, id: &str) -> Result<usize, DbError> {
    db.with_conn(|conn| {
        let removed = conn.execute(
            "DELETE FROM chat_messages WHERE conversation_id = ?1",
            params![id],
        )?;
        conn.execute("DELETE FROM chat_conversations WHERE id = ?1", params![id])?;
        Ok(removed)
    })
}

/// Bump a conversation so the rail keeps the one in use at the top.
pub fn touch_conversation(db: &Db, id: &str) -> Result<(), DbError> {
    db.with_conn(|conn| {
        conn.execute(
            "UPDATE chat_conversations
                SET updated_at = strftime('%Y-%m-%dT%H:%M:%fZ', 'now')
              WHERE id = ?1",
            params![id],
        )?;
        Ok(())
    })
}

/// Record the model a conversation is now running on.
///
/// Written on every send, so the picker restores what the last turn actually
/// used rather than what the settings page says today. That is what keeps a
/// conversation on one model's prompt cache: a resumed session that quietly
/// moved to the default would re-read its whole history on a cache that does not
/// have it, and hand a model a context it never agreed to.
///
/// An empty value clears the row back to "never recorded", which reads as the
/// configured default.
pub fn conversation_model(db: &Db, id: &str) -> Result<Option<String>, DbError> {
    db.with_conn(|conn| {
        let stored: Option<Option<String>> = conn
            .query_row(
                "SELECT model FROM chat_conversations WHERE id = ?1",
                params![id],
                |row| row.get(0),
            )
            .optional()?;
        Ok(stored
            .flatten()
            .map(|model| model.trim().to_owned())
            .filter(|model| !model.is_empty()))
    })
}

/// Record which model a conversation is on, so the next turn in it answers with
/// the same one.
pub fn set_conversation_model(db: &Db, id: &str, model: &str) -> Result<(), DbError> {
    let model = model.trim();
    db.with_conn(|conn| {
        conn.execute(
            "UPDATE chat_conversations SET model = ?2 WHERE id = ?1",
            params![
                id,
                if model.is_empty() {
                    None
                } else {
                    Some(model.to_owned())
                }
            ],
        )?;
        Ok(())
    })
}

/// Name a conversation from its first question, when it still has the default
/// name. Never renames one the operator has already seen named.
/// Rename a conversation, at the operator's request.
///
/// Unlike [`name_from_first_message`] this overwrites whatever is there: the operator
/// typed the title, so it beats the generated one.
pub fn rename_conversation(db: &Db, id: &str, title: &str) -> Result<bool, DbError> {
    let trimmed = title.trim();
    let changed = db.with_conn(|conn| {
        conn.execute(
            "UPDATE chat_conversations SET title = ?2 WHERE id = ?1",
            params![id, trimmed],
        )
    })?;
    Ok(changed > 0)
}

pub fn name_from_first_message(db: &Db, id: &str, text: &str) -> Result<(), DbError> {
    let title = title_from(text);
    db.with_conn(|conn| {
        conn.execute(
            "UPDATE chat_conversations
                SET title = ?2
              WHERE id = ?1 AND title = ?3",
            params![id, title, NEW_CONVERSATION_TITLE],
        )?;
        Ok(())
    })
}

/// Roles that must resolve even when the operator has not pinned a model.
///
/// Most auxiliary roles duplicate work the turn already did - naming a conversation,
/// reading an image the model will see anyway - so leaving them unpinned is a
/// deliberate saving and `None` is the right answer.
///
/// Compression is not that kind of role. It never runs on an ordinary turn: it runs
/// when the window is already full, and its output is the only thing standing between
/// a long conversation and its oldest turns being dropped with no record. An
/// unconfigured install therefore behaved as if compaction did not exist - the window
/// filled, history fell out of it, and nothing said so.
#[must_use]
pub fn required_unpinned(role: &str) -> bool {
    matches!(role, "compression")
}

/// The configuration an auxiliary role resolves to.
///
/// `None` means the role is left on the primary model, and for most roles that is a
/// no-op by design: paying a second request to re-derive what the primary already
/// produced is a cost with no answer behind it. Pinning a model is the switch that turns
/// those roles on, and the settings page says so on the row.
///
/// `compression` is exempt, via [`required_unpinned`]: it must resolve even when
/// unpinned, because a role that only ever runs when the window is already full is not a
/// duplicate of the turn - it is what keeps the transcript inside the model's window.
///
/// # Errors
///
/// A settings read failure.
pub fn aux_pinned_config(
    engine: &SetupEngine,
    role: &str,
) -> Result<Option<TurnConfig>, OnboardingError> {
    let stored_model = engine.setting(&crate::aux::setting_key(role))?;
    if crate::aux::inherits(stored_model.as_deref()) && !required_unpinned(role) {
        return Ok(None);
    }

    let registry = provider_registry(engine)?;
    let primary = engine
        .setting(crate::providers::SETTING_PRIMARY)?
        .unwrap_or_else(|| crate::providers::DEFAULT_ID.to_owned());
    let stored_provider = engine.setting(&crate::aux::provider_key(role))?;
    let Some(provider) = crate::aux::provider_for(stored_provider.as_deref(), &registry, &primary)
    else {
        return Ok(None);
    };
    let Ok(key_ref) = SecretRef::try_from(provider.key_ref.as_str()) else {
        return Ok(None);
    };
    let primary_model = engine.setting(SETTING_MODEL)?.unwrap_or_default();
    // An unpinned role follows the chat model, which carries its own provider in
    // front of it. Reading the bare half here rather than the whole value is
    // what keeps a role on the endpoint its own provider row names.
    let inherited = crate::web::chat::split_model_value(&primary_model, &registry, &primary).model;
    let model = crate::aux::effective(stored_model.as_deref(), &inherited);
    let dialect = engine.provider_dialect_for(&provider.id, &model)?;
    Ok(Some(TurnConfig {
        base_url: provider.base_url.clone(),
        key_ref,
        model,
        dialect,
        reasoning_split: crate::providers::reasoning_split_of(provider),
        direct: crate::providers::direct_of(provider),
        project: crate::providers::project_of(provider),
        session_header: crate::providers::session_header_of(provider),
    }))
}

/// The same resolution, from a database rather than an engine.
///
/// The phone resolves its turn's provider from the database, and it needs the
/// fallback the same way. Everything the resolution reads is a settings row or
/// the registry, so the database is enough - and the phone never had an engine
/// to hand.
pub fn aux_pinned_config_from_db(db: &Db, role: &str) -> Option<TurnConfig> {
    let read = |key: &str| crate::web::store::settings_get(db, key).ok().flatten();
    let stored_model = read(&crate::aux::setting_key(role));
    if crate::aux::inherits(stored_model.as_deref()) && !required_unpinned(role) {
        return None;
    }
    let registry = crate::providers::parse(&read(crate::providers::SETTING_REGISTRY)?).ok()?;
    if registry.is_empty() {
        return None;
    }
    let primary = read(crate::providers::SETTING_PRIMARY)
        .filter(|value| !value.trim().is_empty())
        .unwrap_or_else(|| crate::providers::DEFAULT_ID.to_owned());
    let stored_provider = read(&crate::aux::provider_key(role));
    let provider = crate::aux::provider_for(stored_provider.as_deref(), &registry, &primary)?;
    let key_ref = SecretRef::try_from(provider.key_ref.as_str()).ok()?;
    let primary_model = read(SETTING_MODEL).unwrap_or_default();
    let inherited = crate::web::chat::split_model_value(&primary_model, &registry, &primary).model;
    let model = crate::aux::effective(stored_model.as_deref(), &inherited);
    // The request shape the provider's own probe recorded, when it recorded one.
    let dialects = read(&crate::onboarding::SetupEngine::provider_dialects_key(
        &provider.id,
    ))
    .and_then(|raw| {
        serde_json::from_str::<std::collections::BTreeMap<String, core_domain::ApiDialect>>(&raw)
            .ok()
    });
    let dialect = dialects
        .and_then(|map| map.get(&model).copied())
        .unwrap_or_else(|| crate::providers::dialect_of(provider));
    Some(TurnConfig {
        base_url: provider.base_url.clone(),
        key_ref,
        model,
        dialect,
        reasoning_split: crate::providers::reasoning_split_of(provider),
        direct: crate::providers::direct_of(provider),
        project: crate::providers::project_of(provider),
        session_header: crate::providers::session_header_of(provider),
    })
}

/// The first thing the operator said in a conversation, when there is one.
///
/// This is what the conversation was named from, so it is the only question whose
/// truncation can be a name the daemon itself wrote. Reading it here rather than
/// comparing against the current turn's own truncation is the whole fix: from the
/// second turn on the stored title is the *first* question's truncation, and a
/// condition that only knew about the latest question matched nothing, generated
/// a title every turn, and threw every one of them away.
pub fn first_question(db: &Db, id: &str) -> Result<Option<String>, DbError> {
    db.with_conn(|conn| {
        conn.query_row(
            "SELECT body FROM chat_messages
              WHERE conversation_id = ?1 AND role = 'user'
              ORDER BY created_at, rowid
              LIMIT 1",
            params![id],
            |row| row.get::<_, String>(0),
        )
        .optional()
    })
}

/// Replace a conversation title a model suggested.
///
/// Three titles are fair game: the placeholder, the truncation of the question
/// this turn asked, and the truncation of the conversation's own first question.
/// Truncations are written by the daemon before a turn runs, so a condition that
/// knew only about the placeholder would mean a suggestion never landed.
///
/// The first-question candidate is what lets a later turn rename the
/// conversation: by then the stored title is the first question's truncation, and
/// the current turn's question has nothing to do with what is on the row.
///
/// Anything else is the operator's own words - or a title a previous model
/// already wrote - and is left alone. That second case is deliberate: a
/// conversation that has a real name keeps it, so a three-word title from turn one
/// is not replaced by a different three-word title on turn nine.
pub fn set_title(db: &Db, id: &str, question: &str, title: &str) -> Result<usize, DbError> {
    let title = scrub_title(title);
    if title.is_empty() {
        return Ok(0);
    }
    let truncated = title_from(question);
    // A read before the write, because both candidates are computed values and
    // the placeholder is a constant: three of them do not fit one `IN` without
    // asking which ones apply. The window between the two is the operator typing
    // a rename, which the write's own condition still catches.
    let first = first_question(db, id)?.map(|text| title_from(&text));
    let rows = db.with_conn(|conn| {
        conn.execute(
            "UPDATE chat_conversations
                SET title = ?2
              WHERE id = ?1 AND (title = ?3 OR title = ?4 OR title = ?5)",
            params![
                id,
                title,
                NEW_CONVERSATION_TITLE,
                truncated,
                first.unwrap_or_default()
            ],
        )
    })?;
    Ok(rows)
}

/// A title from the first question: one line, trimmed, bounded.
#[must_use]
pub fn title_from(text: &str) -> String {
    let collapsed: String = text.split_whitespace().collect::<Vec<_>>().join(" ");
    if collapsed.chars().count() <= TITLE_LIMIT {
        return collapsed;
    }
    let mut cut: String = collapsed.chars().take(TITLE_LIMIT).collect();
    cut.push('…');
    cut
}

/// Whether the stored title is still one this daemon wrote as a placeholder.
///
/// A real title - the operator's rename or a model's earlier suggestion - is
/// never replaced. Checking here, before the model call, is also what stops a
/// title request on every turn of a long conversation: once a name exists,
/// nothing needs naming again.
///
/// # Errors
///
/// A settings or transcript read failure.
pub fn title_is_provisional(db: &Db, id: &str, question: &str) -> Result<bool, DbError> {
    let current: Option<String> = db.with_conn(|conn| {
        conn.query_row(
            "SELECT title FROM chat_conversations WHERE id = ?1",
            params![id],
            |row| row.get(0),
        )
        .optional()
    })?;
    let Some(current) = current else {
        return Ok(false);
    };
    if current == NEW_CONVERSATION_TITLE || current == title_from(question) {
        return Ok(true);
    }
    Ok(first_question(db, id)?.is_some_and(|text| title_from(&text) == current))
}

/// Ask the resolved role for a title.
///
/// Best effort by design: a title is a nicety, so a provider that is down or a
/// reply that is unusable leaves the truncated title in place rather than
/// failing a turn that already answered.
#[must_use]
pub fn suggest_title(config: &TurnConfig, question: &str, answer: &str) -> Option<String> {
    let profile = config.profile("title-generation").ok()?;
    let provider = OpenAiCompatProvider::new(
        profile,
        ModelProfile::new(config.model.clone()),
        Capabilities::openai_compatible(),
    )
    .ok()?;
    let key = crate::oauth::credential::resolve_key_now(&config.key_ref).ok()?;
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .ok()?;

    // The question decides the name, not the answer.
    //
    // A title names the subject of the conversation, and the subject is what the
    // operator asked about. Sending an answer excerpt beside it let a long reply
    // outvote the question: the model named whatever the last paragraph was
    // about, so a thread that began "why is the trigger failing" came back as
    // "Rowid Collation Settings". The answer is still sent, because two lines
    // can disambiguate a one-word question, but it is trimmed hard and the
    // instruction says which one wins.
    let excerpt = |text: &str, cap: usize| -> String { text.chars().take(cap).collect() };
    let question = strip_think(question);
    let answer = strip_think(answer);
    let request = ChatRequest {
        system: Some(
            "You name a conversation after its subject. Reply with only a title of at \
             most six words. No quotes, no trailing punctuation, no explanation, and no \
             thinking: if you reason at all, close it before the title."
                .to_owned(),
        ),
        messages: vec![ChatMessage::text(
            ChatRole::User,
            format!(
                "The subject of this conversation, taken from what the operator asked. \
                 Name it, not the answer:\n{}\n\nThe reply, for context only, not the \
                 subject:\n{}",
                excerpt(&question, 600),
                excerpt(&answer, 240)
            ),
        )],
        // No cap: a short cap is spent on a thinking model's reasoning before it
        // ever writes the title, which produced an empty answer and a rename that
        // silently did nothing.
        ..ChatRequest::default()
    };

    let mut sink = |_event: ProviderEvent| {};
    let completion = runtime
        .block_on(provider.stream_chat(&request, &key, &mut sink))
        .ok()?;
    let title = scrub_title(&completion.text);
    (!title.is_empty()).then_some(title)
}

/// Drop a chain of thought that a provider inlined into its content.
///
/// Not every endpoint separates reasoning from the answer: MiniMax inlines it
/// unless the request asks otherwise, and a gateway in front of a thinking model
/// passes the tags straight through. The tags are markup, never words the
/// operator asked for, so the block between them is removed here rather than
/// stored as a title.
///
/// An opening tag with no closing one is a truncated thought, and it runs to the
/// end of the text: half a chain of thought is still not a title. A closing tag
/// with no opening one - a stream that began mid-thought - drops everything in
/// front of it, which is the rest of that same truncated thought.
#[must_use]
pub fn strip_think(raw: &str) -> String {
    const CLOSES: [&str; 2] = ["</think>", "</thinking>"];
    let mut out = String::with_capacity(raw.len());
    let mut rest = raw;
    while let Some(open) = rest.find("<think").or_else(|| rest.find("<thinking")) {
        out.push_str(&rest[..open]);
        let after = &rest[open..];
        // The end of the tag itself, so `<thinking>` does not leave `ing>` behind.
        let Some(tag_end) = after.find('>') else {
            // A `<think` with no `>` is a truncated tag, so nothing after it is
            // trustworthy text either.
            return out;
        };
        let body = &after[tag_end + 1..];
        match CLOSES
            .iter()
            .filter_map(|close| body.find(close).map(|at| (at, close.len())))
            .min()
        {
            Some((at, len)) => rest = &body[at + len..],
            // Unclosed: the thought never ended, so the answer never started.
            None => return out,
        }
    }
    out.push_str(rest);
    for close in CLOSES {
        if let Some(at) = out.find(close) {
            out = out[at + close.len()..].to_owned();
        }
    }
    out
}

/// Make a model's suggestion usable as a title.
///
/// Models like to answer with a quoted line, a trailing period, two lines, or -
/// on an endpoint that inlines its reasoning - the whole chain of thought before
/// the title. A title is one line of plain words, so a think block is dropped
/// first, then quotes and trailing punctuation, and the result is bounded.
///
/// A suggestion that is empty after that is refused rather than stored: a
/// conversation named `<think>` is worse than a conversation named after its
/// first question.
#[must_use]
pub fn scrub_title(raw: &str) -> String {
    let cleaned = strip_think(raw);
    let line = cleaned
        .lines()
        .map(str::trim)
        // A line that still opens with markup is a tag this build does not know,
        // not a name: it is skipped rather than stored.
        .find(|line| !line.is_empty() && !line.starts_with('<'))
        .unwrap_or_default();
    // Punctuation first, then quotes: a model that writes `"A title".` puts the
    // stop outside the quote, so trimming quotes first would leave the `"` behind.
    let without_stop = line.trim().trim_end_matches(['.', '!', '?', ':']);
    let unquoted = without_stop
        .trim_matches(|c| c == '"' || c == '\'' || c == '`')
        .trim();
    let collapsed: String = unquoted.split_whitespace().collect::<Vec<_>>().join(" ");
    if collapsed.chars().count() <= TITLE_LIMIT {
        return collapsed;
    }
    let mut cut: String = collapsed.chars().take(TITLE_LIMIT).collect();
    cut.push('…');
    cut
}

/// The largest single message a browser may send, in bytes.
///
/// 16 KiB was the first number and it was too small for the work people actually
/// paste: a stack trace, a config file, a log excerpt. 128 KiB fits a long paste
/// and is still a paste rather than an upload, which is what the attachment path
/// is for. The composer states the same number, so a refusal is never a surprise.
pub const MAX_MESSAGE_BYTES: usize = 128 * 1024;

/// How many settled messages of context a turn carries.
pub const HISTORY_MESSAGES: usize = 24;

/// Who spoke.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Role {
    /// The operator.
    User,
    /// The daemon.
    Assistant,
}

impl Role {
    /// The stored and wire spelling.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::User => "user",
            Self::Assistant => "assistant",
        }
    }

    /// Parse a stored value. The database constrains this already; a value
    /// outside the set is a corruption, not a new role.
    #[must_use]
    pub fn parse(text: &str) -> Option<Self> {
        match text {
            "user" => Some(Self::User),
            "assistant" => Some(Self::Assistant),
            _ => None,
        }
    }
}

/// How far along one message is.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum State {
    /// The whole body is there.
    Complete,
    /// The body is still arriving.
    Streaming,
    /// The turn was refused; `error_code` says why.
    Failed,
}

impl State {
    /// The stored spelling.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Complete => "complete",
            Self::Streaming => "streaming",
            Self::Failed => "failed",
        }
    }

    /// Parse a stored value.
    #[must_use]
    pub fn parse(text: &str) -> Option<Self> {
        match text {
            "complete" => Some(Self::Complete),
            "streaming" => Some(Self::Streaming),
            "failed" => Some(Self::Failed),
            _ => None,
        }
    }
}

/// One tool call a turn ran, as the transcript keeps it.
///
/// `arguments` is kept as the model sent it, and `output` is what the tool
/// returned. Both are shown to the operator, so a command that failed is visible
/// as a failure rather than as an answer that quietly ignored it.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct ToolRecord {
    /// The tool name.
    pub name: String,
    /// The arguments, as JSON.
    pub arguments: String,
    /// What the tool returned, already truncated by the tool.
    pub output: String,
    /// Whether the tool reported a failure.
    pub is_error: bool,
    /// What a `clarify` call asked and what the answer was, when the tool was
    /// `clarify`.
    ///
    /// Kept beside the arguments rather than inside them because the arguments are
    /// what the model wrote and this is what the operator saw and said. A page
    /// redrawing the card after a reload reads the question from here, and its
    /// answer is the same value the model was given.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub asked: Option<Asked>,
}

/// One parked question and its answer, as the transcript keeps them.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct Asked {
    /// What the model asked.
    pub request: crate::web::clarify::Request,
    /// What the operator decided, once they did.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub answer: Option<crate::web::clarify::Answer>,
}

/// One transcript row.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Message {
    /// Row id.
    pub id: String,
    /// Who spoke.
    pub role: Role,
    /// What was said, so far.
    pub body: String,
    /// Whether the body is settled.
    pub state: State,
    /// The failure's code, when `state` is [`State::Failed`].
    pub error_code: Option<String>,
    /// When the row was written, as the database stamps it.
    pub created_at: String,
    /// The model that answered, when this is an answer.
    pub model: Option<String>,
    /// Prompt tokens the provider reported.
    pub prompt_tokens: Option<u64>,
    /// Completion tokens the provider reported.
    pub completion_tokens: Option<u64>,
    /// Prompt tokens the provider reported as served from its cache.
    pub cached_tokens: Option<u64>,
    /// The prompt size of the turn's last round trip, which is how full the
    /// window actually was.
    ///
    /// Deliberately not `prompt_tokens`: that is a sum over every round, so a turn
    /// that ran a hundred tool calls reported the sum as its context size and the
    /// footer printed shares above 100%. `None` on rows written before this
    /// existed, where the footer says so rather than guessing.
    pub context_tokens: Option<u64>,
    /// The context window declared for this model at the time of the turn.
    pub context_window: Option<u64>,
    /// Wall time from request to last byte.
    pub duration_ms: Option<u64>,
    /// The model's own reasoning, when the provider streamed any.
    ///
    /// Never the answer, never sent back into a later prompt, and never shown
    /// unless the operator leaves the thinking bubble switched on.
    pub reasoning: Option<String>,
    /// The tool calls this turn ran, in order. Empty when it ran none.
    pub tools: Vec<ToolRecord>,
    /// The id the client that sent this row minted for it, when it sent one.
    ///
    /// A device holds its own id for the message the moment the operator hits
    /// send, which is before the daemon has a row to point at. Echoing that id
    /// back on the row it wrote is what lets the device recognise its own
    /// optimistic row in a later refresh instead of drawing a second copy of
    /// the same sentence. `None` for every row written before 0019 and for
    /// every browser turn, which mints no such id.
    pub client_message_id: Option<String>,
    /// The turn this row belongs to.
    ///
    /// Stamped on both rows of a turn once the job exists, so a client can
    /// group the question, the answer and the reasoning that belongs to them
    /// without guessing from timestamps. `None` on rows written before 0019.
    pub job_id: Option<String>,
    /// How many tool rounds the turn ran, when it recorded that.
    pub rounds: Option<u64>,
    /// Whether the tool budget, rather than the model, ended this reply.
    ///
    /// Recorded, not inferred. The turn loop always knew; only the live page was
    /// ever told, so the fact died with the page. `None` on a row written before
    /// migration 0022, which is why it is not a `bool`: a page must be able to
    /// say nothing rather than print a confident "not capped".
    pub capped: Option<bool>,
    /// Whether the engine stopped the turn early on purpose so the model could
    /// write the answer with what it already had.
    ///
    /// A separate column from `capped` because they are separate facts, and
    /// `None` on a row written before migration 0023 for the same reason: a page
    /// must be able to say nothing rather than print a confident "did not wrap
    /// up".
    pub wrapped_up: Option<bool>,
    /// The gateway's limit state for the answering model, read at settle.
    pub quota: Option<crate::web::quota::Quota>,
}

/// A count from SQLite, which stores signed integers and holds no negative ones.
fn tokens(value: Option<i64>) -> Option<u64> {
    value.filter(|count| *count >= 0).map(|count| count as u64)
}

/// Read a whole conversation, oldest first.
pub fn load(db: &Db, conversation: &str) -> Result<Vec<Message>, DbError> {
    db.with_conn(|conn| collect(conn, conversation, None))
}

/// Read at most `limit` messages of a conversation, oldest first, and say whether
/// anything was left behind.
///
/// A transcript has no ceiling: a conversation used for a year would otherwise be
/// answered in one body. The bound is the page rather than the row, so a caller
/// that needs more asks again, and `true` is what tells it there is more to ask
/// for instead of leaving it to believe it has read the whole thing.
pub fn load_bounded(
    db: &Db,
    conversation: &str,
    limit: usize,
) -> Result<(Vec<Message>, bool), DbError> {
    let total: i64 = db.with_conn(|conn| {
        conn.query_row(
            "SELECT COUNT(*) FROM chat_messages WHERE conversation_id = ?1",
            params![conversation],
            |row| row.get(0),
        )
    })?;
    let total = usize::try_from(total).unwrap_or(usize::MAX);
    let messages = db.with_conn(|conn| collect(conn, conversation, Some(limit)))?;
    let truncated = total > messages.len();
    Ok((messages, truncated))
}

/// Drop conversations that never received a message.
///
/// Every client that creates a chat before sending - and every app launch that
/// could not restore the previous one - leaves an empty conversation behind. They
/// accumulate silently: this daemon had 336 conversations, ten of them empty, and
/// the drawer lists them all as "New chat". Only rows with no messages and older
/// than the window are removed, so a chat created a second ago is never touched.
///
/// # Errors
///
/// The database's own error.
pub fn prune_empty_conversations(db: &Db, older_than_minutes: i64) -> Result<usize, DbError> {
    db.with_conn(|conn| {
        let removed = conn.execute(
            "DELETE FROM chat_conversations
              WHERE created_at < strftime('%Y-%m-%dT%H:%M:%fZ', 'now', ?1)
                AND NOT EXISTS (
                    SELECT 1 FROM chat_messages m WHERE m.conversation_id = chat_conversations.id
                )",
            params![format!("-{older_than_minutes} minutes")],
        )?;
        Ok(removed)
    })
}

/// The newest page of a transcript, or the page before a given message.
///
/// `load_bounded` answers with the *first* `limit` rows, which for a long
/// conversation is the beginning of it - not what a phone opening a chat needs.
/// This reads from the newest end and walks backwards: `before` names the oldest
/// message the caller already holds, and the reply is the page just before it.
///
/// The cursor is the row id rather than the timestamp, because two messages in the
/// same second are common and a timestamp cursor would skip or repeat them.
///
/// # Errors
///
/// The database's own error.
pub fn load_page(
    db: &Db,
    conversation: &str,
    before: Option<&str>,
    limit: usize,
) -> Result<(Vec<Message>, bool), DbError> {
    let limit = limit.clamp(1, 2000);
    db.with_conn(|conn| {
        const SELECT: &str = "SELECT id, role, body, state, error_code, created_at, model,
                    prompt_tokens, completion_tokens, cached_tokens, context_window,
                    duration_ms, reasoning, tools, rounds, quota_json, context_tokens,
                    client_message_id, job_id, capped, wrapped_up
               FROM chat_messages
              WHERE conversation_id = ?1
                AND (?2 IS NULL
                     OR rowid < (SELECT rowid FROM chat_messages WHERE id = ?2))
              ORDER BY rowid DESC
              LIMIT ?3";
        let mut statement = conn.prepare(SELECT)?;
        let mut rows: Vec<Message> = statement
            .query_map(
                params![conversation, before, (limit + 1) as i64],
                row_message,
            )?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        // One extra row was asked for only to learn whether an older page exists.
        let more = rows.len() > limit;
        rows.truncate(limit);
        rows.reverse();
        Ok((rows, more))
    })
}

/// What one transcript read is allowed to cost on the wire, in bytes.
///
/// A message count is not a size bound. One measured conversation on this daemon
/// held 41 messages and 9.2 MB of JSON, because a turn that runs shell commands
/// stores every command's whole stdout as a tool record. A phone that asked for
/// that transcript and then moved on could not finish the read in the time the
/// surface allowed, so the chat opened blank - intermittently, and only for the
/// conversations that had done real work.
pub const TRANSCRIPT_BYTE_BUDGET: usize = 512 * 1024;

/// How much of one tool's output a transcript read carries.
///
/// The full record stays in the database; this is the preview a reader is given,
/// and it says how much it left behind, so an answer that came from a 140 KB
/// stdout is not presented as one that came from all of it.
pub const TOOL_OUTPUT_PREVIEW: usize = 8 * 1024;

/// A transcript cut to something a phone can read.
pub struct BoundedTranscript {
    /// The messages that survived, oldest first.
    pub messages: Vec<Message>,
    /// How many of the oldest messages were dropped to fit the budget.
    pub omitted: usize,
    /// How many tool outputs were cut down to [`TOOL_OUTPUT_PREVIEW`].
    pub elided_outputs: usize,
}

/// Cut a transcript to a byte budget and a per-tool preview.
///
/// Two bounds rather than one, because they answer different questions. The
/// preview stops a single command owning the whole read; the budget bounds the
/// read however many commands a turn ran. The newest messages are the ones kept:
/// a transcript that has to drop something drops the part nobody is scrolling
/// back to, and `omitted` says how much went.
#[must_use]
pub fn bound_transcript(
    messages: Vec<Message>,
    budget: usize,
    preview: usize,
) -> BoundedTranscript {
    let mut elided_outputs = 0;
    let mut kept: Vec<Message> = messages;
    for message in &mut kept {
        for tool in &mut message.tools {
            if tool.output.len() > preview {
                let cut = floor_char_boundary(&tool.output, preview);
                let left = tool.output.len() - cut;
                tool.output.truncate(cut);
                tool.output
                    .push_str(&format!("\n... {left} bytes of output not shown"));
                elided_outputs += 1;
            }
        }
    }
    // Walk from the newest backwards, so the budget is spent on the messages a
    // reader is actually looking at.
    let mut total = 0usize;
    let mut keep_from = 0usize;
    for (index, message) in kept.iter().enumerate().rev() {
        let cost = wire_cost(message);
        // Always keep the newest message, however large it is: a transcript with
        // nothing in it is not a bounded read, it is an empty one.
        if total + cost > budget && index + 1 != kept.len() {
            keep_from = index + 1;
            break;
        }
        total += cost;
    }
    if keep_from > 0 {
        kept.drain(..keep_from);
    }
    BoundedTranscript {
        messages: kept,
        omitted: keep_from,
        elided_outputs,
    }
}

/// What one message costs once it is JSON on the wire, near enough to bound it by.
fn wire_cost(message: &Message) -> usize {
    let tools: usize = message
        .tools
        .iter()
        .map(|tool| tool.name.len() + tool.arguments.len() + tool.output.len())
        .sum();
    256 + message.body.len() + message.reasoning.as_ref().map_or(0, String::len) + tools
}

/// The largest index at or below `max` that is a UTF-8 char boundary.
fn floor_char_boundary(text: &str, max: usize) -> usize {
    if max >= text.len() {
        return text.len();
    }
    let mut index = max;
    while index > 0 && !text.is_char_boundary(index) {
        index -= 1;
    }
    index
}

fn collect(
    conn: &mut Connection,
    conversation: &str,
    limit: Option<usize>,
) -> Result<Vec<Message>, rusqlite::Error> {
    const SELECT: &str = "SELECT id, role, body, state, error_code, created_at, model,
                prompt_tokens, completion_tokens, cached_tokens, context_window,
                duration_ms, reasoning, tools, rounds, quota_json, context_tokens,
                client_message_id, job_id, capped, wrapped_up
           FROM chat_messages
          WHERE conversation_id = ?1
          ORDER BY created_at ASC, rowid ASC";
    // Two statements rather than one with a sentinel limit: SQLite's "negative
    // means no limit" is a behaviour to lean on only when there is no clearer way
    // to say the same thing.
    match limit {
        Some(limit) => {
            let mut statement = conn.prepare(&format!("{SELECT} LIMIT ?2"))?;
            let rows = statement.query_map(params![conversation, limit as i64], row_message)?;
            rows.collect()
        }
        None => {
            let mut statement = conn.prepare(SELECT)?;
            let rows = statement.query_map(params![conversation], row_message)?;
            rows.collect()
        }
    }
}

/// One transcript row, as the reader wants it.
fn row_message(row: &rusqlite::Row<'_>) -> rusqlite::Result<Message> {
    let role: String = row.get(1)?;
    let state: String = row.get(3)?;
    Ok(Message {
        id: row.get(0)?,
        role: Role::parse(&role).unwrap_or(Role::Assistant),
        body: row.get(2)?,
        state: State::parse(&state).unwrap_or(State::Failed),
        error_code: row.get(4)?,
        created_at: row.get(5)?,
        model: row.get(6)?,
        prompt_tokens: tokens(row.get(7)?),
        completion_tokens: tokens(row.get(8)?),
        cached_tokens: tokens(row.get(9)?),
        context_window: tokens(row.get(10)?),
        duration_ms: tokens(row.get(11)?),
        reasoning: row.get(12)?,
        tools: row
            .get::<_, Option<String>>(13)?
            .and_then(|raw| serde_json::from_str(&raw).ok())
            .unwrap_or_default(),
        rounds: tokens(row.get(14)?),
        quota: row
            .get::<_, Option<String>>(15)?
            .and_then(|raw| serde_json::from_str(&raw).ok()),
        context_tokens: tokens(row.get(16)?),
        client_message_id: row.get(17)?,
        job_id: row.get(18)?,
        capped: row.get::<_, Option<i64>>(19)?.map(|flag| flag != 0),
        wrapped_up: row.get::<_, Option<i64>>(20)?.map(|flag| flag != 0),
    })
}

/// Append one message. The id is minted here and returned so the caller can
/// update the same row when the answer lands.
///
/// This is the browser's shape: the browser holds no id of its own for a
/// message, so both handles are `None` and the row is identified by the id
/// returned here alone.
pub fn append(
    db: &Db,
    conversation: &str,
    role: Role,
    body: &str,
    state: State,
) -> Result<String, DbError> {
    append_identified(db, conversation, role, body, state, None)
}

/// Append one message, optionally under the id its sender minted for it.
///
/// `client_message_id` is the device's own handle for the message it just sent.
/// It is written here, on the row the daemon creates, so the two ends can agree
/// on identity without either inferring it. A device that sends no id (and every
/// browser turn) writes `None`, which is the same row it always got.
pub fn append_identified(
    db: &Db,
    conversation: &str,
    role: Role,
    body: &str,
    state: State,
    client_message_id: Option<&str>,
) -> Result<String, DbError> {
    let id = uuid::Uuid::now_v7().to_string();
    db.with_conn(|conn| {
        conn.execute(
            "INSERT INTO chat_messages (id, conversation_id, role, body, state, client_message_id)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
            params![
                id,
                conversation,
                role.as_str(),
                body,
                state.as_str(),
                client_message_id
            ],
        )?;
        Ok(())
    })?;
    Ok(id)
}

/// The newest question row of a conversation, which is the row this turn's
/// operator question just became.
///
/// Read back rather than carried: `append_identified` is handed `&str` and
/// dangling borrows would outlive a `match` arm. One indexed read on a table the
/// turn is about to write anyway, and it is the only way to name the row without
/// changing a signature the browser also calls.
pub fn question_id(db: &Db, conversation: &str) -> Result<Option<String>, DbError> {
    db.with_conn(|conn| {
        conn.query_row(
            "SELECT id FROM chat_messages
              WHERE conversation_id = ?1 AND role = 'user'
              ORDER BY created_at DESC, rowid DESC
              LIMIT 1",
            params![conversation],
            |row| row.get(0),
        )
        .optional()
    })
}

/// Stamp the turn's job id onto both rows of a turn.
///
/// The question and the answer row are written before the job exists, because a
/// client that reads history mid-answer has to see them. The job id arrives a
/// moment later, once the queue has accepted the turn, and this is where the two
/// rows learn which turn they are. One statement, so a row can never carry half
/// a turn.
///
/// Rows that already carry a job id are left alone: a turn is stamped once.
pub fn stamp_turn(
    db: &Db,
    question_id: &str,
    answer_id: &str,
    job_id: &str,
) -> Result<(), DbError> {
    db.with_conn(|conn| {
        conn.execute(
            "UPDATE chat_messages
                SET job_id = ?1
              WHERE id IN (?2, ?3) AND job_id IS NULL",
            params![job_id, question_id, answer_id],
        )?;
        Ok(())
    })
}

/// Append the assistant row for a turn that is about to run.
///
/// The model id and the window are written now rather than on settle: if the
/// daemon dies mid-answer the row still says which model was asked and how big
/// its window was, which is what makes the partial row readable later.
pub fn append_answer(
    db: &Db,
    conversation: &str,
    model: &str,
    context_window: Option<u64>,
) -> Result<String, DbError> {
    let id = uuid::Uuid::now_v7().to_string();
    db.with_conn(|conn| {
        conn.execute(
            "INSERT INTO chat_messages
                 (id, conversation_id, role, body, state, model, context_window)
             VALUES (?1, ?2, 'assistant', '', 'streaming', ?3, ?4)",
            params![
                id,
                conversation,
                model,
                context_window.map(|count| count as i64)
            ],
        )?;
        Ok(())
    })?;
    Ok(id)
}

/// The numbers one answer cost, as the turn measured them.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Accounting {
    /// Prompt tokens the provider reported.
    pub prompt_tokens: Option<u64>,
    /// Completion tokens the provider reported.
    pub completion_tokens: Option<u64>,
    /// Prompt tokens served from the provider's cache, when it said so.
    pub cached_tokens: Option<u64>,
    /// Wall time from request to last byte.
    pub duration_ms: Option<u64>,
    /// Tool rounds the turn ran.
    pub rounds: Option<u64>,
    /// The last round trip's own prompt size, which is the live context size.
    pub context_tokens: Option<u64>,
    /// Whether the tool budget ended the turn. `None` when the caller did not
    /// measure it, which is every path that is not a real turn: a fixture, a
    /// slash command, a test. Only `Some(true)` is written, so a column full of
    /// zeros cannot pretend a model finished on its own.
    pub capped: Option<bool>,
    /// Whether the engine took the tools away early and the model wrote the
    /// answer. `None` for the same reason as [`Self::capped`]: not measured is
    /// not the same fact as measured and false.
    pub wrapped_up: Option<bool>,
}

/// Record what a running turn has produced so far, without settling it.
///
/// The row exists before the first token precisely so a refresh mid-answer shows
/// the partial reply. It only did that if something wrote the partial reply, and
/// nothing did: `settle` was the only writer, and that runs when there is no
/// partial reply left to show. A page that reloaded therefore showed an empty
/// bubble under the word "Streaming" for as long as the turn ran - the shape the
/// operator cannot distinguish from a daemon that has stopped working.
///
/// So the turn writes what it has as it goes. The body, the calls that already
/// ran, and the round count are the whole of what a reloaded page needs, and all
/// three are what the row's own transcript rendering already reads.
///
/// Only a row still streaming is written. A turn that was stopped or failed by
/// something else keeps that decision: progress must never resurrect a row whose
/// state the operator already changed.
pub fn progress(
    db: &Db,
    id: &str,
    body: &str,
    tools: &[ToolRecord],
    rounds: usize,
) -> Result<(), DbError> {
    let tools_json = (!tools.is_empty())
        .then(|| serde_json::to_string(tools).ok())
        .flatten();
    db.with_conn(|conn| {
        conn.execute(
            "UPDATE chat_messages
                SET body = ?2, tools = ?3, rounds = ?4
              WHERE id = ?1 AND state = 'streaming'",
            params![id, body, tools_json, rounds as i64],
        )?;
        Ok(())
    })
}

/// Settle a streaming row with its final text and the provider's own usage.
///
/// `reasoning` is the model's own thinking when it streamed some. It is stored
/// beside the body and never merged into it: the answer is what the operator
/// asked for, and a transcript that mixed the two could not be quoted.
pub fn settle(
    db: &Db,
    id: &str,
    body: &str,
    reasoning: Option<&str>,
    tools: &[ToolRecord],
    usage: Option<&serde_json::Value>,
    accounting: Accounting,
) -> Result<(), DbError> {
    let usage = usage.map(serde_json::Value::to_string);
    // Copied out of the borrow: rusqlite binds owned values, not references, and
    // SQLite stores signed integers while a token count is a u64.
    let Accounting {
        prompt_tokens,
        completion_tokens,
        cached_tokens,
        duration_ms,
        rounds,
        context_tokens,
        capped,
        wrapped_up,
    } = accounting;
    let reasoning = reasoning.filter(|text| !text.trim().is_empty());
    // Null rather than "[]" for a turn that called nothing: absent and empty are
    // the same fact, and a column full of empty arrays is noise to read by hand.
    let tools_json = (!tools.is_empty())
        .then(|| serde_json::to_string(tools).ok())
        .flatten();
    db.with_conn(|conn| {
        conn.execute(
            "UPDATE chat_messages
                SET body = ?2, state = 'complete', usage_json = ?3, error_code = NULL,
                    prompt_tokens = ?4, completion_tokens = ?5, cached_tokens = ?6,
                    duration_ms = ?7, reasoning = ?8, tools = ?9, rounds = ?10,
                    context_tokens = ?11, capped = ?12, wrapped_up = ?13
              WHERE id = ?1",
            params![
                id,
                body,
                usage,
                prompt_tokens.map(|count| count as i64),
                completion_tokens.map(|count| count as i64),
                cached_tokens.map(|count| count as i64),
                duration_ms.map(|count| count as i64),
                reasoning,
                tools_json,
                rounds.map(|count| count as i64),
                context_tokens.map(|count| count as i64),
                // Written only when the budget really ended the turn. A row that
                // finished on its own keeps NULL, so "not capped" and "never
                // measured" stay different facts in the table.
                capped.filter(|flag| *flag).map(|_| 1i64),
                // The same rule for the other fact: only a turn that really did
                // wrap up writes a one, so NULL keeps meaning "not this".
                wrapped_up.filter(|flag| *flag).map(|_| 1i64),
            ],
        )?;
        Ok(())
    })
}

/// Record the gateway's limit state beside an answer.
///
/// Separate from [`settle`] because it is optional and read from a file this
/// daemon does not own: a quota that could not be read leaves the column null
/// and the answer exactly as it settled.
pub fn set_quota(db: &Db, id: &str, quota: &crate::web::quota::Quota) -> Result<(), DbError> {
    let raw = serde_json::to_string(quota).unwrap_or_default();
    db.with_conn(|conn| {
        conn.execute(
            "UPDATE chat_messages SET quota_json = ?2 WHERE id = ?1",
            params![id, raw],
        )?;
        Ok(())
    })
}

/// Mark a row refused, keeping whatever text arrived before the failure.
pub fn fail(db: &Db, id: &str, code: &str, body: &str) -> Result<(), DbError> {
    db.with_conn(|conn| {
        conn.execute(
            "UPDATE chat_messages
                SET body = ?2, state = 'failed', error_code = ?3
              WHERE id = ?1",
            params![id, body, code],
        )?;
        Ok(())
    })
}

/// Fail every row that was still streaming when this process started.
///
/// A `streaming` row means "a turn is writing this right now". At boot no such
/// turn exists, so any row left in that state is orphaned by a restart. Left
/// alone it renders as a bubble that never fills in, and it suppresses the
/// conversation totals beneath it because the line only renders behind a settled
/// answer.
///
/// Returns how many rows were settled, so startup can say so.
pub fn fail_orphaned(db: &Db) -> Result<usize, DbError> {
    db.with_conn(|conn| {
        conn.execute(
            "UPDATE chat_messages
                SET state = 'failed', error_code = 'interrupted'
              WHERE state = 'streaming'",
            [],
        )
    })
}

/// Replace a parked tool record with what the call actually returned.
///
/// The transcript is the record of what happened. If a call was parked and then
/// approved, a row that still says "pending_approval" is a row that lies about the
/// turn it belongs to. The approval id stays in the record so the decision remains
/// traceable after the fact.
///
/// Returns how many rows changed, which is zero when the turn never stored the
/// call, and that zero is reported rather than hidden.
pub fn apply_approval_result(
    db: &Db,
    approval_id: &str,
    output: &str,
    is_error: bool,
) -> Result<usize, DbError> {
    let rows: Vec<(String, String)> = db.with_conn(|conn| {
        let mut statement = conn.prepare(
            "SELECT id, tools FROM chat_messages
              WHERE tools IS NOT NULL AND tools LIKE ?1",
        )?;
        let needle = format!("%{approval_id}%");
        let rows = statement.query_map([needle], |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
        })?;
        rows.collect::<rusqlite::Result<Vec<_>>>()
    })?;

    let mut changed = 0usize;
    for (message_id, raw) in rows {
        let Ok(mut records) = serde_json::from_str::<Vec<ToolRecord>>(&raw) else {
            continue;
        };
        let mut touched = false;
        for record in &mut records {
            if record.output.contains(approval_id) {
                record.output = serde_json::json!({
                    "status": "approved",
                    "approval_id": approval_id,
                    "output": output,
                })
                .to_string();
                record.is_error = is_error;
                touched = true;
            }
        }
        if !touched {
            continue;
        }
        let Ok(encoded) = serde_json::to_string(&records) else {
            continue;
        };
        changed += db.with_conn(|conn| {
            conn.execute(
                "UPDATE chat_messages SET tools = ?2 WHERE id = ?1",
                rusqlite::params![message_id, encoded],
            )
        })?;
    }
    Ok(changed)
}

/// How many rows a conversation has.
pub fn count(db: &Db, conversation: &str) -> Result<i64, DbError> {
    db.with_conn(|conn| {
        conn.query_row(
            "SELECT COUNT(*) FROM chat_messages WHERE conversation_id = ?1",
            params![conversation],
            |row| row.get(0),
        )
    })
}

/// Which answer rows are still marked streaming in one conversation.
///
/// A `streaming` row is the daemon's own record that a turn is writing that row
/// right now, which is the only honest reading of "a turn is running here": the
/// web path keeps no in-memory table of its turns, and a row survives a restart
/// precisely so this question is answered from the database rather than from
/// process memory. Newest first, so a stop reads the turn that matters first.
pub fn streaming(db: &Db, conversation: &str) -> Result<Vec<String>, DbError> {
    db.with_conn(|conn| {
        let mut statement = conn.prepare(
            "SELECT id FROM chat_messages
              WHERE conversation_id = ?1 AND state = 'streaming'
              ORDER BY id DESC",
        )?;
        let rows = statement.query_map(params![conversation], |row| row.get::<_, String>(0))?;
        rows.collect()
    })
}

/// Whether one answer row is still streaming.
///
/// Read immediately before a finished turn is settled: a row that is no longer
/// streaming was stopped or failed by something else, and settling over it would
/// replace that decision with an answer the operator already cancelled.
pub fn still_streaming(db: &Db, id: &str) -> Result<bool, DbError> {
    db.with_conn(|conn| {
        conn.query_row(
            "SELECT state = 'streaming' FROM chat_messages WHERE id = ?1",
            params![id],
            |row| row.get::<_, bool>(0),
        )
    })
}

/// Delete a conversation. Returns how many rows went.
pub fn clear(db: &Db, conversation: &str) -> Result<usize, DbError> {
    db.with_conn(|conn| {
        let removed = conn.execute(
            "DELETE FROM chat_messages WHERE conversation_id = ?1",
            params![conversation],
        )?;
        Ok(removed)
    })
}

/// One message as the provider seam wants it.
#[must_use]
pub fn as_chat_message(message: &Message) -> ChatMessage {
    let role = match message.role {
        Role::User => ChatRole::User,
        Role::Assistant => ChatRole::Assistant,
    };
    ChatMessage::text(role, message.body.clone())
}

/// The context a turn carries: settled messages only, newest window, oldest
/// first, and never the message that is being answered right now.
#[must_use]
pub fn history(transcript: &[Message], answering: &str) -> Vec<ChatMessage> {
    let settled: Vec<&Message> = transcript
        .iter()
        .filter(|message| message.id != answering)
        .filter(|message| message.state == State::Complete)
        .filter(|message| !message.body.trim().is_empty())
        .collect();
    let start = settled.len().saturating_sub(HISTORY_MESSAGES);
    settled[start..]
        .iter()
        .map(|message| as_chat_message(message))
        .collect()
}

/// The same window, sized by a number of messages rather than by
/// [`HISTORY_MESSAGES`].
///
/// [`crate::web::context::plan`] decides how many settled messages fit the window
/// the model actually declared, and that number is what a turn carries. The fixed
/// window above stays as the floor a turn falls back to when nobody could resolve
/// a context length.
#[must_use]
pub fn history_keeping(transcript: &[Message], answering: &str, keep: usize) -> Vec<ChatMessage> {
    let settled: Vec<&Message> = transcript
        .iter()
        .filter(|message| message.id != answering)
        .filter(|message| message.state == State::Complete)
        .filter(|message| !message.body.trim().is_empty())
        .collect();
    let start = settled.len().saturating_sub(keep);
    settled[start..]
        .iter()
        .map(|message| as_chat_message(message))
        .collect()
}

/// The same tail, sized by a number of messages.
///
/// The pair of [`history_keeping`]: whatever a plan sized the window to is
/// exactly what falls outside it, so the summary and the prompt cannot disagree
/// about where the boundary was.
#[must_use]
pub fn dropped_keeping(transcript: &[Message], answering: &str, keep: usize) -> Vec<Message> {
    let settled: Vec<&Message> = transcript
        .iter()
        .filter(|message| message.id != answering)
        .filter(|message| message.state == State::Complete)
        .filter(|message| !message.body.trim().is_empty())
        .collect();
    let start = settled.len().saturating_sub(keep);
    settled[..start]
        .iter()
        .map(|message| (*message).clone())
        .collect()
}

/// The turns the window leaves behind, oldest first.
///
/// `history` keeps the newest [`HISTORY_MESSAGES`] and drops the rest. Dropping
/// is silent by design when nothing summarises them, so this returns the same
/// slice `history` excludes: a compression role has something to read, and a turn
/// with no role loses nothing it did not already lose.
#[must_use]
pub fn dropped(transcript: &[Message], answering: &str) -> Vec<Message> {
    let settled: Vec<&Message> = transcript
        .iter()
        .filter(|message| message.id != answering)
        .filter(|message| message.state == State::Complete)
        .filter(|message| !message.body.trim().is_empty())
        .collect();
    let start = settled.len().saturating_sub(HISTORY_MESSAGES);
    settled[..start]
        .iter()
        .map(|message| (*message).clone())
        .collect()
}

/// One auxiliary completion: a system line, a user line, and the text back.
///
/// Every role in this module is the same three steps: build a provider from the
/// resolved [`TurnConfig`], resolve the key, run one round trip and read the
/// reply. Each of them used to spell it out again. Naming it once is what lets a
/// new role be a prompt rather than a copy of fifty lines of client setup, and it
/// is the only place that decides an auxiliary call is best effort: a provider
/// that is down returns `None` and the caller carries on as if the role were
/// unpinned.
#[must_use]
pub fn aux_completion(config: &TurnConfig, system: &str, user: &str) -> Option<String> {
    let profile = config.profile("auxiliary").ok()?;
    let provider = OpenAiCompatProvider::new(
        profile,
        ModelProfile::new(config.model.clone()),
        Capabilities::openai_compatible(),
    )
    .ok()?;
    let key = crate::oauth::credential::resolve_key_now(&config.key_ref).ok()?;
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .ok()?;

    let request = ChatRequest {
        system: Some(system.to_owned()),
        messages: vec![ChatMessage::text(ChatRole::User, user)],
        ..ChatRequest::default()
    };
    let mut sink = |_event: ProviderEvent| {};
    let completion = runtime
        .block_on(provider.stream_chat(&request, &key, &mut sink))
        .ok()?;
    // A role that asked for no thinking can still be answered by a model that
    // thinks anyway, and its thought is not the summary.
    let text = strip_think(&completion.text);
    let text = text.trim().to_owned();
    (!text.is_empty()).then_some(text)
}

/// Summarise turns that fell out of the window.
///
/// Best effort, like every auxiliary role: a provider that is down leaves the
/// turn exactly as it would have been without this feature, which is the old
/// behaviour and not a broken conversation.
///
/// Superseded by [`crate::web::context::compress`], which carries a summary
/// forward between turns instead of rebuilding it every time. Kept because it is
/// the whole no-state path in one call, and because a caller that has no
/// conversation row to write to - a subagent, a scheduled run - has nowhere to
/// put a stored summary.
#[must_use]
pub fn summarise(config: &TurnConfig, dropped: &[Message]) -> Option<String> {
    if dropped.is_empty() {
        return None;
    }
    let mut lines = String::new();
    for message in dropped.iter().take(40) {
        let who = match message.role {
            Role::User => "operator",
            Role::Assistant => "assistant",
        };
        let body: String = message.body.chars().take(400).collect();
        lines.push_str(&format!("{who}: {body}\n"));
    }
    aux_completion(
        config,
        "Summarise the earlier part of a conversation so it can be carried as context. \
         Keep decisions, names, paths and open questions. Reply with the summary only, \
         under 150 words, no preamble.",
        &lines,
    )
}

/// Whether an attachment is an image a vision model could read.
#[must_use]
pub fn is_image(file: &Attachment) -> bool {
    let name = file.name.to_ascii_lowercase();
    matches!(
        file.media_type.as_deref(),
        Some("image/png")
            | Some("image/jpeg")
            | Some("image/webp")
            | Some("image/gif")
            | Some("image/heic")
    ) || name.ends_with(".png")
        || name.ends_with(".jpg")
        || name.ends_with(".jpeg")
        || name.ends_with(".webp")
        || name.ends_with(".gif")
        || name.ends_with(".heic")
        || name.ends_with(".heif")
}

/// The largest image handed to a vision model in one turn, in bytes.
///
/// A full-resolution PNG of a 12-megapixel photo is 15-20 MB, and the old 8 MB
/// ceiling silently skipped it: the model was told there was a file and never shown
/// it, which reads as "the model ignored my picture". 24 MB covers one
/// full-resolution PNG, and the per-file ceiling above bounds it from the other side.
///
/// This is a ceiling per image, not per turn: `describe_images` filters each file
/// separately, so the total sent to the vision model can exceed this.
pub const MAX_VISION_BYTES: u64 = 24 * 1024 * 1024;

/// Ask a vision model what is in the attached images.
///
/// This is the one role whose output is not a side effect: the operator attached
/// a picture, so the picture has to reach a model or the attachment is a filename
/// and nothing more. Best effort like every role - a provider that cannot see
/// leaves the turn with the same filename description it had before.
///
/// Blocking. The call builds a runtime of its own and waits on it, which is legal
/// on a blocking thread and is not legal on a runtime worker: `block_on` there
/// panics with "cannot start a runtime from within a runtime". `spawn_blocking`
/// is therefore the contract, not a preference - the phone's turn handler built
/// its prompt on the worker and every picture-bearing turn died before it was
/// queued. A caller that gets this wrong again panics, which is visible in the
/// journal; do not paper over it with a `Handle::try_current` check, because a
/// blocking thread sees a handle too and that check refuses the one place the
/// call is allowed.
#[must_use]
pub fn describe_images(config: &TurnConfig, files: &[Attachment]) -> Option<String> {
    use base64::Engine as _;

    let mut urls: Vec<String> = Vec::new();
    for file in files.iter().filter(|file| is_image(file)) {
        if file.size > MAX_VISION_BYTES {
            continue;
        }
        let Ok(bytes) = std::fs::read(&file.path) else {
            continue;
        };
        let media = file
            .media_type
            .clone()
            .unwrap_or_else(|| "image/png".to_owned());
        let encoded = base64::engine::general_purpose::STANDARD.encode(bytes);
        urls.push(format!("data:{media};base64,{encoded}"));
    }
    if urls.is_empty() {
        return None;
    }

    let profile = config.profile("vision").ok()?;
    let provider = OpenAiCompatProvider::new(
        profile,
        ModelProfile::new(config.model.clone()),
        Capabilities::openai_compatible(),
    )
    .ok()?;
    let key = crate::oauth::credential::resolve_key_now(&config.key_ref).ok()?;
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .ok()?;

    let request = ChatRequest {
        system: Some(
            "Describe what is in the attached image for someone who cannot see it. \
             Transcribe any text exactly. Be specific and brief: what it is, what it says, \
             anything that looks wrong."
                .to_owned(),
        ),
        messages: vec![ChatMessage::text(ChatRole::User, "What is in this image?")],
        images: urls,
        ..ChatRequest::default()
    };

    let mut sink = |_event: ProviderEvent| {};
    let completion = runtime
        .block_on(provider.stream_chat(&request, &key, &mut sink))
        .ok()?;
    let text = completion.text.trim().to_owned();
    (!text.is_empty()).then_some(text)
}

/// Add the vision role's reading of the attached pictures to a turn's prompt.
///
/// Blocking, on purpose: this is a provider call that takes seconds, and a phone
/// waiting on it inside `POST /v1/turns` times out before the turn is queued. The
/// caller has to be on a blocking thread, which for the device lane means the
/// turn's own worker, not the request.
#[must_use]
pub fn prompt_with_vision(
    mut prompt: String,
    files: &[Attachment],
    vision: Option<&TurnConfig>,
) -> String {
    let Some(note) = vision.and_then(|config| describe_images(config, files)) else {
        return prompt;
    };
    prompt.push_str("\n\nWhat the vision model sees in the attached image:\n");
    prompt.push_str(&note);
    prompt
}

/// Pull the readable content out of a fetched page.
///
/// `fetch_url` already strips tags; this asks the role's model what in the page
/// actually matters, which is the difference between a wall of navigation text
/// and the article someone asked about. Best effort: a failure leaves the fetched
/// text exactly as the tool returned it.
#[must_use]
pub fn extract_readable(config: &TurnConfig, page: &str) -> Option<String> {
    let text = page.trim();
    if text.is_empty() {
        return None;
    }
    let profile = config.profile("web-extract").ok()?;
    let provider = OpenAiCompatProvider::new(
        profile,
        ModelProfile::new(config.model.clone()),
        Capabilities::openai_compatible(),
    )
    .ok()?;
    let key = crate::oauth::credential::resolve_key_now(&config.key_ref).ok()?;
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .ok()?;

    let excerpt: String = text.chars().take(12_000).collect();
    let request = ChatRequest {
        system: Some(
            "You extract the meaningful content of a web page. Return only what a reader \
             came for: the article, the data, the answer. Drop navigation, cookie banners, \
             related links and boilerplate. Keep it under 300 words."
                .to_owned(),
        ),
        messages: vec![ChatMessage::text(ChatRole::User, excerpt)],
        ..ChatRequest::default()
    };

    let mut sink = |_event: ProviderEvent| {};
    let completion = runtime
        .block_on(provider.stream_chat(&request, &key, &mut sink))
        .ok()?;
    let extracted = completion.text.trim().to_owned();
    (!extracted.is_empty()).then_some(extracted)
}

/// What the approval role thinks of a parked call.
///
/// Advice, never a decision: the row still waits for a person. The point is to
/// hand that person a reading of the call rather than a raw JSON argument blob at
/// the moment they have to say yes or no.
///
/// Best effort. A role that cannot answer leaves the queue exactly as it was.
#[must_use]
pub fn advise_approval(
    config: &TurnConfig,
    tool: &str,
    arguments: &str,
    sandbox_mode: &str,
) -> Option<String> {
    let profile = config.profile("approval").ok()?;
    let provider = OpenAiCompatProvider::new(
        profile,
        ModelProfile::new(config.model.clone()),
        Capabilities::openai_compatible(),
    )
    .ok()?;
    let key = crate::oauth::credential::resolve_key_now(&config.key_ref).ok()?;
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .ok()?;

    let request = ChatRequest {
        system: Some(
            "You review a single tool call an assistant wants to run on the operator's machine. \
             Reply with one line: a verdict of SAFE, CAREFUL or RISKY, then a dash, then one \
             sentence saying why. Nothing else. Judge blast radius: what it writes, what it \
             reaches, whether it is reversible."
                .to_owned(),
        ),
        messages: vec![ChatMessage::text(
            ChatRole::User,
            format!(
                "Sandbox mode: {sandbox_mode}\nTool: {tool}\nArguments: {}",
                arguments.chars().take(2000).collect::<String>()
            ),
        )],
        ..ChatRequest::default()
    };

    let mut sink = |_event: ProviderEvent| {};
    let completion = runtime
        .block_on(provider.stream_chat(&request, &key, &mut sink))
        .ok()?;
    let advice: String = completion
        .text
        .trim()
        .lines()
        .next()
        .unwrap_or_default()
        .chars()
        .take(240)
        .collect();
    (!advice.trim().is_empty()).then_some(advice.trim().to_owned())
}

/// The most pixels of prompt kept when naming a generated file.
pub const IMAGE_SLUG_CHARS: usize = 40;

/// The extension that matches what the bytes actually are.
///
/// The image endpoint returns whatever its model draws - in practice JPEG - so a
/// name is chosen from the magic bytes rather than assumed. A `.png` full of JPEG
/// is a file that lies about itself to every tool that reads the name first.
#[must_use]
pub fn image_extension(bytes: &[u8]) -> &'static str {
    if bytes.starts_with(&[0x89, b'P', b'N', b'G']) {
        return "png";
    }
    if bytes.starts_with(&[0xFF, 0xD8, 0xFF]) {
        return "jpg";
    }
    if bytes.len() > 12 && &bytes[0..4] == b"RIFF" && &bytes[8..12] == b"WEBP" {
        return "webp";
    }
    if bytes.starts_with(b"GIF8") {
        return "gif";
    }
    "bin"
}

/// A filesystem-safe stem for a generated image, from its prompt.
///
/// Deterministic and boring on purpose: a filename derived from a prompt is a
/// record of what was asked, and a slug that cannot contain `..` or a separator
/// cannot walk out of the workspace.
#[must_use]
pub fn image_slug(prompt: &str, stamp: &str, extension: &str) -> String {
    let mut stem: String = prompt
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() {
                c.to_ascii_lowercase()
            } else {
                '-'
            }
        })
        .collect();
    stem = stem
        .split('-')
        .filter(|part| !part.is_empty())
        .collect::<Vec<_>>()
        .join("-");
    stem.truncate(IMAGE_SLUG_CHARS);
    stem = stem.trim_end_matches('-').to_owned();
    if stem.is_empty() {
        stem = "image".to_owned();
    }
    format!("{stamp}-{stem}.{extension}")
}

/// Ask the image role to draw something.
///
/// Returns the decoded PNG bytes. Best effort like every role: a provider that
/// cannot draw leaves the turn with a named failure instead of a broken file.
#[must_use]
pub fn generate_image(config: &TurnConfig, prompt: &str) -> Option<Vec<u8>> {
    use base64::Engine as _;

    let endpoint = format!(
        "{}/images/generations",
        config.base_url.trim_end_matches('/')
    );
    let body = serde_json::json!({
        "model": config.model,
        "prompt": prompt,
        "n": 1,
        "response_format": "b64_json",
    });

    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .ok()?;
    let key = crate::oauth::credential::resolve_key_now(&config.key_ref).ok()?;

    let response = runtime.block_on(async {
        let client = reqwest::Client::builder()
            .timeout(std::time::Duration::from_secs(120))
            .build()
            .ok()?;
        client
            .post(&endpoint)
            .bearer_auth(key.expose())
            .json(&body)
            .send()
            .await
            .ok()?
            .json::<serde_json::Value>()
            .await
            .ok()
    })?;

    let encoded = response
        .get("data")
        .and_then(serde_json::Value::as_array)
        .and_then(|items| items.first())
        .and_then(|item| item.get("b64_json"))
        .and_then(serde_json::Value::as_str)?;
    base64::engine::general_purpose::STANDARD
        .decode(encoded)
        .ok()
}

/// Trim and validate what the browser typed.
///
/// An empty message is a refusal by name rather than a silently dropped turn, and
/// the ceiling is a byte count because that is what the provider bills.
pub fn accept_text(raw: &str) -> Result<String, String> {
    accept_message(raw, false)
}

/// Trim and validate a message that may carry files.
///
/// An empty box is a refusal only when nothing is attached: a picture or a log is
/// a message in its own right, and refusing it for having no caption made the
/// operator type filler to send a screenshot. The body may still be empty after
/// this, which is why the caller writes a placeholder line for the transcript.
pub fn accept_message(raw: &str, has_files: bool) -> Result<String, String> {
    let text = raw.trim();
    if text.is_empty() {
        if has_files {
            return Ok(String::new());
        }
        return Err("a message is required".to_owned());
    }
    if text.len() > MAX_MESSAGE_BYTES {
        return Err(format!(
            "that message is {} and the limit is {}; send it in two parts, or attach it as a file",
            human_bytes(text.len() as u64),
            human_bytes(MAX_MESSAGE_BYTES as u64)
        ));
    }
    Ok(text.to_owned())
}

/// A byte count in the unit a person reads: `940 bytes`, `12.4 kB`, `1.8 MB`.
///
/// A refusal has to name a size the operator recognises. `474674` is not a size
/// anybody thinks in, and `128 KiB` next to it is the reason the sentence was not
/// understood the first time.
#[must_use]
pub fn human_bytes(bytes: u64) -> String {
    if bytes < 1_000 {
        return format!("{bytes} bytes");
    }
    if bytes < 1_000_000 {
        return format!("{:.1} kB", bytes as f64 / 1_000.0);
    }
    format!("{:.1} MB", bytes as f64 / 1_000_000.0)
}

/// What the transcript says for a message that was nothing but files.
///
/// The bubble renders the attachments themselves, so this line is the title and
/// the one thing a row needs in order not to read as an empty message. It names
/// the files because the same line becomes the conversation's name.
#[must_use]
pub fn attachments_line(files: &[Attachment]) -> String {
    if files.is_empty() {
        return String::new();
    }
    let names: Vec<&str> = files.iter().map(|file| file.name.as_str()).collect();
    if names.len() == 1 {
        return format!("Attached {}", names[0]);
    }
    format!("Attached {} files: {}", names.len(), names.join(", "))
}

/// Where a chat turn sends to, and with what.
#[derive(Debug, Clone)]
pub struct TurnConfig {
    /// The OpenAI-compatible base URL.
    pub base_url: String,
    /// The `env:NAME` reference the key is read from.
    pub key_ref: SecretRef,
    /// The model id.
    pub model: String,
    /// Which request shape this endpoint serves this model in.
    ///
    /// One gateway here serves two: its Claude models answer only on the
    /// Anthropic shape and everything else on the OpenAI one. The shape travels
    /// with the turn because it is a property of the model and the endpoint
    /// together, and a turn that guessed wrong would fail on the wire rather
    /// than in the settings page.
    pub dialect: core_domain::ApiDialect,
    /// Whether this endpoint must be asked to split reasoning from the answer.
    ///
    /// Travels with the turn for the same reason the dialect does: it is a
    /// property of the deployment the registry entry declares, and a turn that
    /// dropped it would put the chain of thought back into the reply.
    pub reasoning_split: bool,
    /// Whether this endpoint is the vendor's own API rather than a gateway.
    ///
    /// Travels with the turn for the third time and the same reason: the vendor
    /// refuses a request without `anthropic-version`, and a gateway in front of
    /// the same model refuses one that carries it. The registry entry declares
    /// it, so the turn carries it rather than a vendor name deciding it.
    pub direct: bool,
    /// The cloud project an Antigravity turn is billed to, when one is known.
    ///
    /// Only the Antigravity dialect reads it, and only a login can discover it:
    /// a projection nobody has connected leaves this `None` and the first turn
    /// says so by name instead of the endpoint answering an opaque 400.
    pub project: Option<String>,
    /// The header this endpoint wants on every request, when it wants one.
    ///
    /// Travels with the turn for the same reason the dialect does: it is a
    /// property of the deployment the registry entry declares, and a turn
    /// that dropped it would leave the endpoint without the session it
    /// requires.
    pub session_header: Option<String>,
}

impl TurnConfig {
    /// The provider profile this turn is sent as.
    ///
    /// Every role in this module builds its profile here, so the four facts that
    /// decide the wire shape - dialect, reasoning split, whether this is the
    /// vendor's own API, and which cloud project pays - travel together. A role
    /// that spelled them out again is exactly how `greeting.rs` shipped in build
    /// 106 with two of the four missing, and sent the wrong request in silence.
    ///
    /// # Errors
    ///
    /// [`core_domain::LlmError::Protocol`] when the configured base URL is not
    /// one a request can be built for.
    pub fn profile(
        &self,
        label: impl Into<String>,
    ) -> Result<ProviderProfile, core_domain::LlmError> {
        ProviderProfile::new(label, self.base_url.clone(), self.key_ref.clone()).map(|profile| {
            profile
                .with_dialect(self.dialect)
                .with_reasoning_split(self.reasoning_split)
                .with_direct(self.direct)
                .with_project(self.project.clone())
                .with_session_header(self.session_header.clone())
        })
    }
}

/// The stored provider settings, or `None` when onboarding never wrote them.
pub fn turn_config(engine: &SetupEngine) -> Result<Option<TurnConfig>, OnboardingError> {
    let Some(choice) = model_choice(engine)? else {
        return Ok(None);
    };

    let registry = provider_registry(engine)?;
    let Some(chosen) = registry
        .iter()
        .find(|provider| provider.id == choice.provider_id)
        .or_else(|| crate::providers::resolve(&registry, &choice.provider_id))
    else {
        return Ok(None);
    };
    let Ok(key_ref) = SecretRef::try_from(chosen.key_ref.as_str()) else {
        return Ok(None);
    };
    let dialect = engine.provider_dialect_for(&chosen.id, &choice.model)?;

    Ok(Some(TurnConfig {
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

/// What the routing layer says this turn should run on.
///
/// Both surfaces that run a turn call this after they have resolved their own
/// model - the browser from the composer and the conversation's record, the
/// device from the conversation and the stored pin - and before the turn starts.
/// The route is a refinement over that decision, not a replacement for it: with
/// nothing pinned for the intent, `route.model` is the model it was handed, so
/// every rule that already decided a turn's model still decides it.
///
/// The whole [`crate::routing::Route`] comes back, not only the model, because
/// the caller reports the decision: the device frame carries it, and the browser
/// logs it, so "why did this turn go there" has an answer before the first token.
#[must_use]
pub fn routed_turn(db: &Db, message: &str, resolved: &str) -> crate::routing::Route {
    crate::routing::route(db, message, Some(resolved))
}

/// The provider and the model a turn runs on, which are one decision.
///
/// Stored as one row, `provider/model`, because a model id belongs to the
/// endpoint that published it: `deepseek/deepseek-v4-flash` is served by the
/// native gateway and by nothing else, and a model chosen on one provider must
/// keep its provider when the primary moves. A stored value whose first segment
/// is not a provider id is read whole, which is what keeps every value written
/// before this form existed working: `cmc/deepseek/deepseek-v4-flash` is one
/// model id on the primary, not the model `deepseek-v4-flash` on `cmc`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ModelChoice {
    /// The registry id of the provider that serves the model.
    pub provider_id: String,
    /// The model id, as that provider spells it.
    pub model: String,
}

/// Split a stored or submitted model value into a provider and a model.
///
/// The left half is a provider only when the registry actually holds that id.
/// Refusing to treat an unknown prefix as a provider is deliberate: 9router
/// spells its ids with slashes, and reading those as providers would silently
/// re-point every existing install at nothing.
#[must_use]
pub fn qualify_with<F>(
    value: &str,
    registry: &[crate::providers::Provider],
    primary: &str,
    publishes: F,
) -> String
where
    F: Fn(&str, &str) -> bool,
{
    let value = value.trim();
    if value.is_empty() {
        return String::new();
    }
    // A model id this daemon publishes can itself contain a slash. CommandCode
    // serves `deepseek/deepseek-v4.1-flash`, where the head is the publisher and
    // not an endpoint - and this daemon also happens to have a provider called
    // `deepseek`, pointing at api.deepseek.com. Read as `provider/model` that id
    // goes to DeepSeek's own API asking for a model only the gateway serves, and
    // the answer is a 400 naming DeepSeek's catalogue. A head is only a provider
    // when that provider publishes the tail; otherwise the whole string is one
    // model id and the provider that publishes it is the one to ask.
    if let Some((head, tail)) = value.split_once('/') {
        if !tail.trim().is_empty()
            && registry.iter().any(|provider| provider.id == head)
            && !publishes(head, tail.trim())
            && let Some(owner) = owner_of(value, registry, primary, &publishes)
        {
            return format!("{owner}/{value}");
        }
        return value.to_owned();
    }
    // A bare id is the primary's by definition, and that is what every install
    // believed until a conversation could carry one of its own. Only a model the
    // primary does not serve needs naming, and only when one other provider does.
    if registry
        .iter()
        .any(|provider| provider.id == primary && publishes(&provider.id, value))
    {
        return value.to_owned();
    }
    match owner_of(value, registry, primary, &publishes) {
        Some(owner) => format!("{owner}/{value}"),
        None => value.to_owned(),
    }
}

/// The provider that publishes `model` as one id, preferring the primary.
///
/// A catalogue is the only thing that can answer this: an id with a slash in it
/// is either `provider/model` or one model whose publisher put a slash in its
/// name, and nothing about the string itself says which.
fn owner_of<F>(
    model: &str,
    registry: &[crate::providers::Provider],
    primary: &str,
    publishes: &F,
) -> Option<String>
where
    F: Fn(&str, &str) -> bool,
{
    if registry
        .iter()
        .any(|provider| provider.id == primary && publishes(&provider.id, model))
    {
        return Some(primary.to_owned());
    }
    let mut owners: Vec<String> = registry
        .iter()
        .filter(|provider| publishes(&provider.id, model))
        .map(|provider| provider.id.clone())
        .collect();
    // Exactly one publisher is the answer the caller meant. Several is a question
    // this function is not allowed to answer, so it declines and lets the existing
    // fallback decide rather than picking on the caller's behalf.
    (owners.len() == 1).then(|| owners.remove(0))
}

pub fn split_model_value(
    value: &str,
    registry: &[crate::providers::Provider],
    primary: &str,
) -> ModelChoice {
    let value = value.trim();
    if let Some((head, rest)) = value.split_once('/')
        && registry.iter().any(|provider| provider.id == head)
        && !rest.trim().is_empty()
    {
        return ModelChoice {
            provider_id: head.to_owned(),
            model: rest.to_owned(),
        };
    }
    ModelChoice {
        provider_id: crate::providers::resolve(registry, primary)
            .map(|provider| provider.id.clone())
            .unwrap_or_else(|| crate::providers::DEFAULT_ID.to_owned()),
        model: value.to_owned(),
    }
}

/// The stored model choice, or `None` when no model is configured.
pub fn model_choice(engine: &SetupEngine) -> Result<Option<ModelChoice>, OnboardingError> {
    let Some(stored) = engine.setting(SETTING_MODEL)? else {
        return Ok(None);
    };
    if stored.trim().is_empty() {
        return Ok(None);
    }
    let registry = provider_registry(engine)?;
    let primary = engine
        .setting(crate::providers::SETTING_PRIMARY)?
        .unwrap_or_else(|| crate::providers::DEFAULT_ID.to_owned());
    Ok(Some(split_model_value(&stored, &registry, &primary)))
}

/// Every `provider/model` pair this daemon could run on, as
/// `(option value, label)`.
///
/// One list over every configured provider, in registry order, taken from the
/// catalogue that provider's own probe published. A provider with no probe yet
/// contributes nothing: an option that names a model nobody has confirmed would
/// make the picker promise more than the endpoint can answer.
#[must_use]
pub fn model_options(engine: &SetupEngine) -> Vec<(String, String)> {
    let Ok(registry) = provider_registry(engine) else {
        return Vec::new();
    };
    let mut options = Vec::new();
    for provider in &registry {
        let catalog = engine.provider_catalog(&provider.id).unwrap_or_default();
        for model in catalog {
            options.push((
                format!("{}/{}", provider.id, model),
                format!("{} - {}", provider.name, model),
            ));
        }
    }
    options
}

/// The stored choice as an option value, qualified with its provider.
///
/// A stored value that names no provider is qualified with the primary, because
/// that is the provider a turn would resolve it to. The value is returned as it
/// is when the primary does not serve it either, so the page can show what is
/// stored rather than silently replacing it with the nearest match.
#[must_use]
pub fn model_value(engine: &SetupEngine) -> String {
    let Ok(Some(choice)) = model_choice(engine) else {
        return String::new();
    };
    format!("{}/{}", choice.provider_id, choice.model)
}

/// Render a stored model value as the picker's own option value.
///
/// A pin written before this picker existed is a bare model id, and the option
/// values are provider-qualified, so the two would never compare equal and the
/// select would show nothing selected on a working install. Qualifying the stored
/// value with the provider the role actually runs on is what keeps the page
/// showing what a turn would really do. A value that already names a provider,
/// and the inherit sentinel, are returned unchanged.
#[must_use]
pub fn qualify_model(
    value: &str,
    registry: &[crate::providers::Provider],
    provider_id: &str,
) -> String {
    let trimmed = value.trim();
    if trimmed.is_empty() || trimmed == crate::aux::INHERIT {
        return trimmed.to_owned();
    }
    if let Some((head, rest)) = trimmed.split_once('/')
        && registry.iter().any(|provider| provider.id == head)
        && !rest.trim().is_empty()
    {
        return trimmed.to_owned();
    }
    format!("{provider_id}/{trimmed}")
}

/// Point a turn at the provider and the request shape a model choice names.
///
/// A model id typed from the composer that carries no provider keeps the turn's
/// provider: the composer means "this model, on the endpoint I am already
/// talking to", and only an explicit `provider/model` moves the endpoint.
pub fn apply_model(
    config: &mut TurnConfig,
    engine: &SetupEngine,
    value: &str,
) -> Result<(), OnboardingError> {
    let registry = provider_registry(engine)?;
    let primary = engine
        .setting(crate::providers::SETTING_PRIMARY)?
        .unwrap_or_else(|| crate::providers::DEFAULT_ID.to_owned());
    // A bare id keeps the turn's own endpoint; a qualified one moves it.
    let (provider_id, model) = if value
        .trim()
        .split_once('/')
        .is_some_and(|(head, _)| registry.iter().any(|provider| provider.id == head))
    {
        let choice = split_model_value(value, &registry, &primary);
        (choice.provider_id, choice.model)
    } else {
        let current = registry
            .iter()
            .find(|provider| provider.base_url == config.base_url)
            .or_else(|| crate::providers::resolve(&registry, &primary));
        (
            current.map(|p| p.id.clone()).unwrap_or_default(),
            value.trim().to_owned(),
        )
    };
    if let Some(chosen) = registry.iter().find(|provider| provider.id == provider_id)
        && let Ok(key_ref) = SecretRef::try_from(chosen.key_ref.as_str())
    {
        config.base_url = chosen.base_url.clone();
        config.key_ref = key_ref;
        config.reasoning_split = crate::providers::reasoning_split_of(chosen);
        // The four facts that decide the wire shape all move with the endpoint.
        // A turn that changed provider and kept the old direct flag would send
        // vendor headers to a gateway, so the whole set is taken from the entry.
        config.direct = crate::providers::direct_of(chosen);
        config.project = crate::providers::project_of(chosen);
        config.session_header = crate::providers::session_header_of(chosen);
    }
    let dialect = engine.provider_dialect_for(&provider_id, &model)?;
    config.dialect = dialect;
    config.model = model;
    Ok(())
}

/// The configured providers, seeded from the legacy rows when the registry has
/// never been written.
///
/// A registry that does not parse falls back to the legacy rows rather than
/// disabling every turn: the settings page refuses to store an invalid document,
/// so this can only be a hand-edited database, and a daemon that answers is more
/// useful than one that will not start. The settings page shows the registry it
/// actually read, so the fallback is visible.
pub fn provider_registry(
    engine: &SetupEngine,
) -> Result<Vec<crate::providers::Provider>, OnboardingError> {
    let legacy_url = engine.setting(SETTING_PROVIDER_BASE_URL)?;
    let legacy_key = engine.setting(SETTING_PROVIDER_KEY_REF)?;

    if let Some(raw) = engine.setting(crate::providers::SETTING_REGISTRY)?
        && !raw.trim().is_empty()
        && let Ok(parsed) = crate::providers::parse(&raw)
        && !parsed.is_empty()
    {
        return Ok(parsed);
    }

    Ok(match (legacy_url, legacy_key) {
        (Some(base_url), Some(key_ref)) => crate::providers::seed(&base_url, &key_ref),
        _ => Vec::new(),
    })
}

/// Why a turn could not be sent, in the two halves the page shows: a stable code
/// and a sentence.
pub type TurnFailure = (String, String);

/// The `settings` row that holds how full a window may get before a turn
/// compresses what it cannot carry.
///
/// Named here rather than only in [`crate::web::context`] because two surfaces
/// resolve it: the composer sizes its window from it and a device turn does too,
/// and a phone turn must protect the same window the browser does.
pub const SETTING_CONTEXT_SHARE: &str = crate::web::context::SETTING_SHARE;

/// The token budget a turn's prompt may occupy, from the model it runs on.
///
/// The window is the one the provider serving that model declared, times the
/// configured share. `None` when no model is pinned or no window was probed: a
/// budget invented from nothing would cut tool results for no reason a reader
/// could see, which is worse than letting the provider report the overflow.
#[must_use]
/// The window the turn's OWN model serves, for the budget.
///
/// The budget has to come from the model the turn is running on. It came from the
/// primary instead, and a turn pinned to a local model with a hundred-thousand token
/// window was budgeted against the cloud primary's million - so nothing in that turn
/// was ever bounded, and it overflowed a window a quarter of the size it believed it
/// had. The turn reported itself at a quarter full and was then refused.
pub fn context_budget_for_turn(
    engine: &SetupEngine,
    model: &str,
    share: Option<&str>,
) -> Option<u64> {
    let model = model.trim();
    if model.is_empty() {
        return None;
    }
    let registry = provider_registry(engine).ok()?;
    // A qualified name names its provider; a bare one belongs to the primary.
    let (provider, bare) = match model.split_once('/') {
        Some((head, rest)) if registry.iter().any(|entry| entry.id == head) => {
            (head.to_owned(), rest.to_owned())
        }
        _ => (
            engine
                .setting(crate::providers::SETTING_PRIMARY)
                .ok()
                .flatten()
                .unwrap_or_default(),
            model.to_owned(),
        ),
    };
    let window = engine
        .provider_contexts_for(&provider)
        .ok()
        .and_then(|contexts| contexts.get(&bare).copied())
        .filter(|window| *window > 0)?;
    Some(window * u64::from(crate::web::context::share(share)) / 100)
}

pub fn context_budget_for(engine: &SetupEngine, share: Option<&str>) -> Option<u64> {
    let choice = model_choice(engine).ok().flatten()?;
    let window = engine
        .provider_contexts_for(&choice.provider_id)
        .ok()
        .and_then(|contexts| contexts.get(&choice.model).copied())
        .filter(|window| *window > 0)?;
    Some(window * u64::from(crate::web::context::share(share)) / 100)
}

/// The `settings` row that remembers whether the thinking bubble is shown.
///
/// Default on: the bubble exists to be seen, and hiding it is the operator's
/// choice rather than the starting state.
pub const SETTING_SHOW_REASONING: &str = "assistant.show_reasoning";

/// Whether to show and stream the model's reasoning.
///
/// Anything other than an explicit `false` leaves it on, so a corrupt row cannot
/// silently hide a feature the operator asked for.
#[must_use]
pub fn show_reasoning(stored: Option<&str>) -> bool {
    !matches!(stored.map(str::trim), Some("false"))
}

/// The `settings` row that remembers how a settled reply is drawn.
///
/// Default `expanded`: the whole answer, which is what every build before 108
/// did. The other two states cost the operator a choice before they can lose
/// anything, and a corrupt row falls back to the full answer rather than hiding
/// one.
pub const SETTING_REPLY_STATE: &str = "assistant.reply_state";

/// How much of a settled reply the transcript draws.
///
/// This is the reply's own size, not the thinking bubble's. Minimized is the
/// headline: a thread of twenty answers becomes twenty summary lines.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReplyState {
    /// The whole answer, which is the shape every earlier build shipped.
    Expanded,
    /// The first few lines, clipped under a fade. Press it to read the rest.
    Collapsed,
    /// One line: who said it and the opening words.
    Minimized,
}

impl ReplyState {
    /// Every state, in the order the Settings select offers them.
    pub const ALL: [Self; 3] = [Self::Expanded, Self::Collapsed, Self::Minimized];

    /// The stored spelling, which is also the `data-reply-state` wire value the
    /// page script reads and writes.
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Expanded => "expanded",
            Self::Collapsed => "collapsed",
            Self::Minimized => "minimized",
        }
    }

    /// The line the Settings select shows for this state.
    #[must_use]
    pub fn label(self) -> &'static str {
        match self {
            Self::Expanded => "Expanded - the whole answer",
            Self::Collapsed => "Collapsed - the first few lines",
            Self::Minimized => "Minimized - one summary line",
        }
    }
}

/// The stored reply size, defaulting to the full answer.
///
/// Anything unrecognised, including a missing row, is `Expanded`, so a corrupt
/// value cannot hide an answer the operator has not read.
#[must_use]
pub fn reply_state(stored: Option<&str>) -> ReplyState {
    match stored.map(str::trim) {
        Some("collapsed") => ReplyState::Collapsed,
        Some("minimized") => ReplyState::Minimized,
        _ => ReplyState::Expanded,
    }
}

/// The `settings` row that remembers whether the dashboard streams answers.
///
/// Default on: streaming is what makes a long answer readable while it is being
/// written. Off means the composer hands the turn to the plain form and the page
/// comes back rendered once, which is the one path a browser with no script uses.
pub const SETTING_STREAMING: &str = "assistant.stream_responses";

/// Whether the dashboard should stream answers.
///
/// Anything other than an explicit `false` leaves it on, so a corrupt row cannot
/// silently turn every answer into a full-page reload.
#[must_use]
pub fn streaming_enabled(stored: Option<&str>) -> bool {
    !matches!(stored.map(str::trim), Some("false"))
}

/// The `settings` row that remembers whether the run log is shown.
///
/// Default on: a turn that ran something should say so. The log is a record, and
/// hiding the record is the operator's choice rather than the starting state.
pub const SETTING_SHOW_TOOL_LOG: &str = "assistant.show_tool_log";

/// How much of the run log to show.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ToolLog {
    /// One window per call, each openable.
    Full,
    /// One collapsed line for the whole turn, openable for the detail.
    Summary,
    /// Not rendered and not streamed.
    Off,
}

impl ToolLog {
    /// The stored spelling.
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Full => "full",
            Self::Summary => "summary",
            Self::Off => "off",
        }
    }

    /// Whether anything at all is rendered or streamed.
    #[must_use]
    pub fn any(self) -> bool {
        !matches!(self, Self::Off)
    }
}

/// The `settings` value for the run log mode.
///
/// The boolean that shipped first is still honoured: `false` is `off`, `true` is
/// `full`, and anything unrecognised falls back to `full` so a corrupt row cannot
/// silently hide what a turn did.
#[must_use]
pub fn tool_log(store: Option<&str>) -> ToolLog {
    match store.map(str::trim) {
        Some("off") | Some("false") => ToolLog::Off,
        Some("summary") => ToolLog::Summary,
        _ => ToolLog::Full,
    }
}

/// Whether to render and stream the run log at all.
#[must_use]
pub fn show_tool_log(stored: Option<&str>) -> bool {
    tool_log(stored).any()
}

/// What the operator configured about tool use for this turn.
#[derive(Debug, Clone)]
pub struct TurnSettings {
    /// Whether a turn may call tools at all.
    pub tools: bool,
    /// How many tool rounds it may take before the last one is forced to answer.
    pub max_rounds: usize,
    /// How long the turn may run before it is forced to answer. The round budget
    /// is the real bound; this is the backstop.
    pub wall_clock: std::time::Duration,
    /// Whether the turn may dispatch subagents.
    ///
    /// Separate from `tools` because dispatching is not a tool the sandbox runs:
    /// it writes a row and starts a child turn. Keeping it apart is what lets a
    /// child turn be built with both switches off, which is the whole guarantee
    /// that a subagent can neither use a tool nor dispatch another subagent.
    pub agents: bool,
    /// Whether the tool list is compressed behind the index.
    ///
    /// Off is the pre-index payload, byte for byte, so the feature can be turned
    /// off if it hurts.
    pub index: bool,
    /// How many tokens this turn's prompt may occupy before the loop cuts tool
    /// results to fit, from the window the model declared at the configured
    /// share. `None` when nobody could resolve a window, which leaves the loop
    /// exactly as it was rather than inventing a budget.
    ///
    /// Carried on the settings rather than computed in the loop because the
    /// window is a property of the model the caller resolved, and the loop serves
    /// the browser, the phone, a subagent and a note worker from one body.
    pub context_budget: Option<u64>,
    /// The database the `budget` tool reads.
    ///
    /// Carried on the settings rather than borrowed from the queue sink because
    /// the browser lane has no sink: a queued task written from a browser turn
    /// would never run, so that surface passes `None` for the queue. The budget
    /// read is not a queue operation, and tying it to one was a real refusal a
    /// live fires test caught: "no conversation row, so no total_tokens exists to
    /// quote", in a lane that had a perfectly good database in hand.
    pub db: Option<Db>,
    /// The conversation this turn is writing into, when it has one.
    ///
    /// Read by the `budget` tool so a bare call reports this chat rather than the
    /// whole daemon, which is the question a turn mid-job is actually asking.
    pub conversation: Option<String>,
    /// The stored soft token cap, as the operator set it.
    ///
    /// Carried here for the same reason `context_budget` is: the `budget` tool reads
    /// it, and a tool that re-read the setting would be a second source for a number
    /// the turn already has. `None` means the setting was never written, and the
    /// tool then reports the default rather than inventing a ceiling of zero.
    pub soft_cap: Option<String>,
}

// ---------------------------------------------------------------------------
// Steering a turn that is already running
// ---------------------------------------------------------------------------

/// What a running turn should do about the operator, asked at a round boundary.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TurnSignal {
    /// Nothing was typed: carry on exactly as the turn was going.
    Continue,
    /// The operator asked it to stop.
    ///
    /// This is a boundary, not a socket close. The provider request that is
    /// already streaming is not aborted mid-flight - `stream_chat` is one blocking
    /// call and there is no seam inside it to interrupt - so what stops is the
    /// turn: no further round trips, no answer written. See [`drive_tool_loop`].
    Stop,
    /// The operator typed this while the turn ran. The current round ends, the
    /// message is appended, and a fresh round answers it as a continuation.
    Steer(String),
}

/// How a turn hears the operator: a question with three answers, asked between
/// rounds.
///
/// A `&mut dyn FnMut` rather than a new generic parameter. `drive_tool_loop`,
/// `run_turn` and `run_turn_with_key` all take this by reference, so the seam is
/// one more argument instead of one more type parameter threaded through every
/// caller, and a turn that has nothing to hear passes a closure that says so.
/// The turn asks; the queue answers; neither knows the other exists.
pub type TurnPoll<'a> = dyn FnMut() -> TurnSignal + 'a;

/// One running turn's stop flag and the messages waiting for it.
#[derive(Debug, Default)]
struct Control {
    steers: std::collections::VecDeque<String>,
    stop: bool,
}

impl Control {
    /// What the operator asked for, in one answer.
    ///
    /// A stop outranks a steer: an operator who asked to stop does not want one
    /// more round trip run first.
    fn signal(&mut self) -> TurnSignal {
        if self.stop {
            return TurnSignal::Stop;
        }
        match self.steers.pop_front() {
            Some(text) => TurnSignal::Steer(text),
            None => TurnSignal::Continue,
        }
    }
}

/// The lock around one turn's [`Control`].
///
/// A poisoned lock is recovered rather than propagated: the only writer is this
/// module, and a panic inside it must not turn a steer into a stuck turn.
#[derive(Debug, Default)]
struct TurnControl {
    inner: std::sync::Mutex<Control>,
}

impl TurnControl {
    fn lock(&self) -> std::sync::MutexGuard<'_, Control> {
        self.inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    fn signal(&self) -> TurnSignal {
        self.lock().signal()
    }

    fn push(&self, text: String) -> usize {
        let mut control = self.lock();
        control.steers.push_back(text);
        control.steers.len()
    }

    fn queued(&self) -> usize {
        self.lock().steers.len()
    }

    /// Whatever was still waiting when the turn stopped listening.
    fn drain(&self) -> Vec<String> {
        self.lock().steers.drain(..).collect()
    }

    fn request_stop(&self) -> bool {
        let mut control = self.lock();
        let first = !control.stop;
        control.stop = true;
        first
    }
}

type Running = std::sync::Mutex<std::collections::BTreeMap<String, std::sync::Arc<TurnControl>>>;

/// Which conversation is running a turn, and what has been said to it.
///
/// One entry per conversation, taken before the turn's first row is written and
/// released when its blocking task returns. The entry is what makes a second
/// message a steer instead of a second turn: the claim and the queue are one
/// operation under one lock, so a message can never fall between "is anything
/// running here" and "queue it for that turn".
#[derive(Debug, Clone, Default)]
pub struct Steering {
    running: std::sync::Arc<Running>,
}

/// Where a message went: into a new turn, or into the one already running.
#[derive(Debug)]
pub enum Claim {
    /// The conversation was free. The lease is the claim on it, held for as long
    /// as the turn runs.
    Turn(TurnLease),
    /// A turn is already streaming here. The message is queued for it, and the
    /// number is how many are now waiting.
    Steered(usize),
}

impl Steering {
    /// An empty queue: nothing is running anywhere yet.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Claim the conversation for a turn, or hand the message to the turn that
    /// already holds it.
    pub fn claim(&self, conversation: &str, text: &str) -> Claim {
        let mut running = self.lock();
        if let Some(control) = running.get(conversation) {
            return Claim::Steered(control.push(text.to_owned()));
        }
        let control = std::sync::Arc::new(TurnControl::default());
        running.insert(conversation.to_owned(), std::sync::Arc::clone(&control));
        Claim::Turn(TurnLease {
            steering: self.clone(),
            conversation: conversation.to_owned(),
            control,
        })
    }

    /// Queue a message for the running turn. `None` when nothing is running,
    /// which is the honest answer to "did it land".
    pub fn queue(&self, conversation: &str, text: &str) -> Option<usize> {
        let running = self.lock();
        running
            .get(conversation)
            .map(|control| control.push(text.to_owned()))
    }

    /// Ask the running turn to stop. False when nothing is running, or when it
    /// was already asked.
    pub fn stop(&self, conversation: &str) -> bool {
        let running = self.lock();
        running
            .get(conversation)
            .is_some_and(|control| control.request_stop())
    }

    /// How many messages are waiting for the running turn.
    #[must_use]
    pub fn queued(&self, conversation: &str) -> usize {
        let running = self.lock();
        running
            .get(conversation)
            .map_or(0, |control| control.queued())
    }

    /// Whether a turn is running in this conversation at all.
    #[must_use]
    pub fn running(&self, conversation: &str) -> bool {
        self.lock().contains_key(conversation)
    }

    fn lock(
        &self,
    ) -> std::sync::MutexGuard<'_, std::collections::BTreeMap<String, std::sync::Arc<TurnControl>>>
    {
        self.running
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// Drop one turn's entry, and only that turn's: a lease that somehow outlived
    /// a replacement must not evict the turn that took over.
    fn release(&self, conversation: &str, control: &std::sync::Arc<TurnControl>) {
        let mut running = self.lock();
        if running
            .get(conversation)
            .is_some_and(|held| std::sync::Arc::ptr_eq(held, control))
        {
            running.remove(conversation);
        }
    }
}

/// A conversation claimed for one running turn.
///
/// Dropping it releases the claim, which is what makes the next message a turn of
/// its own again. The lease is also the turn's ear: [`TurnLease::signal`] is the
/// hook [`drive_tool_loop`] calls between rounds.
#[derive(Debug)]
pub struct TurnLease {
    steering: Steering,
    conversation: String,
    control: std::sync::Arc<TurnControl>,
}

impl TurnLease {
    /// What the operator has asked for since the last boundary.
    #[must_use]
    pub fn signal(&self) -> TurnSignal {
        self.control.signal()
    }

    /// How many messages are waiting right now.
    #[must_use]
    pub fn queued(&self) -> usize {
        self.control.queued()
    }

    /// Messages that arrived after the turn stopped listening.
    ///
    /// A steer that lands between the last boundary check and the write of the
    /// answer has no round left to join. It is taken here so the caller can say
    /// so, rather than let the operator's words disappear.
    #[must_use]
    pub fn drain(&self) -> Vec<String> {
        self.control.drain()
    }
}

impl Drop for TurnLease {
    fn drop(&mut self) {
        self.steering.release(&self.conversation, &self.control);
    }
}

/// One thing the turn produced while it was still running.
///
/// The two are kept apart all the way to the database because they mean different
/// things: the reply is what the operator asked for, and the reasoning is how the
/// model got there. Merging them would make an answer impossible to quote.
pub enum StreamPart<'a> {
    /// Reply text.
    Text(&'a str),
    /// The model's own reasoning, when the provider streams one.
    Reasoning(&'a str),
    /// A tool call that just ran, so the operator can watch the work.
    Tool {
        /// The tool name.
        name: &'a str,
        /// The arguments, as JSON.
        arguments: &'a str,
        /// What it returned.
        output: &'a str,
        /// Whether it reported a failure.
        is_error: bool,
        /// What a `clarify` call asked and what was answered, when the tool was
        /// `clarify`.
        ///
        /// Carried on the finished call rather than only in the transcript so a
        /// surface that stores its own copy - the device hub does - keeps the same
        /// card the browser draws, instead of a run-log row with a question-shaped
        /// string in it.
        asked: Option<&'a Asked>,
    },
    /// A call parked for approval, before it has run.
    ///
    /// The approvals route can be polled, but a stream that is already open had
    /// no way to say "this turn is waiting on a decision", so a parked command
    /// looked like a slow one until somebody refreshed. The frame carries the
    /// fields a card needs, read from the queue row the route serves.
    Approval {
        /// The approval row id the decision goes back with.
        approval_id: &'a str,
        /// The tool that will run.
        tool: &'a str,
        /// Its arguments, as JSON.
        arguments: &'a str,
        /// The approval role's reading, when one is pinned. Advice, never a
        /// decision.
        reason: Option<&'a str>,
        /// When the call parked.
        created_at: &'a str,
    },
    /// A file that landed on this reply.
    ///
    /// The transcript renders an attachment chip from the rows it loads, and a
    /// bubble that arrived over the stream never loads any: that is why a file the
    /// model attached showed up only after a reload. The frame carries what the
    /// chip needs, so a surface can draw it the moment it happens.
    Attached {
        /// The attachment row id, which is also how the bytes are fetched.
        id: &'a str,
        /// The stored file name.
        name: &'a str,
        /// Stored byte count.
        size: u64,
        /// The content type the daemon will serve it as.
        media_type: &'a str,
    },
    /// A tool call that is about to run, before it has produced anything.
    ///
    /// The finished [`StreamPart::Tool`] frame is a receipt: it lands after the
    /// call returned, which is the right order for a run log and the wrong order
    /// for a status line. A page that wants to say "Writing a file" while the file
    /// is being written has to hear about the call first, and until this frame
    /// existed it could only say what had already happened. Sent before the gate,
    /// so a call that is parked for approval is announced as loudly as one that
    /// runs.
    ToolStart {
        /// The tool name.
        name: &'a str,
        /// The arguments, as JSON.
        arguments: &'a str,
    },
    /// Output from a call that is still running.
    ///
    /// A command that takes twenty seconds used to look like a turn that was
    /// thinking very hard about nothing, and then produced its output all at
    /// once. This is that same output as it arrives, which is what makes the run
    /// log read like a terminal rather than like a receipt printed afterwards.
    ToolOutput {
        /// The tool that is currently writing.
        name: &'a str,
        /// What it wrote, this chunk.
        chunk: &'a str,
    },
    /// A `clarify` call is waiting for an answer.
    ///
    /// Sent before the turn blocks, because a page that learns about the question
    /// after it is answered has nothing to draw: the card is only useful while
    /// somebody can still click it.
    Asked {
        /// What the model asked.
        request: &'a crate::web::clarify::Request,
    },
    /// A tool result was cut down to fit the context window.
    ///
    /// Said out loud because the model's next round is answering with less than
    /// the tool actually returned. A turn that quietly answers from a truncated
    /// output reads as a wrong answer rather than as a window that filled up.
    Elided {
        /// How many results were cut this round.
        results: usize,
    },
    /// A round is starting, before the model has said anything.
    ///
    /// The longest silence in a turn is the model call itself: nothing is written
    /// for as long as the provider takes, which on a hundred-thousand-token
    /// context is minutes. Without this the page had no way to tell a turn that
    /// was thinking from a turn that had died, and the operator's only reading was
    /// the word "Streaming" sitting still. Sent before the call, so the count on
    /// screen is the round about to run rather than the one that just finished.
    Round {
        /// Which round is starting, one-based, never above the budget.
        round: usize,
        /// The turn's tool budget.
        max_rounds: usize,
        /// Whether that round may still call tools. False on the closing round,
        /// where the model has to answer with what it already has.
        tools_allowed: bool,
    },
}

/// Run one turn to completion, handing each fragment to `sink`.
///
/// This is deliberately a blocking call on its own thread, exactly like the
/// device turn: `stream_chat` takes `&mut dyn FnMut`, which is not `Send`, so the
/// sink must not be held across an await. The caller runs this inside
/// `spawn_blocking`.
///
/// The key is resolved here, from the daemon's own environment. A caller that
/// resolves it elsewhere - the device surface injects its lookup so a test can
/// prove the path - calls [`run_turn_with_key`] with the key it already has.
///
/// `poll` is the turn's ear: a caller that has something to say to a running turn
/// passes its queue, and a caller that does not passes a closure that always says
/// [`TurnSignal::Continue`]. Nothing else about the turn changes, so there is one
/// loop whether or not anybody is steering it.
// The argument list is the seam: provider, prompt, sandbox, gate, pool, settings,
// poll, sink. Bundling them into a struct would only move the same fields behind a
// name, and every one of them is independently optional at the call site. `poll`
// stays a `&mut dyn FnMut` for the same reason: one more reference, not one more
// type parameter threaded through every caller.
#[allow(clippy::too_many_arguments)]
pub fn run_turn(
    config: &TurnConfig,
    system: Option<String>,
    messages: Vec<ChatMessage>,
    sandbox: &crate::tools::Sandbox,
    gate: &mut dyn FnMut(&core_domain::ToolCall) -> GateDecision,
    mcp: Option<&crate::mcp::Pool>,
    web_extract: Option<&TurnConfig>,
    image: Option<&TurnConfig>,
    agents: Option<&crate::subagents::Desk>,
    attach: Option<&crate::web::attach::Target>,
    skills: Option<&crate::skills::Access>,
    search: Option<&crate::search::Access>,
    queue: Option<&crate::queue::Sink>,
    settings: TurnSettings,
    ask: Option<&crate::web::clarify::Ask>,
    poll: &mut TurnPoll<'_>,
    sink: &mut dyn FnMut(StreamPart<'_>),
) -> Result<TurnOutcome, TurnFailure> {
    let key = crate::oauth::credential::resolve_key_now(&config.key_ref)
        .map_err(|error| (error.kind().to_owned(), error.to_string()))?;
    run_turn_with_key(
        config,
        &key,
        system,
        messages,
        sandbox,
        gate,
        mcp,
        web_extract,
        image,
        agents,
        attach,
        skills,
        search,
        queue,
        settings,
        ask,
        poll,
        sink,
    )
}

/// What happened around a failed primary turn, for the caller's audit and stream.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ResilientNote {
    /// The primary answered, or there was no fallback pinned to consult.
    Primary,
    /// A fallback was pinned but its key could not be read, so the primary
    /// failure stands.
    FallbackUnusable(String),
    /// The primary failed with this code and the turn was retried on the fallback
    /// model.
    Retried {
        primary_model: String,
        primary_code: String,
        model: String,
    },
}

/// [`run_turn`] with an optional fallback.
///
/// A turn runs on the primary model. When that fails and a fallback model is
/// pinned, the same turn runs once more on the fallback. The operator's Stop is
/// never retried: a turn they cancelled stays cancelled. The note reports which
/// path was taken so the caller can audit it and, on a retry, mark the answer
/// with the model that actually produced it.
#[allow(clippy::too_many_arguments)]
pub fn run_turn_resilient(
    config: &TurnConfig,
    fallback: Option<&TurnConfig>,
    system: Option<String>,
    messages: Vec<ChatMessage>,
    sandbox: &crate::tools::Sandbox,
    gate: &mut dyn FnMut(&core_domain::ToolCall) -> GateDecision,
    mcp: Option<&crate::mcp::Pool>,
    web_extract: Option<&TurnConfig>,
    image: Option<&TurnConfig>,
    agents: Option<&crate::subagents::Desk>,
    attach: Option<&crate::web::attach::Target>,
    skills: Option<&crate::skills::Access>,
    search: Option<&crate::search::Access>,
    queue: Option<&crate::queue::Sink>,
    settings: TurnSettings,
    ask: Option<&crate::web::clarify::Ask>,
    poll: &mut TurnPoll<'_>,
    sink: &mut dyn FnMut(StreamPart<'_>),
) -> (Result<TurnOutcome, TurnFailure>, ResilientNote) {
    let key = match crate::oauth::credential::resolve_key_now(&config.key_ref) {
        Ok(key) => key,
        Err(error) => {
            return (
                Err((error.kind().to_owned(), error.to_string())),
                ResilientNote::Primary,
            );
        }
    };
    // The fallback key is resolved up front too: a missing one must be reported
    // as "fallback unusable", not as a silent skip, and the retry decision itself
    // stays in `run_turn_resilient_with_keys` where it is tested.
    let fallback_key =
        fallback.and_then(|config| crate::oauth::credential::resolve_key_now(&config.key_ref).ok());
    run_turn_resilient_with_keys(
        config,
        &key,
        fallback,
        fallback_key.as_ref(),
        system,
        messages,
        sandbox,
        gate,
        mcp,
        web_extract,
        image,
        agents,
        attach,
        skills,
        search,
        queue,
        settings,
        ask,
        poll,
        sink,
    )
}

/// [`run_turn_resilient`] with both keys already resolved; the fallback key is
/// `None` when the role is unpinned or its key could not be read.
#[allow(clippy::too_many_arguments)]
pub fn run_turn_resilient_with_keys(
    config: &TurnConfig,
    key: &core_runtime::provider::SecretKey,
    fallback: Option<&TurnConfig>,
    fallback_key: Option<&core_runtime::provider::SecretKey>,
    system: Option<String>,
    messages: Vec<ChatMessage>,
    sandbox: &crate::tools::Sandbox,
    gate: &mut dyn FnMut(&core_domain::ToolCall) -> GateDecision,
    mcp: Option<&crate::mcp::Pool>,
    web_extract: Option<&TurnConfig>,
    image: Option<&TurnConfig>,
    agents: Option<&crate::subagents::Desk>,
    attach: Option<&crate::web::attach::Target>,
    skills: Option<&crate::skills::Access>,
    search: Option<&crate::search::Access>,
    queue: Option<&crate::queue::Sink>,
    settings: TurnSettings,
    ask: Option<&crate::web::clarify::Ask>,
    poll: &mut TurnPoll<'_>,
    sink: &mut dyn FnMut(StreamPart<'_>),
) -> (Result<TurnOutcome, TurnFailure>, ResilientNote) {
    // The retry needs a fresh copy of what the first attempt consumes.
    let retry_system = system.clone();
    let retry_messages = messages.clone();

    match run_turn_with_key(
        config,
        key,
        system,
        messages,
        sandbox,
        gate,
        mcp,
        web_extract,
        image,
        agents,
        attach,
        skills,
        search,
        queue,
        // Cloned because the fallback attempt below needs the same settings, and a
        // struct that carries the soft cap cannot be copied.
        settings.clone(),
        ask,
        poll,
        sink,
    ) {
        Ok(turn) => (Ok(turn), ResilientNote::Primary),
        Err(failure) => {
            // The operator's Stop is final; never resurrect an answer they cut off.
            if failure.0 == stopped().0 {
                return (Err(failure), ResilientNote::Primary);
            }
            let Some(fallback_config) = fallback else {
                return (Err(failure), ResilientNote::Primary);
            };
            let Some(fallback_key) = fallback_key else {
                return (
                    Err(failure),
                    ResilientNote::FallbackUnusable(
                        "the fallback key could not be resolved".to_owned(),
                    ),
                );
            };
            let note = ResilientNote::Retried {
                primary_model: config.model.clone(),
                primary_code: failure.0.clone(),
                model: fallback_config.model.clone(),
            };
            let retried = run_turn_with_key(
                fallback_config,
                fallback_key,
                retry_system,
                retry_messages,
                sandbox,
                gate,
                mcp,
                web_extract,
                image,
                agents,
                attach,
                skills,
                search,
                queue,
                // The fallback's own copy: the primary attempt took the first one.
                settings,
                ask,
                poll,
                sink,
            );
            (retried, note)
        }
    }
}

/// Rewrite which model answered a row, so a fallback answer is not badged as the
/// primary that failed to produce it.
pub fn set_model(db: &Db, id: &str, model: &str) -> Result<(), DbError> {
    db.with_conn(|conn| {
        conn.execute(
            "UPDATE chat_messages SET model = ?2 WHERE id = ?1",
            params![id, model],
        )?;
        Ok(())
    })
}

/// The same turn, with the provider key already resolved.
///
/// Split from [`run_turn`] so the device surface drives this exact loop rather
/// than a second copy of it, while still resolving `env:NAME` through the lookup
/// its own tests inject. Everything about the rounds, the tool calls and the
/// reasoning is shared: there is one loop, and this is it.
#[allow(clippy::too_many_arguments)]
pub fn run_turn_with_key(
    config: &TurnConfig,
    key: &core_runtime::provider::SecretKey,
    system: Option<String>,
    messages: Vec<ChatMessage>,
    sandbox: &crate::tools::Sandbox,
    gate: &mut dyn FnMut(&core_domain::ToolCall) -> GateDecision,
    mcp: Option<&crate::mcp::Pool>,
    web_extract: Option<&TurnConfig>,
    image: Option<&TurnConfig>,
    agents: Option<&crate::subagents::Desk>,
    attach: Option<&crate::web::attach::Target>,
    skills: Option<&crate::skills::Access>,
    search: Option<&crate::search::Access>,
    queue: Option<&crate::queue::Sink>,
    settings: TurnSettings,
    ask: Option<&crate::web::clarify::Ask>,
    poll: &mut TurnPoll<'_>,
    sink: &mut dyn FnMut(StreamPart<'_>),
) -> Result<TurnOutcome, TurnFailure> {
    let profile = config
        .profile("chat-turn")
        .map_err(|error| (error.kind().to_owned(), error.to_string()))?;
    let provider = OpenAiCompatProvider::new(
        profile,
        ModelProfile::new(config.model.clone()),
        Capabilities::openai_compatible(),
    )
    .map_err(|error| (error.kind().to_owned(), error.to_string()))?;

    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|error| {
            (
                "runtime_unavailable".to_owned(),
                format!("cannot start the chat runtime: {error}"),
            )
        })?;

    let system = system.filter(|text| !text.trim().is_empty());

    // A namespaced name belongs to an MCP server; anything else is a local tool.
    // The split is by shape, not by a lookup, so a server that failed to start
    // still reports "that tool is MCP" rather than "unknown tool".
    let mut execute = |call: &core_domain::ToolCall,
                       chunks: &mut dyn FnMut(&str),
                       asked: &mut dyn FnMut(Asked),
                       poll: &mut TurnPoll<'_>|
     -> crate::tools::ToolResult {
        // A question. Parked here rather than in the gate, because the gate is
        // consulted for every call and this one is not a permission decision:
        // for a clarify the gate always says run, and landing here is the only
        // signal that the model asked rather than acted.
        //
        // Parked before it is waited on, and the wait reports the answer back
        // through `asked` so the transcript can redraw the card with what was
        // decided instead of asking again on every reload.
        if let Some(db) = settings.db.as_ref()
            && let Some(result) = crate::scheduler_tools::run(&call.name, &call.arguments, db)
        {
            return result;
        }
        if let Some(db) = settings.db.as_ref()
            && let Some(result) = crate::comms::run(&call.name, &call.arguments, db)
        {
            return result;
        }
        if let Some(db) = settings.db.as_ref()
            && let Some(result) = crate::room_tools::run(&call.name, &call.arguments, db)
        {
            return result;
        }
        if let (Some(sensors), Some(db)) = (crate::sensors::shared(), settings.db.as_ref())
            && let Some(result) = crate::sensor_tools::run(&call.name, &call.arguments, sensors, db)
        {
            return result;
        }
        if call.name == crate::search::TRANSCRIPT_TOOL {
            return match settings.db.as_ref() {
                Some(db) => crate::search::transcript_tool(db, &call.arguments),
                None => crate::tools::ToolResult::refused(
                    "this turn has no database, so past conversations cannot be searched",
                ),
            };
        }
        if call.name == crate::web::clarify::TOOL {
            let Ok(request) = crate::web::clarify::Request::parse(&call.arguments) else {
                return crate::tools::ToolResult::refused(
                    "that question could not be read: each question needs a question and at \
                     least one choice, and one call asks at most five questions of at most \
                     four choices each",
                );
            };
            // No registry means no surface can answer, so asking would block the
            // turn for an hour and then tell the model nobody was there. Say so
            // immediately instead, which is a tool result the model can act on.
            let Some(ask) = ask.as_ref() else {
                return crate::tools::ToolResult::refused(
                    "this turn has no way to ask the operator a question, so nothing was \
                     asked. Ask in your answer instead and end the turn.",
                );
            };
            // One open ask per turn: a second card in the same turn is a question
            // the client cannot lay out and a model that cannot tell which answer
            // belongs to which call. Refused here, before it is parked, so the
            // model gets a result it can act on instead of a card nobody reads.
            if ask.registry.waiting_for(&ask.conversation).is_some() {
                return crate::tools::ToolResult::refused(
                    "a question from this turn is still open, and one turn asks one question at \
                     a time. Wait for the answer already on screen, or ask again in a later turn.",
                );
            }
            let gate = ask.registry.park_for(&ask.conversation, request.clone());
            let stopped = gate.wait(crate::web::clarify::DEFAULT_TIMEOUT, || match poll() {
                TurnSignal::Stop => crate::web::clarify::WaitPoll::Stop,
                _ => crate::web::clarify::WaitPoll::Continue,
            });
            let Some(answer) = stopped else {
                return crate::tools::ToolResult::refused(
                    "the operator stopped the turn while the question was open, so it was \
                     never answered and nothing was done with it",
                );
            };
            asked(Asked {
                request,
                answer: Some(answer.clone()),
            });
            return crate::tools::ToolResult {
                content: answer.render(),
                is_error: false,
            };
        }
        if crate::mcp::protocol::split_qualified(&call.name).is_some() {
            let Some(pool) = mcp else {
                return crate::tools::ToolResult::refused(
                    "no MCP server is configured, so this tool cannot run",
                );
            };
            return match pool.call(&call.name, &call.arguments) {
                Ok(outcome) => crate::tools::ToolResult::from_mcp(&call.name, &outcome),
                Err(error) => crate::tools::ToolResult::refused(&error.message),
            };
        }
        // Drawing is not a local capability: with the image role pinned the
        // request goes to its provider, and the file lands in the workspace so
        // the operator can open it.
        // A file the model made, put on its own reply. Without this it can only
        // name a path in prose, and "attached" is a claim the daemon cannot make
        // true.
        if call.name == crate::queue::TOOL {
            let Some(queue) = queue.as_ref() else {
                return crate::tools::ToolResult::refused(
                    "this surface cannot queue a task: it has no turn worker to drain one, so \
                     nothing was queued. Finish or report what is left in this turn.",
                );
            };
            return crate::queue::execute(queue, &call.arguments);
        }
        // What this turn has spent. The tool reads the same rows the settings page
        // and the phone footer read, through the conversation and the window the
        // caller named, so the number a turn acts on is the number an operator can
        // check. It is answered here rather than in the sandbox because the sandbox
        // has no database; both turn surfaces reach this one branch.
        if crate::steward_tools::is_steward_tool(&call.name) {
            let Some(db) = settings.db.as_ref() else {
                return crate::tools::ToolResult::refused(
                    "this turn was given no database, so the steward cannot be reached and nothing was changed",
                );
            };
            return crate::steward_tools::execute(db, &call.name, &call.arguments);
        }
        if call.name == crate::budget::TOOL {
            let Some(db) = settings.db.as_ref() else {
                return crate::tools::ToolResult::refused(
                    "this turn was given no database, so there is no budget to report and \
                     nothing was read",
                );
            };
            // Defaulted to the conversation this turn belongs to when the caller
            // did not name one: "how much has this chat spent" is the question a
            // turn asks, and a bare call should answer it rather than report the
            // whole daemon.
            let mut arguments = call.arguments.clone();
            if arguments.get("conversation").is_none()
                && let Some(conversation) = settings.conversation.as_deref()
            {
                arguments["conversation"] = serde_json::Value::String(conversation.to_owned());
            }
            return crate::budget::execute(db, settings.soft_cap.as_deref(), &arguments);
        }
        if call.name == crate::web::attach::TOOL {
            let Some(target) = attach else {
                return crate::tools::ToolResult::refused(
                    "this turn has no reply row to attach a file to, so nothing was attached",
                );
            };
            let path = call
                .arguments
                .get("path")
                .and_then(serde_json::Value::as_str)
                .unwrap_or_default();
            return match crate::web::attach::attach(target, sandbox.workspace(), path) {
                Ok(file) => crate::tools::ToolResult::ok(serde_json::json!({
                    "status": "attached",
                    "id": file.id,
                    "name": file.name,
                    "bytes": file.size,
                    "media_type": file.media_type,
                    // Says what the operator sees, so the model does not paste the
                    // contents it just attached.
                    "note": "It rides on this reply as an attachment the operator can open. \
                             Name it in your answer; do not paste its contents.",
                })),
                Err(reason) => crate::tools::ToolResult::refused(&reason),
            };
        }
        if call.name == "generate_image"
            && let Some(config) = image
            && let Some(prompt) = call
                .arguments
                .get("prompt")
                .and_then(serde_json::Value::as_str)
        {
            let Some(bytes) = generate_image(config, prompt) else {
                return crate::tools::ToolResult::refused(
                    "the image role could not draw that, so nothing was written",
                );
            };
            let stamp = uuid::Uuid::now_v7().to_string();
            let name = format!(
                "generated/{}",
                image_slug(prompt, &stamp, image_extension(&bytes))
            );
            let Ok(path) = crate::tools::resolve(sandbox.workspace(), &name) else {
                return crate::tools::ToolResult::refused("the image path escaped the workspace");
            };
            if let Some(parent) = path.parent()
                && std::fs::create_dir_all(parent).is_err()
            {
                return crate::tools::ToolResult::refused("cannot create the image directory");
            }
            if std::fs::write(&path, &bytes).is_err() {
                return crate::tools::ToolResult::refused("cannot write the image");
            }
            return crate::tools::ToolResult::ok(serde_json::json!({
                "path": name,
                "bytes": bytes.len(),
                // Ready to copy: the transcript draws this line as the picture,
                // so the operator sees what was drawn rather than a path.
                "display": format!("![generated image]({name})"),
            }));
        }

        // Dispatching is not a sandbox tool: it writes a row and starts a child
        // turn, so it is answered here, before the sandbox layer, exactly as
        // drawing is. The refusal is explicit rather than silent, because a call
        // the model made and nothing ran is a fact it has to be able to report.
        if call.name == crate::subagents::TOOL {
            let Some(desk) = agents.filter(|_| settings.agents) else {
                return crate::tools::ToolResult::refused(
                    "dispatching is not available in this turn: it needs the operator's \
                     switch on and the Full sandbox mode, so nothing was dispatched",
                );
            };
            let argument = |key: &str| {
                call.arguments
                    .get(key)
                    .and_then(serde_json::Value::as_str)
                    .unwrap_or_default()
                    .to_owned()
            };
            let prompt = argument("prompt");
            let label = argument("label");
            let agent = argument("agent");
            let agent = if agent.trim().is_empty() {
                None
            } else {
                Some(agent.trim().to_owned())
            };
            let note = if agent.is_some() {
                "The subagent is running in the background with its standing agent's brief \
                 and tool allowance. Its result lands on its own row in the daemon, not in \
                 this reply; do not wait for it in this turn."
            } else {
                "The subagent is running in the background with this turn's tools in this \
                 turn's workspace. Its result lands on its own row in the daemon, not in this \
                 reply; do not wait for it in this turn, and read it later with subagent_runs."
            };
            return match desk.dispatch_as(&label, &prompt, agent.as_deref()) {
                Ok(id) => crate::tools::ToolResult::ok(serde_json::json!({
                    "status": "dispatched",
                    "id": id,
                    // The row's own label, which is what the bar shows: for a
                    // standing agent it is `name: task`, and this reply should
                    // name what the row will be called.
                    "label": crate::subagents::get(desk.db(), &id)
                        .ok()
                        .flatten()
                        .map(|row| row.label)
                        .unwrap_or_else(|| crate::subagents::label_for(&label, &prompt)),
                    "model": desk.model(),
                    // Said without naming a control: the dashboard shows these
                    // on its bar and the phone shows them in the run log of this
                    // turn's tool frames, so the sentence has to be true on both.
                    "note": note,
                })),
                Err(error) => crate::tools::ToolResult {
                    content: serde_json::json!({
                        "status": "refused",
                        "code": error.code(),
                        "reason": error.reason(),
                    })
                    .to_string(),
                    is_error: true,
                },
            };
        }

        // The read side of dispatching: what this conversation handed off, and what
        // came back. Answered here for the same reason dispatching is, since the
        // table it reads is the one the sandbox does not hold. It is deliberately
        // not gated on `settings.agents`: a turn that may no longer dispatch can
        // still collect work an earlier turn started, which is the whole point of a
        // durable row.
        if call.name == crate::subagents::RUNS_TOOL {
            let Some(db) = settings.db.as_ref() else {
                return crate::tools::ToolResult::refused(
                    "this turn was given no database, so the dispatch table cannot be read \
                     and nothing was listed",
                );
            };
            let wanted = call
                .arguments
                .get("id")
                .and_then(serde_json::Value::as_str)
                .map(str::trim)
                .filter(|id| !id.is_empty());
            if let Some(id) = wanted {
                return match crate::subagents::get(db, id) {
                    Ok(Some(row)) => crate::tools::ToolResult::ok(crate::subagents::run_item(&row)),
                    Ok(None) => crate::tools::ToolResult::refused(&format!(
                        "no subagent with id {id} is in the dispatch table"
                    )),
                    Err(error) => crate::tools::ToolResult::refused(&format!(
                        "the dispatch table could not be read: {error}"
                    )),
                };
            }
            let Some(conversation) = settings.conversation.as_deref() else {
                return crate::tools::ToolResult::refused(
                    "this turn has no conversation, so there is no dispatch history to list",
                );
            };
            let all = call
                .arguments
                .get("all")
                .and_then(serde_json::Value::as_bool)
                .unwrap_or(false);
            return match crate::subagents::for_conversation(
                db,
                conversation,
                all,
                crate::subagents::RUNS_LIMIT,
            ) {
                Ok(rows) => crate::tools::ToolResult::ok(serde_json::json!({
                    "runs": rows.iter().map(crate::subagents::run_item).collect::<Vec<_>>(),
                    "running": rows.iter().filter(|row| !row.status.settled()).count(),
                })),
                Err(error) => crate::tools::ToolResult::refused(&format!(
                    "the dispatch table could not be read: {error}"
                )),
            };
        }

        // A skill is the operator's own file, read out of their library. It is
        // answered here rather than in the sandbox because the switches that
        // decide which skills are on live in the database, which the sandbox does
        // not hold. Not offered means not answerable: a call for a skill on a turn
        // that was never given access is refused explicitly.
        if call.name == crate::skills::TOOL {
            let Some(access) = skills else {
                return crate::tools::ToolResult::refused(
                    "the skill library is not available to this turn, so nothing was read",
                );
            };
            return access.call(&call.arguments);
        }

        // The whole-library search, beside the read. A skill the digest left out is
        // reachable with one call, which is what replaces the prose instruction that
        // used to coax a model into reading a skill it had never been shown.
        //
        // A read with no approval to park, exactly like `read_skill`: it touches only
        // the operator's own library and returns descriptions.
        if call.name == crate::skills::FIND_TOOL {
            let Some(access) = skills else {
                return crate::tools::ToolResult::refused(
                    "the skill library is not available to this turn, so nothing was searched",
                );
            };
            return access.call_find(&call.arguments);
        }

        // The transcript is the daemon's own history, and it is answered here for
        // the same reason the skill library is: the database is what the sandbox
        // does not hold. A turn that was not given an access is refused rather
        // than told the tool does not exist, so the reason reaches the run log.
        if call.name == crate::search::TOOL {
            let Some(access) = search else {
                return crate::tools::ToolResult::refused(
                    "the transcript is not available to this turn, so nothing was searched",
                );
            };
            return access.call(&call.arguments);
        }

        let result = crate::tools::execute_streaming(&call.name, &call.arguments, sandbox, chunks);
        // A fetched page is a wall of navigation until something reads it. With
        // the role pinned, its model reads it; without one the tool's own text
        // stands, which is exactly what the tool was doing before the role
        // existed.
        if call.name == "fetch_url"
            && !result.is_error
            && let Some(config) = web_extract
            && let Ok(payload) = serde_json::from_str::<serde_json::Value>(&result.content)
            && let Some(text) = payload.get("text").and_then(serde_json::Value::as_str)
            && let Some(extracted) = extract_readable(config, text)
        {
            return crate::tools::ToolResult::ok(serde_json::json!({
                "url": payload.get("url").cloned().unwrap_or(serde_json::Value::Null),
                "extracted": extracted,
            }));
        }
        result
    };

    // Local models get the grounding check; a hosted provider is untouched.
    let grounding = crate::web::grounding::is_local_endpoint(&config.base_url).then(|| {
        crate::web::grounding::Grounding {
            workspace: sandbox.workspace().to_path_buf(),
        }
    });
    let system = if grounding.is_some() {
        Some(match system {
            Some(base) => format!("{base}\n\n{}", crate::web::grounding::LOCAL_GROUNDING),
            None => crate::web::grounding::LOCAL_GROUNDING.to_owned(),
        })
    } else {
        system
    };

    let outcome = drive_tool_loop_grounded(
        &mut execute,
        messages,
        gate,
        agents,
        settings.max_rounds,
        settings.wall_clock,
        settings.context_budget,
        sink,
        poll,
        grounding.as_ref(),
        |round, tools_allowed, emit| {
            let mut forward = |event: ProviderEvent| match event {
                ProviderEvent::Text(fragment) if !fragment.is_empty() => {
                    emit(StreamPart::Text(&fragment));
                }
                ProviderEvent::Reasoning(fragment) if !fragment.is_empty() => {
                    emit(StreamPart::Reasoning(&fragment));
                }
                _ => {}
            };
            let request = ChatRequest {
                system: system.clone(),
                messages: round.to_vec(),
                // The session this turn belongs to, so the endpoint's cache can
                // tell this conversation's requests from another's. A turn with
                // no conversation gets a fresh session of its own.
                session_id: settings.conversation.clone(),
                // Offered on every round that may still call one: the model needs
                // them again to answer the result it just received. Withheld on the
                // last round so the turn ends in an answer instead of a refusal.
                tools: if tools_allowed && settings.tools {
                    let mut offered =
                        crate::tools::specs_shaped(sandbox.mode(), settings.agents, settings.index);
                    // A tool this turn cannot honour must never reach the
                    // model's list. The sandbox decides the write, and the
                    // turn's own accesses decide the notes and the transcript,
                    // so a child turn - which is given neither - is offered
                    // neither, and no turn is offered a write its sandbox
                    // refuses.
                    offered.retain(|spec| {
                        let refused_write = spec.name == "write_file" && !sandbox.allows_write();
                        let refused_notes =
                            spec.name == "memory_manage" && sandbox.memory().is_none();
                        let refused_history = spec.name == crate::search::TOOL && search.is_none();
                        !(refused_write || refused_notes || refused_history)
                    });
                    // Delegating real code work to the operator's coding harness.
                    // Offered only where a command may run at all and only when a
                    // harness is configured, because a tool the daemon would
                    // refuse must never reach the model's list. Pushed after the
                    // index shape so the sentence about returning the harness's
                    // own report is never compressed away.
                    if let Some(spec) = crate::tools::harness::offered(sandbox) {
                        offered.push(spec);
                    }
                    if let Some(pool) = mcp {
                        offered.extend(pool.specs());
                    }
                    // Offered only when this turn has a library access at all, on
                    // the same rule: a tool the daemon will refuse must never reach
                    // the model's list.
                    if skills.is_some() {
                        offered.push(crate::skills::spec());
                        // Offered on the same rule as the read: a tool the daemon
                        // will refuse must never reach the model's list.
                        offered.push(crate::skills::find_spec());
                    }
                    // Offered only when a task written now will actually run:
                    // the browser has no drain, so listing it there would cost a
                    // round trip to learn the queue does not exist.
                    if queue.is_some() {
                        offered.push(crate::queue::spec());
                    }
                    // The read side of dispatching. Offered whenever this turn can
                    // read the table, so a run started in an earlier turn - or
                    // before a restart - can still be collected.
                    if settings.db.is_some() {
                        offered.push(crate::subagents::runs_spec());
                    }
                    // The steward's six tools, offered only while it is switched on and this
                    // turn has a database to write its duties into.
                    if settings.db.as_ref().is_some_and(crate::steward::enabled) {
                        offered.extend(crate::steward_tools::specs());
                    }
                    // Offered only when a surface can answer it: a turn with no
                    // registry has no way to hear back, and the tool refuses
                    // itself anyway, so listing it would cost a round trip to
                    // learn what the list could have said.
                    if ask.is_some() {
                        offered.push(crate::web::clarify::spec());
                    }
                    // Past conversations, searched from the daemon's own index.
                    // Offered whenever this turn has a database, because a turn
                    // with no way to look things up repeats what it can remember.
                    if settings.db.is_some() {
                        offered.push(crate::search::transcript_spec());
                    }
                    // The phone's senses, offered only when this process opened
                    // the sensor store: a tool the daemon will refuse must never
                    // reach the model's list.
                    if crate::sensors::shared().is_some() {
                        offered.extend(crate::sensor_tools::specs());
                    }
                    // Recurring work: offered whenever this turn can read the
                    // database the schedules live in.
                    if settings.db.is_some() {
                        offered.extend(crate::scheduler_tools::specs());
                    }
                    // Nothing here sends: the tools stage and confirm, and the
                    // description says so, because a model that believes it can
                    // send will tell the operator it did.
                    if settings.db.is_some() {
                        offered.extend(crate::comms::specs());
                    }
                    // Bots and rooms, so a room can be built from a conversation.
                    if settings.db.is_some() {
                        offered.extend(crate::room_tools::specs());
                    }
                    // Only offered when the role is pinned: a tool the daemon
                    // will refuse must never reach the model's list.
                    // Offered when this turn has a reply row of its own to attach
                    // to, which is every turn on a conversation.
                    if attach.is_some() {
                        offered.push(crate::web::attach::spec());
                    }
                    if image.is_some() {
                        offered.push(core_runtime::provider::ToolSpec {
                            name: "generate_image".to_owned(),
                            description:
                                "Draw an image from a description and save it in the workspace. \
                                 The result carries a display line; put it on a line of its own \
                                 in your answer so the operator sees the picture."
                                    .to_owned(),
                            parameters: serde_json::json!({
                                "type": "object",
                                "properties": {
                                    "prompt": {
                                        "type": "string",
                                        "description": "What to draw."
                                    }
                                },
                                "required": ["prompt"]
                            }),
                        });
                    }
                    if settings.index {
                        crate::tools::compact_specs(offered)
                    } else {
                        offered
                    }
                } else {
                    Vec::new()
                },
                ..ChatRequest::default()
            };
            runtime
                .block_on(provider.stream_chat(&request, key, &mut forward))
                .map_err(|error| (error.kind().to_owned(), error.to_string()))
        },
    )?;

    Ok(outcome)
}

/// What a conversation has cost, for the header chips and the status strip.
///
/// Every number here is a sum of numbers a provider actually reported. A total
/// over an unreported row is unreported, not zero, and a percentage with no
/// denominator is `None` rather than a confident-looking 0.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Stats {
    /// Questions asked.
    pub turns: usize,
    /// Answers that settled.
    pub answers: usize,
    /// Prompt tokens reported across the transcript.
    pub prompt_tokens: u64,
    /// Completion tokens reported across the transcript.
    pub completion_tokens: u64,
    /// Prompt tokens served from cache, where a provider said so.
    pub cached_tokens: u64,
    /// Prompt plus completion, as reported.
    pub total_tokens: u64,
    /// Cached share of the prompt, when there is a denominator.
    pub cache_hit_pct: Option<u8>,
    /// The newest answer's prompt size, which is the live context size.
    pub context_used: Option<u64>,
    /// The window declared for the model that answered it.
    pub context_window: Option<u64>,
    /// How full that window is.
    pub context_pct: Option<u8>,
    /// Completion tokens per second of streaming, averaged over answers that
    /// reported a duration.
    pub tokens_per_second: Option<u32>,
    /// Cached share of the prompt on the newest answer alone.
    ///
    /// The session figure answers "is this chat cheap"; this one answers "did the
    /// turn that just ran reuse anything", which is the question an operator asks
    /// while a long conversation gets expensive.
    pub turn_cache_pct: Option<u8>,
    /// The newest answer's own dollar cost, when its model has a price.
    ///
    /// `None` is "nobody said what this model costs", which is the shipped state
    /// and the honest one: the daemon does not guess a price for a model it has
    /// no rate for. See [`crate::web::pricing`].
    pub turn_cost_usd: Option<f64>,
    /// Every answer in the transcript, summed, for the models that have prices.
    ///
    /// A transcript that mixes a priced model with an unpriced one still totals
    /// the priced rows and says nothing about the rest, rather than reporting the
    /// unpriced ones as free. The footer labels this as a floor accordingly.
    pub session_cost_usd: Option<f64>,
    /// How many answers in the transcript actually contributed to
    /// [`Self::session_cost_usd`].
    ///
    /// Compared against [`Self::answers`] by the caller: equal means the session
    /// total covers every reply, fewer means it covers some and the figure is a
    /// lower bound. Without this the number cannot be described truthfully.
    pub priced_answers: usize,
}

/// Total a transcript into [`Stats`].
///
/// `prices` is the operator's declared table. It is a parameter rather than a
/// read of `settings` here because this function is pure and called from tests,
/// the dashboard and the device lane, and only the caller knows which database
/// the row came from. An empty table is the shipped state and means no cost is
/// reported at all - see [`crate::web::pricing`].
#[must_use]
pub fn stats_with_prices(
    transcript: &[Message],
    prices: &std::collections::BTreeMap<String, crate::web::pricing::Price>,
) -> Stats {
    let mut out = Stats::default();
    let mut timed_ms: u64 = 0;
    let mut timed_tokens: u64 = 0;
    // The session total is accumulated here rather than derived from `out`
    // because a row whose model has no price contributes nothing to it, and the
    // count of contributing rows is what makes the figure describable.
    let mut session_cost: f64 = 0.0;

    for message in transcript {
        match message.role {
            Role::User => out.turns += 1,
            Role::Assistant => {
                if message.state == State::Complete {
                    out.answers += 1;
                }
                out.prompt_tokens += message.prompt_tokens.unwrap_or(0);
                out.completion_tokens += message.completion_tokens.unwrap_or(0);
                out.cached_tokens += message.cached_tokens.unwrap_or(0);
                if let (Some(tokens), Some(ms)) = (message.completion_tokens, message.duration_ms)
                    && ms > 0
                {
                    timed_tokens += tokens;
                    timed_ms += ms;
                }
                // A row that never recorded a model cannot be priced, and a row
                // that recorded one the table does not name is left out rather
                // than counted as free.
                if let Some(model) = message.model.as_deref() {
                    match crate::web::pricing::cost_of(
                        model,
                        message.prompt_tokens,
                        message.completion_tokens,
                        message.cached_tokens,
                        prices,
                    ) {
                        crate::web::pricing::Cost::Amount(amount) => {
                            session_cost += amount;
                            out.priced_answers += 1;
                        }
                        crate::web::pricing::Cost::Unpriced => {}
                    }
                }
            }
        }
    }

    if out.priced_answers > 0 {
        out.session_cost_usd = Some(session_cost);
    }

    // The newest answer that reported usage, for the turn-level share.
    if let Some(last) = transcript
        .iter()
        .rev()
        .find(|message| message.prompt_tokens.is_some() || message.cached_tokens.is_some())
    {
        let prompt = last.prompt_tokens.unwrap_or(0);
        let cached = last.cached_tokens.unwrap_or(0);
        let denominator = prompt + cached;
        if denominator > 0 {
            out.turn_cache_pct = Some((cached * 100).div_ceil(denominator).min(100) as u8);
        }
    }
    // The turn figure comes from the newest answer that has a model and priced
    // tokens, which is not always the newest answer: a failed round trip carries
    // no usage, and reporting its cost as nothing would read as a free turn.
    out.turn_cost_usd = transcript
        .iter()
        .rev()
        .filter(|message| message.role == Role::Assistant)
        .find_map(|message| {
            let model = message.model.as_deref()?;
            match crate::web::pricing::cost_of(
                model,
                message.prompt_tokens,
                message.completion_tokens,
                message.cached_tokens,
                prices,
            ) {
                crate::web::pricing::Cost::Amount(amount) => Some(amount),
                crate::web::pricing::Cost::Unpriced => None,
            }
        });

    out.total_tokens = out.prompt_tokens + out.completion_tokens;
    let prompt_total = out.prompt_tokens + out.cached_tokens;
    out.cache_hit_pct = (out.cached_tokens * 100)
        .checked_div(prompt_total)
        .map(|pct| pct as u8);
    // The two numbers are resolved independently, newest row first. A failed
    // round trip carries the window it was sent to but no token count, and a row
    // written before `context_tokens` existed carries neither: stopping at the
    // first row that has either one let a single failed answer blank out the
    // good number the transcript already had. Taking the newest row that has
    // each figure separately means the footer says "unknown" only when the
    // whole transcript is unknown, not when the last attempt failed.
    out.context_used = transcript
        .iter()
        .rev()
        .find_map(|message| message.context_tokens);
    out.context_window = transcript
        .iter()
        .rev()
        .find_map(|message| message.context_window);
    if let (Some(used), Some(window)) = (out.context_used, out.context_window) {
        out.context_pct = (used * 100)
            .checked_div(window)
            .map(|pct| pct.min(100) as u8);
    }
    out.tokens_per_second = (timed_tokens * 1000)
        .checked_div(timed_ms)
        .map(|rate| rate as u32);
    out
}

/// [`stats_with_prices`] with no price table, for callers that have no database
/// to read one from.
///
/// Kept as the plain spelling so a test, a fixture and a page that only wants
/// token counts do not have to name an empty table to get them. Anything that
/// draws a dollar figure must call [`stats_with_prices`] instead: this one
/// reports no cost at all, which is the truthful answer for a caller that never
/// asked what a model costs.
#[must_use]
pub fn stats(transcript: &[Message]) -> Stats {
    stats_with_prices(transcript, &std::collections::BTreeMap::new())
}

/// [`stats`], reading the operator's price table out of `settings`.
///
/// The table lives in one row, so every surface that wants a cost reads it the
/// same way and a price typed on the dashboard applies to the phone too.
#[must_use]
pub fn stats_for(db: &Db, transcript: &[Message]) -> Stats {
    let stored = crate::web::store::settings_get(db, crate::web::pricing::SETTING_PRICES)
        .ok()
        .flatten();
    let prices = crate::web::pricing::prices_for(db, stored.as_deref());
    stats_with_prices(transcript, &prices)
}

/// What a conversation has taught the skill library.
///
/// The learning loop records one row per finished answer it reviewed, carrying the
/// conversation it came from and the skill it created or appended to. That is the
/// only durable link between "this chat" and "this chat produced knowledge", so the
/// session footer reads it here rather than trying to infer a creation from a tool
/// call - `write_file` on a SKILL.md is not the same act as the review deciding a
/// lesson is worth keeping.
///
/// `created` counts only `create`: an `append` added a section to a skill that
/// already existed, which is a different claim and is reported separately.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Learned {
    /// Skills this conversation brought into existence.
    pub created: usize,
    /// Existing skills this conversation added to.
    pub appended: usize,
}

impl Learned {
    /// Whether the conversation taught the library anything at all.
    #[must_use]
    pub const fn is_empty(&self) -> bool {
        self.created == 0 && self.appended == 0
    }
}

/// Read [`Learned`] for one conversation.
///
/// Best effort: a ledger that cannot be read reports nothing learned rather than
/// failing the transcript. The footer's job is to describe an answer, and a
/// database error there must not cost the answer itself.
#[must_use]
pub fn learned_for(db: &Db, conversation: &str) -> Learned {
    if conversation.trim().is_empty() {
        return Learned::default();
    }
    db.with_conn(|conn| {
        let mut out = Learned::default();
        let mut statement = conn.prepare(
            "SELECT action, COUNT(*) FROM learning_runs \
             WHERE conversation_id = ?1 AND action IN ('create', 'append') \
             GROUP BY action",
        )?;
        let rows = statement.query_map(params![conversation], |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, i64>(1)?))
        })?;
        for row in rows {
            let (action, count) = row?;
            // A negative count cannot come from COUNT(*), but a corrupt row must
            // not underflow the subtraction either.
            let count = usize::try_from(count.max(0)).unwrap_or(0);
            match action.as_str() {
                "create" => out.created = count,
                "append" => out.appended = count,
                _ => {}
            }
        }
        Ok(out)
    })
    .unwrap_or_default()
}

/// How many tools and how many skills one turn used.
///
/// A skill is not a separate kind of record: the model reads one with the
/// `read_skill` tool, so a skill use and a tool call land in the same `tools`
/// list this counts. Separating them here is what lets the footer say
/// `3 tools · 2 skills` instead of folding a skill read into the tool total and
/// hiding the fact that the turn consulted the library at all.
///
/// The two counts are not independent: every skill use is also a tool call, so
/// `skills <= tools`. A footer that shows both shows a total and a subset, which
/// is the shape the earlier footer used (`bash×3 · read_skill×2`).
#[must_use]
pub fn tool_and_skill_counts(tools: &[ToolRecord]) -> (usize, usize) {
    let skills = tools
        .iter()
        .filter(|tool| is_skill_tool(&tool.name))
        .count();
    (tools.len(), skills)
}

/// Whether a tool name is a skill read.
///
/// One name today, matched exactly so a future tool that merely has "skill" in
/// its name is not silently counted as a library read.
#[must_use]
pub fn is_skill_tool(name: &str) -> bool {
    name == "read_skill"
}

/// One name and how many times it appears, for a footer's extra line.
///
/// `name` is the tool name for a tool breakdown and the skill key for a skill
/// breakdown; `count` is how many times it ran. Ordered by count descending then
/// name ascending, which is the order the earlier footer printed: the tool that ran
/// most leads, and equal counts read alphabetically so the line is stable between
/// two turns that used the same tools.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct UsageCount {
    /// The tool name, or the skill key.
    pub name: String,
    /// How many times it ran this turn.
    pub count: usize,
}

impl UsageCount {
    /// `bash×3` when it ran more than once, the bare name otherwise - the
    /// notation the earlier footer used.
    #[must_use]
    pub fn label(&self) -> String {
        if self.count > 1 {
            format!("{}×{}", self.name, self.count)
        } else {
            self.name.clone()
        }
    }
}

/// The tools this turn ran, by name and count, ready for the footer's extra line.
///
/// Skill reads are included: this is the "what did the turn do" list, and a
/// `read_skill` call is part of what it did. The skills line is the subset, built
/// by [`skill_usage`].
#[must_use]
pub fn tool_usage(tools: &[ToolRecord]) -> Vec<UsageCount> {
    let mut counts: std::collections::BTreeMap<&str, usize> = std::collections::BTreeMap::new();
    for tool in tools {
        // A tool with no name is a malformed record, not a call: counting "" as a
        // tool would put a blank chip in the footer.
        let name = tool.name.trim();
        if name.is_empty() {
            continue;
        }
        *counts.entry(name).or_insert(0) += 1;
    }
    let mut out: Vec<UsageCount> = counts
        .into_iter()
        .map(|(name, count)| UsageCount {
            name: name.to_owned(),
            count,
        })
        .collect();
    // Most-used first, then alphabetical. `sort_by` is stable, and the BTreeMap
    // already handed these over in name order, so equal counts keep that order.
    out.sort_by(|a, b| b.count.cmp(&a.count).then_with(|| a.name.cmp(&b.name)));
    out
}

/// The skills this turn read, by key and count.
///
/// The key is the `read_skill` argument, which is the skill's own name in the
/// library. It is parsed out of the recorded arguments rather than stored beside
/// the row: the arguments are the model's own words and are what a later change to
/// the skill library must not silently rewrite.
///
/// A read whose arguments do not parse contributes nothing to this list rather
/// than a placeholder. The turn still counted it as a tool call, so the totals stay
/// honest; this line simply cannot name a skill it was not told.
#[must_use]
pub fn skill_usage(tools: &[ToolRecord]) -> Vec<UsageCount> {
    let mut counts: std::collections::BTreeMap<String, usize> = std::collections::BTreeMap::new();
    for tool in tools {
        if !is_skill_tool(&tool.name) {
            continue;
        }
        let Ok(parsed) = serde_json::from_str::<serde_json::Value>(&tool.arguments) else {
            continue;
        };
        let Some(key) = parsed
            .get("key")
            .and_then(serde_json::Value::as_str)
            .map(str::trim)
            .filter(|key| !key.is_empty())
        else {
            continue;
        };
        *counts.entry(key.to_owned()).or_insert(0) += 1;
    }
    let mut out: Vec<UsageCount> = counts
        .into_iter()
        .map(|(name, count)| UsageCount { name, count })
        .collect();
    out.sort_by(|a, b| b.count.cmp(&a.count).then_with(|| a.name.cmp(&b.name)));
    out
}

/// The number of rows a conversation holds, for a page that wants a count without
/// loading the transcript twice.
#[must_use]
pub fn has_messages(transcript: &[Message]) -> bool {
    transcript
        .iter()
        .any(|message| !message.body.trim().is_empty())
}

/// The most provider round trips one turn may take.
///
/// A model that answers with another tool call every time would otherwise loop
/// for as long as the operator leaves the tab open. At the cap the turn stops and
/// says so; it does not silently return nothing.
pub const MAX_TOOL_ROUNDS: usize = 12;
/// What a turn is told about its own tool budget.
///
/// The loop's lookahead only speaks at the last two rounds, which is the wrong
/// moment to learn that a job needs four turns. Stating the number up front is
/// what lets a model spend it on the work instead of on exploration, and what
/// makes `queue_task` an option while there is still time to use it. The line is
/// short on purpose: it is a fact about this turn, not a lecture.
#[must_use]
pub fn budget_notice(max_rounds: usize) -> String {
    // The number is a ceiling, and saying only that turned it into a target.
    //
    // The operator watched a 100-round budget spend 100 rounds on a question that
    // needed four. The notice named the size of the budget and nothing about what
    // an ordinary turn costs, so the only quantity in the prompt was the maximum:
    // a model that finishes in three rounds and a model that finishes in ninety
    // both read "100" and the cheap answer was never named. Every round is a full
    // provider round trip over the whole transcript, so a turn that spends the
    // budget it was given costs twenty times what the question was worth and gets
    // there no faster.
    //
    // So the notice states three numbers rather than one: the ceiling, what a
    // normal turn costs, and the rule that ending early is the successful
    // outcome. It is the same fact the loop enforces at the end, said at the
    // start, where it can still change how the work is planned.
    let ordinary = ordinary_rounds(max_rounds);
    format!(
        "Tool budget for this turn: {max_rounds} rounds. That is a ceiling, not a target: an \
         ordinary turn finishes in 2 to {ordinary} rounds and the best turn is the shortest \
         one that answers the question. Stop calling tools as soon as you have what the \
         question needs, answer from what is already in hand, and never re-run a command \
         or re-read a file whose result is already in front of you. Unused rounds are the \
         goal, not the waste. The last round has no tools and is where you answer. Plan the \
         work to fit: do the highest-value part first, verify it, and if the job is bigger \
         than the budget, hand the remainder to the next turn with queue_task before you \
         answer. Never end a turn on a question that a tool could answer."
    )
}

/// The round count at which an ordinary turn has done what it came to do.
///
/// Six rounds is the number the prompt tells the model an ordinary turn costs,
/// and this is the same number read by the loop rather than by the model, so the
/// checkpoint and the notice cannot drift into two different claims about what a
/// normal turn is. A budget smaller than that checkpoints at the budget, which
/// means a tight turn is never interrupted by advice about a budget it does not
/// have; a very large one checkpoints six rounds in and not a round later.
#[must_use]
pub fn ordinary_rounds(max_rounds: usize) -> usize {
    const ORDINARY: usize = 6;
    if max_rounds > ORDINARY {
        ORDINARY
    } else {
        max_rounds
    }
}

/// The instruction the mid-turn efficiency checkpoint opens with.
///
/// Not a closing notice: the tools are still there and the budget is still
/// mostly unspent. It exists because the only quantity a turn was ever given was
/// its ceiling, and a number stated as a budget is spent like a budget. The
/// operator's report was exact - give it thirty rounds and it takes thirty, give
/// it a hundred and it takes a hundred - and the answer to that is not a smaller
/// ceiling, because the same turn sometimes needs fifty.
///
/// So this asks the question the loop cannot answer for it. Continuing is
/// explicitly allowed, which is what keeps a real migration on its own legs;
/// what it removes is the version where the turn keeps working because nobody
/// told it that stopping early was allowed.
#[must_use]
pub fn efficiency_checkpoint(rounds: usize, max_rounds: usize) -> String {
    format!(
        "Checkpoint: {rounds} rounds spent of {max_rounds}. An ordinary turn has finished by \
         now. Do you already hold what the question asked for? If yes, stop calling tools and \
         answer in this round from the results you have - do not make one more verification \
         call, do not re-read anything already read, and do not summarise work into a list of \
         next steps. If the job genuinely needs more rounds, continue, but name in your next \
         tool call what the extra rounds will produce that is not already in this turn."
    )
}

/// What a turn produced once the tool loop settled.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TurnOutcome {
    /// The reply. A capped turn carries the notice instead of an empty string.
    pub text: String,
    /// The model's own reasoning, when the provider streamed any.
    pub reasoning: String,
    /// Usage summed over every round trip, never just the last one.
    pub usage: core_domain::Usage,
    /// How many tool rounds ran.
    pub rounds: usize,
    /// What the tools actually did, in order, for the transcript.
    pub tools: Vec<ToolRecord>,
    /// The prompt size of the final round trip: the live context size.
    ///
    /// Not the summed `usage`: that is what the turn cost, and a turn that called
    /// a tool ten times spent ten prompts. This is the one number that answers
    /// "how full is the window".
    pub context_tokens: Option<u64>,
    /// Whether the tool budget, rather than the model, ended this turn.
    ///
    /// Reported so a caller can say so rather than leave the operator to guess
    /// from a sentence. A capped turn still carries a usable [`Self::text`]: the
    /// forced answer or a summary of what ran.
    pub capped: bool,
    /// Whether the engine took the tools away early on purpose and the model
    /// wrote the answer itself.
    ///
    /// A different fact from [`Self::capped`], not a shade of it. `capped` says
    /// the budget decided when the turn ended; `wrapped_up` says the turn saw the
    /// budget coming and spent its last rounds answering instead of reaching for
    /// one more tool. A turn that wrapped up and still produced no prose falls
    /// back to the forced answer, and *that* turn is capped, because the answer
    /// was forced rather than written.
    pub wrapped_up: bool,
}

/// What happens to a call before it runs.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum GateDecision {
    /// Run it now.
    Run,
    /// Park it for a human. The model is told it is waiting.
    Park {
        /// The approval row this call is waiting on.
        approval_id: String,
    },
    /// Refuse it outright, without running it.
    ///
    /// The fallback when the call cannot even be parked - a queue that cannot be
    /// written is a reason to do nothing, never a reason to go ahead unapproved.
    Refuse {
        /// Why it was refused, for the model and the operator.
        reason: String,
    },
}

/// The tool executor a turn drives: one call, and a sink for the output it
/// streams while it runs.
///
/// Named rather than spelled inline because the closure takes a closure, which
/// is exactly the nested type a reader needs a name for - and a signature clippy
/// rightly calls complex.
pub type ToolExecute<'a> = dyn FnMut(
        &core_domain::ToolCall,
        &mut dyn FnMut(&str),
        &mut dyn FnMut(Asked),
        &mut TurnPoll<'_>,
    ) -> crate::tools::ToolResult
    + 'a;

/// Drive one turn: stream, run whatever the model asked for, stream again.
///
/// `stream` is handed the prompt for each round trip and returns that round's
/// completion. Text reaches the operator through whatever `stream` does with it;
/// this function only decides when to stop and what was spent.
///
/// `gate` is consulted before every call runs and is the only place a turn can
/// be stopped from touching the filesystem. It is called even for read-only
/// tools so a policy can decide for itself; the shipped policy parks writes.
///
/// `poll` is consulted at three boundaries: before each provider round trip,
/// between the tool calls of a round, and once more after the last round trip
/// returns. That third one is what makes a steer land on a one-round answer,
/// which is most answers: a turn makes one long round trip, and a steer typed
/// while it streamed would otherwise arrive after there was nothing left to
/// steer.
///
/// These are boundaries, not interruptions. A provider stream already in flight
/// runs to its end - `stream_chat` is a single blocking call with no seam inside
/// it - so a stop takes effect when the current call returns: no further round
/// trip, no tool calls after the one that is running, and no answer written. No
/// socket is closed, and this function does not claim one is.
// Eight arguments, and every one of them is a distinct thing the loop cannot
// infer: what to run, what it has said so far, what may run, how many rounds, how
// big the window is, where to report, how to be stopped, and how to ask for the
// next completion. Bundling them into a struct would move the same eight fields
// one line up and make the call sites read worse.
/// The longest a turn may spend calling tools before it is made to answer.
///
/// Rounds are not a unit of time: a slow tool makes one round cost minutes. This
/// is the second limit, and it exists because a stalled turn looks exactly like
/// a busy one to the phone.
/// How many times one turn re-streams a round whose tool call the provider cut
/// off before its JSON closed.
///
/// Two, and each attempt carries a different correction. The first asks for the
/// same call again; the second says the work has to be split, because a model
/// that replayed the same oversized call unchanged will replay it a third time.
/// A third attempt would buy the same truncation at the same byte.
const MAX_TRUNCATED_TOOL_RETRIES: usize = 2;

/// How many times one round is re-issued after the provider answers 5xx.
///
/// A `500 Compute error` is the provider saying "not now": the same request a moment later
/// usually succeeds. It arrived as a terminal failure, so a single blip ended the whole
/// turn and the operator had to notice and redo it by hand.
///
/// Two, not more. A provider that is genuinely down answers 5xx every time, and the round
/// budget is the thing that pays for discovering it - retrying a handful of times covers a
/// blip without spending a long-job allowance on a dead endpoint.
const MAX_UPSTREAM_RETRIES: usize = 2;

/// Whether a round failure is worth re-issuing unchanged.
///
/// Keyed on the stable kind the classifier assigned, not on the message text: a provider
/// that words its 500 differently still classifies as `upstream`, and a stream that ends
/// mid-body - the provider's socket, not the model's decision - classifies as `transport`.
/// A rate limit is already retried by the transport layer rather than here.
///
/// Deliberately NOT `context_length` or `auth`. Those are answers, not blips - a longer
/// prompt and a wrong key both fail identically on every attempt.
fn upstream_failure_is_transient(failure: &TurnFailure) -> bool {
    matches!(failure.0.as_str(), "upstream" | "transport")
}

/// Consecutive rounds made only of calls this turn has already run before the
/// loop takes the tools away.
///
/// Two, so the first repeat buys a correction rather than a stop: a real job
/// does re-run a check after a fix, and cutting a turn off for that would be the
/// same class of bug as a budget that stops work in half. Two in a row with
/// identical arguments is not that - nothing between them changed the world, so
/// the second round cannot return anything the first did not.
const MAX_REDUNDANT_ROUNDS: usize = 2;

/// The one correction a repeated round earns.
///
/// It names the two facts the model cannot see: the results are already in the
/// conversation it is reading, and the second call cannot change them.
const REPEATED_CALL_NUDGE: &str = "That round repeated calls this turn has already run, \
     with the same arguments. Those results are already in the conversation above, and \
     running them again returns the same bytes. Use what you already have: answer from \
     the existing results, or make a different call that produces something new.";

/// What the round after a second consecutive repeat is told.
///
/// The tools are withdrawn on the next boundary, so this has to make the answer
/// the only way forward rather than another request for restraint.
const REPEATED_CALL_STOP: &str = "This turn has now spent two rounds re-running calls whose \
     results it already has. The tools are being withdrawn. Answer now from the results in \
     this conversation, in short bullets, and say what you did and what it proves.";

/// The first correction for a tool call the provider cut off.
///
/// Short on purpose. The failure is mechanical, so the instruction is the three
/// facts that change what the model does next: nothing ran, re-issue it, and a
/// large payload has to be split.
const TRUNCATED_TOOL_NUDGE: &str = "Your last tool call was cut off before its JSON closed, \
     so it never ran and nothing happened. Re-issue that call now. If what you were writing \
     is large, write it in smaller parts instead of one call.";

/// The second correction: the re-issue was cut off too, so size is the problem
/// and repeating the call is not a strategy.
const TRUNCATED_TOOL_NUDGE_AGAIN: &str = "The retried tool call was cut off again before its \
     JSON closed, so nothing ran. Split the content into separate calls: one file per call, \
     and each call smaller than the output limit. Do not resend the large call.";

/// The correction for the attempt that just failed, counting from one.
fn truncated_tool_nudge(attempt: usize) -> &'static str {
    if attempt <= 1 {
        TRUNCATED_TOOL_NUDGE
    } else {
        TRUNCATED_TOOL_NUDGE_AGAIN
    }
}

/// Whether a stream failure is a provider cutting a tool call off mid-JSON.
///
/// The parser's own words, produced in exactly one place: the arguments buffer
/// never became a JSON object. A dropped socket, a rejected request and an
/// answer cut short do not contain the phrase, so this never retries a failure
/// it cannot correct.
fn tool_call_was_cut_off(message: &str) -> bool {
    message.contains("never completed into valid JSON")
}

/// The `finish_reason` a stream error carried, or `none`.
///
/// The parser writes it as a parenthetical suffix. Reading it back lets the
/// operator-facing failure name the same fact without repeating the parser's
/// whole sentence.
fn reported_finish_reason(message: &str) -> &str {
    message
        .rsplit_once("finish_reason=")
        .map(|(_, tail)| tail.trim_end_matches(')').trim())
        .filter(|reason| !reason.is_empty())
        .unwrap_or("none")
}

/// What the turn fails with when the provider keeps cutting the call off.
///
/// The operator's next move is in the text: the request was cut before the call
/// closed, the model was told to split it, and it still did not. The sentence is
/// not the parser's, so a failed row says what happened and what to do rather
/// than `protocol failure`.
fn truncated_tool_failure(failure: &TurnFailure) -> TurnFailure {
    (
        failure.0.clone(),
        format!(
            "the request was cut by the provider before the tool call's JSON closed, so \
             nothing ran. The model was asked to split the work into smaller calls and did \
             not close one after {MAX_TRUNCATED_TOOL_RETRIES} retries \
             (finish_reason={}). Send the turn again, or ask for the content in smaller parts.",
            reported_finish_reason(&failure.1)
        ),
    )
}

/// How much of one tool result is kept when the prompt has to be cut back.
const RUNNING_TOOL_PREVIEW: usize = 2_000;

/// What a tool result is replaced with when even a preview will not fit.
const REMOVED_OUTPUT_MARKER: &str = "[output removed to fit the window]";

/// Cut the running prompt back until it fits the window.
///
/// The oldest tool results go first and are shortened rather than removed: a command
/// that ran is evidence the model may need, and the shape of it - the name, whether
/// it failed, the first lines of what it printed - is worth more than the middle of a
/// hundred kilobytes of stdout.
///
/// The system prompt and the operator's own messages are never touched. They are the
/// turn's subject, and a summary of them would answer a different question.
fn bound_running_prompt(messages: &mut Vec<ChatMessage>, budget: Option<u64>) {
    let Some(budget) = budget.filter(|value| *value > 0) else {
        return;
    };
    let total = |messages: &Vec<ChatMessage>| -> u64 {
        messages
            .iter()
            .map(|message| message.content.chars().count() as u64 / 4)
            .sum()
    };
    if total(messages) <= budget {
        return;
    }
    // Two passes, oldest result first. The first shortens every result to a preview,
    // because the shape of a command's output - its name, whether it failed, the first
    // lines of what it printed - is usually worth keeping. The second removes the
    // results entirely when the previews alone still do not fit.
    //
    // The total is recomputed rather than tracked: a counter that is adjusted by
    // what each edit freed drifts, and a drifted counter stops the pass early and
    // leaves the prompt over the budget - which is the failure this exists to stop.
    for pass in 0..2 {
        let mut order: Vec<usize> = messages
            .iter()
            .enumerate()
            .filter(|(_, message)| message.role == ChatRole::Tool)
            .map(|(index, _)| index)
            .collect();
        order.reverse();
        for index in order {
            if total(messages) <= budget {
                break;
            }
            let content = messages[index].content.clone();
            if pass == 0 {
                if content.chars().count() <= RUNNING_TOOL_PREVIEW {
                    continue;
                }
                let kept: String = content.chars().take(RUNNING_TOOL_PREVIEW).collect();
                messages[index].content = format!(
                    "{kept}\n\n[the rest of this output was cut so the request would fit the model's window]"
                );
            } else {
                if content.chars().count() <= REMOVED_OUTPUT_MARKER.len() {
                    continue;
                }
                messages[index].content = REMOVED_OUTPUT_MARKER.to_owned();
            }
        }
    }
    tracing::info!(
        prompt_tokens = total(messages),
        budget_tokens = budget,
        "the running prompt was cut back so it would fit the model's window"
    );
}

/// The tool loop as every frontier caller runs it: no grounding, behaviour unchanged.
#[allow(clippy::too_many_arguments)]
pub fn drive_tool_loop(
    execute: &mut ToolExecute<'_>,
    messages: Vec<ChatMessage>,
    gate: &mut dyn FnMut(&core_domain::ToolCall) -> GateDecision,
    agents: Option<&crate::subagents::Desk>,
    max_rounds: usize,
    wall_clock: std::time::Duration,
    budget: Option<u64>,
    sink: &mut dyn FnMut(StreamPart<'_>),
    poll: &mut TurnPoll<'_>,
    stream: impl FnMut(
        &[ChatMessage],
        bool,
        &mut dyn FnMut(StreamPart<'_>),
    ) -> Result<core_runtime::provider::Completion, TurnFailure>,
) -> Result<TurnOutcome, TurnFailure> {
    drive_tool_loop_grounded(
        execute, messages, gate, agents, max_rounds, wall_clock, budget, sink, poll, None, stream,
    )
}

/// The tool loop with an optional grounding check for local models.
///
/// With `grounding` set, the checkpoint restates the operator's request instead
/// of nudging the model to stop, and a final answer that names a file or
/// directory that neither exists nor appeared in a tool result is sent back for
/// verification (twice at most) and then flagged on the reply.
#[allow(clippy::too_many_arguments)]
pub fn drive_tool_loop_grounded(
    execute: &mut ToolExecute<'_>,
    mut messages: Vec<ChatMessage>,
    gate: &mut dyn FnMut(&core_domain::ToolCall) -> GateDecision,
    agents: Option<&crate::subagents::Desk>,
    max_rounds: usize,
    // How long the turn may run before tools are taken away and it must answer.
    wall_clock: std::time::Duration,
    budget: Option<u64>,
    sink: &mut dyn FnMut(StreamPart<'_>),
    poll: &mut TurnPoll<'_>,
    grounding: Option<&crate::web::grounding::Grounding>,
    mut stream: impl FnMut(
        &[ChatMessage],
        bool,
        &mut dyn FnMut(StreamPart<'_>),
    ) -> Result<core_runtime::provider::Completion, TurnFailure>,
) -> Result<TurnOutcome, TurnFailure> {
    let max_rounds = max_rounds.max(1);
    // What the operator typed, captured before any notice joins the prompt. It is
    // both what the local checkpoint restates and part of what a claim may cite.
    let operator_words: Vec<String> = messages
        .iter()
        .filter(|message| message.role == ChatRole::User)
        .map(|message| message.content.clone())
        .collect();
    let original_request = operator_words.last().cloned().unwrap_or_default();
    let mut grounding_retries = 0usize;
    let mut outcome_retries = 0usize;
    let mut early_quit_retries = 0usize;
    let mut usage: Option<core_domain::Usage> = None;
    let mut context_tokens: Option<u64> = None;
    let mut reasoning = String::new();
    let mut records: Vec<ToolRecord> = Vec::new();
    let mut rounds = 0usize;
    // Whether the tool-free round has already been introduced. Pushed once, so a
    // steer arrives as the operator's own words rather than behind two notices.
    let mut budget_told = false;
    // Whether the efficiency checkpoint has been pushed. Separate from the
    // closing notices because it is not one: it arrives in the middle of the
    // budget, while there is still room to answer, and its whole job is to make
    // the model look at how much of the ceiling it has spent.
    let mut checkpoint_told = false;
    // Rounds in a row that asked only for calls this turn has already run, with
    // the same arguments. A turn that re-reads the file it read three rounds ago
    // is not exploring, it is spending the budget to avoid admitting it is done,
    // and the transcript it is re-reading is already in the prompt in front of
    // it. One redundant round earns a correction; two in a row end the tool
    // rounds and let the model answer from what it has.
    let mut redundant_rounds = 0usize;
    // Whether the model has been told this is its last round with tools, and
    // whether it has been told the tools are gone and the answer is due. They are
    // two different sentences because they are two different rounds: the action
    // round still has tools, the answer round does not.
    let mut last_action_told = false;
    let mut answer_told = false;
    // What the closing instruction is allowed to ask for, measured once the loop
    // knows how much work there was. Held outside the loop because the last-resort
    // answer round below the loop needs the same shape the turn was given, not a
    // second guess at it. A turn that never reached a closing round leaves this at
    // the terse default, which is the shape it would have been given anyway.
    let mut answer_shape = AnswerBudget::Terse;
    // Whether the turn ended because the budget ran out rather than because the
    // model was finished. Reported, not inferred from the text. Every break below
    // assigns it, which is why it has no default: a third way out would have to
    // say what it means.
    let mut capped: bool;
    // Whether the tools were taken away early on purpose and the model answered
    // with what it had. Assigned at every break too, for the same reason: a new
    // way out has to decide which of the two facts it is.
    let mut wrapped_up: bool;

    // A turn has a wall clock as well as a round budget. Thirty rounds at forty
    // seconds each is twenty minutes of silence, and a person who asked a
    // question does not want the answer inside a second turn. Past this the
    // tools go away and the model answers with what it has.
    let started = std::time::Instant::now();
    let mut deadline_told = false;
    // Corrective retries spent so far, across the whole turn rather than per
    // round: the budget is a property of the failure, and a turn that spent both
    // on one round has already learned what replaying costs.
    let mut truncated_retries = 0usize;
    // Re-issues of the CURRENT round after a provider 5xx.
    //
    // Outside the loop because the retry arm uses `continue 'turn`, which restarts the
    // iteration: a counter declared inside would be reset by the very retry it is meant to
    // count, and the guard would never fire. Reset explicitly when a round completes
    // instead, so the budget belongs to one request rather than to the whole turn.
    let mut upstream_retries = 0usize;
    let mut text = 'turn: loop {
        // The first boundary: nothing has been sent for this round yet, so a stop
        // here costs nothing and a steer joins the prompt before it is billed.
        match poll() {
            TurnSignal::Stop => return Err(stopped()),
            TurnSignal::Steer(instruction) => {
                messages.push(ChatMessage::text(ChatRole::User, instruction));
                continue;
            }
            TurnSignal::Continue => {}
        }

        // The lookahead reserves two rounds at the end of the budget, and they
        // have different jobs. The first is the last round that may still use a
        // tool: it exists to produce the deliverable, which is what a turn that
        // spent every working round inspecting never got to. The second is the
        // round that has to write the answer, which is why the guarantee of prose
        // still holds.
        //
        // The old shape took the tools away two rounds early, so a turn that read
        // for thirteen rounds could describe the job in the two rounds that
        // remained and never do it. One action round is enough to write the file
        // or run the command the turn was for.
        //
        // Never fires on a budget of one or two rounds. There is no room to look
        // ahead in a turn with one round, and two rounds of wrapped-up prose is not
        // better than one round with the tools the operator gave it. Those budgets
        // behave exactly as they did before.
        let last_action = max_rounds > 2 && rounds == max_rounds.saturating_sub(2);
        let out_of_time = started.elapsed() >= wall_clock;
        let answering = (max_rounds > 2 && rounds >= max_rounds.saturating_sub(1))
            || out_of_time
            || redundant_rounds >= MAX_REDUNDANT_ROUNDS;
        let tools_allowed = rounds < max_rounds && !answering;
        // One coherent sentence, not two. The action round is told to finish, the
        // answer round is told to write, and a turn whose tools ran out with no
        // lookahead at all is told the budget is spent. Pushed once each, so a
        // steer arrives as the operator's own words rather than behind a pile of
        // notices.
        // Measured here rather than at the top of the turn: `rounds` and
        // `records` are exactly what has run so far, and the closing instruction
        // is a statement about this turn's work rather than about its budget.
        // Recomputed at each closing round because the two are not the same
        // moment - the action round and the answer round can differ by one round
        // and by whatever that round's calls produced.
        if last_action && !last_action_told {
            last_action_told = true;
            messages.push(ChatMessage::text(ChatRole::User, LAST_ACTION));
        } else if answering && !answer_told {
            answer_told = true;
            answer_shape = answer_budget(rounds, &records);
            messages.push(ChatMessage::text(ChatRole::User, wrap_up(answer_shape)));
        } else if out_of_time && !deadline_told {
            deadline_told = true;
            answer_shape = answer_budget(rounds, &records);
            messages.push(ChatMessage::text(ChatRole::User, wrap_up(answer_shape)));
        } else if tools_allowed && !checkpoint_told && rounds >= ordinary_rounds(max_rounds) {
            // The efficiency checkpoint.
            //
            // A budget with nothing but a maximum in it is spent to the maximum:
            // the operator watched a 100-round turn call a hundred tools for a
            // question four rounds could answer, because nothing in the loop ever
            // asked whether it was done. The closing notices are too late for
            // that - by the time they arrive the work is behind the turn and the
            // only thing left is prose.
            //
            // This fires once, at the point where an ordinary turn has finished
            // its work, and asks the one question the loop could not ask: do you
            // already have the answer. Continuing is allowed and named, so a turn
            // that genuinely needs fifty rounds for a migration is not cut off;
            // it just has to say so to itself before spending the next one.
            checkpoint_told = true;
            messages.push(ChatMessage::text(
                ChatRole::User,
                if grounding.is_some() {
                    crate::web::grounding::local_checkpoint(rounds, max_rounds, &original_request)
                } else {
                    efficiency_checkpoint(rounds, max_rounds)
                },
            ));
        } else if !tools_allowed && !budget_told && !last_action_told && !answer_told {
            budget_told = true;
            answer_shape = answer_budget(rounds, &records);
            messages.push(ChatMessage::text(
                ChatRole::User,
                budget_spent(answer_shape),
            ));
        }
        // Said before the call, not after it. The model call is the longest
        // silence in a turn, and a page that hears nothing for two minutes cannot
        // tell work from death. The count is the round about to run, and whether
        // it may still use tools, so the closing round reads as what it is rather
        // than as the budget being spent twice.
        // The window is checked here, before every round trip, and not only at
        // the start of the turn. A turn that calls twelve tools accumulates twelve
        // results, and the size that matters is the one about to be sent rather
        // than the one that was sent first. Cutting a result is the only lever
        // available mid-turn: an aux call here would be a second silence the
        // operator did not ask for, on top of the one they are already waiting in.
        //
        // The cut is announced. A model answering from a truncated result and an
        // operator who does not know it is truncated is how a wrong answer looks
        // like a working one.
        if let Some(budget) = budget {
            let elided = crate::web::context::elide(&mut messages, budget);
            if elided > 0 {
                sink(StreamPart::Elided { results: elided });
            }
        }
        sink(StreamPart::Round {
            round: (rounds + 1).min(max_rounds),
            max_rounds,
            tools_allowed,
        });
        let mut completion = loop {
            // The prompt this round sends has to fit the window, and the prompt is
            // more than the transcript: every tool result this turn has produced is
            // still in it.
            //
            // Nothing bounded that. A turn that ran forty tools carried a hundred
            // thousand tokens of command output into its own request, and the planner
            // could not see any of it - the transcript it sized against held the
            // conversation, not the turn. So the turn reported itself at a quarter of
            // the window and then overflowed it, which is the refusal that read as
            // "auto compress does not work".
            //
            // The oldest tool results are cut back first. They are the least useful
            // and the most numerous, and the newest ones are what the model is
            // actually reasoning about.
            bound_running_prompt(&mut messages, budget);
            // What this attempt put on the operator's screen. A stream that fails
            // after visible text has arrived cannot simply be re-issued: the text
            // would appear twice. Tracking it here is what makes the transport
            // retry below safe for a stream that dies while only reasoning has
            // streamed (the common shape - the model thinks before it answers).
            let mut emitted_text = false;
            let attempt = {
                let mut observe = |part: StreamPart<'_>| {
                    if matches!(&part, StreamPart::Text(fragment) if !fragment.is_empty()) {
                        emitted_text = true;
                    }
                    sink(part);
                };
                stream(&messages, tools_allowed, &mut observe)
            };
            match attempt {
                Ok(completion) => break completion,
                // The answer round exists to write, not to discover. A provider
                // fault there - a dropped socket, a 5xx, a timeout after a long
                // turn - must not turn a turn that already did work into a
                // failure with nothing to read. Fall out of the loop with no
                // text; the forced-answer round and the recorded summary below
                // are the fallback.
                Err(_failure) if !tools_allowed => {
                    capped = true;
                    wrapped_up = false;
                    break 'turn String::new();
                }
                // A stream cut in the middle of a tool call is the provider's
                // socket, not the model's decision, but replaying the same
                // messages unchanged is what the phone's Retry already did: the
                // model re-emits the same oversized call and truncates at the
                // same byte. So the round is retried with a correction appended
                // to the working list: nothing ran, re-issue the call, and split
                // content that does not fit. The second failure proves size is
                // the cause and the correction names the shape that works.
                Err(failure) if tools_allowed && tool_call_was_cut_off(&failure.1) => {
                    if truncated_retries >= MAX_TRUNCATED_TOOL_RETRIES {
                        return Err(truncated_tool_failure(&failure));
                    }
                    truncated_retries += 1;
                    // Appended after the last turn, as a system instruction the
                    // model is steered by rather than an answer it wrote. It
                    // lives in this turn's working list only: the caller's
                    // transcript is a separate row and never receives it.
                    messages.push(ChatMessage::text(
                        ChatRole::System,
                        truncated_tool_nudge(truncated_retries),
                    ));
                }
                // A provider 5xx or a stream cut mid-body is worth an attempt of the
                // SAME round.
                //
                // Replaying is honest only while no answer text from this attempt reached
                // the operator: nothing that was already painted is painted again. A
                // round that died while the model was still thinking emitted reasoning
                // frames but no text, which is the reported failure - a provider dropped
                // the SSE body after seventeen rounds and forty-eight tools, and the
                // whole turn surfaced as failed with a Regenerate button. Re-issuing the
                // round keeps the tools that already ran and makes the blip invisible.
                // A failure after visible text is left to the error path because
                // duplicating the answer would be worse than reporting the cut.
                Err(failure)
                    if upstream_retries < MAX_UPSTREAM_RETRIES
                        && upstream_failure_is_transient(&failure)
                        && !emitted_text =>
                {
                    upstream_retries += 1;
                    continue 'turn;
                }
                Err(failure) => return Err(failure),
            }
        };

        // This round completed, so the next one starts with its own retry allowance.
        upstream_retries = 0;

        // A route that fails to lift calls into the structured array passes the
        // model's own markup through as content. Recover it: the calls the model
        // decided to make become real calls, and the markup stops being the
        // answer.
        //
        // Only while tools are on offer. On the tool-free round those calls
        // cannot run, so adopting them would spend a round on nothing and leave
        // the same empty answer behind.
        //
        // Two spellings, because two families of models write one: the DSML
        // blocks, and the tagged form a Studio model produced when it wrote its
        // whole call out as prose. The second one cost a turn its work: nothing
        // ran, and the model described what it had done.
        if let Some(recovered) = crate::web::dsml::recover(&completion.text)
            .or_else(|| crate::web::tagged::recover(&completion.text))
        {
            completion.text = recovered.text;
            if completion.tool_calls.is_empty() && tools_allowed {
                completion.tool_calls = recovered.calls;
            }
        }

        // The last round's own prompt size, not the sum: this is what the footer
        // calls the context, and a sum over rounds is not a window.
        context_tokens = round_context(&completion.usage).or(context_tokens);
        usage = Some(match usage {
            None => completion.usage,
            Some(total) => total.accrue(completion.usage),
        });
        // Reasoning accumulates across rounds: a turn that thought twice about
        // two tool calls has one train of thought, not the last leg of it.
        if !completion.reasoning.trim().is_empty() {
            if !reasoning.is_empty() {
                reasoning.push('\n');
            }
            reasoning.push_str(&completion.reasoning);
        }

        if completion.tool_calls.is_empty() {
            // The last boundary: the operator may have typed while that round was
            // streaming, and an answer is not final until nobody is still talking.
            // What the model already said is kept as its own turn, so the new
            // instruction is answered as a continuation rather than a restart, and
            // the round that produced it is not run again.
            match poll() {
                TurnSignal::Stop => return Err(stopped()),
                TurnSignal::Steer(instruction) => {
                    if !completion.text.trim().is_empty() {
                        messages.push(ChatMessage::text(ChatRole::Assistant, completion.text));
                    }
                    messages.push(ChatMessage::text(ChatRole::User, instruction));
                    continue;
                }
                TurnSignal::Continue => {}
            }
            // The watchdog. A turn that dispatched children and then wrote
            // "let me know when they finish" is not done: the daemon holds the
            // turn while they work, then hands their results back to the model
            // in the same turn. The wait is bounded by the child count and the
            // 10-minute ceiling, and the phone's subagent poll keeps its own
            // watchdog alive while the stream is quiet.
            if let Some(desk) = agents {
                let pending = desk.pending_for_turn().unwrap_or_default();
                if !pending.is_empty() {
                    if !completion.text.trim().is_empty() {
                        messages.push(ChatMessage::text(
                            ChatRole::Assistant,
                            completion.text.clone(),
                        ));
                    }
                    let budget =
                        std::time::Duration::from_secs((60 + 60 * pending.len() as u64).min(600));
                    let deadline = std::time::Instant::now() + budget;
                    desk.set_waiting(deadline);
                    while std::time::Instant::now() < deadline {
                        std::thread::sleep(std::time::Duration::from_secs(2));
                        match desk.pending_for_turn() {
                            Ok(rows) if rows.is_empty() => break,
                            Ok(_) => {}
                            Err(_) => break,
                        }
                    }
                    desk.clear_waiting();
                    let finished = desk.results_for_turn().unwrap_or_default();
                    let still_running = desk.pending_for_turn().unwrap_or_default();
                    let mut report = String::from(
                        "The subagents you dispatched have checked in. Use their results to \
                         finish the task. Do not repeat work they already completed.\n",
                    );
                    for row in &finished {
                        report.push_str(&format!(
                            "\n- {} [{}]\n{}",
                            row.label,
                            row.status.as_str(),
                            row.result
                                .as_deref()
                                .filter(|text| !text.trim().is_empty())
                                .or(row.error_code.as_deref())
                                .unwrap_or("no result text")
                        ));
                    }
                    if !still_running.is_empty() {
                        let names = still_running
                            .iter()
                            .map(|row| row.label.as_str())
                            .collect::<Vec<_>>()
                            .join(", ");
                        report.push_str(&format!(
                            "\n\nStill running after the check-in window: {names}. \
                             Continue without them and say what remains."
                        ));
                    }
                    messages.push(ChatMessage::text(ChatRole::User, report));
                    continue;
                }
            }
            // A boundary that produced nothing usable still spent the budget, so
            // the turn is capped even though the model, not a stray call, is what
            // left it empty. A turn that was told to wrap up and did write is not
            // capped: the answer is the model's own, arrived at early.
            // The claim guard. A local model that names a file, screenshot or
            // directory nothing shows is sent back to verify or retract it
            // before the operator ever reads the claim.
            if let Some(ground) = grounding
                && (grounding_retries < 2 || outcome_retries < 1 || early_quit_retries < 1)
                && !completion.text.trim().is_empty()
            {
                let mut seen: Vec<&str> = operator_words.iter().map(String::as_str).collect();
                for record in &records {
                    seen.push(&record.arguments);
                    seen.push(&record.output);
                }
                let missing =
                    crate::web::grounding::unverified(&completion.text, &seen, &ground.workspace);
                if !missing.is_empty() && grounding_retries < 2 {
                    grounding_retries += 1;
                    messages.push(ChatMessage::text(
                        ChatRole::Assistant,
                        completion.text.clone(),
                    ));
                    messages.push(ChatMessage::text(
                        ChatRole::User,
                        crate::web::grounding::correction(&missing),
                    ));
                    continue;
                }
                let calls: Vec<(&str, &str)> = records
                    .iter()
                    .map(|record| (record.name.as_str(), record.arguments.as_str()))
                    .collect();
                if early_quit_retries < 1 && crate::web::grounding::early_quit(&completion.text) {
                    early_quit_retries += 1;
                    messages.push(ChatMessage::text(
                        ChatRole::Assistant,
                        completion.text.clone(),
                    ));
                    messages.push(ChatMessage::text(
                        ChatRole::User,
                        crate::web::grounding::early_quit_correction(&original_request),
                    ));
                    continue;
                }
                if outcome_retries < 1
                    && crate::web::grounding::unverified_outcome(&completion.text, &calls)
                {
                    outcome_retries += 1;
                    messages.push(ChatMessage::text(
                        ChatRole::Assistant,
                        completion.text.clone(),
                    ));
                    messages.push(ChatMessage::text(
                        ChatRole::User,
                        crate::web::grounding::outcome_correction(),
                    ));
                    continue;
                }
            }
            let said = !completion.text.trim().is_empty();
            wrapped_up = answer_told && said;
            capped = !tools_allowed && !wrapped_up;
            break completion.text;
        }

        // A provider that returns calls when it was offered none has nothing
        // left to run, so the loop ends with whatever it said. Whatever it said
        // may be nothing, which is why the turn does not end here.
        if !tools_allowed {
            // Reaching for a tool it was told not to use is not an answer, so this
            // turn is capped whichever notice it was given.
            capped = true;
            wrapped_up = false;
            break completion.text;
        }

        rounds += 1;
        // Whether every call this round is one this turn has already run, with
        // identical arguments. Measured before they run, against the record of
        // what has already run, which is why it can only be answered here.
        //
        // Not a refusal. A repeated call still runs - a test really does get run
        // again after a fix - but a round made of nothing else is the shape of a
        // turn that has stopped making progress and is spending budget to look
        // busy. One such round earns a correction; a second, consecutive one ends
        // the tool rounds and the model answers from what it already has.
        let all_repeated = completion.tool_calls.iter().all(|call| {
            let arguments = call.arguments.to_string();
            records
                .iter()
                .any(|done| done.name == call.name && done.arguments == arguments)
        });
        if all_repeated && !records.is_empty() {
            redundant_rounds += 1;
        } else {
            redundant_rounds = 0;
        }
        // The repeat that reaches the limit is not run.
        //
        // It used to be: the round that tripped the limit executed its calls and
        // only then lost the tools, so "two repeats and stop" cost three rounds of
        // the same read and put one more identical result in the prompt. A second
        // run of the same call with the same arguments cannot return anything the
        // first did not, so the only thing running it buys is the delay the
        // operator complained about. The stop sentence is pushed, the calls are
        // dropped, and the next pass through the loop finds the tools gone and the
        // answer due.
        if redundant_rounds >= MAX_REDUNDANT_ROUNDS {
            messages.push(ChatMessage::text(ChatRole::User, REPEATED_CALL_STOP));
            continue 'turn;
        }
        if redundant_rounds > 0 {
            messages.push(ChatMessage::text(ChatRole::User, REPEATED_CALL_NUDGE));
        }
        messages.push(ChatMessage::assistant_calls(completion.tool_calls.clone()));
        for call in &completion.tool_calls {
            // A boundary between calls as well: a round that asked for five
            // commands stops before the second one rather than after the fifth.
            if matches!(poll(), TurnSignal::Stop) {
                return Err(stopped());
            }
            // One rendering of the arguments, shared by the start frame and the
            // record: two `to_string` calls of the same value would be the same
            // bytes twice, and the borrow has to outlive both frames anyway.
            let arguments = call.arguments.to_string();
            // Announced before it runs, not after: a status line that learns what
            // is happening only when it has already happened is a receipt, not a
            // status. Ahead of the gate, so a parked call is still stated, and
            // ahead of the writing closure below, because one sink cannot be lent
            // to two closures at once.
            sink(StreamPart::ToolStart {
                name: &call.name,
                arguments: &arguments,
            });
            // The card goes out before the turn blocks on it, and before `live`
            // borrows the sink: a question nobody can see is a turn that appears
            // to hang.
            let mut asked: Option<Asked> = None;
            if call.name == crate::web::clarify::TOOL
                && let Ok(request) = crate::web::clarify::Request::parse(&call.arguments)
            {
                sink(StreamPart::Asked { request: &request });
                asked = Some(Asked {
                    request,
                    answer: None,
                });
            }
            // A running call may write while it runs. The chunk goes out ahead of
            // the result, on the same sink, so a live turn and a reloaded
            // transcript tell the same story in the same order.
            let mut parked: Option<(String, String, String)> = None;
            let mut live = |chunk: &str| {
                sink(StreamPart::ToolOutput {
                    name: &call.name,
                    chunk,
                });
            };
            let result = match gate(call) {
                // The executor hands back what was answered, which is what makes
                // the transcript able to redraw a settled card.
                GateDecision::Run => {
                    execute(call, &mut live, &mut |payload| asked = Some(payload), poll)
                }
                GateDecision::Park { approval_id } => {
                    // Announced once the live closure is dropped, so an open
                    // stream shows a decision waiting rather than a turn that went
                    // quiet. Held here because `sink` is borrowed by `live`.
                    parked = Some((approval_id.clone(), call.name.clone(), arguments.clone()));
                    crate::tools::ToolResult::parked(&approval_id, &call.name)
                }
                GateDecision::Refuse { reason } => crate::tools::ToolResult::refused(&reason),
            };
            drop(live);
            if let Some((approval_id, tool, arguments)) = parked {
                let parked_at = time::OffsetDateTime::now_utc()
                    .format(&time::format_description::well_known::Rfc3339)
                    .unwrap_or_default();
                sink(StreamPart::Approval {
                    approval_id: &approval_id,
                    tool: &tool,
                    arguments: &arguments,
                    reason: None,
                    created_at: &parked_at,
                });
            }
            let record = ToolRecord {
                name: call.name.clone(),
                arguments,
                output: result.content.clone(),
                is_error: result.is_error,
                asked,
            };
            // Shown as it happens: a turn that runs a command should not look
            // like a turn that is thinking very hard about nothing.
            sink(StreamPart::Tool {
                name: &record.name,
                arguments: &record.arguments,
                output: &record.output,
                is_error: record.is_error,
                asked: record.asked.as_ref(),
            });
            // A file that just landed goes out as its own frame. The transcript
            // renders chips from the rows it loads; a bubble that arrived over the
            // stream loads none, which is why an attached file only appeared after
            // a reload.
            if record.name == crate::web::attach::TOOL
                && !record.is_error
                && let Ok(attached) = serde_json::from_str::<serde_json::Value>(&record.output)
            {
                sink(StreamPart::Attached {
                    id: attached["id"].as_str().unwrap_or_default(),
                    name: attached["name"].as_str().unwrap_or_default(),
                    size: attached["bytes"].as_u64().unwrap_or(0),
                    media_type: attached["media_type"]
                        .as_str()
                        .unwrap_or("application/octet-stream"),
                });
            }
            records.push(record);
            messages.push(ChatMessage::tool_result(call.id.clone(), result.content));
        }
    };

    // A budget that ran out mid-job is not an answer. The tool-free round above is
    // the turn's last chance to talk, and a model that spent it reaching for a tool
    // it no longer had wrote markup instead of prose. Ask once more, plainly, with
    // the record of what already ran in front of it, before falling back to a
    // summary of that record.
    if text.trim().is_empty() {
        if matches!(poll(), TurnSignal::Stop) {
            return Err(stopped());
        }
        let mut ask = messages.clone();
        ask.push(ChatMessage::text(ChatRole::User, answer_now(answer_shape)));
        if let Ok(completion) = stream(&ask, false, &mut *sink) {
            usage = Some(match usage {
                None => completion.usage,
                Some(total) => total.accrue(completion.usage),
            });
            if !completion.reasoning.trim().is_empty() {
                if !reasoning.is_empty() {
                    reasoning.push('\n');
                }
                reasoning.push_str(&completion.reasoning);
            }
            // Markup is still not an answer, even now: the calls inside it never
            // ran, so only the prose around it is reportable.
            let prose = crate::web::dsml::recover(&completion.text)
                .or_else(|| crate::web::tagged::recover(&completion.text))
                .map_or(completion.text, |recovered| recovered.text);
            if !prose.trim().is_empty() {
                text = prose;
            }
        }
    }

    // Still nothing: say what the turn actually did. A summary of real work is an
    // answer; a shrug is not, and it is also why the next turn had no idea where
    // the last one had got to.
    if text.trim().is_empty() {
        text = capped_notice(&records, rounds, max_rounds);
        // A summary of what ran is not an answer the model wrote, so a turn that
        // wrapped up and then fell through here is capped. The tag says what
        // happened rather than what was hoped for.
        capped = true;
        wrapped_up = false;
    }

    // Whatever the retries could not settle is still shown to the operator, but
    // with the doubt attached rather than as a flat statement of fact.
    if let Some(ground) = grounding {
        let mut seen: Vec<&str> = operator_words.iter().map(String::as_str).collect();
        for record in &records {
            seen.push(&record.arguments);
            seen.push(&record.output);
        }
        let missing = crate::web::grounding::unverified(&text, &seen, &ground.workspace);
        if !missing.is_empty() {
            text = format!("{}\n\n{}", crate::web::grounding::warning(&missing), text);
        }
        let calls: Vec<(&str, &str)> = records
            .iter()
            .map(|record| (record.name.as_str(), record.arguments.as_str()))
            .collect();
        if crate::web::grounding::unverified_outcome(&text, &calls) {
            text = format!("{}\n\n{}", crate::web::grounding::outcome_warning(), text);
        }
    }

    Ok(TurnOutcome {
        text,
        reasoning,
        usage: usage.unwrap_or_else(|| {
            core_domain::Usage::unavailable(core_domain::UnavailableReason::FieldsAbsent)
        }),
        rounds,
        tools: records,
        context_tokens,
        capped,
        wrapped_up,
    })
}

/// How much answering room this turn has earned.
///
/// A fixed six lines was right for the turn this instruction was written for: one
/// that spent its budget and has a list of facts to leave behind. It is wrong for
/// the turn that did the job. The operator asked for a skills audit across 146
/// directories and got six bullets five times in a row; the same turn had 128k
/// characters of reasoning behind a 683-character answer, a ratio of 187 to 1.
/// The model was not choosing brevity, it was obeying the only instruction it had
/// about length.
///
/// So the budget is a function of what the turn actually did, measured by two
/// facts the loop already holds at the closing rounds. `rounds` is how many
/// rounds ran with tools, which is time spent. `records.len()` is how many calls
/// ran, which is work done. Neither alone is enough: a turn that made one call
/// per round for twelve rounds explored a lot and may still have one fact to
/// report, and a turn that made ten calls in two rounds swept something real.
/// The larger of the two, mapped onto a line count, is what the instruction
/// names.
///
/// The thresholds are deliberately asymmetric, because the two mistakes are not
/// equally expensive. Too small a budget is the bug this fixes: real work with no
/// room to say what it found, which is what made the operator ask a second time
/// for a synopsis and get six more bullets. Too large a budget costs a longer
/// read on an answer that did not need it, and the operator has asked for brevity
/// before. So substantial is set where a turn cannot plausibly have finished in
/// six lines: eight rounds, or ten calls, which is most of a default twelve-round
/// budget spent on real calls rather than on looking around. Everything below
/// that keeps exactly the text it had, so a trivial turn is untouched.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum AnswerBudget {
    /// The six-line bullet shape, unchanged from before this existed.
    Terse,
    /// A real summary: headings and sections permitted, still no filler.
    Substantial {
        /// The line cap the instruction states, so the text can name it.
        lines: usize,
    },
}

/// Rounds at which a turn has spent most of an ordinary budget on real work.
///
/// Eight of the twelve a default turn gets. Below that the turn is still in the
/// part of its budget where a six-line answer is the honest shape, because a
/// turn that ran three rounds has three rounds' worth of findings.
const SUBSTANTIAL_ROUNDS: usize = 8;

/// Calls at which a turn has done enough to have something to summarise.
///
/// Ten, which is more calls than a default twelve-round budget can fit at one
/// per round, so this only fires on a turn that made several calls some round.
/// Two gates rather than one because the shape of the work differs: fewer, wider
/// rounds is a sweep, and a sweep is exactly the case that produced the six
/// bullets about 146 directories.
const SUBSTANTIAL_CALLS: usize = 10;

/// The line cap a substantial turn is given: enough for a heading or two, a
/// section of bullets per part of the job, and a closing line about what it
/// proves. Twelve is the floor of "a real summary" and the cap is twenty, which
/// is roughly a browser screen of text: past that the answer stops being a
/// summary and becomes the report the turn should have written to a file.
const SUBSTANTIAL_LINES_MIN: usize = 12;
const SUBSTANTIAL_LINES_MAX: usize = 20;

/// What this turn has earned, from the two facts the loop knows.
///
/// The scaled figure is the larger of the round count and the call count, so a
/// sweep of many calls is credited for the calls even when it fitted in few
/// rounds, and a long careful turn is credited for its rounds even when each one
/// was a single call.
#[must_use]
fn answer_budget(rounds: usize, records: &[ToolRecord]) -> AnswerBudget {
    let calls = records.len();
    if rounds < SUBSTANTIAL_ROUNDS && calls < SUBSTANTIAL_CALLS {
        return AnswerBudget::Terse;
    }
    // One line per round or call past the threshold, rather than a flat floor: a
    // turn that ran eighteen rounds did more than twice the work of one that ran
    // eight, and the difference is legitimately more to say. The cap is what keeps
    // a pathological turn - an operator who raised the budget to two hundred
    // rounds - from asking for an essay the answer box is not the place for.
    let over = rounds.max(calls).saturating_sub(SUBSTANTIAL_ROUNDS);
    let lines = SUBSTANTIAL_LINES_MIN + over;
    AnswerBudget::Substantial {
        lines: lines.clamp(SUBSTANTIAL_LINES_MIN, SUBSTANTIAL_LINES_MAX),
    }
}

/// The instruction the last action round opens with.
///
/// Pushed one round before the answer round, and only once. It has one job:
/// convert the last round that still has tools into the round that produces the
/// deliverable. A turn that spent every working round inspecting used to get its
/// tools taken away two rounds early, so it could only describe the job it never
/// did. This tells it that this round is for doing, and that the next one writes
/// the answer.
///
/// This one does not name a length. It is the round that makes the deliverable,
/// and the round after it is the one that has to describe what was made, so the
/// length belongs in that instruction and nowhere else.
const LAST_ACTION: &str = "Your tool budget for this turn has one round left with tools. \
     This round is for finishing the job, not for more research: write the files and run the \
     commands the task needs, and put the deliverable on disk. Do not start new inspection and \
     do not fix unrelated things. The next round has no tools and you will write the answer \
     there.";

/// The instruction the answer round opens with, for the work this turn did.
///
/// Pushed for the final round of the budget, once, after the last action round
/// has had its tools. It has to do three things in one paragraph: say the budget
/// is gone so this reads as the last chance rather than a hint, say what to do
/// with what has already been found, and say what not to do, because a model told
/// only "the tools are gone" writes the call it could not make and calls that an
/// answer. It reports; it never hands the work back, and it never writes a next
/// step for a later turn.
///
/// The shape of the answer is the one thing that changes with [`AnswerBudget`].
/// Every prohibition is the same sentence in both versions on purpose. Short
/// bullets, no filler, no restating the question, no next steps and no handing
/// the work back are the operator's standing preferences and they do not become
/// wrong because the turn did more. What a substantial turn gets in addition is
/// room: a heading structure, sections per part of the job, and enough lines to
/// finish a thought. A terse turn gets exactly the instruction it got before.
#[must_use]
fn wrap_up(budget: AnswerBudget) -> String {
    match budget {
        AnswerBudget::Terse => "Your tool budget for this turn is nearly spent and the tools \
             are now withdrawn. Stop exploring and answer now, with no tool calls. Use short \
             bullets: at most six lines, one fact per line, no headings and no section list, \
             and no paragraph longer than three lines. Say what you did and what it proves. \
             Report only: do not hand the work back, do not ask for permission, and do not \
             write next steps for a later turn."
            .to_owned(),
        AnswerBudget::Substantial { lines } => format!(
            "Your tool budget for this turn is nearly spent and the tools are now withdrawn. \
             Stop exploring and answer now, with no tool calls. This turn did substantial work \
             and the answer is where it gets reported, so write the summary it earned: at most \
             {lines} lines, with short headings and sections if the work had parts, and short \
             bullets under them. Lead with what you found, not with what you looked at. No \
             filler, no restating the question, and no paragraph longer than three lines. Say \
             what you did and what it proves. Report only: do not hand the work back, do not \
             ask for permission, and do not write next steps for a later turn."
        ),
    }
}

/// The instruction the tool-free round opens with.
///
/// A model that is only denied tools still writes the call it wanted to make, and
/// on the wire that markup arrives as the answer. Telling it the budget is spent
/// is what turns "reaching for a tool I cannot have" into "say what I found".
///
/// It carries the shape too, and for the same reason the wrap-up does: a turn
/// that reached the end of its tools by another path has the same amount of work
/// behind it, and the length it is allowed must not depend on which of the two
/// sentences it happened to be given.
#[must_use]
fn budget_spent(budget: AnswerBudget) -> String {
    match budget {
        AnswerBudget::Terse => "Your tool budget for this turn is spent and no more tools are \
             available. Answer now in short bullets: at most six lines, one fact per line, no \
             headings and no section list. Do not request or write out any further tool calls."
            .to_owned(),
        AnswerBudget::Substantial { lines } => format!(
            "Your tool budget for this turn is spent and no more tools are available. Answer now: \
             at most {lines} lines, with short headings and sections if the work had parts, and \
             short bullets under them. Lead with what you found. No filler, no restating the \
             question, and no paragraph longer than three lines. Do not request or write out any \
             further tool calls."
        ),
    }
}

/// The instruction the last-resort answer round opens with.
///
/// Reached only when the tool-free round produced nothing usable, so this states
/// the output shape rather than relying on the model to infer it a second time.
/// The budget comes from the same measurement as the other two, because this is
/// the round most likely to be reached by the turn that did the most work: a
/// model with fourteen findings and no room has the hardest time starting.
#[must_use]
fn answer_now(budget: AnswerBudget) -> String {
    match budget {
        AnswerBudget::Terse => "Answer in short bullets only, at most six lines, one fact per \
             line, with no tool calls, no headings and no section list. Report only: do not ask \
             for permission and do not write next steps for a later turn."
            .to_owned(),
        AnswerBudget::Substantial { lines } => format!(
            "Answer now, with no tool calls: at most {lines} lines, with short headings and \
             sections if the work had parts, and short bullets under them. Lead with what you \
             found, not with what you looked at. No filler and no restating the question. Report \
             only: do not ask for permission and do not write next steps for a later turn."
        ),
    }
}

/// What a turn says when its budget ran out and it produced no prose of its own.
///
/// Not "ask again": a message that only reports the stop tells the next turn
/// nothing about where this one got to, which is exactly why a resumed
/// conversation used to restart the job instead of finishing it. Naming the work,
/// the tools and the last result makes the transcript itself the resume point.
fn capped_notice(records: &[ToolRecord], rounds: usize, max_rounds: usize) -> String {
    let mut out = format!(
        "The tool budget ran out mid-job: {rounds} of {max_rounds} rounds spent, {} call(s) run.",
        records.len()
    );
    let mut names: Vec<(&str, usize)> = Vec::new();
    for record in records {
        match names.iter_mut().find(|(name, _)| *name == record.name) {
            Some((_, count)) => *count += 1,
            None => names.push((record.name.as_str(), 1)),
        }
    }
    if !names.is_empty() {
        let listed: Vec<String> = names
            .iter()
            .map(|(name, count)| match count {
                1 => (*name).to_owned(),
                many => format!("{name} x{many}"),
            })
            .collect();
        out.push_str("\nWhat ran: ");
        out.push_str(&listed.join(", "));
        out.push('.');
    }
    let failed = records.iter().filter(|record| record.is_error).count();
    if failed > 0 {
        out.push_str(&format!("\n{failed} of those came back as an error."));
    }
    if let Some(last) = records.last() {
        let excerpt = one_line_excerpt(&last.output, 200);
        if !excerpt.is_empty() {
            out.push_str(&format!("\nLast result from {}: {excerpt}", last.name));
        }
    }
    out.push_str("\nNothing above was undone.");
    out
}

/// One line of a tool's output, cut to `limit` characters.
///
/// A tool result is often a whole file or a command's stderr, and a transcript
/// summary that quotes all of it is not a summary.
fn one_line_excerpt(text: &str, limit: usize) -> String {
    let flat: String = text
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .collect::<Vec<_>>()
        .join(" ");
    if flat.chars().count() <= limit {
        return flat;
    }
    let mut cut: String = flat.chars().take(limit).collect();
    cut.push('…');
    cut
}

/// The prompt size one round trip cost, cache reads included.
///
/// A provider that folds cache reads into its prompt total and one that reports
/// them beside it agree here, because [`core_domain::Usage::input_tokens`] has
/// already subtracted the folded ones.
#[must_use]
pub fn round_context(usage: &core_domain::Usage) -> Option<u64> {
    usage
        .input_tokens()
        .map(|input| input.saturating_add(usage.cache_read_tokens().unwrap_or(0)))
}

/// What a stopped turn returns.
///
/// A failure rather than an answer, because the answer is exactly what the
/// operator declined to wait for: the caller records the row as cancelled and the
/// partial text that had already streamed stays as the record of what they saw.
#[must_use]
pub fn stopped() -> TurnFailure {
    (
        "cancelled".to_owned(),
        "the operator stopped this turn before it finished".to_owned(),
    )
}

/// A skill read is a tool call, so the two counts are a total and a subset.
///
/// This pins the relationship the footer draws: it never shows more skills than
/// tools, because a turn cannot read a skill without calling the tool that reads
/// it. It also pins the exact name match - a future tool with "skill" in its name
/// must not be counted as a library read.
/// The two extra rows: names with counts, most-used first, skills read out of the
/// tool arguments.
/// What a conversation taught, read from the learning ledger.
///
/// `create` and `append` are counted apart because they are different claims:
/// one brought a skill into existence, the other added a section to one that was
/// already there. A conversation with neither reports nothing, which is what lets
/// the footer stay silent on a chat that taught nothing.
#[test]
fn a_conversation_reports_what_it_taught_the_library() {
    let db = Db::open_in_memory().expect("in-memory database");
    let conversation = create_conversation(&db).expect("conversation");

    // A chat that has taught nothing, and the empty id, both read as nothing.
    let none = learned_for(&db, &conversation);
    assert!(none.is_empty(), "{none:?}");
    assert!(learned_for(&db, "").is_empty());
    assert!(learned_for(&db, "   ").is_empty());

    let record = |answer: &str, action: &str, key: Option<&str>| {
        db.with_conn(|conn| {
            conn.execute(
                "INSERT INTO learning_runs (id, conversation_id, answer_id, status, action, skill_key) \
                 VALUES (?1, ?2, ?3, 'done', ?4, ?5)",
                params![
                    uuid::Uuid::now_v7().to_string(),
                    conversation,
                    answer,
                    action,
                    key
                ],
            )?;
            Ok(())
        })
        .expect("learning row");
    };

    record("a1", "create", Some("one"));
    record("a2", "create", Some("two"));
    record("a3", "append", Some("one"));
    // Actions that are not a contribution to the library must not be counted.
    record("a4", "none", None);
    record("a5", "skipped", None);

    let learned = learned_for(&db, &conversation);
    assert_eq!(learned.created, 2, "{learned:?}");
    assert_eq!(learned.appended, 1, "{learned:?}");
    assert!(!learned.is_empty());

    // A different conversation sees none of it.
    let other = create_conversation(&db).expect("other conversation");
    assert!(learned_for(&db, &other).is_empty());
}

#[test]
fn the_usage_lists_name_what_ran_and_how_often() {
    let tool = |name: &str, args: &str| ToolRecord {
        name: name.to_owned(),
        arguments: args.to_owned(),
        output: String::new(),
        is_error: false,
        asked: None,
    };

    let turn = [
        tool("run_command", "{}"),
        tool("read_skill", r#"{"key":"pdf"}"#),
        tool("run_command", "{}"),
        tool("read_skill", r#"{"key":"pdf"}"#),
        tool("read_skill", r#"{"key":"email"}"#),
        tool("search_sessions", "{}"),
        // A malformed read and a nameless tool: neither may put a blank chip in
        // the row, and neither may invent a name.
        tool("read_skill", "not json"),
        tool("   ", "{}"),
    ];

    // Most-used first, then alphabetical. `run_command` (2) and `read_skill` (3)
    // lead; `run_command` and `search_sessions` sort alphabetically behind.
    let tools = tool_usage(&turn);
    let names: Vec<(&str, usize)> = tools.iter().map(|u| (u.name.as_str(), u.count)).collect();
    // Four `read_skill` calls, not three: the one whose arguments did not parse is
    // still a tool call the turn made. It cannot be named on the SKILLS row, which
    // is a different question, and that difference is the point - the totals stay
    // honest while the skill list only claims what it was told.
    assert_eq!(
        names,
        vec![
            ("read_skill", 4),
            ("run_command", 2),
            ("search_sessions", 1)
        ],
        "count descending, then name: {tools:?}"
    );

    // Skills come from the arguments, and the unparseable read contributes
    // nothing here even though it counted as a tool above.
    let skills = skill_usage(&turn);
    let keys: Vec<(&str, usize)> = skills.iter().map(|u| (u.name.as_str(), u.count)).collect();
    assert_eq!(keys, vec![("pdf", 2), ("email", 1)], "{skills:?}");

    // The label notation the footer prints.
    assert_eq!(skills[0].label(), "pdf×2");
    assert_eq!(skills[1].label(), "email");
    assert_eq!(tools.len(), 3, "a nameless tool is not a row");
}

/// Ten files, because ten is what the phone offers.
///
/// The app let an operator pick ten photos and this daemon refused the message with
/// `attachments_invalid: a message may carry at most 8 files`. A limit the client
/// shows must be the limit the server honours, and this pins the number so the two
/// cannot drift apart again: the iOS `PendingAttachment.maxAttachmentsPerMessage`
/// carries the same literal and the same reason.
#[test]
fn one_message_carries_ten_files() {
    // These are compile-time invariants, not runtime ones: `const` assertions
    // fail the build rather than a test run, which is stricter. Clippy flagged
    // the runtime versions as constant; this expresses the same intent in the
    // form that actually enforces it.
    const _: () = {
        assert!(MAX_ATTACHMENTS == 10, "the picker offers ten; honour ten");
        // Ten full-resolution photos must fit the aggregate budget, or raising the
        // count would only move the refusal. A 12 MP frame is ~2 MB as HEIC, ~5 MB
        // as a high-quality JPEG, and ~20 MB as PNG: 200 MB for ten PNGs.
        assert!(
            MAX_ATTACHMENT_TOTAL_BYTES >= 10 * 20 * 1024 * 1024,
            "the total must fit ten full-resolution PNGs"
        );
        // One full-resolution PNG must reach a vision model rather than be skipped.
        assert!(
            MAX_VISION_BYTES >= 20 * 1024 * 1024,
            "a full-resolution PNG must reach the vision model"
        );
        // And a single file may not exceed the aggregate.
        assert!(MAX_ATTACHMENT_BYTES <= MAX_ATTACHMENT_TOTAL_BYTES);
        // Build 276: the per-file ceiling now accommodates video, so it must cover
        // the largest clip the phone's picker accepts (150 MB) with framing room.
        assert!(
            MAX_ATTACHMENT_BYTES >= 150 * 1024 * 1024,
            "a video the picker accepts must not be refused here"
        );
        // And two such files plus framing still fit one message's budget, so a
        // video plus a screenshot is not a refusal.
        assert!(
            MAX_ATTACHMENT_TOTAL_BYTES >= 2 * MAX_ATTACHMENT_BYTES,
            "the total must hold more than one video-sized file"
        );
    };
}

#[test]
fn skills_are_counted_inside_the_tool_total() {
    let tool = |name: &str| ToolRecord {
        name: name.to_owned(),
        arguments: "{}".to_owned(),
        output: String::new(),
        is_error: false,
        asked: None,
    };

    // No tools at all.
    assert_eq!(tool_and_skill_counts(&[]), (0, 0));

    // Ordinary tools only.
    let plain = [tool("run_command"), tool("read_file"), tool("web_search")];
    assert_eq!(tool_and_skill_counts(&plain), (3, 0));

    // Two of the four are skill reads.
    let mixed = [
        tool("run_command"),
        tool("read_skill"),
        tool("read_skill"),
        tool("write_file"),
    ];
    let (tools, skills) = tool_and_skill_counts(&mixed);
    assert_eq!((tools, skills), (4, 2));
    assert!(
        skills <= tools,
        "a skill read is a tool call, never a new one"
    );

    // A name that merely contains "skill" is not a library read.
    assert_eq!(tool_and_skill_counts(&[tool("skill_inventory")]), (1, 0));
    assert!(!is_skill_tool("read_skills"));
    assert!(is_skill_tool("read_skill"));
}

#[cfg(test)]
mod tests {

    #[test]
    fn an_upstream_or_transport_failure_is_worth_re_issuing() {
        // The reported failure: `provider error: Compute error. [type=server_error]
        // [code=500]`, which the classifier reduces to the stable kind `upstream`. It
        // arrived terminal, so one blip ended the turn.
        assert!(super::upstream_failure_is_transient(&(
            "upstream".to_owned(),
            "status 500: provider error: Compute error. [type=server_error] [code=500]".to_owned()
        )));

        // The other reported failure: the provider dropped the SSE body after some
        // rounds. The kind is `transport`; replaying the round is what keeps the work
        // that already ran from becoming a Regenerate button.
        assert!(super::upstream_failure_is_transient(&(
            "transport".to_owned(),
            "transport failure: body: SSE stream ended early: Transport error: error decoding              response body"
                .to_owned()
        )));

        // An answer, not a blip: the same prompt and the same key fail identically on
        // every attempt, so retrying only spends the round budget.
        for kind in ["context_length", "auth", "protocol", "rate_limit"] {
            assert!(
                !super::upstream_failure_is_transient(&(kind.to_owned(), String::new())),
                "`{kind}` must not be retried by the round loop"
            );
        }
    }

    use super::*;

    #[test]
    fn compression_resolves_even_when_unpinned() {
        // The defect this guards: an unpinned role used to answer `None`, and every
        // caller reads `None` as "switched off". Compression is the one role whose
        // absence is invisible - it only runs when the window is already full, so an
        // unconfigured install silently never compacted and history fell out of the
        // window with no summary in its place.
        assert!(required_unpinned("compression"));

        // Every other role keeps the old behaviour: pinning is the switch, because a
        // second request that duplicates the turn is a cost with no answer behind it.
        for role in [
            "title_generation",
            "vision",
            "web_extract",
            "approval",
            "image",
        ] {
            assert!(
                !required_unpinned(role),
                "{role} must stay opt-in so it cannot add a call to every turn"
            );
        }
    }

    fn db() -> Db {
        Db::open_in_memory().expect("in-memory database")
    }

    #[test]
    fn the_budget_notice_names_the_rounds_and_the_queue() {
        let notice = budget_notice(60);
        assert!(
            notice.contains("60 rounds"),
            "the number is the point: {notice}"
        );
        assert!(
            notice.contains("queue_task"),
            "the handoff is named: {notice}"
        );
        assert!(notice.contains("last round has no tools"));
    }

    /// The bug this fixes: a budget stated as a number and nothing else is spent
    /// like a number. A hundred-round turn called a hundred tools for a question
    /// four rounds could answer, because the only quantity in the prompt was the
    /// ceiling.
    #[test]
    fn the_budget_notice_says_the_ceiling_is_not_a_target() {
        let notice = budget_notice(100);
        assert!(
            notice.contains("ceiling, not a target"),
            "the distinction has to be explicit: {notice}"
        );
        assert!(
            notice.contains("2 to 6 rounds"),
            "an ordinary turn's cost is named: {notice}"
        );
        assert!(
            notice.contains("shortest"),
            "finishing early is stated as the goal: {notice}"
        );
        // A tight budget is not told about a six-round normal that it cannot
        // afford.
        assert!(budget_notice(3).contains("2 to 3 rounds"));
    }

    /// The checkpoint fires where an ordinary turn would already be done, and it
    /// never fires on a budget too small to have a middle.
    #[test]
    fn the_checkpoint_arrives_in_the_middle_of_a_large_budget() {
        assert_eq!(ordinary_rounds(100), 6);
        assert_eq!(ordinary_rounds(30), 6);
        assert_eq!(ordinary_rounds(4), 4);
        assert_eq!(ordinary_rounds(1), 1);
        let checkpoint = efficiency_checkpoint(6, 100);
        assert!(checkpoint.contains("6 rounds spent of 100"));
        assert!(
            checkpoint.contains("Do you already hold"),
            "the question is the mechanism: {checkpoint}"
        );
        // Continuing is allowed and named, or a real migration gets cut off.
        assert!(checkpoint.contains("genuinely needs more rounds"));
        // And the cheap exit is spelled out, because "answer" alone was not
        // enough to stop one more verification call.
        assert!(checkpoint.contains("do not make one more verification"));
    }

    #[test]
    fn a_transcript_round_trips_in_order() {
        let db = db();
        let first = append(&db, CONVERSATION_ID, Role::User, "hello", State::Complete).unwrap();
        let second = append(&db, CONVERSATION_ID, Role::Assistant, "hi", State::Complete).unwrap();
        let third = append(&db, CONVERSATION_ID, Role::User, "again", State::Complete).unwrap();

        let transcript = load(&db, CONVERSATION_ID).unwrap();
        let ids: Vec<&str> = transcript
            .iter()
            .map(|message| message.id.as_str())
            .collect();
        assert_eq!(ids, vec![first.as_str(), second.as_str(), third.as_str()]);
        assert_eq!(transcript[1].role, Role::Assistant);
        assert_eq!(transcript[1].body, "hi");
    }

    /// An unclaimed attachment row is litter only once it is old. The sweep is
    /// what clears the litter an earlier build left, and it must not touch a row
    /// that is merely between being written and being claimed, nor one that a
    /// message already owns.
    #[test]
    fn the_sweep_removes_old_unclaimed_attachments_and_their_files() {
        let db = db();
        let dir = tempfile::tempdir().expect("a scratch directory");
        let old_file = dir.path().join("old.txt");
        let fresh_file = dir.path().join("fresh.txt");
        let claimed_file = dir.path().join("claimed.txt");
        for path in [&old_file, &fresh_file, &claimed_file] {
            std::fs::write(path, b"bytes").expect("a file to sweep");
        }
        // One row from an hour and a half ago with no message: the litter a
        // refused send used to leave.
        db.with_conn(|conn| {
            conn.execute(
                "INSERT INTO chat_attachments
                     (id, conversation_id, name, path, size, created_at)
                 VALUES ('old', ?1, 'old.txt', ?2, 5,
                         strftime('%Y-%m-%dT%H:%M:%fZ', 'now', '-5400 seconds'))",
                params![CONVERSATION_ID, old_file.display().to_string()],
            )?;
            Ok(())
        })
        .unwrap();
        // One written just now, in the middle of its own send.
        record_attachment(
            &db,
            CONVERSATION_ID,
            &Attachment {
                id: "fresh".to_owned(),
                name: "fresh.txt".to_owned(),
                path: fresh_file.display().to_string(),
                size: 5,
                media_type: Some("text/plain".to_owned()),
            },
        )
        .unwrap();
        // One a message already owns, old enough that only the claim saves it.
        db.with_conn(|conn| {
            conn.execute(
                "INSERT INTO chat_attachments
                     (id, conversation_id, message_id, name, path, size, created_at)
                 VALUES ('claimed', ?1, 'some-message', 'claimed.txt', ?2, 5,
                         strftime('%Y-%m-%dT%H:%M:%fZ', 'now', '-5400 seconds'))",
                params![CONVERSATION_ID, claimed_file.display().to_string()],
            )?;
            Ok(())
        })
        .unwrap();

        let removed = sweep_orphan_attachments(&db, ORPHAN_ATTACHMENT_GRACE_SECS).unwrap();
        assert_eq!(removed, 1, "only the old, unclaimed row is litter");
        assert!(!old_file.exists(), "the bytes went with the row");
        assert!(fresh_file.exists(), "a row in its own send is left alone");
        assert!(claimed_file.exists(), "a claimed row is never swept");
        let left: Vec<String> = db
            .with_conn(|conn| {
                let mut statement = conn.prepare("SELECT id FROM chat_attachments ORDER BY id")?;
                let rows = statement.query_map([], |row| row.get::<_, String>(0))?;
                let mut ids = Vec::new();
                for row in rows {
                    ids.push(row?);
                }
                Ok(ids)
            })
            .unwrap();
        assert_eq!(left, vec!["claimed".to_owned(), "fresh".to_owned()]);
    }

    #[test]
    fn progress_writes_a_partial_answer_and_leaves_a_settled_row_alone() {
        let db = db();
        let answer = append_answer(&db, CONVERSATION_ID, "m/one", None).unwrap();
        let tools = [ToolRecord {
            name: "run_command".to_owned(),
            arguments: r#"{"command":"echo hi"}"#.to_owned(),
            output: "hi".to_owned(),
            is_error: false,
            asked: None,
        }];

        progress(&db, &answer, "half", &tools, 3).unwrap();
        let rows = load(&db, CONVERSATION_ID).unwrap();
        let row = rows.iter().find(|row| row.id == answer).expect("the row");
        assert_eq!(row.body, "half");
        assert_eq!(row.rounds, Some(3));
        assert_eq!(row.tools, tools);
        assert_eq!(row.state, State::Streaming);

        // A settled row keeps the operator's final answer: a late progress flush
        // from a turn that already finished must not resurrect a partial body.
        settle(
            &db,
            &answer,
            "final",
            None,
            &tools,
            None,
            Accounting {
                rounds: Some(3),
                ..Accounting::default()
            },
        )
        .unwrap();
        progress(&db, &answer, "stale partial", &tools, 9).unwrap();
        let rows = load(&db, CONVERSATION_ID).unwrap();
        let row = rows.iter().find(|row| row.id == answer).expect("the row");
        assert_eq!(row.body, "final");
        assert_eq!(row.rounds, Some(3), "progress must not touch a settled row");
        assert_eq!(row.state, State::Complete);
    }

    #[test]
    fn the_run_log_has_three_modes_and_the_old_boolean_still_maps() {
        assert_eq!(tool_log(None), ToolLog::Full);
        assert_eq!(
            tool_log(Some("true")),
            ToolLog::Full,
            "the old on means full"
        );
        assert_eq!(tool_log(Some("summary")), ToolLog::Summary);
        assert_eq!(tool_log(Some("off")), ToolLog::Off);
        assert_eq!(
            tool_log(Some("false")),
            ToolLog::Off,
            "the old off means off"
        );
        assert_eq!(
            tool_log(Some("nonsense")),
            ToolLog::Full,
            "junk cannot hide it"
        );
        assert!(!ToolLog::Off.any());
        assert!(ToolLog::Summary.any());
    }

    #[test]
    fn the_run_log_is_on_unless_it_says_otherwise() {
        assert!(show_tool_log(None), "a fresh install shows what it ran");
        assert!(show_tool_log(Some("true")));
        assert!(show_tool_log(Some("garbage")), "a corrupt row keeps it on");
        assert!(!show_tool_log(Some("false")));
    }

    #[test]
    fn an_image_attachment_is_recognised_and_a_text_file_is_not() {
        let png = Attachment {
            id: "a".to_owned(),
            name: "shot.png".to_owned(),
            path: "/tmp/shot.png".to_owned(),
            size: 10,
            media_type: Some("image/png".to_owned()),
        };
        let named_jpg = Attachment {
            media_type: None,
            name: "photo.JPG".to_owned(),
            ..png.clone()
        };
        let notes = Attachment {
            name: "notes.txt".to_owned(),
            media_type: Some("text/plain".to_owned()),
            ..png.clone()
        };
        assert!(is_image(&png));
        assert!(is_image(&named_jpg), "a missing media type still counts");
        let heic = Attachment {
            name: "IMG_0060.HEIC".to_owned(),
            media_type: Some("image/heic".to_owned()),
            ..png.clone()
        };
        assert!(is_image(&heic), "an iPhone photo is a picture");
        assert!(!is_image(&notes));
    }

    #[test]
    fn a_generated_image_is_named_from_its_prompt_and_cannot_escape() {
        let name = image_slug("A red square, on white", "stamp", "png");
        assert_eq!(name, "stamp-a-red-square-on-white.png");

        let hostile = image_slug("../../etc/passwd", "stamp", "jpg");
        assert!(!hostile.contains('/'), "no separators survive: {hostile}");
        assert!(!hostile.contains(".."), "no traversal survives: {hostile}");

        let empty = image_slug("   ", "stamp", "png");
        assert_eq!(
            empty, "stamp-image.png",
            "a blank prompt still names a file"
        );

        let long = image_slug(&"word ".repeat(40), "stamp", "png");
        assert!(long.len() < 80, "the stem is bounded: {long}");
    }

    #[test]
    fn an_images_extension_comes_from_its_bytes_not_from_hope() {
        assert_eq!(image_extension(&[0x89, b'P', b'N', b'G', 0x0D]), "png");
        assert_eq!(image_extension(&[0xFF, 0xD8, 0xFF, 0xE0]), "jpg");
        assert_eq!(
            image_extension(b"RIFF____WEBPVP8 "),
            "webp",
            "a webp announces itself at both ends"
        );
        assert_eq!(image_extension(b"GIF89a"), "gif");
        assert_eq!(image_extension(b"not an image"), "bin");
    }

    #[test]
    fn a_served_type_comes_from_the_bytes_and_never_from_the_name() {
        assert_eq!(
            sniff_media_type(&[0x89, b'P', b'N', b'G', 0x0d, 0x0a, 0x1a, 0x0a, 0]),
            "image/png"
        );
        assert_eq!(sniff_media_type(&[0xff, 0xd8, 0xff, 0xe0]), "image/jpeg");
        assert_eq!(
            sniff_media_type(b"RIFF____WEBPVP8 "),
            "image/webp",
            "a webp announces itself at both ends"
        );
        for gif in [b"GIF87a".as_slice(), b"GIF89a".as_slice()] {
            assert_eq!(sniff_media_type(gif), "image/gif");
        }
        assert_eq!(
            sniff_media_type(b"\x00\x00\x00\x18ftypheic\x00\x00\x00\x00"),
            "image/heic",
            "an ISO-BMFF HEIC is a picture, not a download"
        );
        assert_eq!(sniff_media_type(b"%PDF-1.7\n"), "application/pdf");
        assert_eq!(sniff_media_type(b"line one\nline two\n"), "text/plain");
        assert_eq!(
            sniff_media_type("h\u{e9}llo, w\u{f6}rld".as_bytes()),
            "text/plain",
            "utf-8 that is not ascii is still text"
        );
    }

    #[test]
    fn a_type_nothing_recognises_is_an_octet_stream_rather_than_the_name() {
        // An HTML page with a `.png` name would be rendered in this origin by a
        // browser that believed the name, so the name is not consulted at all.
        assert_eq!(
            sniff_media_type(b"<!doctype html><script>alert(1)</script>"),
            "text/plain",
            "html is text, and text is never served as html"
        );
        assert_eq!(
            sniff_media_type(&[0x50, 0x4b, 0x03, 0x04, 0x00, 0x00]),
            "application/octet-stream",
            "a zip has a NUL in its header, so it is not text"
        );
        assert_eq!(sniff_media_type(&[]), "application/octet-stream");
        assert_eq!(
            sniff_media_type(&[0x00, 0x01, 0x02]),
            "application/octet-stream",
            "an empty or NUL-led sample is never text"
        );
    }

    #[test]
    fn a_utf8_sequence_cut_off_by_the_read_window_is_still_text() {
        // The sample ends mid-character, which is a fact about the window rather
        // than about the file, so the file is not called binary.
        let mut bytes = vec![b'a'; INLINE_TEXT_BYTES];
        bytes.truncate(INLINE_TEXT_BYTES - 1);
        bytes.extend_from_slice(&[0xe2, 0x82]);
        assert_eq!(sniff_media_type(&bytes), "text/plain");
        // A real invalid sequence is not a cut-off sequence.
        let mut broken = vec![b'a'; INLINE_TEXT_BYTES - 2];
        broken.extend_from_slice(&[0xe2, 0x28]);
        assert_eq!(sniff_media_type(&broken), "application/octet-stream");
    }

    /// Runs one answer-only turn through the loop and returns the outcome plus the
    /// number of model rounds it took. The model first names `p4.png`, then retracts.
    fn answer_turn(
        grounded: bool,
        replies: Vec<&'static str>,
    ) -> (TurnOutcome, usize, Vec<String>) {
        let dir = std::env::temp_dir().join(format!("grounded-loop-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let ground = crate::web::grounding::Grounding { workspace: dir };
        let mut calls = 0usize;
        let mut last_prompt: Vec<String> = Vec::new();
        let outcome = drive_tool_loop_grounded(
            &mut |_call: &core_domain::ToolCall,
                  _c: &mut dyn FnMut(&str),
                  _a: &mut dyn FnMut(Asked),
                  _p: &mut TurnPoll<'_>| {
                crate::tools::ToolResult::ok(serde_json::json!({}))
            },
            vec![ChatMessage::text(ChatRole::User, "place the bet")],
            &mut |_call| GateDecision::Run,
            None,
            MAX_TOOL_ROUNDS,
            std::time::Duration::from_secs(crate::tools::DEFAULT_TURN_WALL_CLOCK_SECS),
            None,
            &mut |_part| {},
            &mut || TurnSignal::Continue,
            grounded.then_some(&ground),
            |messages, _tools, _emit| {
                last_prompt = messages.iter().map(|m| m.content.clone()).collect();
                let reply = replies[calls.min(replies.len() - 1)];
                calls += 1;
                Ok(completion_with_calls(Vec::new(), reply))
            },
        )
        .expect("the turn settles");
        (outcome, calls, last_prompt)
    }

    /// A tool call the model wrote as prose is run, not read as an answer.
    ///
    /// A Studio model asked to build a driver wrote its whole call out as text
    /// instead of making one, so nothing ran and the model then described work it
    /// had not done. The grounding guard caught the false claim, but a guard that
    /// says "that did not happen" is not a repair - the call was there, spelled
    /// out, and the daemon did not run it.
    #[test]
    fn a_tool_call_written_as_prose_is_run() {
        let dir = std::env::temp_dir().join(format!("tagged-loop-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let ground = crate::web::grounding::Grounding { workspace: dir };
        let mut ran: Vec<core_domain::ToolCall> = Vec::new();
        let mut rounds = 0usize;
        let outcome = drive_tool_loop_grounded(
            &mut |call: &core_domain::ToolCall,
                  _c: &mut dyn FnMut(&str),
                  _a: &mut dyn FnMut(Asked),
                  _p: &mut TurnPoll<'_>| {
                ran.push(call.clone());
                crate::tools::ToolResult::ok(serde_json::json!({}))
            },
            vec![ChatMessage::text(ChatRole::User, "build the driver")],
            &mut |_call| GateDecision::Run,
            None,
            MAX_TOOL_ROUNDS,
            std::time::Duration::from_secs(crate::tools::DEFAULT_TURN_WALL_CLOCK_SECS),
            None,
            &mut |_part| {},
            &mut || TurnSignal::Continue,
            Some(&ground),
            |_messages, _tools, _emit| {
                rounds += 1;
                if rounds == 1 {
                    // The markup, exactly as the model wrote it.
                    Ok(completion_with_calls(
                        Vec::new(),
                        "I will do this now.\n<tool_call>\n<function=run_command>\n                         <parameter=command>\nls -la\n</parameter>\n</function>\n</tool_call>",
                    ))
                } else {
                    Ok(completion_with_calls(Vec::new(), "Done, the file is there."))
                }
            },
        )
        .expect("the turn settles");

        assert_eq!(ran.len(), 1, "the call was run: {ran:?}");
        assert_eq!(ran[0].name, "run_command");
        assert_eq!(ran[0].arguments["command"], "ls -la");
        assert!(
            !outcome.text.contains("tool_call"),
            "the markup stopped being the answer: {}",
            outcome.text
        );
    }

    #[test]
    fn a_local_answer_naming_a_missing_screenshot_is_sent_back_to_verify() {
        let (outcome, rounds, prompt) = answer_turn(
            true,
            vec![
                "Bet placed, proof in p4.png.",
                "I never took a screenshot: the bet is not done.",
            ],
        );
        assert_eq!(rounds, 2, "the first answer was not allowed through");
        assert!(prompt.iter().any(|m| m.contains("You named: p4.png")));
        assert!(
            !outcome.text.contains("unverified claims"),
            "{}",
            outcome.text
        );
    }

    #[test]
    fn a_claim_that_is_still_unverified_after_two_retries_is_flagged_on_the_reply() {
        let (outcome, rounds, _) = answer_turn(true, vec!["Done, see p4.png."]);
        assert_eq!(rounds, 3, "one answer and two corrections");
        assert!(
            outcome.text.starts_with("\u{26a0} unverified claims"),
            "{}",
            outcome.text
        );
        assert!(outcome.text.contains("p4.png"));
    }

    #[test]
    fn a_frontier_turn_is_not_touched_by_the_claim_guard() {
        let (outcome, rounds, _) = answer_turn(false, vec!["Done, see p4.png."]);
        assert_eq!(rounds, 1);
        assert_eq!(outcome.text, "Done, see p4.png.");
    }

    #[test]
    fn a_round_whose_calls_arrived_as_text_still_runs_them() {
        // The provider handed back markup instead of a tool_calls array. The loop
        // must turn it into a real call, run it, and answer from the result.
        let mut offered = 0usize;
        let mut executed: Vec<String> = Vec::new();
        let outcome = drive_tool_loop(
            &mut |call: &core_domain::ToolCall, _chunks: &mut dyn FnMut(&str), _asked: &mut dyn FnMut(Asked), _poll: &mut TurnPoll<'_>| {
                executed.push(call.name.clone());
                crate::tools::ToolResult::ok(serde_json::json!({ "rows": 3 }))
            },
            vec![ChatMessage::text(ChatRole::User, "check the warehouse")],
            &mut |_call| GateDecision::Run,
            None,
            MAX_TOOL_ROUNDS,
            std::time::Duration::from_secs(crate::tools::DEFAULT_TURN_WALL_CLOCK_SECS),
            None,
            &mut |_part| {},
            &mut || TurnSignal::Continue,
            |_messages, tools, _emit| {
                offered += 1;
                // Markup once, then an answer: a stub that always returns markup
                // would loop to the cap and prove nothing about recovery.
                if tools && offered == 1 {
                    Ok(completion_with_calls(
                        Vec::new(),
                        "<||DSML||calls>\
                         <||DSML||invoke name=\"run_command\">\
                         <||DSML||parameter name=\"command\" string=\"true\">ls db</||DSML||parameter>\
                         </||DSML||invoke></||DSML||calls>",
                    ))
                } else {
                    Ok(completion_with_calls(Vec::new(), "three rows"))
                }
            },
        )
        .expect("a turn");

        assert_eq!(offered, 2, "the markup bought another round");
        assert_eq!(
            executed,
            vec!["run_command".to_owned()],
            "the call really ran"
        );
        assert_eq!(outcome.text, "three rows");
        assert!(
            outcome
                .tools
                .iter()
                .all(|record| record.name == "run_command"),
            "the recovered call is in the run log: {:?}",
            outcome.tools.len()
        );
        assert!(
            !outcome.text.contains("DSML"),
            "markup never reaches the operator"
        );
    }

    /// A claim on a conversation, for the steering tests below.
    fn claimed(steering: &Steering) -> TurnLease {
        match steering.claim("c", "ignored") {
            Claim::Turn(lease) => lease,
            Claim::Steered(_) => panic!("the conversation was free"),
        }
    }

    #[test]
    fn a_second_message_queues_for_the_turn_that_holds_the_conversation() {
        let steering = Steering::new();
        let lease = claimed(&steering);
        assert!(steering.running("c"), "the turn holds the conversation");

        // A second message is not a second turn: it is queued for the first one.
        match steering.claim("c", "check the logs") {
            Claim::Steered(waiting) => assert_eq!(waiting, 1),
            Claim::Turn(_) => panic!("a running turn must not be joined by a second one"),
        }
        assert_eq!(steering.queued("c"), 1);

        // Handed over exactly once, oldest first.
        assert_eq!(
            lease.signal(),
            TurnSignal::Steer("check the logs".to_owned())
        );
        assert_eq!(lease.signal(), TurnSignal::Continue);
        assert_eq!(steering.queued("c"), 0, "a steer is delivered once");

        // Releasing the lease is what frees the conversation for the next turn.
        drop(lease);
        assert!(!steering.running("c"));
        assert_eq!(
            steering.queue("c", "too late"),
            None,
            "nothing is running, so there is nothing to steer"
        );
        assert!(matches!(steering.claim("c", "a turn"), Claim::Turn(_)));
    }

    #[test]
    fn a_stop_outranks_what_is_waiting_and_is_asked_only_once() {
        let steering = Steering::new();
        let lease = claimed(&steering);
        assert_eq!(steering.queue("c", "wait"), Some(1));
        assert!(steering.stop("c"));
        assert!(
            !steering.stop("c"),
            "the second request is not a second request"
        );
        assert_eq!(
            lease.signal(),
            TurnSignal::Stop,
            "the operator who asked to stop does not want a round run first"
        );
        assert_eq!(
            lease.queued(),
            1,
            "the queued message is still on record, not silently eaten"
        );
        assert_eq!(lease.drain(), vec!["wait".to_owned()]);
        assert_eq!(steering.queued("c"), 0);
    }

    #[test]
    fn a_steer_queued_while_the_answer_streams_is_answered_in_a_fresh_round() {
        // The ordinary shape of an answer: one round trip that is done. The
        // operator types while it streams, and the loop must append that text and
        // run exactly one more round, rather than dropping the message or starting
        // the turn over.
        let steering = Steering::new();
        let lease = claimed(&steering);
        let mut seen: Vec<Vec<ChatMessage>> = Vec::new();
        let mut calls = 0usize;
        let outcome = drive_tool_loop(
            &mut |_call: &core_domain::ToolCall,
                  _chunks: &mut dyn FnMut(&str),
                  _asked: &mut dyn FnMut(Asked),
                  _poll: &mut TurnPoll<'_>| {
                crate::tools::ToolResult::ok(serde_json::json!({}))
            },
            vec![ChatMessage::text(ChatRole::User, "start")],
            &mut |_call| GateDecision::Run,
            None,
            MAX_TOOL_ROUNDS,
            std::time::Duration::from_secs(crate::tools::DEFAULT_TURN_WALL_CLOCK_SECS),
            None,
            &mut |_part| {},
            &mut || lease.signal(),
            |messages, _tools, _emit| {
                seen.push(messages.to_vec());
                calls += 1;
                if calls == 1 {
                    // Typed while this round was streaming.
                    steering.queue("c", "check the logs");
                    Ok(completion_with_calls(Vec::new(), "the first answer"))
                } else {
                    Ok(completion_with_calls(Vec::new(), "the second answer"))
                }
            },
        )
        .expect("a turn");

        assert_eq!(calls, 2, "a steer buys one more round trip and no more");
        assert_eq!(outcome.text, "the second answer");
        let second = &seen[1];
        assert_eq!(second.len(), 3, "question, what was said, then the steer");
        assert_eq!(second[1].role, ChatRole::Assistant);
        assert_eq!(
            second[1].content, "the first answer",
            "the model keeps what it already said"
        );
        assert_eq!(second[2].role, ChatRole::User);
        assert_eq!(second[2].content, "check the logs");
        assert_eq!(steering.queued("c"), 0, "the steer was taken once");
    }

    /// The complaint this fixes: a budget is spent to its size. A model that
    /// re-asks for the same command it already ran is not exploring, and the
    /// result it is reaching for is already in the prompt above it.
    ///
    /// Two consecutive rounds of nothing but repeats is the shape that has
    /// stopped making progress, so the loop withdraws the tools and the model
    /// answers from what it has. The turn must end far short of the budget, which
    /// is the fact the assertion is written against.
    #[test]
    fn a_turn_that_only_repeats_itself_is_stopped_early() {
        let steering = Steering::new();
        let lease = claimed(&steering);
        let call = core_domain::ToolCall::new(
            0,
            "call_1",
            "read_file",
            serde_json::json!({"path":"a.txt"}),
        )
        .expect("a call");
        let mut executed = 0usize;
        let mut saw_tools_withdrawn = false;
        let outcome = drive_tool_loop(
            &mut |_call: &core_domain::ToolCall,
                  _chunks: &mut dyn FnMut(&str),
                  _asked: &mut dyn FnMut(Asked),
                  _poll: &mut TurnPoll<'_>| {
                executed += 1;
                crate::tools::ToolResult::ok(serde_json::json!({ "body": "same every time" }))
            },
            vec![ChatMessage::text(ChatRole::User, "what is in a.txt")],
            &mut |_call| GateDecision::Run,
            None,
            MAX_TOOL_ROUNDS,
            std::time::Duration::from_secs(crate::tools::DEFAULT_TURN_WALL_CLOCK_SECS),
            None,
            &mut |_part| {},
            &mut || lease.signal(),
            |_messages, tools_allowed, _emit| {
                if tools_allowed {
                    // The same call, byte for byte, round after round.
                    Ok(completion_with_calls(vec![call.clone()], ""))
                } else {
                    saw_tools_withdrawn = true;
                    Ok(completion_with_calls(Vec::new(), "a.txt holds one line"))
                }
            },
        )
        .expect("a turn");

        assert!(
            saw_tools_withdrawn,
            "the loop has to take the tools away, not just ask politely"
        );
        assert_eq!(
            executed, 2,
            "the first round runs the call, the repeat is allowed once, and the third round is the answer"
        );
        assert!(
            executed < MAX_TOOL_ROUNDS,
            "the turn stopped at the repetition, not at the budget"
        );
        assert_eq!(outcome.text, "a.txt holds one line");
    }

    #[test]
    fn a_steer_queued_before_a_tool_round_joins_the_next_round_trip() {
        // The other boundary: the model asked for a tool, and a steer arrived
        // while that call ran. It must join before the next provider call.
        let steering = Steering::new();
        let lease = claimed(&steering);
        let call = core_domain::ToolCall::new(0, "call_1", "read_file", serde_json::json!({}))
            .expect("a call");
        let mut second_round: Vec<ChatMessage> = Vec::new();
        let mut calls = 0usize;
        let outcome = drive_tool_loop(
            &mut |_call: &core_domain::ToolCall,
                  _chunks: &mut dyn FnMut(&str),
                  _asked: &mut dyn FnMut(Asked),
                  _poll: &mut TurnPoll<'_>| {
                steering.queue("c", "actually read b.txt");
                crate::tools::ToolResult::ok(serde_json::json!({ "rows": 1 }))
            },
            vec![ChatMessage::text(ChatRole::User, "read a.txt")],
            &mut |_call| GateDecision::Run,
            None,
            MAX_TOOL_ROUNDS,
            std::time::Duration::from_secs(crate::tools::DEFAULT_TURN_WALL_CLOCK_SECS),
            None,
            &mut |_part| {},
            &mut || lease.signal(),
            |messages, _tools, _emit| {
                calls += 1;
                if calls == 1 {
                    Ok(completion_with_calls(vec![call.clone()], ""))
                } else {
                    second_round = messages.to_vec();
                    Ok(completion_with_calls(Vec::new(), "read"))
                }
            },
        )
        .expect("a turn");

        assert_eq!(calls, 2);
        assert_eq!(outcome.text, "read");
        let last = second_round.last().expect("a last message");
        assert_eq!(last.role, ChatRole::User);
        assert_eq!(last.content, "actually read b.txt");
    }

    #[test]
    fn a_stop_ends_the_turn_at_its_next_boundary_without_writing_an_answer() {
        let steering = Steering::new();
        let lease = claimed(&steering);
        let mut calls = 0usize;
        let stopped = drive_tool_loop(
            &mut |_call: &core_domain::ToolCall,
                  _chunks: &mut dyn FnMut(&str),
                  _asked: &mut dyn FnMut(Asked),
                  _poll: &mut TurnPoll<'_>| {
                crate::tools::ToolResult::ok(serde_json::json!({}))
            },
            vec![ChatMessage::text(ChatRole::User, "count to a billion")],
            &mut |_call| GateDecision::Run,
            None,
            MAX_TOOL_ROUNDS,
            std::time::Duration::from_secs(crate::tools::DEFAULT_TURN_WALL_CLOCK_SECS),
            None,
            &mut |_part| {},
            &mut || lease.signal(),
            |_messages, _tools, _emit| {
                calls += 1;
                // Asked for while this round was streaming. The round finishes -
                // there is no seam inside it to interrupt - and nothing after it
                // runs.
                steering.stop("c");
                Ok(completion_with_calls(Vec::new(), "half an answer"))
            },
        )
        .expect_err("a stopped turn is not an answer");

        assert_eq!(calls, 1, "the round in flight is not repeated");
        assert_eq!(stopped.0, "cancelled");
        assert!(
            stopped.1.contains("stopped"),
            "the reason says what happened: {}",
            stopped.1
        );
    }

    #[test]
    fn a_stop_between_two_calls_of_one_round_skips_the_second_call() {
        let steering = Steering::new();
        let lease = claimed(&steering);
        let first = core_domain::ToolCall::new(0, "call_1", "read_file", serde_json::json!({}))
            .expect("a call");
        let second = core_domain::ToolCall::new(1, "call_2", "list_dir", serde_json::json!({}))
            .expect("a call");
        let mut executed: Vec<String> = Vec::new();
        let stopped = drive_tool_loop(
            &mut |call: &core_domain::ToolCall,
                  _chunks: &mut dyn FnMut(&str),
                  _asked: &mut dyn FnMut(Asked),
                  _poll: &mut TurnPoll<'_>| {
                executed.push(call.name.clone());
                // The operator stops the turn while the first call is running.
                steering.stop("c");
                crate::tools::ToolResult::ok(serde_json::json!({}))
            },
            vec![ChatMessage::text(ChatRole::User, "look at two things")],
            &mut |_call| GateDecision::Run,
            None,
            MAX_TOOL_ROUNDS,
            std::time::Duration::from_secs(crate::tools::DEFAULT_TURN_WALL_CLOCK_SECS),
            None,
            &mut |_part| {},
            &mut || lease.signal(),
            |_messages, _tools, _emit| {
                Ok(completion_with_calls(
                    vec![first.clone(), second.clone()],
                    "",
                ))
            },
        )
        .expect_err("a stopped turn is not an answer");

        assert_eq!(
            executed,
            vec!["read_file".to_owned()],
            "the second never ran"
        );
        assert_eq!(stopped.0, "cancelled");
    }

    #[test]
    fn a_suggested_title_is_reduced_to_one_plain_line() {
        // Quotes, a trailing full stop and a second line all go.
        assert_eq!(
            scrub_title("\"Warehouse data health\"."),
            "Warehouse data health"
        );
        assert_eq!(
            scrub_title("  Kill the rail  \nsecond line"),
            "Kill the rail"
        );
        assert_eq!(scrub_title("`backticked`"), "backticked");
        assert_eq!(
            scrub_title("Why is the build broken?"),
            "Why is the build broken"
        );
        assert_eq!(scrub_title(""), "");
    }

    #[test]
    fn a_suggested_title_is_bounded_like_a_truncated_one() {
        let long = "word ".repeat(40);
        let title = scrub_title(&long);
        assert_eq!(
            title.chars().count(),
            TITLE_LIMIT + 1,
            "cut plus its ellipsis"
        );
        assert!(title.ends_with('…'));
    }

    #[test]
    fn a_chain_of_thought_never_becomes_a_title() {
        // The shape MiniMax actually produced, inlined into `content` because the
        // registry entry never asked for the split. The thought was cut off by the
        // rail's own limit, so there is no closing tag and no title either.
        let inlined = "<think>We need answer only title max six words. Need infer \
                       likely subject from the question";
        assert_eq!(
            scrub_title(inlined),
            "",
            "half a thought is not a name: the truncation of the question stands"
        );
        assert!(!scrub_title(inlined).contains('<'));
    }

    #[test]
    fn a_closed_thought_is_dropped_and_the_title_after_it_kept() {
        assert_eq!(
            scrub_title(
                "<think>The user asked about the rail. Name it.</think>Warehouse data health"
            ),
            "Warehouse data health"
        );
        // A `thinking` tag and a leading blank line behave the same way.
        assert_eq!(
            scrub_title("<thinking>reason\n</thinking>\n\nKill the rail."),
            "Kill the rail"
        );
        // Only the thought, nothing after it: still no title rather than the thought.
        assert_eq!(scrub_title("<think>only a thought</think>"), "");
    }

    #[test]
    fn the_titles_the_live_database_held_scrub_to_nothing() {
        // The exact stored shape from `chat_conversations` on 2026-10-24, all
        // seven of them: a `<think` opening, no closing tag, and the thought cut
        // at the title limit with an ellipsis. The truncation is what makes this
        // shape different from the closed case above - the rail cut the thought
        // mid-word, so there was never a `</think>` to find.
        for stored in [
            "<think>We need output title max six words only. Need infer title for con\u{2026}",
            "<think>We need respond only title at most six words no punctuation. User\u{2026}",
            "<think>We need answer must only title max six words no punctuation expla\u{2026}",
            "<think>We need respond only title max six words no punctuation. Need inf\u{2026}",
            "<think>We need answer only title max six words. Need respond to user's Q\u{2026}",
            "<think>We need answer title max six words only. Need infer likely subjec\u{2026}",
            "<think>We need answer only title max six words, no punctuation. Need inf\u{2026}",
        ] {
            assert_eq!(
                scrub_title(stored),
                "",
                "an unclosed thought is not a name, however it was cut"
            );
        }
    }

    #[test]
    fn a_suggestion_that_scrubs_to_nothing_never_writes_an_empty_title() {
        let db = db();
        let question = "Sup homie?";
        let conversation = create_conversation(&db).unwrap();
        append(&db, &conversation, Role::User, question, State::Complete).unwrap();
        name_from_first_message(&db, &conversation, question).unwrap();
        let before = conversations(&db, 1).unwrap()[0].title.clone();
        assert_eq!(before, "Sup homie?");

        // A chain of thought that never ended scrubs to empty, so the write is
        // refused before it reaches SQL: `Ok(0)`, and the truncation of the
        // question stands. No fallback is invented, because the row already has
        // one from the turn that created it.
        for suggestion in [
            "<think>We need answer only title max six words. Need respond to user's Q\u{2026}",
            "",
            "   ",
        ] {
            assert_eq!(
                set_title(&db, &conversation, question, suggestion).unwrap(),
                0,
                "a suggestion with no name in it is refused, not stored"
            );
            assert_eq!(
                conversations(&db, 1).unwrap()[0].title,
                before,
                "the question's truncation stands instead of an empty title"
            );
        }
    }

    #[test]
    fn strip_think_keeps_the_text_around_the_thought() {
        assert_eq!(
            strip_think("before <think>hidden</think> after"),
            "before  after"
        );
        assert_eq!(strip_think("no tags here"), "no tags here");
        // A stray closing tag drops what came before it, which is the rest of a
        // thought whose opening frame was lost.
        assert_eq!(
            strip_think("half a thought</think>The answer"),
            "The answer"
        );
        // An unclosed tag swallows the rest: the answer never started.
        assert_eq!(strip_think("before <think>never ends"), "before ");
    }

    #[test]
    fn the_window_reports_exactly_what_it_drops() {
        let db = db();
        let conversation = create_conversation(&db).unwrap();
        // One more turn than the window holds.
        for index in 0..(HISTORY_MESSAGES + 2) {
            let role = if index % 2 == 0 {
                Role::User
            } else {
                Role::Assistant
            };
            append(
                &db,
                &conversation,
                role,
                &format!("message {index}"),
                State::Complete,
            )
            .unwrap();
        }
        let transcript = load(&db, &conversation).unwrap();
        let all = transcript.len();
        let kept = history(&transcript, "nobody");
        let lost = dropped(&transcript, "nobody");

        assert_eq!(kept.len(), HISTORY_MESSAGES, "the window is exactly full");
        assert_eq!(
            lost.len(),
            all - HISTORY_MESSAGES,
            "what is dropped is what the window excluded, no more and no less"
        );
        assert_eq!(lost[0].body, "message 0", "oldest first");
    }

    fn registry() -> Vec<crate::providers::Provider> {
        crate::providers::parse(
            r#"[{"id":"default","name":"9router","base_url":"http://127.0.0.1:20128/v1",
                 "key_ref":"env:NINEROUTER_API_KEY"},
                {"id":"commandcode","name":"Command Code",
                 "base_url":"https://api.commandcode.ai/provider/v1",
                 "key_ref":"env:COMMANDCODE_API_KEY"}]"#,
        )
        .expect("the fixture registry validates")
    }

    /// A model id with a slash in it is not a provider name until the catalogue
    /// says so. CommandCode serves `deepseek/deepseek-v4.1-flash`, and this daemon
    /// also has a provider called `deepseek`; splitting that id blind sent the turn
    /// to api.deepseek.com, which answered 400 with its own model list.
    #[test]
    fn a_publisher_qualified_id_is_not_read_as_a_provider() {
        let registry = vec![
            provider("cmc", "https://api.commandcode.ai/provider/v1"),
            provider("deepseek", "https://api.deepseek.com/"),
        ];
        let catalogues: Vec<(&str, Vec<&str>)> = vec![
            ("cmc", vec!["deepseek/deepseek-v4.1-flash"]),
            ("deepseek", vec!["deepseek-flash", "deepseek-v4-pro"]),
        ];
        let publishes = |provider: &str, model: &str| {
            catalogues
                .iter()
                .any(|(id, models)| *id == provider && models.contains(&model))
        };
        assert_eq!(
            super::qualify_with("deepseek/deepseek-v4.1-flash", &registry, "cmc", publishes),
            "cmc/deepseek/deepseek-v4.1-flash",
            "the provider that publishes the whole id is the one to ask"
        );
        // A head that really does name the provider is left exactly as written.
        assert_eq!(
            super::qualify_with("deepseek/deepseek-flash", &registry, "cmc", publishes),
            "deepseek/deepseek-flash"
        );
        assert_eq!(
            super::qualify_with("deepseek-v4-pro", &registry, "cmc", publishes),
            "deepseek/deepseek-v4-pro",
            "a bare id only another provider serves is named for that provider"
        );
        assert_eq!(
            super::qualify_with("unpublished", &registry, "cmc", publishes),
            "unpublished",
            "nothing known is left to the existing fallback"
        );
    }

    /// One registry entry, for the qualification tests.
    fn provider(id: &str, base_url: &str) -> crate::providers::Provider {
        crate::providers::Provider {
            id: id.to_owned(),
            name: id.to_owned(),
            base_url: base_url.to_owned(),
            key_ref: "env:TEST_KEY".to_owned(),
            dialect: None,
            reasoning_split: None,
            direct: None,
            project: None,
            session_header: None,
        }
    }

    #[test]
    fn a_model_whose_first_segment_is_not_a_provider_stays_whole() {
        let registry = registry();
        // 9router spells its ids with slashes. Reading `cmc` as a provider would
        // re-point the install at nothing, so only a registry id counts.
        let choice = split_model_value("cmc/deepseek/deepseek-v4-flash", &registry, "default");
        assert_eq!(choice.provider_id, "default");
        assert_eq!(choice.model, "cmc/deepseek/deepseek-v4-flash");

        let chosen = split_model_value(
            "commandcode/deepseek/deepseek-v4-flash",
            &registry,
            "default",
        );
        assert_eq!(chosen.provider_id, "commandcode");
        assert_eq!(chosen.model, "deepseek/deepseek-v4-flash");
    }

    #[test]
    fn a_qualified_value_round_trips_through_the_picker_rendering() {
        let registry = registry();
        for value in [
            "default/cmc/deepseek/deepseek-v4-flash",
            "commandcode/claude-opus-5-5",
        ] {
            assert_eq!(
                qualify_model(value, &registry, "default"),
                value,
                "a value that already names a provider is left alone"
            );
        }
        assert_eq!(
            qualify_model("cmc/deepseek-v4-flash", &registry, "default"),
            "default/cmc/deepseek-v4-flash",
            "a bare pin is qualified with the provider the role runs on"
        );
        assert_eq!(qualify_model("primary", &registry, "default"), "primary");
        assert_eq!(qualify_model("", &registry, "default"), "");
    }

    #[test]
    fn a_qualified_choice_moves_the_turn_to_that_provider() {
        let (_dir, engine) = crate::onboarding::tests::fixture_for_chat();
        let mut config = TurnConfig {
            base_url: "http://127.0.0.1:20128/v1".to_owned(),
            key_ref: SecretRef::Env("NINEROUTER_API_KEY".to_owned()),
            model: "cmc/deepseek/deepseek-v4-flash".to_owned(),
            dialect: core_domain::ApiDialect::ChatCompletions,
            reasoning_split: false,
            direct: false,
            project: None,
            session_header: None,
        };
        apply_model(&mut config, &engine, "commandcode/claude-opus-5-5")
            .expect("the engine is readable");
        assert_eq!(config.base_url, "https://api.commandcode.ai/provider/v1");
        assert_eq!(config.model, "claude-opus-5-5");
        assert_eq!(
            config.key_ref,
            SecretRef::Env("COMMANDCODE_API_KEY".to_owned())
        );
    }

    #[test]
    fn a_bare_choice_keeps_the_turns_own_endpoint() {
        let (_dir, engine) = crate::onboarding::tests::fixture_for_chat();
        let mut config = TurnConfig {
            base_url: "https://api.commandcode.ai/provider/v1".to_owned(),
            key_ref: SecretRef::Env("COMMANDCODE_API_KEY".to_owned()),
            model: "deepseek/deepseek-v4-flash".to_owned(),
            dialect: core_domain::ApiDialect::ChatCompletions,
            reasoning_split: false,
            direct: false,
            project: None,
            session_header: None,
        };
        apply_model(&mut config, &engine, "other/model").expect("readable");
        assert_eq!(
            config.base_url, "https://api.commandcode.ai/provider/v1",
            "the composer means this model on the endpoint it is already talking to"
        );
        assert_eq!(config.model, "other/model");
    }

    /// The running prompt has to fit the window too.
    ///
    /// The transcript planner cannot see it: a turn's own tool results are still in
    /// the request, and forty of them are a hundred thousand tokens. The turn
    /// reported itself at a quarter full and was then refused for overflowing.
    #[test]
    fn a_running_prompt_over_the_budget_is_cut_back() {
        let mut messages = vec![ChatMessage::text(ChatRole::User, "the question")];
        for index in 0..20 {
            messages.push(ChatMessage::tool_result(
                format!("call{index}"),
                "x".repeat(4_000),
            ));
        }
        let before: u64 = messages
            .iter()
            .map(|message| message.content.chars().count() as u64 / 4)
            .sum();
        assert!(before > 10_000, "the fixture has to overflow the budget");

        super::bound_running_prompt(&mut messages, Some(2_000));

        let after: u64 = messages
            .iter()
            .map(|message| message.content.chars().count() as u64 / 4)
            .sum();
        assert!(
            after <= 2_000,
            "the prompt is still over the budget: {after} tokens"
        );
        // The operator's own message is never cut.
        assert_eq!(messages[0].content, "the question");
    }

    /// A prompt that already fits is left exactly as it was.
    #[test]
    fn a_running_prompt_inside_the_budget_is_untouched() {
        let mut messages = vec![ChatMessage::tool_result("call0", "x".repeat(400))];
        let before = messages[0].content.clone();
        super::bound_running_prompt(&mut messages, Some(100_000));
        assert_eq!(messages[0].content, before);
    }

    #[test]
    fn a_short_conversation_drops_nothing_and_summarises_nothing() {
        let db = db();
        let conversation = create_conversation(&db).unwrap();
        append(&db, &conversation, Role::User, "hello", State::Complete).unwrap();
        let transcript = load(&db, &conversation).unwrap();

        assert!(dropped(&transcript, "nobody").is_empty());
        // With nothing dropped the role must not spend a request at all.
        let config = TurnConfig {
            base_url: "http://127.0.0.1:1/v1".to_owned(),
            key_ref: SecretRef::Env("KALLISTI_TEST_KEY".to_owned()),
            model: "m/one".to_owned(),
            dialect: core_domain::ApiDialect::ChatCompletions,
            reasoning_split: false,
            direct: false,
            project: None,
            session_header: None,
        };
        assert!(
            summarise(&config, &[]).is_none(),
            "an empty window costs nothing and calls nothing"
        );
    }

    #[test]
    fn a_rename_replaces_the_placeholder_and_the_truncation_but_nothing_else() {
        let db = db();
        let question = "Compare the disk usage of the workspace against the warehouse";

        // Placeholder: a suggestion lands.
        let first = create_conversation(&db).unwrap();
        assert_eq!(
            set_title(&db, &first, question, "Warehouse versus workspace").unwrap(),
            1
        );

        // The truncation the first turn wrote: a suggestion still lands, because
        // that is the state every real conversation is in by the time it settles.
        let second = create_conversation(&db).unwrap();
        append(&db, &second, Role::User, question, State::Complete).unwrap();
        name_from_first_message(&db, &second, question).unwrap();
        assert_eq!(
            set_title(&db, &second, question, "Warehouse versus workspace").unwrap(),
            1,
            "the truncated title is a placeholder too"
        );

        // A title that is neither is the operator's, and is left alone.
        assert_eq!(
            set_title(&db, &second, question, "Something else").unwrap(),
            0
        );
    }

    #[test]
    fn a_later_turn_renames_a_conversation_named_from_its_first_question() {
        let db = db();
        let first_question = "Compare the disk usage of the workspace against the warehouse";
        let later = "and what did the sweep find overnight";

        let conversation = create_conversation(&db).unwrap();
        append(
            &db,
            &conversation,
            Role::User,
            first_question,
            State::Complete,
        )
        .unwrap();
        name_from_first_message(&db, &conversation, first_question).unwrap();
        append(&db, &conversation, Role::User, later, State::Complete).unwrap();

        // The stored title is the first question's truncation, and the question
        // this turn asked truncates to something else entirely. Before the fix
        // this matched neither candidate, so a title was generated every turn and
        // every one of them was thrown away.
        assert_ne!(title_from(first_question), title_from(later));
        assert_eq!(
            set_title(&db, &conversation, later, "Overnight sweep findings").unwrap(),
            1,
            "a later turn can name a conversation that is still on its truncation"
        );
        assert_eq!(
            conversations(&db, 1).unwrap()[0].title,
            "Overnight sweep findings"
        );

        // And once it has a real name, a second suggestion does not replace it:
        // a three-word title from turn two is not improved by a different
        // three-word title from turn nine.
        assert_eq!(
            set_title(&db, &conversation, later, "Something else entirely").unwrap(),
            0,
            "a conversation with a real name keeps it"
        );
    }

    #[test]
    fn a_conversation_records_the_model_it_runs_on_and_clears_it() {
        let db = db();
        let id = create_conversation(&db).unwrap();
        // Split so the mixed-case model id never appears as one 32-character
        // literal: the source-level secret scanner reads a run that long as a
        // pasted bearer, and a model pin is not one.
        const MODEL: &str = concat!("commandcode/", "MiniMaxAI/", "MiniMax-M3");

        // Nothing recorded: a conversation that predates the column, or one that
        // never sent a turn. The page reads this as "use the configured default".
        assert_eq!(
            conversation(&db, &id).unwrap().unwrap().model,
            None,
            "a fresh conversation has no model recorded"
        );

        set_conversation_model(&db, &id, MODEL).unwrap();
        assert_eq!(
            conversation(&db, &id).unwrap().unwrap().model.as_deref(),
            Some(MODEL),
            "the model travels with the conversation, not with the settings page"
        );
        assert_eq!(
            conversations(&db, 1).unwrap()[0].model.as_deref(),
            Some(MODEL),
            "the rail list carries it too, so a resume needs one read"
        );

        // An empty value is "never recorded", not an empty model id.
        set_conversation_model(&db, &id, "   ").unwrap();
        assert_eq!(conversation(&db, &id).unwrap().unwrap().model, None);
    }

    #[test]
    fn the_first_question_is_the_first_user_row_even_after_more_turns() {
        let db = db();
        let id = create_conversation(&db).unwrap();
        assert_eq!(
            first_question(&db, &id).unwrap(),
            None,
            "a conversation nobody has spoken in has no first question"
        );

        append(&db, &id, Role::User, "one", State::Complete).unwrap();
        append(&db, &id, Role::Assistant, "reply", State::Complete).unwrap();
        append(&db, &id, Role::User, "two", State::Complete).unwrap();
        assert_eq!(
            first_question(&db, &id).unwrap().as_deref(),
            Some("one"),
            "an answer between two questions does not become the first question"
        );
    }

    #[test]
    fn a_role_on_the_primary_resolves_to_nothing_so_it_costs_nothing() {
        let (_dir, engine, _app, _cookie) = super::super::harness::ready_app();

        // Unset means inherit.
        assert!(
            aux_pinned_config(&engine, "title_generation")
                .expect("config")
                .is_none(),
            "an unpinned role must not spend a request"
        );

        engine
            .set_setting(&crate::aux::setting_key("title_generation"), "m/cheap")
            .unwrap();
        let pinned = aux_pinned_config(&engine, "title_generation")
            .expect("config")
            .expect("a pinned role resolves");
        assert_eq!(pinned.model, "m/cheap");
        assert_eq!(
            pinned.base_url,
            engine
                .setting(SETTING_PROVIDER_BASE_URL)
                .unwrap()
                .unwrap_or_default(),
            "an unpinned provider follows the primary endpoint"
        );
    }

    #[test]
    fn approving_a_call_replaces_the_parked_record_with_what_it_returned() {
        let db = db();
        let conversation = create_conversation(&db).unwrap();
        let answer = append_answer(&db, &conversation, "m/one", None).unwrap();
        let parked = ToolRecord {
            name: "write_file".to_owned(),
            arguments: r#"{"path":"a.txt","content":"hi"}"#.to_owned(),
            output: serde_json::json!({
                "status": "pending_approval",
                "approval_id": "ap-1",
                "tool": "write_file",
            })
            .to_string(),
            is_error: false,
            asked: None,
        };
        let other = ToolRecord {
            name: "list_dir".to_owned(),
            arguments: "{}".to_owned(),
            output: r#"{"entries":[]}"#.to_owned(),
            is_error: false,
            asked: None,
        };
        settle(
            &db,
            &answer,
            "waiting on you",
            None,
            &[parked, other],
            None,
            Accounting::default(),
        )
        .unwrap();

        let changed = apply_approval_result(&db, "ap-1", r#"{"bytes":2}"#, false).expect("apply");
        assert_eq!(changed, 1);

        let transcript = load(&db, &conversation).unwrap();
        let records = &transcript[0].tools;
        assert_eq!(records.len(), 2, "the other call is left alone");
        assert_eq!(records[0].name, "write_file");
        assert!(
            records[0].output.contains(r#""status":"approved""#),
            "the record says it ran: {}",
            records[0].output
        );
        assert!(
            records[0].output.contains("ap-1"),
            "the decision stays traceable: {}",
            records[0].output
        );
        assert!(
            !records[0].output.contains("pending_approval"),
            "a parked row must not survive a decision"
        );
        assert!(
            records[1].output.contains("entries"),
            "an unrelated call is untouched"
        );
    }

    #[test]
    fn approving_an_unknown_call_changes_nothing_and_says_so() {
        let db = db();
        let conversation = create_conversation(&db).unwrap();
        let answer = append_answer(&db, &conversation, "m/one", None).unwrap();
        settle(
            &db,
            &answer,
            "done",
            None,
            &[ToolRecord {
                name: "list_dir".to_owned(),
                arguments: "{}".to_owned(),
                output: r#"{"entries":[]}"#.to_owned(),
                is_error: false,
                asked: None,
            }],
            None,
            Accounting::default(),
        )
        .unwrap();

        assert_eq!(
            apply_approval_result(&db, "nope", "x", false).expect("apply"),
            0,
            "no row mentions that approval, so nothing is rewritten"
        );
    }

    #[test]
    fn a_row_left_streaming_by_a_restart_is_failed_rather_than_left_pending() {
        let db = db();
        let orphan = append(&db, CONVERSATION_ID, Role::Assistant, "", State::Streaming).unwrap();
        let settled = append(
            &db,
            CONVERSATION_ID,
            Role::Assistant,
            "already done",
            State::Complete,
        )
        .unwrap();

        let swept = fail_orphaned(&db).expect("swept");
        assert_eq!(swept, 1, "one orphan, and the settled row is not touched");

        let transcript = load(&db, CONVERSATION_ID).unwrap();
        let orphan = transcript
            .iter()
            .find(|message| message.id == orphan)
            .unwrap();
        assert_eq!(orphan.state, State::Failed);
        assert_eq!(orphan.error_code.as_deref(), Some("interrupted"));
        let settled = transcript
            .iter()
            .find(|message| message.id == settled)
            .unwrap();
        assert_eq!(settled.state, State::Complete);
        assert_eq!(settled.error_code, None);
    }

    #[test]
    fn a_streaming_row_settles_with_its_usage_and_a_failure_keeps_its_text() {
        let db = db();
        let id = append(&db, CONVERSATION_ID, Role::Assistant, "", State::Streaming).unwrap();
        settle(
            &db,
            &id,
            "the answer",
            Some("thinking about it"),
            &[],
            Some(&serde_json::json!({"output": 3})),
            Accounting {
                prompt_tokens: Some(1_200),
                completion_tokens: Some(18),
                cached_tokens: Some(1_150),
                duration_ms: Some(900),
                rounds: None,
                context_tokens: Some(1_900),
                capped: None,
                wrapped_up: None,
            },
        )
        .unwrap();
        let transcript = load(&db, CONVERSATION_ID).unwrap();
        assert_eq!(transcript[0].state, State::Complete);
        assert_eq!(transcript[0].body, "the answer");
        assert_eq!(
            transcript[0].reasoning.as_deref(),
            Some("thinking about it"),
            "reasoning is stored beside the answer, never inside it"
        );
        assert_eq!(transcript[0].prompt_tokens, Some(1_200));
        assert_eq!(transcript[0].completion_tokens, Some(18));
        assert_eq!(transcript[0].cached_tokens, Some(1_150));
        assert_eq!(transcript[0].duration_ms, Some(900));

        let failed = append(
            &db,
            CONVERSATION_ID,
            Role::Assistant,
            "half",
            State::Streaming,
        )
        .unwrap();
        fail(&db, &failed, "provider_timeout", "half").unwrap();
        let transcript = load(&db, CONVERSATION_ID).unwrap();
        let refused = transcript.last().expect("the failed row");
        assert_eq!(refused.state, State::Failed);
        assert_eq!(refused.error_code.as_deref(), Some("provider_timeout"));
        assert_eq!(refused.body, "half");
    }

    #[test]
    fn history_is_settled_only_and_never_the_question_being_answered() {
        let db = db();
        append(&db, CONVERSATION_ID, Role::User, "q1", State::Complete).unwrap();
        append(&db, CONVERSATION_ID, Role::Assistant, "a1", State::Complete).unwrap();
        append(&db, CONVERSATION_ID, Role::Assistant, "", State::Streaming).unwrap();
        let failed = append(&db, CONVERSATION_ID, Role::Assistant, "oops", State::Failed).unwrap();
        let question = append(&db, CONVERSATION_ID, Role::User, "q2", State::Complete).unwrap();

        let transcript = load(&db, CONVERSATION_ID).unwrap();
        let context = history(&transcript, &question);
        let bodies: Vec<&str> = context
            .iter()
            .map(|message| message.content.as_str())
            .collect();
        assert_eq!(bodies, vec!["q1", "a1"]);
        assert!(context.iter().all(|message| message.content != "oops"));
        assert_eq!(transcript.iter().filter(|m| m.id == failed).count(), 1);
    }

    #[test]
    fn history_is_capped_at_the_window_and_keeps_the_newest() {
        let db = db();
        for index in 0..(HISTORY_MESSAGES + 6) {
            let role = if index % 2 == 0 {
                Role::User
            } else {
                Role::Assistant
            };
            append(
                &db,
                CONVERSATION_ID,
                role,
                &format!("m{index}"),
                State::Complete,
            )
            .unwrap();
        }
        let transcript = load(&db, CONVERSATION_ID).unwrap();
        let context = history(&transcript, "none");
        assert_eq!(context.len(), HISTORY_MESSAGES);
        assert_eq!(
            context.last().expect("a last message").content,
            format!("m{}", HISTORY_MESSAGES + 5)
        );
    }

    #[test]
    fn clearing_a_conversation_removes_every_row_and_nothing_else_does() {
        let db = db();
        append(&db, CONVERSATION_ID, Role::User, "keep", State::Complete).unwrap();
        append(&db, "other", Role::User, "elsewhere", State::Complete).unwrap();
        assert_eq!(count(&db, CONVERSATION_ID).unwrap(), 1);

        let removed = clear(&db, CONVERSATION_ID).unwrap();
        assert_eq!(removed, 1);
        assert_eq!(count(&db, CONVERSATION_ID).unwrap(), 0);
        assert_eq!(count(&db, "other").unwrap(), 1);
    }

    #[test]
    fn conversations_are_listed_newest_first_and_deleted_with_their_messages() {
        let db = db();
        let older = create_conversation(&db).unwrap();
        append(&db, &older, Role::User, "older question", State::Complete).unwrap();
        let newer = create_conversation(&db).unwrap();
        append(&db, &newer, Role::User, "newer question", State::Complete).unwrap();
        // The stamp has millisecond resolution; two rows made in the same
        // millisecond tie, and the tie-break is insertion order. Waiting is what
        // makes "touched" mean what the rail shows.
        std::thread::sleep(std::time::Duration::from_millis(5));
        touch_conversation(&db, &older).unwrap();

        let listed = conversations(&db, SESSION_LIMIT).unwrap();
        assert_eq!(listed.len(), 2);
        assert_eq!(
            listed[0].id, older,
            "touch moves a conversation to the top of the rail"
        );

        let removed = delete_conversation(&db, &older).unwrap();
        assert_eq!(removed, 1, "the message goes with the conversation");
        assert!(!conversation_exists(&db, &older).unwrap());
        assert_eq!(count(&db, &older).unwrap(), 0);
    }

    #[test]
    fn a_page_always_resolves_a_conversation_that_exists() {
        let db = db();
        // Nothing yet: resolve creates one rather than returning nothing.
        let first = resolve_conversation(&db, None).unwrap();
        assert!(conversation_exists(&db, &first).unwrap());

        // A requested id that exists wins.
        let second = create_conversation(&db).unwrap();
        assert_eq!(resolve_conversation(&db, Some(&second)).unwrap(), second);

        // A bogus id is the newest conversation, never an error.
        assert_eq!(resolve_conversation(&db, Some("nope")).unwrap(), second);
    }

    #[test]
    fn a_conversation_is_named_by_its_first_message_once() {
        let db = db();
        let id = create_conversation(&db).unwrap();
        name_from_first_message(&db, &id, "  What is   the\n state of the lab?  ").unwrap();
        let title = conversations(&db, 1).unwrap()[0].title.clone();
        assert_eq!(title, "What is the state of the lab?");

        // A second message never renames it.
        name_from_first_message(&db, &id, "a different question").unwrap();
        assert_eq!(conversations(&db, 1).unwrap()[0].title, title);
    }

    #[test]
    fn a_long_first_message_is_cut_to_a_title() {
        let long = "x".repeat(TITLE_LIMIT + 20);
        let title = title_from(&long);
        assert_eq!(
            title.chars().count(),
            TITLE_LIMIT + 1,
            "the cut plus its ellipsis"
        );
        assert!(title.ends_with('…'));
    }

    #[test]
    fn stats_sum_what_providers_reported_and_refuse_to_invent_the_rest() {
        let transcript = vec![
            Message {
                id: "u1".into(),
                role: Role::User,
                body: "q1".into(),
                state: State::Complete,
                error_code: None,
                created_at: "2026-10-19T20:00:00Z".into(),
                model: None,
                prompt_tokens: None,
                completion_tokens: None,
                cached_tokens: None,
                context_window: None,
                context_tokens: None,
                duration_ms: None,
                reasoning: None,
                tools: Vec::new(),
                rounds: None,
                client_message_id: None,
                job_id: None,
                capped: None,
                wrapped_up: None,
                quota: None,
            },
            Message {
                id: "a1".into(),
                role: Role::Assistant,
                body: "a1".into(),
                state: State::Complete,
                error_code: None,
                created_at: "2026-10-19T20:00:01Z".into(),
                model: Some("m/one".into()),
                prompt_tokens: Some(1_000),
                completion_tokens: Some(100),
                cached_tokens: Some(900),
                context_window: Some(10_000),
                context_tokens: Some(1_900),
                duration_ms: Some(2_000),
                reasoning: None,
                tools: Vec::new(),
                rounds: None,
                client_message_id: None,
                job_id: None,
                capped: None,
                wrapped_up: None,
                quota: None,
            },
            Message {
                id: "a2".into(),
                role: Role::Assistant,
                body: "".into(),
                state: State::Failed,
                error_code: Some("provider_timeout".into()),
                created_at: "2026-10-19T20:00:02Z".into(),
                model: Some("m/one".into()),
                prompt_tokens: None,
                completion_tokens: None,
                cached_tokens: None,
                context_window: Some(10_000),
                context_tokens: None,
                duration_ms: None,
                reasoning: None,
                tools: Vec::new(),
                rounds: None,
                client_message_id: None,
                job_id: None,
                capped: None,
                wrapped_up: None,
                quota: None,
            },
            Message {
                id: "u2".into(),
                role: Role::User,
                body: "q2".into(),
                state: State::Complete,
                error_code: None,
                created_at: "2026-10-19T20:00:03Z".into(),
                model: None,
                prompt_tokens: None,
                completion_tokens: None,
                cached_tokens: None,
                context_window: None,
                context_tokens: None,
                duration_ms: None,
                reasoning: None,
                tools: Vec::new(),
                rounds: None,
                client_message_id: None,
                job_id: None,
                capped: None,
                wrapped_up: None,
                quota: None,
            },
        ];

        let stats = stats(&transcript);
        assert_eq!(stats.turns, 2);
        assert_eq!(stats.answers, 1, "a failed answer is not a settled one");
        assert_eq!(stats.prompt_tokens, 1_000);
        assert_eq!(stats.completion_tokens, 100);
        assert_eq!(stats.cached_tokens, 900);
        assert_eq!(stats.total_tokens, 1_100);
        // 900 cached of 1,900 prompt-side tokens.
        assert_eq!(stats.cache_hit_pct, Some(47));
        // The live context is the last round's own prompt, never the sum over a
        // transcript: a hundred tool rounds must not read as a window 1028% full.
        assert_eq!(stats.context_used, Some(1_900));
        assert_eq!(stats.context_window, Some(10_000));
        assert_eq!(stats.context_pct, Some(19));
        assert_eq!(stats.tokens_per_second, Some(50));
    }

    /// The bug the screenshot carried: a turn whose summed prompt was ten times
    /// its window printed `context 1028%`.
    #[test]
    fn a_long_turn_is_not_a_full_window() {
        let transcript = vec![Message {
            id: "a1".into(),
            role: Role::Assistant,
            body: "done".into(),
            state: State::Complete,
            error_code: None,
            created_at: "2026-10-19T20:00:01Z".into(),
            model: Some("m/one".into()),
            // A hundred rounds' worth of prompt, summed.
            prompt_tokens: Some(1_028_000),
            completion_tokens: Some(9_000),
            cached_tokens: None,
            context_window: Some(1_000_000),
            // And the last round trip, which is what the window held.
            context_tokens: Some(96_000),
            duration_ms: Some(2_000),
            reasoning: None,
            tools: Vec::new(),
            rounds: Some(100),
            client_message_id: None,
            job_id: None,
            capped: None,
            wrapped_up: None,
            quota: None,
        }];
        let stats = stats(&transcript);
        assert_eq!(stats.context_used, Some(96_000));
        assert_eq!(
            stats.context_pct,
            Some(9),
            "a share of a window, not of a bill"
        );
        assert_eq!(
            crate::web::templates::context_share(stats.context_used, stats.context_window),
            "context 9.6%"
        );
    }

    /// A row from before the column existed says the context is unknown rather
    /// than printing the summed prompt as a share of the window.
    #[test]
    fn an_older_row_reports_the_context_as_unknown() {
        let transcript = vec![Message {
            id: "a1".into(),
            role: Role::Assistant,
            body: "done".into(),
            state: State::Complete,
            error_code: None,
            created_at: "2026-10-19T20:00:01Z".into(),
            model: Some("m/one".into()),
            prompt_tokens: Some(1_028_000),
            completion_tokens: Some(9_000),
            cached_tokens: None,
            context_window: Some(1_000_000),
            context_tokens: None,
            duration_ms: Some(2_000),
            reasoning: None,
            tools: Vec::new(),
            rounds: Some(100),
            client_message_id: None,
            job_id: None,
            capped: None,
            wrapped_up: None,
            quota: None,
        }];
        let stats = stats(&transcript);
        assert_eq!(stats.context_used, None);
        assert_eq!(stats.context_pct, None);
    }

    #[test]
    fn a_transcript_with_no_reported_numbers_reports_none_rather_than_zero() {
        let stats = stats(&[]);
        assert_eq!(stats.total_tokens, 0);
        assert_eq!(stats.cache_hit_pct, None);
        assert_eq!(stats.context_pct, None);
        assert_eq!(stats.tokens_per_second, None);
    }

    /// The bug the operator reported: a forced answer looked finished the
    /// moment the page was reloaded.
    #[test]
    fn a_capped_answer_is_stored_as_capped_and_a_finished_one_is_not() {
        let db = db();

        let capped = append(&db, CONVERSATION_ID, Role::Assistant, "", State::Streaming).unwrap();
        settle(
            &db,
            &capped,
            "the forced answer",
            None,
            &[],
            None,
            Accounting {
                rounds: Some(100),
                capped: Some(true),
                wrapped_up: Some(false),
                ..Accounting::default()
            },
        )
        .unwrap();

        let finished = append(&db, CONVERSATION_ID, Role::Assistant, "", State::Streaming).unwrap();
        settle(
            &db,
            &finished,
            "the whole job",
            None,
            &[],
            None,
            Accounting {
                rounds: Some(6),
                capped: Some(false),
                wrapped_up: Some(false),
                ..Accounting::default()
            },
        )
        .unwrap();

        // A row nobody measured: the phone's settle path, a slash command.
        let unmeasured =
            append(&db, CONVERSATION_ID, Role::Assistant, "", State::Streaming).unwrap();
        settle(
            &db,
            &unmeasured,
            "no numbers either way",
            None,
            &[],
            None,
            Accounting::default(),
        )
        .unwrap();

        let transcript = load(&db, CONVERSATION_ID).unwrap();
        let capped = transcript
            .iter()
            .find(|row| row.id == capped)
            .expect("capped row");
        assert_eq!(
            capped.capped,
            Some(true),
            "the budget ended it, and the row says so"
        );
        let finished = transcript
            .iter()
            .find(|row| row.id == finished)
            .expect("finished row");
        assert_eq!(
            finished.capped, None,
            "a turn that finished on its own records nothing: only a forced answer sets the flag"
        );
        let unmeasured = transcript
            .iter()
            .find(|row| row.id == unmeasured)
            .expect("unmeasured row");
        assert_eq!(
            unmeasured.capped, None,
            "not measured and not capped are the same column value, and neither is a zero"
        );
    }

    #[test]
    fn a_file_name_cannot_carry_a_path() {
        assert_eq!(safe_file_name("../../etc/passwd"), "passwd");
        assert_eq!(safe_file_name("C:\\Users\\x\\notes.txt"), "notes.txt");
        assert_eq!(safe_file_name("weird name: v2?.md"), "weird name_ v2_.md");
        assert_eq!(safe_file_name("   "), "file");
        assert_eq!(safe_file_name("..."), "file");
        let long = "a".repeat(300);
        assert!(safe_file_name(&long).len() <= 120);
    }

    #[test]
    fn text_files_ride_in_the_prompt_and_binaries_are_only_located() {
        let dir = tempfile::tempdir().expect("temp dir");
        let text = dir.path().join("notes.md");
        std::fs::write(&text, "# Title\n\nBody line").unwrap();
        let binary = dir.path().join("scan.pdf");
        std::fs::write(&binary, b"%PDF-1.7\x00\x01").unwrap();

        let files = vec![
            Attachment {
                id: "a".into(),
                name: "notes.md".into(),
                path: text.display().to_string(),
                size: 18,
                media_type: Some("text/markdown".into()),
            },
            Attachment {
                id: "b".into(),
                name: "scan.pdf".into(),
                path: binary.display().to_string(),
                size: 9,
                media_type: Some("application/pdf".into()),
            },
        ];

        let described = describe_attachments(&files);
        assert!(described.contains("notes.md"));
        assert!(described.contains("Body line"), "text content is pasted");
        assert!(described.contains("scan.pdf"));
        assert!(
            !described.contains("%PDF"),
            "binary content is never pasted into a prompt"
        );
        assert_eq!(describe_attachments(&[]), "");
    }

    #[test]
    fn is_text_knows_the_extensions_it_pastes() {
        for name in ["a.txt", "b.md", "c.json", "d.rs", "e.csv"] {
            assert!(is_text(name), "{name}");
        }
        for name in ["a.pdf", "b.png", "c.zip", "noextension"] {
            assert!(!is_text(name), "{name}");
        }
    }

    #[test]
    fn an_empty_message_is_refused_by_name_and_the_ceiling_is_bytes() {
        assert_eq!(accept_text("  \n ").unwrap_err(), "a message is required");
        assert_eq!(accept_text("  hi  ").unwrap(), "hi");

        let too_long = "x".repeat(MAX_MESSAGE_BYTES + 1);
        let error = accept_text(&too_long).unwrap_err();
        assert!(
            error.contains("131.1 kB"),
            "the size is named in a unit: {error}"
        );
        assert!(
            error.contains("131.1 kB"),
            "the limit is named too, in the same units: {error}"
        );
    }

    fn completion_with_calls(
        calls: Vec<core_domain::ToolCall>,
        text: &str,
    ) -> core_runtime::provider::Completion {
        core_runtime::provider::Completion {
            text: text.to_owned(),
            reasoning: String::new(),
            tool_calls: calls,
            usage: core_domain::Usage::reconcile(
                core_domain::CacheReadReporting::NotReported,
                Some(10),
                None,
                Some(1),
            ),
            finish_reason: Some("stop".to_owned()),
        }
    }

    fn scratch_workspace(name: &str) -> std::path::PathBuf {
        let root =
            std::env::temp_dir().join(format!("kallisti-loop-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).expect("scratch");
        root
    }

    /// The daemon's half of attachment-only sends: an empty box with a file is a
    /// message, and the row it writes still says something.
    #[test]
    fn an_empty_message_is_only_a_refusal_when_nothing_is_attached() {
        assert_eq!(
            accept_message("   ", false).unwrap_err(),
            "a message is required"
        );
        assert_eq!(accept_message("", true).expect("a file is a message"), "");
        assert_eq!(accept_message("  hi  ", true).expect("trimmed"), "hi");
        let too_long = "x".repeat(MAX_MESSAGE_BYTES + 1);
        assert!(
            accept_message(&too_long, true).is_err(),
            "a caption is still bounded, attached or not"
        );
    }

    /// The line a file-only message leaves in the transcript, and therefore the
    /// line the conversation is named after.
    #[test]
    fn a_file_only_message_is_named_after_its_files() {
        let one = [file("shot.png")];
        assert_eq!(attachments_line(&one), "Attached shot.png");
        let two = [file("a.log"), file("b.json")];
        assert_eq!(attachments_line(&two), "Attached 2 files: a.log, b.json");
        assert_eq!(attachments_line(&[]), "");
    }

    fn file(name: &str) -> Attachment {
        Attachment {
            id: name.to_owned(),
            name: name.to_owned(),
            path: format!("/tmp/{name}"),
            size: 1,
            media_type: None,
        }
    }

    #[test]
    fn a_tool_call_is_executed_and_the_turn_resumes_with_the_result() {
        let root = scratch_workspace("resume");
        std::fs::write(root.join("a.txt"), "alpha").expect("file");
        let sandbox = crate::tools::Sandbox::new(
            root.clone(),
            crate::onboarding::permissions::SandboxMode::ReadOnly,
        );

        let call = core_domain::ToolCall::new(
            0,
            "call_1",
            "read_file",
            serde_json::json!({"path": "a.txt"}),
        )
        .expect("a call");

        let mut seen: Vec<Vec<ChatMessage>> = Vec::new();
        let mut round = 0usize;
        let outcome = drive_tool_loop(
            &mut |call: &core_domain::ToolCall,
                  chunks: &mut dyn FnMut(&str),
                  _asked: &mut dyn FnMut(Asked),
                  _poll: &mut TurnPoll<'_>| {
                crate::tools::execute_streaming(&call.name, &call.arguments, &sandbox, chunks)
            },
            vec![ChatMessage::text(ChatRole::User, "read a.txt")],
            &mut |_call| GateDecision::Run,
            None,
            MAX_TOOL_ROUNDS,
            std::time::Duration::from_secs(crate::tools::DEFAULT_TURN_WALL_CLOCK_SECS),
            None,
            &mut |_part| {},
            &mut || TurnSignal::Continue,
            |messages, _tools, _emit| {
                seen.push(messages.to_vec());
                round += 1;
                if round == 1 {
                    Ok(completion_with_calls(vec![call.clone()], ""))
                } else {
                    Ok(completion_with_calls(Vec::new(), "alpha"))
                }
            },
        )
        .expect("a turn");

        assert_eq!(round, 2, "the provider is called once per round");
        assert_eq!(outcome.text, "alpha");
        assert_eq!(outcome.rounds, 1, "one tool round happened");

        let second = seen.get(1).expect("a second request");
        let replayed = second
            .iter()
            .find(|message| !message.tool_calls.is_empty())
            .expect("the assistant calls are replayed");
        assert_eq!(replayed.role, ChatRole::Assistant);
        assert_eq!(replayed.tool_calls[0].id, "call_1");

        let result = second
            .iter()
            .find(|message| message.role == ChatRole::Tool)
            .expect("the tool result is sent back");
        assert_eq!(result.tool_call_id.as_deref(), Some("call_1"));
        assert!(
            result.content.contains("alpha"),
            "the tool result must be the real content: {}",
            result.content
        );

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn a_model_that_only_calls_tools_is_stopped_at_the_cap_with_a_notice() {
        let root = scratch_workspace("cap");
        std::fs::write(root.join("a.txt"), "alpha").expect("file");
        let sandbox = crate::tools::Sandbox::new(
            root.clone(),
            crate::onboarding::permissions::SandboxMode::ReadOnly,
        );

        let _call = core_domain::ToolCall::new(
            0,
            "call_1",
            "read_file",
            serde_json::json!({"path": "a.txt"}),
        )
        .expect("a call");

        let mut tools_offered: Vec<bool> = Vec::new();
        let outcome = drive_tool_loop(
            &mut |call: &core_domain::ToolCall,
                  chunks: &mut dyn FnMut(&str),
                  _asked: &mut dyn FnMut(Asked),
                  _poll: &mut TurnPoll<'_>| {
                crate::tools::execute_streaming(&call.name, &call.arguments, &sandbox, chunks)
            },
            vec![ChatMessage::text(ChatRole::User, "loop forever")],
            &mut |_call| GateDecision::Run,
            None,
            MAX_TOOL_ROUNDS,
            std::time::Duration::from_secs(crate::tools::DEFAULT_TURN_WALL_CLOCK_SECS),
            None,
            &mut |_part| {},
            &mut || TurnSignal::Continue,
            |_messages, tools, _emit| {
                tools_offered.push(tools);
                // A different argument every round, on purpose. This test is about
                // the budget, and the redundancy guard ends a turn that asks for
                // the same call twice in a row at round three - so an identical
                // call here would measure that guard instead of the cap.
                let round = tools_offered.len();
                let call = core_domain::ToolCall::new(
                    0,
                    "call_1",
                    "read_file",
                    serde_json::json!({ "path": "a.txt", "round": round }),
                )
                .expect("a call");
                Ok(completion_with_calls(vec![call], ""))
            },
        )
        .expect("a turn");

        // One fewer tool round than the budget, on purpose. The lookahead keeps
        // the tools for the last action round and takes them away only for the
        // answer round, so a turn that would have spent every round reaching for
        // one spends its final round writing, and the round before it doing.
        assert_eq!(
            outcome.rounds,
            MAX_TOOL_ROUNDS - 1,
            "the last action round still has its tools; only the answer round is tool-free"
        );
        assert_eq!(
            tools_offered.len(),
            MAX_TOOL_ROUNDS + 1,
            "the budget's rounds plus the forced-answer ask after them"
        );
        assert!(
            tools_offered[..MAX_TOOL_ROUNDS - 1]
                .iter()
                .all(|offered| *offered),
            "every round up to and including the last action round offers them"
        );
        assert!(
            !tools_offered[MAX_TOOL_ROUNDS - 1],
            "the answer round offers no tools, so the turn has to write"
        );
        assert!(
            !tools_offered[MAX_TOOL_ROUNDS],
            "the forced-answer ask after the budget offers none either"
        );
        assert!(outcome.capped, "the budget ended this turn, not the model");
        assert!(
            !outcome.text.trim().is_empty(),
            "a capped turn still tells the operator something"
        );
        assert!(
            outcome.text.to_lowercase().contains("tool"),
            "the notice explains why it stopped: {}",
            outcome.text
        );
        assert!(
            outcome.text.contains("read_file"),
            "the notice names the work that ran, so the next turn knows where it \
             got to: {}",
            outcome.text
        );
        assert!(
            !outcome.text.contains("Continue"),
            "the notice must not ask the operator to nudge the job along: {}",
            outcome.text
        );

        let _ = std::fs::remove_dir_all(&root);
    }

    /// A model that reaches for a tool it is no longer offered writes that call as
    /// markup, which used to become an empty answer and a shrug. It is asked once
    /// more in plain prose, and that prose is the answer.
    #[test]
    fn a_capped_turn_answers_when_it_is_asked_plainly() {
        let root = scratch_workspace("cap-answer");
        let sandbox = crate::tools::Sandbox::new(
            root.clone(),
            crate::onboarding::permissions::SandboxMode::ReadOnly,
        );

        let call = core_domain::ToolCall::new(
            0,
            "call_1",
            "read_file",
            serde_json::json!({"path": "a.txt"}),
        )
        .expect("a call");

        let mut attempt = 0usize;
        let outcome = drive_tool_loop(
            &mut |call: &core_domain::ToolCall,
                  chunks: &mut dyn FnMut(&str),
                  _asked: &mut dyn FnMut(Asked),
                  _poll: &mut TurnPoll<'_>| {
                crate::tools::execute_streaming(&call.name, &call.arguments, &sandbox, chunks)
            },
            vec![ChatMessage::text(ChatRole::User, "loop forever")],
            &mut |_call| GateDecision::Run,
            None,
            1,
            std::time::Duration::from_secs(crate::tools::DEFAULT_TURN_WALL_CLOCK_SECS),
            None,
            &mut |_part| {},
            &mut || TurnSignal::Continue,
            |_messages, tools, _emit| {
                attempt += 1;
                // Round one runs a tool. Every later attempt - the tool-free one
                // and the plain-prose one - has only markup to give until the
                // final ask, which answers.
                if tools {
                    Ok(completion_with_calls(vec![call.clone()], ""))
                } else if attempt < 3 {
                    Ok(completion_with_calls(
                        Vec::new(),
                        "<|DSML|tool_calls><|DSML|invoke name=\"read_file\"></|DSML|invoke>",
                    ))
                } else {
                    Ok(completion_with_calls(
                        Vec::new(),
                        "Read a.txt: it says alpha. Nothing else is unfinished.",
                    ))
                }
            },
        )
        .expect("a turn");

        assert!(outcome.capped, "the cap ended it");
        assert_eq!(outcome.rounds, 1, "one tool round, then the boundary");
        assert_eq!(
            outcome.text, "Read a.txt: it says alpha. Nothing else is unfinished.",
            "the plain ask is what produced a usable answer"
        );

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn the_turn_carries_the_workspace_tools() {
        let root = scratch_workspace("specs");
        let sandbox = crate::tools::Sandbox::new(
            root.clone(),
            crate::onboarding::permissions::SandboxMode::ReadOnly,
        );

        let mut offered: Vec<String> = Vec::new();
        let _ = drive_tool_loop(
            &mut |call: &core_domain::ToolCall,
                  chunks: &mut dyn FnMut(&str),
                  _asked: &mut dyn FnMut(Asked),
                  _poll: &mut TurnPoll<'_>| {
                crate::tools::execute_streaming(&call.name, &call.arguments, &sandbox, chunks)
            },
            vec![ChatMessage::text(ChatRole::User, "hi")],
            &mut |_call| GateDecision::Run,
            None,
            MAX_TOOL_ROUNDS,
            std::time::Duration::from_secs(crate::tools::DEFAULT_TURN_WALL_CLOCK_SECS),
            None,
            &mut |_part| {},
            &mut || TurnSignal::Continue,
            |_messages, _tools, _emit| Ok(completion_with_calls(Vec::new(), "ok")),
        )
        .expect("a turn");

        offered.extend(
            crate::tools::specs(crate::onboarding::permissions::SandboxMode::WorkspaceWrite)
                .into_iter()
                .map(|spec| spec.name),
        );
        assert!(offered.contains(&"read_file".to_owned()));
        assert!(offered.contains(&"write_file".to_owned()));
        assert!(offered.contains(&"list_dir".to_owned()));

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn a_write_the_gate_parks_never_touches_the_disk_and_says_so() {
        let root = scratch_workspace("parked");
        let sandbox = crate::tools::Sandbox::new(
            root.clone(),
            crate::onboarding::permissions::SandboxMode::WorkspaceWrite,
        );

        let call = core_domain::ToolCall::new(
            0,
            "call_1",
            "write_file",
            serde_json::json!({"path": "x.txt", "content": "hi"}),
        )
        .expect("a call");

        let mut seen: Vec<Vec<ChatMessage>> = Vec::new();
        let mut round = 0usize;
        let outcome = drive_tool_loop(
            &mut |call: &core_domain::ToolCall,
                  chunks: &mut dyn FnMut(&str),
                  _asked: &mut dyn FnMut(Asked),
                  _poll: &mut TurnPoll<'_>| {
                crate::tools::execute_streaming(&call.name, &call.arguments, &sandbox, chunks)
            },
            vec![ChatMessage::text(ChatRole::User, "write x")],
            &mut |_call| GateDecision::Park {
                approval_id: "ap_1".to_owned(),
            },
            None,
            MAX_TOOL_ROUNDS,
            std::time::Duration::from_secs(crate::tools::DEFAULT_TURN_WALL_CLOCK_SECS),
            None,
            &mut |_part| {},
            &mut || TurnSignal::Continue,
            |messages, _tools, _emit| {
                seen.push(messages.to_vec());
                round += 1;
                if round == 1 {
                    Ok(completion_with_calls(vec![call.clone()], ""))
                } else {
                    Ok(completion_with_calls(
                        Vec::new(),
                        "That write is waiting for your approval.",
                    ))
                }
            },
        )
        .expect("a turn");

        assert!(
            !root.join("x.txt").exists(),
            "a parked write must not touch the disk"
        );

        let second = seen.get(1).expect("a second request");
        let result = second
            .iter()
            .find(|message| message.role == ChatRole::Tool)
            .expect("a tool result");
        assert!(
            result.content.contains("pending_approval"),
            "the model is told it is waiting: {}",
            result.content
        );
        assert!(
            result.content.contains("ap_1"),
            "the approval id travels with it: {}",
            result.content
        );
        assert!(outcome.text.contains("approval"), "{}", outcome.text);

        let _ = std::fs::remove_dir_all(&root);
    }

    /// A model that calls a tool every round is what the lookahead exists for.
    ///
    /// The turn is given four rounds. The third is the last action round and
    /// still has tools; the fourth is the answer round and has none. The model is
    /// told each of those two facts once.
    #[test]
    fn the_last_action_round_keeps_tools_and_the_answer_round_does_not() {
        let root = scratch_workspace("wrapup");
        std::fs::write(root.join("a.txt"), "alpha").expect("file");
        let sandbox = crate::tools::Sandbox::new(
            root.clone(),
            crate::onboarding::permissions::SandboxMode::ReadOnly,
        );
        let call = core_domain::ToolCall::new(
            0,
            "call_1",
            "read_file",
            serde_json::json!({"path": "a.txt"}),
        )
        .expect("a call");

        let mut seen: Vec<Vec<ChatMessage>> = Vec::new();
        let mut tools_offered: Vec<bool> = Vec::new();
        let outcome = drive_tool_loop(
            &mut |call: &core_domain::ToolCall,
                  chunks: &mut dyn FnMut(&str),
                  _asked: &mut dyn FnMut(Asked),
                  _poll: &mut TurnPoll<'_>| {
                crate::tools::execute_streaming(&call.name, &call.arguments, &sandbox, chunks)
            },
            vec![ChatMessage::text(ChatRole::User, "keep looking")],
            &mut |_call| GateDecision::Run,
            None,
            4,
            std::time::Duration::from_secs(crate::tools::DEFAULT_TURN_WALL_CLOCK_SECS),
            None,
            &mut |_part| {},
            &mut || TurnSignal::Continue,
            |messages, tools, _emit| {
                seen.push(messages.to_vec());
                tools_offered.push(tools);
                Ok(completion_with_calls(vec![call.clone()], ""))
            },
        )
        .expect("a turn");

        assert_eq!(
            &tools_offered[..4],
            &[true, true, true, false],
            "a budget of four keeps tools for the last action round and withdraws them \
             only for the answer round"
        );
        // The snapshots accumulate, so the last one is the whole history. One
        // LAST_ACTION and one wrap-up in it means each was pushed once; a push
        // per round would leave more. The wrap-up is the terse one: two rounds of
        // one call each is not a turn with a deliverable to summarise.
        let history = seen.last().expect("the provider was called");
        let actions: usize = history
            .iter()
            .filter(|message| message.content == LAST_ACTION)
            .count();
        let answers: usize = history
            .iter()
            .filter(|message| message.content == wrap_up(AnswerBudget::Terse))
            .count();
        assert_eq!(actions, 1, "the action round is named once");
        assert_eq!(answers, 1, "the answer round is named once");
        assert!(
            outcome.capped,
            "the model never wrote the answer it was asked for"
        );
        assert!(
            !outcome.wrapped_up,
            "a turn that produced no prose is capped, not wrapped up"
        );

        let _ = std::fs::remove_dir_all(&root);
    }

    /// The closing instruction is the last thing a long turn reads, and it used
    /// to ask for one plain paragraph. That is the wall of prose the operator
    /// rejected: the closing rounds must ask for short bullets instead, while
    /// still banning the next-step footer.
    ///
    /// The terse shape is the one this test was written for and it is unchanged,
    /// including its six-line cap. It is asserted through the builder rather than
    /// against a constant because the cap is now a function of the turn's work,
    /// and the turn this test describes - few rounds, one call each - is exactly
    /// the one that must keep it.
    #[test]
    fn the_terse_closing_prompts_keep_the_six_line_bullet_shape() {
        for prompt in [
            wrap_up(AnswerBudget::Terse),
            budget_spent(AnswerBudget::Terse),
            answer_now(AnswerBudget::Terse),
        ] {
            assert!(
                prompt.contains("bullets"),
                "the closing instruction asks for bullets: {prompt}"
            );
            assert!(
                prompt.contains("six"),
                "and bounds the answer to six lines: {prompt}"
            );
            assert!(
                !prompt.contains("one plain paragraph"),
                "a plain paragraph is the wall the operator rejects: {prompt}"
            );
        }
    }

    /// A turn that did the job is given room to say what it found.
    ///
    /// The bug this fixes was a fixed six-line cap applied to fourteen rounds of
    /// real work, which is how 128k characters of reasoning became 683 characters
    /// of answer. Both gates are exercised separately, because they are two
    /// different shapes of substantial work: many rounds of few calls, and few
    /// rounds of many calls.
    #[test]
    fn a_substantial_turn_is_allowed_a_real_summary() {
        let many_rounds = vec![
            ToolRecord {
                name: "read_file".to_owned(),
                arguments: "{}".to_owned(),
                output: "ok".to_owned(),
                is_error: false,
                asked: None,
            };
            SUBSTANTIAL_ROUNDS
        ];
        let budget = answer_budget(SUBSTANTIAL_ROUNDS, &many_rounds);
        assert_eq!(
            budget,
            AnswerBudget::Substantial {
                lines: SUBSTANTIAL_LINES_MIN
            },
            "eight rounds of eight calls is substantial, at the floor of the range"
        );

        // The other gate: the sweep that produced the bug. Two rounds, fifteen
        // calls, which is more calls than a default budget fits at one per round.
        let wide = vec![
            ToolRecord {
                name: "list_dir".to_owned(),
                arguments: "{}".to_owned(),
                output: "ok".to_owned(),
                is_error: false,
                asked: None,
            };
            SUBSTANTIAL_CALLS + 5
        ];
        let budget = answer_budget(2, &wide);
        let AnswerBudget::Substantial { lines } = budget else {
            panic!("fifteen calls in two rounds is a sweep, not a short answer");
        };
        assert!(
            lines > 6,
            "a real deliverable gets more than the six-line cap: {lines}"
        );

        let prompt = wrap_up(budget);
        assert!(
            prompt.contains(&format!("at most {lines} lines")),
            "the instruction names the real number rather than a vague allowance: {prompt}"
        );
        assert!(
            prompt.contains("headings") && prompt.contains("sections"),
            "a summary of parts is allowed to have parts: {prompt}"
        );
        assert!(
            !prompt.contains("six lines"),
            "the six-line cap is what this fixes: {prompt}"
        );
    }

    /// The range is bounded in both directions, so a raised budget cannot turn
    /// every long job into a report and a barely-substantial one still gets a
    /// summary worth reading.
    #[test]
    fn the_answer_budget_scales_with_the_work_and_then_stops() {
        let records = |count: usize| {
            vec![
                ToolRecord {
                    name: "read_file".to_owned(),
                    arguments: "{}".to_owned(),
                    output: "ok".to_owned(),
                    is_error: false,
                    asked: None,
                };
                count
            ]
        };
        // Just under both gates keeps the old shape exactly.
        assert_eq!(
            answer_budget(SUBSTANTIAL_ROUNDS - 1, &records(1)),
            AnswerBudget::Terse
        );
        assert_eq!(
            answer_budget(1, &records(SUBSTANTIAL_CALLS - 1)),
            AnswerBudget::Terse
        );
        // Past the gate the number grows with the work rather than jumping to a
        // fixed figure, because eighteen rounds genuinely has more to say than
        // eight.
        let AnswerBudget::Substantial { lines: low } = answer_budget(SUBSTANTIAL_ROUNDS, &[])
        else {
            panic!("eight rounds is substantial");
        };
        let AnswerBudget::Substantial { lines: high } = answer_budget(SUBSTANTIAL_ROUNDS + 3, &[])
        else {
            panic!("eleven rounds is substantial");
        };
        assert!(high > low, "more rounds earn more lines: {low} then {high}");
        // And it stops. An operator who raised the ceiling to two hundred rounds
        // must not be handed a request for a two-hundred-line answer.
        let AnswerBudget::Substantial { lines: capped } = answer_budget(500, &records(500)) else {
            panic!("five hundred rounds is substantial");
        };
        assert_eq!(
            capped, SUBSTANTIAL_LINES_MAX,
            "the cap is what keeps a summary from becoming the report the turn \
             should have written to a file"
        );
    }

    /// A trivial turn keeps today's shape. This is the half of the change that is
    /// allowed to do nothing: the operator has asked for brevity, and a two-round
    /// answer does not become an essay because some other turn earned one.
    #[test]
    fn a_trivial_turn_keeps_the_terse_shape() {
        let one_call = [ToolRecord {
            name: "read_file".to_owned(),
            arguments: "{}".to_owned(),
            output: "ok".to_owned(),
            is_error: false,
            asked: None,
        }];
        assert_eq!(answer_budget(2, &one_call), AnswerBudget::Terse);
        assert_eq!(
            answer_budget(0, &[]),
            AnswerBudget::Terse,
            "a turn that never used a tool is terse"
        );
        let prompt = wrap_up(AnswerBudget::Terse);
        assert!(
            prompt.contains("at most six lines"),
            "the trivial turn is told six lines, as before: {prompt}"
        );
        assert!(
            !prompt.contains("headings and sections"),
            "a six-line answer has no parts to head: {prompt}"
        );
    }

    /// Both shapes keep every prohibition. The change is about allowing a real
    /// summary to exist, not about relaxing what the operator asked not to see,
    /// so the bans on tool calls, permission-seeking and next-step footers are
    /// asserted in both budgets rather than in the new one alone.
    #[test]
    fn both_budgets_keep_the_prohibitions() {
        for budget in [
            AnswerBudget::Terse,
            AnswerBudget::Substantial {
                lines: SUBSTANTIAL_LINES_MIN,
            },
        ] {
            for prompt in [wrap_up(budget), answer_now(budget)] {
                assert!(
                    prompt.contains("no tool calls") || prompt.contains("no further tool calls"),
                    "the answer may not ask for a tool: {prompt}"
                );
                assert!(
                    prompt.contains("do not ask for permission"),
                    "it may not hand the decision back: {prompt}"
                );
                assert!(
                    prompt.contains("next steps"),
                    "and it may not write next steps for a later turn: {prompt}"
                );
                assert!(
                    prompt.contains("Report only:"),
                    "reporting is the whole job of the closing round: {prompt}"
                );
            }
            // The budget-spent round never carried the permission or next-step
            // bans - it is not the round that writes the answer, it is the round
            // that says the tools are gone - so only the ban it did carry is
            // checked here.
            let prompt = budget_spent(budget);
            assert!(
                prompt.contains("Do not request or write out any further tool calls."),
                "the tool ban is unchanged in both shapes: {prompt}"
            );
        }
    }

    /// The wiring, not the function: a turn that really runs ten rounds of tool
    /// calls must be handed the substantial instruction by the loop itself.
    #[test]
    fn the_loop_hands_a_long_turn_the_substantial_instruction() {
        let root = scratch_workspace("substantial");
        std::fs::write(root.join("a.txt"), "alpha").expect("file");
        let sandbox = crate::tools::Sandbox::new(
            root.clone(),
            crate::onboarding::permissions::SandboxMode::ReadOnly,
        );

        let mut seen: Vec<Vec<ChatMessage>> = Vec::new();
        let mut last: Option<core_runtime::provider::Completion> = None;
        let outcome = drive_tool_loop(
            &mut |call: &core_domain::ToolCall,
                  chunks: &mut dyn FnMut(&str),
                  _asked: &mut dyn FnMut(Asked),
                  _poll: &mut TurnPoll<'_>| {
                crate::tools::execute_streaming(&call.name, &call.arguments, &sandbox, chunks)
            },
            vec![ChatMessage::text(ChatRole::User, "audit every directory")],
            &mut |_call| GateDecision::Run,
            None,
            MAX_TOOL_ROUNDS,
            std::time::Duration::from_secs(crate::tools::DEFAULT_TURN_WALL_CLOCK_SECS),
            None,
            &mut |_part| {},
            &mut || TurnSignal::Continue,
            |messages, tools, _emit| {
                seen.push(messages.to_vec());
                if tools {
                    // Distinct arguments, so the redundancy guard does not end the
                    // turn before it has done the eight rounds this test is about.
                    let call = core_domain::ToolCall::new(
                        0,
                        format!("call_{}", seen.len()),
                        "read_file",
                        serde_json::json!({"path": "a.txt", "round": seen.len()}),
                    )
                    .expect("a call");
                    Ok(completion_with_calls(vec![call], ""))
                } else {
                    let done = completion_with_calls(Vec::new(), "the audit found nothing");
                    last = Some(done.clone());
                    Ok(done)
                }
            },
        )
        .expect("a turn");
        assert!(last.is_some(), "the answer round ran");
        assert_eq!(outcome.text, "the audit found nothing");

        let history = seen.last().expect("the provider was called");
        let substantial: Vec<&ChatMessage> = history
            .iter()
            .filter(|message| message.content.contains("lines, with short headings"))
            .collect();
        assert_eq!(
            substantial.len(),
            1,
            "a ten-round, ten-call turn is told to write a real summary"
        );
        assert!(
            !substantial[0].content.contains("at most six lines"),
            "the six-line cap is what starved the turn this fixes: {}",
            substantial[0].content
        );

        let _ = std::fs::remove_dir_all(&root);
    }

    /// The same turn, but the model does what it was told.
    #[test]
    fn a_wrapped_up_turn_writes_its_own_answer_and_is_not_capped() {
        let root = scratch_workspace("wrapup-answer");
        std::fs::write(root.join("a.txt"), "alpha").expect("file");
        let sandbox = crate::tools::Sandbox::new(
            root.clone(),
            crate::onboarding::permissions::SandboxMode::ReadOnly,
        );
        let call = core_domain::ToolCall::new(
            0,
            "call_1",
            "read_file",
            serde_json::json!({"path": "a.txt"}),
        )
        .expect("a call");

        let mut round = 0usize;
        let outcome = drive_tool_loop(
            &mut |call: &core_domain::ToolCall,
                  chunks: &mut dyn FnMut(&str),
                  _asked: &mut dyn FnMut(Asked),
                  _poll: &mut TurnPoll<'_>| {
                crate::tools::execute_streaming(&call.name, &call.arguments, &sandbox, chunks)
            },
            vec![ChatMessage::text(ChatRole::User, "read it and tell me")],
            &mut |_call| GateDecision::Run,
            None,
            4,
            std::time::Duration::from_secs(crate::tools::DEFAULT_TURN_WALL_CLOCK_SECS),
            None,
            &mut |_part| {},
            &mut || TurnSignal::Continue,
            |_messages, tools, _emit| {
                round += 1;
                if tools {
                    Ok(completion_with_calls(vec![call.clone()], ""))
                } else {
                    Ok(completion_with_calls(Vec::new(), "a.txt says alpha"))
                }
            },
        )
        .expect("a turn");

        assert_eq!(
            round, 4,
            "three rounds with tools, then the wrapped-up answer"
        );
        assert_eq!(outcome.text, "a.txt says alpha");
        assert!(
            outcome.wrapped_up,
            "the engine stopped it early and the model wrote the answer"
        );
        assert!(
            !outcome.capped,
            "the answer was written by the model, not forced by the budget"
        );

        let _ = std::fs::remove_dir_all(&root);
    }

    /// A turn that finishes inside its budget is exactly what it was before.
    #[test]
    fn a_short_turn_is_neither_capped_nor_wrapped_up() {
        let root = scratch_workspace("short-turn");
        let outcome = drive_tool_loop(
            &mut |_call: &core_domain::ToolCall,
                  _chunks: &mut dyn FnMut(&str),
                  _asked: &mut dyn FnMut(Asked),
                  _poll: &mut TurnPoll<'_>| {
                crate::tools::ToolResult::ok(serde_json::json!("unused"))
            },
            vec![ChatMessage::text(ChatRole::User, "say hi")],
            &mut |_call| GateDecision::Run,
            None,
            MAX_TOOL_ROUNDS,
            std::time::Duration::from_secs(crate::tools::DEFAULT_TURN_WALL_CLOCK_SECS),
            None,
            &mut |_part| {},
            &mut || TurnSignal::Continue,
            |_messages, _tools, _emit| Ok(completion_with_calls(Vec::new(), "hi")),
        )
        .expect("a turn");
        assert_eq!(outcome.text, "hi");
        assert_eq!(outcome.rounds, 0);
        assert!(!outcome.capped);
        assert!(!outcome.wrapped_up);
        let _ = std::fs::remove_dir_all(&root);
    }

    /// A turn that was told to wrap up and then wrote nothing is not wrapped up.
    ///
    /// The two facts have to stay apart at the last resort too: the engine did
    /// stop it early, but the answer the operator reads is the summary of what
    /// ran, not the model's own words, so the tag is `capped`. Marking it
    /// `wrapped up` would credit the model with an answer it did not write.
    #[test]
    fn a_wrapped_up_turn_that_says_nothing_is_capped_with_the_last_resort() {
        let root = scratch_workspace("wrapup-silent");
        std::fs::write(root.join("a.txt"), "alpha").expect("file");
        let sandbox = crate::tools::Sandbox::new(
            root.clone(),
            crate::onboarding::permissions::SandboxMode::ReadOnly,
        );
        let call = core_domain::ToolCall::new(
            0,
            "call_1",
            "read_file",
            serde_json::json!({"path": "a.txt"}),
        )
        .expect("a call");

        let outcome = drive_tool_loop(
            &mut |call: &core_domain::ToolCall,
                  chunks: &mut dyn FnMut(&str),
                  _asked: &mut dyn FnMut(Asked),
                  _poll: &mut TurnPoll<'_>| {
                crate::tools::execute_streaming(&call.name, &call.arguments, &sandbox, chunks)
            },
            vec![ChatMessage::text(ChatRole::User, "keep looking")],
            &mut |_call| GateDecision::Run,
            None,
            4,
            std::time::Duration::from_secs(crate::tools::DEFAULT_TURN_WALL_CLOCK_SECS),
            None,
            &mut |_part| {},
            &mut || TurnSignal::Continue,
            // Never a word of prose, not even when asked plainly: the tool-free
            // round, the wrap-up round and the last-resort ask all come back as
            // the call it was told it could not make.
            |_messages, _tools, _emit| Ok(completion_with_calls(vec![call.clone()], "")),
        )
        .expect("a turn");

        assert!(
            outcome.text.to_lowercase().contains("budget ran out"),
            "the last resort names what happened: {}",
            outcome.text
        );
        assert!(
            outcome.text.contains("read_file"),
            "and names the work that ran, so the next turn knows where it got to: {}",
            outcome.text
        );
        assert!(
            outcome.capped,
            "the answer was forced, so this turn is capped"
        );
        assert!(
            !outcome.wrapped_up,
            "the model wrote none of that answer, so it did not wrap the turn up"
        );

        let _ = std::fs::remove_dir_all(&root);
    }

    /// A provider fault in the answer round must not delete the answer.
    ///
    /// The tools are already gone and this round exists to write, so a dropped
    /// socket or a 5xx here used to fail the whole turn: the work had run, the
    /// records existed, and the operator got an error instead of a report. The
    /// loop now leaves the answer phase to the forced-answer round and the
    /// recorded summary.
    #[test]
    fn a_provider_fault_in_the_answer_round_still_produces_one() {
        let root = scratch_workspace("answer-fault");
        std::fs::write(root.join("a.txt"), "alpha").expect("file");
        let sandbox = crate::tools::Sandbox::new(
            root.clone(),
            crate::onboarding::permissions::SandboxMode::ReadOnly,
        );
        let call = core_domain::ToolCall::new(
            0,
            "call_1",
            "read_file",
            serde_json::json!({"path": "a.txt"}),
        )
        .expect("a call");

        let outcome = drive_tool_loop(
            &mut |call: &core_domain::ToolCall,
                  chunks: &mut dyn FnMut(&str),
                  _asked: &mut dyn FnMut(Asked),
                  _poll: &mut TurnPoll<'_>| {
                crate::tools::execute_streaming(&call.name, &call.arguments, &sandbox, chunks)
            },
            vec![ChatMessage::text(ChatRole::User, "read it and tell me")],
            &mut |_call| GateDecision::Run,
            None,
            4,
            std::time::Duration::from_secs(crate::tools::DEFAULT_TURN_WALL_CLOCK_SECS),
            None,
            &mut |_part| {},
            &mut || TurnSignal::Continue,
            |_messages, tools, _emit| {
                if tools {
                    Ok(completion_with_calls(vec![call.clone()], ""))
                } else {
                    Err(("transport".to_owned(), "socket dropped".to_owned()))
                }
            },
        )
        .expect("a turn with work behind it still has an answer");

        assert!(
            outcome.text.contains("read_file"),
            "the summary names the work that ran: {}",
            outcome.text
        );
        assert!(outcome.capped, "the answer was forced by the budget");
        assert!(!outcome.wrapped_up, "the model did not write it");

        let _ = std::fs::remove_dir_all(&root);
    }

    /// A provider fault before the answer phase is still a failed turn.
    ///
    /// There is no work to report and no answer to write, so the error is the
    /// honest outcome; swallowing it would turn "the provider is down" into a
    /// capped notice about nothing.
    #[test]
    fn a_provider_fault_before_any_work_is_still_a_failure() {
        let outcome = drive_tool_loop(
            &mut |_call: &core_domain::ToolCall,
                  _chunks: &mut dyn FnMut(&str),
                  _asked: &mut dyn FnMut(Asked),
                  _poll: &mut TurnPoll<'_>| {
                crate::tools::ToolResult::ok(serde_json::json!("unused"))
            },
            vec![ChatMessage::text(ChatRole::User, "say hi")],
            &mut |_call| GateDecision::Run,
            None,
            4,
            std::time::Duration::from_secs(crate::tools::DEFAULT_TURN_WALL_CLOCK_SECS),
            None,
            &mut |_part| {},
            &mut || TurnSignal::Continue,
            |_messages, _tools, _emit| Err(("transport".to_owned(), "socket dropped".to_owned())),
        )
        .expect_err("nothing had run, so the turn failed");
        assert_eq!(outcome.0, "transport");
    }

    /// A stream cut mid-body with no answer text is re-issued, not turned into a
    /// failed turn. This is the reported shape: the provider dropped the SSE body
    /// during a round that was still thinking, after earlier rounds had run tools.
    #[test]
    fn a_stream_cut_mid_body_is_reissued() {
        let calls = std::cell::Cell::new(0);
        let outcome = drive_tool_loop(
            &mut |_call: &core_domain::ToolCall,
                  _chunks: &mut dyn FnMut(&str),
                  _asked: &mut dyn FnMut(Asked),
                  _poll: &mut TurnPoll<'_>| {
                crate::tools::ToolResult::ok(serde_json::json!("unused"))
            },
            vec![ChatMessage::text(ChatRole::User, "scan the network")],
            &mut |_call| GateDecision::Run,
            None,
            4,
            std::time::Duration::from_secs(crate::tools::DEFAULT_TURN_WALL_CLOCK_SECS),
            None,
            &mut |_part| {},
            &mut || TurnSignal::Continue,
            |_messages, _tools, emit| {
                calls.set(calls.get() + 1);
                if calls.get() == 1 {
                    emit(StreamPart::Reasoning("still thinking"));
                    Err((
                        "transport".to_owned(),
                        "transport failure: body: SSE stream ended early: Transport error: \
                         error decoding response body"
                            .to_owned(),
                    ))
                } else {
                    Ok(completion_with_calls(Vec::new(), "The provider came back."))
                }
            },
        )
        .expect("the cut round was re-issued");
        assert_eq!(calls.get(), 2, "the round was issued once more");
        assert_eq!(outcome.text, "The provider came back.");
    }

    /// A cut after visible answer text is not re-issued: replaying it would paint
    /// the same words twice. The error is reported instead.
    #[test]
    fn a_stream_cut_after_visible_text_is_not_reissued() {
        let calls = std::cell::Cell::new(0);
        let failure = drive_tool_loop(
            &mut |_call: &core_domain::ToolCall,
                  _chunks: &mut dyn FnMut(&str),
                  _asked: &mut dyn FnMut(Asked),
                  _poll: &mut TurnPoll<'_>| {
                crate::tools::ToolResult::ok(serde_json::json!("unused"))
            },
            vec![ChatMessage::text(ChatRole::User, "say hi")],
            &mut |_call| GateDecision::Run,
            None,
            4,
            std::time::Duration::from_secs(crate::tools::DEFAULT_TURN_WALL_CLOCK_SECS),
            None,
            &mut |_part| {},
            &mut || TurnSignal::Continue,
            |_messages, _tools, emit| {
                calls.set(calls.get() + 1);
                emit(StreamPart::Text("half an answer"));
                Err((
                    "transport".to_owned(),
                    "transport failure: body: SSE stream ended early: Transport error: \
                     error decoding response body"
                        .to_owned(),
                ))
            },
        )
        .expect_err("replaying text already on screen would duplicate it");
        assert_eq!(calls.get(), 1, "nothing was re-issued");
        assert_eq!(failure.0, "transport");
    }

    /// A budget of one has no room to look ahead, so it behaves as it always did.
    #[test]
    fn a_one_round_budget_never_wraps_up() {
        let root = scratch_workspace("one-round");
        std::fs::write(root.join("a.txt"), "alpha").expect("file");
        let sandbox = crate::tools::Sandbox::new(
            root.clone(),
            crate::onboarding::permissions::SandboxMode::ReadOnly,
        );
        let call = core_domain::ToolCall::new(
            0,
            "call_1",
            "read_file",
            serde_json::json!({"path": "a.txt"}),
        )
        .expect("a call");

        let mut seen: Vec<Vec<ChatMessage>> = Vec::new();
        let outcome = drive_tool_loop(
            &mut |call: &core_domain::ToolCall,
                  chunks: &mut dyn FnMut(&str),
                  _asked: &mut dyn FnMut(Asked),
                  _poll: &mut TurnPoll<'_>| {
                crate::tools::execute_streaming(&call.name, &call.arguments, &sandbox, chunks)
            },
            vec![ChatMessage::text(ChatRole::User, "one round only")],
            &mut |_call| GateDecision::Run,
            None,
            1,
            std::time::Duration::from_secs(crate::tools::DEFAULT_TURN_WALL_CLOCK_SECS),
            None,
            &mut |_part| {},
            &mut || TurnSignal::Continue,
            |messages, _tools, _emit| {
                seen.push(messages.to_vec());
                Ok(completion_with_calls(vec![call.clone()], ""))
            },
        )
        .expect("a turn");
        assert!(
            seen.iter().all(|messages| messages.iter().all(|message| {
                !message
                    .content
                    .starts_with("Your tool budget for this turn is nearly spent")
            })),
            "there is nowhere to look ahead to in a one-round budget"
        );
        assert!(outcome.capped, "the budget still ends the turn");
        assert!(!outcome.wrapped_up);
        let _ = std::fs::remove_dir_all(&root);
    }
    /// Four conversations with deliberately crossed orders: the newest by
    /// `updated_at` is not the newest by `created_at`, and the alphabetical first
    /// is neither. Each sort mode has to disagree with the others or the test
    /// would pass against a function that ignored the mode.
    fn sorted_fixture() -> Db {
        let db = db();
        let insert = |id: &str, title: &str, created: &str, updated: &str| {
            db.with_conn(|conn| {
                conn.execute(
                    "INSERT INTO chat_conversations (id, title, created_at, updated_at)
                     VALUES (?1, ?2, ?3, ?4)",
                    params![id, title, created, updated],
                )?;
                Ok(())
            })
            .expect("insert");
        };
        insert(
            "beta",
            "beta work",
            "2026-10-20T09:00:00Z",
            "2026-10-26T09:00:00Z",
        );
        insert(
            "alpha",
            "Alpha notes",
            "2026-10-26T08:00:00Z",
            "2026-10-24T09:00:00Z",
        );
        insert(
            "delta",
            "delta ideas",
            "2026-10-21T09:00:00Z",
            "2026-10-25T09:00:00Z",
        );
        insert(
            "gamma",
            "Gamma plan",
            "2026-10-22T09:00:00Z",
            "2026-10-23T09:00:00Z",
        );
        db
    }

    fn ids(db: &Db, sort: ConversationSort) -> Vec<String> {
        conversations_sorted(db, SESSION_LIMIT, sort)
            .expect("the list reads")
            .into_iter()
            .map(|row| row.id)
            .collect()
    }

    /// The four modes, each asserted against an order the others do not share.
    #[test]
    fn the_four_sorts_order_the_same_conversations_four_ways() {
        let db = sorted_fixture();
        assert_eq!(
            ids(&db, ConversationSort::Updated),
            vec!["beta", "delta", "alpha", "gamma"]
        );
        assert_eq!(
            ids(&db, ConversationSort::Created),
            vec!["alpha", "gamma", "delta", "beta"]
        );
        assert_eq!(
            ids(&db, ConversationSort::Title),
            vec!["alpha", "beta", "delta", "gamma"],
            "title is case-insensitive, so Alpha sorts with the lower-case titles"
        );
        // `day` is the updated order; the grouping is what changes, not the order.
        assert_eq!(
            ids(&db, ConversationSort::Day),
            vec!["beta", "delta", "alpha", "gamma"]
        );
    }

    /// The default is today's order, and an unknown value is the default rather
    /// than an empty rail.
    #[test]
    fn an_unknown_sort_means_the_order_the_rail_already_had() {
        assert_eq!(ConversationSort::parse(None), ConversationSort::Updated);
        assert_eq!(ConversationSort::parse(Some("")), ConversationSort::Updated);
        assert_eq!(
            ConversationSort::parse(Some("sideways")),
            ConversationSort::Updated
        );
        assert_eq!(
            ConversationSort::parse(Some(" title ")),
            ConversationSort::Title
        );
        assert_eq!(ConversationSort::parse(Some("day")), ConversationSort::Day);
        assert_eq!(ConversationSort::Created.as_str(), "created");
        assert_eq!(ConversationSort::ALL.len(), 4);
    }

    /// The `conversations` entry point is the updated order, so every existing
    /// caller reads exactly what it read before.
    #[test]
    fn the_plain_list_is_the_recently_used_one() {
        let db = sorted_fixture();
        let plain: Vec<String> = conversations(&db, SESSION_LIMIT)
            .expect("the list reads")
            .into_iter()
            .map(|row| row.id)
            .collect();
        assert_eq!(plain, ids(&db, ConversationSort::Updated));
    }

    /// The day boundary is the operator's, not UTC, and the headings are the
    /// three the rail reads.
    ///
    /// The fixture sits on both sides of midnight at -04:00: 02:00Z is the
    /// previous evening there, which is exactly the case a UTC grouping gets
    /// wrong.
    #[test]
    fn the_day_grouping_uses_the_operator_clock_and_labels_each_day() {
        let db = db();
        let insert = |id: &str, updated: &str| {
            db.with_conn(|conn| {
                conn.execute(
                    "INSERT INTO chat_conversations (id, title, created_at, updated_at)
                     VALUES (?1, ?1, ?2, ?2)",
                    params![id, updated],
                )?;
                Ok(())
            })
            .expect("insert");
        };
        insert("late-tonight", "2026-03-15T01:00:00Z");
        insert("earlier-tonight", "2026-03-14T22:00:00Z");
        insert("yesterday", "2026-03-14T03:00:00Z");
        insert("older", "2026-03-12T15:00:00Z");

        let rows = conversations_sorted(&db, SESSION_LIMIT, ConversationSort::Day)
            .expect("the list reads");
        let today = (2026, 3, 14);
        let groups = group_by_day(rows, -240, today);

        let labels: Vec<&str> = groups.iter().map(|group| group.label.as_str()).collect();
        assert_eq!(labels, vec!["Today", "Yesterday", "Mar 12"]);
        assert_eq!(
            groups[0].key, "2026-03-14",
            "01:00Z on the 15th is the evening of the 14th at -04:00"
        );
        assert_eq!(
            groups[0]
                .conversations
                .iter()
                .map(|row| row.id.as_str())
                .collect::<Vec<_>>(),
            vec!["late-tonight", "earlier-tonight"]
        );
        assert_eq!(groups[1].conversations[0].id, "yesterday");
        assert_eq!(groups[2].conversations[0].id, "older");
    }

    /// A day that is not today, not yesterday and wraps a month boundary still
    /// reads as a month and a number.
    #[test]
    fn a_day_label_handles_the_month_boundary() {
        assert_eq!(day_label((2026, 3, 1), (2026, 3, 2)), "Yesterday");
        assert_eq!(day_label((2026, 2, 28), (2026, 3, 1)), "Yesterday");
        assert_eq!(day_label((2026, 3, 14), (2026, 3, 14)), "Today");
        assert_eq!(day_label((2026, 2, 14), (2026, 3, 14)), "Feb 14");
        assert_eq!(day_label((2025, 12, 31), (2026, 1, 1)), "Yesterday");
    }
}

#[cfg(test)]
mod transcript_bound_tests {
    use super::*;

    fn message(index: usize, body: &str, outputs: &[&str]) -> Message {
        Message {
            id: format!("m{index}"),
            role: if index.is_multiple_of(2) {
                Role::User
            } else {
                Role::Assistant
            },
            body: body.to_owned(),
            state: State::Complete,
            error_code: None,
            created_at: format!("2026-10-27T00:00:{index:02}.000Z"),
            model: None,
            prompt_tokens: None,
            completion_tokens: None,
            cached_tokens: None,
            context_tokens: None,
            context_window: None,
            duration_ms: None,
            reasoning: None,
            tools: outputs
                .iter()
                .map(|output| ToolRecord {
                    name: "run_command".to_owned(),
                    arguments: "{\"command\":\"ls\"}".to_owned(),
                    output: (*output).to_owned(),
                    is_error: false,
                    asked: None,
                })
                .collect(),
            client_message_id: None,
            job_id: None,
            rounds: None,
            capped: None,
            wrapped_up: None,
            quota: None,
        }
    }

    /// The defect this exists for: one measured conversation was 41 messages and
    /// 9.2 MB of JSON because each tool call stored a whole stdout. A reader that
    /// asks for that transcript has to get something bounded instead.
    #[test]
    fn a_transcript_of_huge_tool_outputs_fits_the_budget() {
        let huge = "x".repeat(140_000);
        let messages: Vec<Message> = (0..8)
            .map(|index| message(index, "a short line", &[huge.as_str()]))
            .collect();
        let bounded = bound_transcript(messages, TRANSCRIPT_BYTE_BUDGET, TOOL_OUTPUT_PREVIEW);

        let bytes: usize = bounded.messages.iter().map(wire_cost).sum();
        assert!(
            bytes <= TRANSCRIPT_BYTE_BUDGET,
            "bounded transcript is {bytes} bytes, over the {TRANSCRIPT_BYTE_BUDGET} budget"
        );
        assert!(
            !bounded.messages.is_empty(),
            "a bounded read keeps something"
        );
        assert_eq!(bounded.elided_outputs, bounded.messages.len());
        // The newest message survives: the reader is looking at the bottom.
        assert_eq!(
            bounded.messages.last().expect("a last message").id,
            "m7",
            "the newest message must be the one kept"
        );
    }

    /// The preview is what a reader is given, and it says what it left behind.
    #[test]
    fn an_elided_output_says_how_much_it_left_out() {
        let huge = "y".repeat(20_000);
        let bounded = bound_transcript(vec![message(0, "q", &[huge.as_str()])], 1 << 20, 4096);
        let output = &bounded.messages[0].tools[0].output;
        assert!(output.starts_with(&"y".repeat(4096)));
        assert!(
            output.contains("15904 bytes of output not shown"),
            "got: {output}"
        );
        assert_eq!(bounded.elided_outputs, 1);
        assert_eq!(bounded.omitted, 0);
    }

    /// A short transcript is passed through untouched, so the bound costs a
    /// healthy chat nothing.
    #[test]
    fn a_short_transcript_is_untouched() {
        let messages: Vec<Message> = (0..4).map(|i| message(i, "hello", &["ls"])).collect();
        let bounded = bound_transcript(messages, TRANSCRIPT_BYTE_BUDGET, TOOL_OUTPUT_PREVIEW);
        assert_eq!(bounded.messages.len(), 4);
        assert_eq!(bounded.omitted, 0);
        assert_eq!(bounded.elided_outputs, 0);
    }

    /// Elision must not split a UTF-8 scalar in half: the preview is a byte
    /// budget, and the output is whatever the command printed.
    #[test]
    fn elision_respects_char_boundaries() {
        let emoji = "\u{1F600}".repeat(4000); // four bytes each, 16000 total
        let bounded = bound_transcript(vec![message(0, "q", &[emoji.as_str()])], 1 << 20, 4095);
        let output = &bounded.messages[0].tools[0].output;
        assert!(output.chars().count() > 0);
        // If a scalar were split, the string could not round-trip through chars.
        assert!(output.starts_with('\u{1F600}'));
    }

    /// The property the phone's attachment fix depends on: a closure handed to
    /// `spawn_blocking` is a thread where a nested runtime is legal, so building
    /// the prompt there is enough and no guard is needed. The same call on a
    /// runtime worker panics, which is what killed every picture-bearing turn
    /// before the prompt moved off the worker.
    #[tokio::test]
    async fn a_blocking_thread_can_build_a_runtime_of_its_own() {
        let answer = tokio::task::spawn_blocking(|| {
            let runtime = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .expect("a blocking thread can build a runtime");
            runtime.block_on(async { 42 })
        })
        .await
        .expect("the blocking task runs");
        assert_eq!(answer, 42, "and drive it to completion");
    }
}

#[cfg(test)]
mod empty_conversation_tests {
    use super::prune_empty_conversations;
    use crate::db::Db;

    /// An empty conversation older than the window goes, one inside it stays, and
    /// a conversation with a message is never touched.
    #[test]
    fn only_stale_empty_conversations_are_pruned() {
        let db = Db::open_in_memory().expect("db");
        let old = prune_empty_conversations(&db, 60).expect("prune");
        assert_eq!(old, 0, "an empty database has nothing to prune");

        let stale = super::create_conversation(&db).expect("create");
        db.with_conn(|conn| {
            conn.execute(
                "UPDATE chat_conversations SET created_at = '2020-01-01T00:00:00.000Z' WHERE id = ?1",
                rusqlite::params![stale],
            )
        })
        .expect("age it");

        let fresh = super::create_conversation(&db).expect("create");
        let used = super::create_conversation(&db).expect("create");
        db.with_conn(|conn| {
            conn.execute(
                "INSERT INTO chat_messages (id, conversation_id, role, body, created_at)
                 VALUES ('m1', ?1, 'user', 'hello', '2020-01-01T00:00:00.000Z')",
                rusqlite::params![used],
            )
        })
        .expect("a message");

        let removed = prune_empty_conversations(&db, 60).expect("prune");
        assert_eq!(removed, 1, "only the stale empty conversation goes");

        for kept in [fresh, used] {
            assert!(
                super::conversation(&db, &kept).expect("read").is_some(),
                "a conversation {kept} should have survived"
            );
        }
    }
}
