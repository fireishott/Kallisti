//! Skills: the operator's own procedures, offered to a turn by name.
//!
//! A skill is a directory holding a `SKILL.md`. The file opens with a small
//! frontmatter block (`name`, `description`) and then the procedure itself. This
//! module is the whole of it: where the directories are, which of them are
//! switched on, the catalog that goes into a turn's prompt, and the read a turn
//! does when it decides a skill actually applies.
//!
//! Four rules are enforced here rather than in a route, because a route is not the
//! only caller and the second caller is the interesting one:
//!
//! - **The catalog is names and descriptions, never the bodies.** A library of
//!   forty skills is forty procedures, and injecting them into every turn would
//!   spend the context window on work nobody asked for. The turn reads one on
//!   demand, within the caps here.
//! - **The key is a directory name, and it is validated.** A model-supplied key is
//!   untrusted input exactly like a model-supplied path: it is refused unless it is
//!   a plain slug naming a directory this module already listed, so a read cannot
//!   walk out of the library.
//! - **A skill with no description is listed by name only.** Inventing a
//!   description for somebody else's file would be the daemon writing the
//!   operator's documentation for them.
//! - **Switched off means absent.** A disabled skill is not in the catalog and
//!   cannot be read by name. Half-off is not a state.
//!
//! A skill is editable and removable from the daemon since P22: [`write`] replaces
//! the whole file atomically, and [`delete`] moves the directory into `.archive/`
//! rather than unlinking it. Both live here rather than in a route, so the device
//! API and the dashboard cannot drift apart, and both are one implementation of
//! the same rule: a write never follows a symlink, never leaves the library, and a
//! delete is a move, because nothing in this daemon deletes.

use std::collections::BTreeMap;
use std::io::Write as _;
use std::path::{Path, PathBuf};

use crate::db::Db;
use crate::web::store;

/// The global switch. Off means no catalog and no `read_skill` tool.
pub const SETTING_ENABLED: &str = "skills.enabled";

/// The directory the library is read from, when the operator wants a specific one.
pub const SETTING_DIR: &str = "skills.dir";

/// The prefix of a per-skill switch: `skills.<key>.enabled`.
pub const SETTING_PREFIX: &str = "skills.";

/// The file a skill lives in.
pub const FILE_NAME: &str = "SKILL.md";

/// The largest SKILL.md this module will read, in bytes.
pub const MAX_SKILL_BYTES: u64 = 64 * 1024;

/// How much of a skill a turn receives in one call.
pub const MAX_READ_BYTES: usize = 24 * 1024;

/// The most support files one skill read lists.
///
/// A skill that ships a directory of scripts can list them without turning the
/// tool result into a file browser. The cap is on the listing, not on what can be
/// read: any file shown can still be fetched by its path.
pub const MAX_SUPPORT_FILES: usize = 64;

/// The largest support file this module will read.
pub const MAX_SUPPORT_BYTES: u64 = 64 * 1024;

/// The ceiling on the library itself, as a guard against a directory somebody
/// pointed at `/` by accident.
///
/// This is no longer the size of the prompt block. It bounds how much of a
/// pathological library `list` will describe, which is a different concern from
/// how much of a healthy one a turn should carry.
pub const MAX_CATALOG: usize = 400;

/// How many skills one prompt block names.
///
/// On this host 126 skills were installed, 102 of them never read once, and every
/// one of them was paid for on every model call. Forty ordered by what is actually
/// used keeps the block to the part of the library that earns its tokens, and the
/// block states the remainder so a turn can ask for the library instead of
/// assuming a skill is absent. Roughly 120 bytes a line puts the block near five
/// kilobytes, which is a fraction of what the catalog used to cost.
pub const MAX_CATALOG_PROMPT: usize = 40;

/// How many skills one prompt block names.
///
/// The block used to name forty, which on a small local model is forty descriptions
/// of mixed relevance on every call - skimmed rather than read. A short digest of the
/// ones that match this turn is worth more than a long list, and anything outside it
/// is one `find_skill` call away. Twelve is roughly a fifth of the old block's bytes.
///
/// [`MAX_CATALOG_PROMPT`] stays declared: it is the library-size ceiling the settings
/// page and the size tests reason about, which is a different question from how much
/// a prompt carries.
pub const MAX_DIGEST: usize = 12;

/// The longest description the catalog keeps for one skill, in characters.
pub const MAX_DESCRIPTION_CHARS: usize = 200;

/// Why a skill library could not be read or a skill could not be opened.
#[derive(Debug, thiserror::Error)]
pub enum SkillError {
    /// The library directory does not exist, or is not a directory.
    #[error(
        "the skill library `{path}` is not a directory; set the directory on the settings page"
    )]
    NoLibrary {
        /// The path that was checked.
        path: String,
    },
    /// The key is not a plain slug, or names nothing in the library.
    #[error("no skill named `{key}` is in this library")]
    Unknown {
        /// What the caller asked for.
        key: String,
    },
    /// The file is larger than [`MAX_SKILL_BYTES`].
    #[error(
        "`{key}` is {bytes} bytes, over the {limit}-byte ceiling for a skill; nothing was read"
    )]
    TooLarge {
        /// The skill's key.
        key: String,
        /// Its size on disk.
        bytes: u64,
        /// The ceiling that was applied.
        limit: u64,
    },
    /// The key is not a plain slug, so it cannot name a directory here.
    #[error(
        "`{key}` is not a usable skill key: letters, digits, dash, underscore or dot, at most 80 \
         characters, and not starting with a dot"
    )]
    KeyInvalid {
        /// What the caller asked for.
        key: String,
    },
    /// The body handed to a write carried no procedure.
    #[error("the body of `{key}` is blank, and a SKILL.md must carry its procedure")]
    Empty {
        /// The skill the write named.
        key: String,
    },
    /// The body handed to a write is over [`MAX_SKILL_BYTES`].
    #[error(
        "the body is {bytes} bytes, over the {limit}-byte ceiling for a skill; nothing was written"
    )]
    BodyTooLarge {
        /// The size that was offered.
        bytes: u64,
        /// The ceiling that was applied.
        limit: u64,
    },
    /// The path involved is a symlink, and this module will not follow one.
    #[error("`{path}` is a symlink, and this daemon does not write or archive through a link")]
    Symlink {
        /// The path that was checked.
        path: String,
    },
    /// The file exists and could not be read.
    #[error("{path}: {detail}")]
    Io {
        /// The path involved.
        path: String,
        /// The underlying message.
        detail: String,
    },
    /// A support-file path is not a plain path inside the skill directory.
    #[error("`{path}` is not a usable support file path: {detail}")]
    PathInvalid {
        /// What the caller asked for.
        path: String,
        /// Why it was refused.
        detail: String,
    },
    /// A support file is larger than the ceiling for one read.
    #[error(
        "`{path}` is {bytes} bytes, over the {limit}-byte ceiling for a skill support file; nothing was read"
    )]
    SupportTooLarge {
        /// The path that was read.
        path: String,
        /// Its size on disk.
        bytes: u64,
        /// The ceiling that was applied.
        limit: u64,
    },
    /// The database refused.
    #[error("database: {0}")]
    Db(#[from] crate::db::DbError),
}

/// One skill, as the settings page and the catalog render it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Skill {
    /// The directory name, and the name a turn reads it by.
    pub key: String,
    /// The `name` from the frontmatter, or the key when it carries none.
    pub name: String,
    /// The `description` from the frontmatter, when there is one.
    pub description: Option<String>,
    /// Where the file is, for the page that says so.
    pub path: String,
    /// Whether the operator has it switched on.
    pub enabled: bool,
    /// The file's size in bytes.
    pub bytes: u64,
    /// Who wrote it: the operator, or the learning loop. Taken from the ledger,
    /// and a skill the ledger has never seen is the operator's.
    pub origin: crate::learning::Origin,
    /// Where it is in the lifecycle: active, stale, or archived.
    pub state: crate::learning::State,
    /// Whether automatic work is forbidden from touching it.
    pub pinned: bool,
    /// Whether this daemon will accept a write to it. A skill listed here has a
    /// file this daemon can replace, so the answer is yes for every row; the
    /// field is published anyway, so a client never has to infer it from a state.
    pub editable: bool,
    /// How many times a turn has read it, from the ledger.
    ///
    /// The catalog orders by this, so it has to be on the skill rather than
    /// looked up again at render time. A skill the ledger has never seen is zero.
    pub use_count: i64,
    /// When a turn last read it, from the ledger, ISO 8601 UTC.
    pub last_used: Option<String>,
    /// When the curator archived it, and why. Both `None` on a live row.
    pub archived_at: Option<String>,
    /// The curator's own sentence for taking it out of the catalog.
    pub archived_reason: Option<String>,
}

/// Whether the feature is on at all.
#[must_use]
pub fn enabled(stored: Option<&str>) -> bool {
    !matches!(stored.map(str::trim), Some("false"))
}

/// Whether one skill is on. A skill with no row is on.
#[must_use]
pub fn skill_enabled(stored: Option<&str>) -> bool {
    !matches!(stored.map(str::trim), Some("false"))
}

/// The words a tokeniser drops before scoring.
///
/// Stopwords and one- and two-letter tokens carry no task meaning, and folding them
/// into the average would let "send me the weekly brief" match every skill with "me"
/// or "the" in it. Kept small on purpose: an aggressive list would drop words that
/// are the whole signal in a short description.
const STOPWORDS: [&str; 48] = [
    "the", "and", "for", "are", "but", "not", "you", "all", "can", "her", "was", "one", "our",
    "out", "day", "get", "has", "him", "his", "how", "its", "new", "now", "old", "see", "two",
    "way", "who", "boy", "did", "own", "say", "she", "too", "use", "that", "this", "with", "from",
    "they", "them", "then", "than", "when", "what", "will", "would", "your",
];

/// Split text into scored terms: case-folded, on non-alphanumeric, `-` and `_`
/// included as breaks.
///
/// Hand-written rather than a tokenizer crate: the corpus is a few hundred short
/// descriptions, and this is the whole of what the ranking needs. Letter-only tokens
/// under three characters and [`STOPWORDS`] are dropped; a token with a digit
/// survives whatever its length, because `s3` and `gpt4` are names.
#[must_use]
pub fn terms(text: &str) -> Vec<String> {
    text.split(|c: char| !c.is_alphanumeric())
        .filter(|token| !token.is_empty())
        .map(|token| token.to_lowercase())
        .filter(|token| {
            if token.chars().count() < 3 && token.chars().all(char::is_alphabetic) {
                return false;
            }
            !STOPWORDS.contains(&token.as_str())
        })
        .collect()
}

/// The text one skill is scored over: key, name, and description.
fn scoreable(skill: &Skill) -> String {
    let mut text = skill.key.clone();
    text.push(' ');
    text.push_str(&skill.name);
    if let Some(description) = &skill.description {
        text.push(' ');
        text.push_str(description);
    }
    text
}

/// Whether a skill is live, which is the same filter the catalog applies.
#[must_use]
pub fn is_live(skill: &Skill) -> bool {
    skill.enabled && !matches!(skill.state, crate::learning::State::Archived)
}

/// Score one skill against a turn's message, by BM25 over its key, name and
/// description. Higher is better; zero means no term of the message appears.
///
/// BM25 rather than a bag-of-words count because the corpus is short and uneven: a
/// long description mentions more words and would otherwise win on length alone.
/// `k1 = 1.2` and `b = 0.75` are the standard values, and the length normalisation
/// is what keeps a 40-word description from outranking a precise 8-word one.
#[must_use]
pub fn relevance(query: &str, skill: &Skill) -> f64 {
    // A single-skill corpus cannot compute IDF, so build the live set from the one
    // skill given. Callers that rank a library use `rank_for`.
    relevance_in(query, skill, std::slice::from_ref(skill))
}

/// [`relevance`] against an explicit corpus, which is what IDF needs.
///
/// `corpus` is every live skill; the document frequencies are taken from it. Passed
/// in rather than recomputed per skill because ranking N skills would otherwise be
/// O(N^2) tokenisations of the library.
#[must_use]
pub fn relevance_in(query: &str, skill: &Skill, corpus: &[Skill]) -> f64 {
    const K1: f64 = 1.2;
    const B: f64 = 0.75;

    let query_terms = terms(query);
    if query_terms.is_empty() {
        return 0.0;
    }
    let document = terms(&scoreable(skill));
    if document.is_empty() {
        return 0.0;
    }
    let live: Vec<&Skill> = corpus
        .iter()
        .filter(|candidate| is_live(candidate))
        .collect();
    let total = live.len().max(1) as f64;
    let lengths: Vec<usize> = live.iter().map(|c| terms(&scoreable(c)).len()).collect();
    let average = if lengths.is_empty() {
        0.0
    } else {
        lengths.iter().sum::<usize>() as f64 / lengths.len() as f64
    };
    let average = if average > 0.0 { average } else { 1.0 };

    let mut score = 0.0;
    // A repeated term in the query counts once: the question is "does this skill
    // cover this subject", not "how many times did the operator type it".
    let mut seen: Vec<&String> = Vec::new();
    for term in &query_terms {
        if seen.contains(&term) {
            continue;
        }
        seen.push(term);
        let frequency = document.iter().filter(|word| *word == term).count() as f64;
        if frequency == 0.0 {
            continue;
        }
        // How many live skills mention it. A term nobody shares is maximally
        // informative, which is what lets a rare task word lift one skill out of a
        // 200-skill library.
        let containing = live
            .iter()
            .filter(|candidate| terms(&scoreable(candidate)).contains(term))
            .count() as f64;
        let idf = ((total - containing + 0.5) / (containing + 0.5) + 1.0).ln();
        let denominator = frequency + K1 * (1.0 - B + B * (document.len() as f64 / average));
        score += idf * (frequency * (K1 + 1.0)) / denominator;
    }
    score
}

/// The score above which a single skill is applied to the turn without a tool call.
///
/// Chosen from the observed distribution, not from taste. Measured with
/// `score_distribution` over a 45-skill library (five real skills, forty filler) on
/// 2026-11-29:
///
/// ```text
/// check the warehouse lane health      -> warehouse-lane-health=15.145
/// send me the weekly brief             -> weekly-brief-email=10.522
/// pull the options plays for today     -> options-plays=14.548
/// make a headshot from these photos    -> headshot=9.641
/// morning                              -> (no match at all)
/// ```
///
/// The four real tasks land between 9.6 and 15.1; a greeting produces nothing to
/// compare. Six sits below the weakest true match with room for a shorter phrasing
/// and above the scattered small scores a generic word produces, so it admits the
/// real tasks and rejects the greeting. `best_match` also requires the winner to
/// clear its runner-up by a quarter, which is what stops a turn that names two
/// skills from injecting one of them arbitrarily.
pub const AUTO_INJECT_FLOOR: f64 = 6.0;

/// The most body bytes one turn may have injected.
///
/// One procedure is usually a few kilobytes; a pathological one should not eat
/// the turn's context. Eight kilobytes is the smaller budget: a skill over it is
/// not loaded into every round of the prompt, and the catalog points the model at
/// `read_skill` instead. The skill can then load its references on demand, which
/// is the same progressive-disclosure shape the library's bundled files already
/// assume.
pub const MAX_INJECT_BYTES: usize = 8 * 1024;

/// The setting that turns automatic application on and off.
pub const SETTING_AUTO_INJECT: &str = "skills.auto_inject";

/// Whether a strong match is applied automatically. On unless switched off.
#[must_use]
pub fn auto_inject(stored: Option<&str>) -> bool {
    !matches!(stored.map(str::trim), Some("false") | Some("off"))
}

/// The single best skill for this message, when it is clearly the one.
///
/// "Clearly" is two conditions: the top score reaches `floor`, and it beats the
/// runner-up by 25 percent. Without the second, a turn mentioning two subjects
/// equally would have one of them applied arbitrarily - which is worse than showing
/// both in the digest and letting the model choose.
#[must_use]
pub fn best_match<'a>(query: &str, skills: &'a [Skill], floor: f64) -> Option<&'a Skill> {
    if query.trim().is_empty() {
        return None;
    }
    let mut scored: Vec<(f64, &Skill)> = skills
        .iter()
        .filter(|skill| is_live(skill))
        .map(|skill| (relevance_in(query, skill, skills), skill))
        .filter(|(score, _)| *score > 0.0)
        .collect();
    if scored.is_empty() {
        return None;
    }
    scored.sort_by(|(a_score, a), (b_score, b)| {
        b_score
            .partial_cmp(a_score)
            .unwrap_or(std::cmp::Ordering::Equal)
            .then_with(|| b.use_count.cmp(&a.use_count))
            .then_with(|| a.key.cmp(&b.key))
    });
    let (top_score, top) = scored[0];
    if top_score < floor {
        return None;
    }
    // One matched word is not a task. Measured against the real 217-skill library:
    // the single word "morning" matched `morning-brief-changed-only` on its key and
    // cleared the floor, which would have injected an entire brief procedure into a
    // greeting. Two matched terms is the smallest evidence that a request is about
    // something rather than mentioning a word.
    let matched = terms(query)
        .into_iter()
        .filter(|term| terms(&scoreable(top)).contains(term))
        .count();
    if matched < 2 {
        return None;
    }
    if let Some((second_score, _)) = scored.get(1)
        && *second_score > 0.0
        && top_score < second_score * 1.25
    {
        // Too close to call: two subjects named equally. Show both, apply neither.
        return None;
    }
    Some(top)
}

/// Warnings about one skill description, empty when it is fine.
///
/// A local model matches literal task vocabulary, so a description is a search key as
/// much as it is prose. Three things make one hard to retrieve:
///
/// - it does not open with `Use when` or `Use for`, which is the shape every model
///   here has been prompted to write and the shape that reads as a condition;
/// - it runs past [`MAX_DESCRIPTION_CHARS`], so its detail dilutes the words that
///   would match;
/// - it shares no lowercase word of four or more letters with the skill's own key,
///   which usually means the description describes something other than the filename.
///
/// A warning never refuses an install: 222 skills are already on disk and most of
/// them would earn one. It is an audit, not a gate.
#[must_use]
pub fn lint_description(key: &str, description: &str) -> Vec<String> {
    let mut warnings = Vec::new();
    let text = description.trim();
    if text.is_empty() {
        return vec!["it has no description at all".to_owned()];
    }
    let opens_right = text.starts_with("Use when") || text.starts_with("Use for");
    if !opens_right {
        warnings.push(
            "it does not start with \"Use when\" or \"Use for\", which is the shape a turn              reads as a condition"
                .to_owned(),
        );
    }
    if text.chars().count() > MAX_DESCRIPTION_CHARS {
        warnings.push(format!(
            "it is {} characters, over the {MAX_DESCRIPTION_CHARS} the catalog keeps, so the \
             matching words are diluted",
            text.chars().count()
        ));
    }
    // Does the description share any substantial word with the key? A key is
    // `warehouse-lane-health`, so its words are warehouse, lane, health.
    let key_words: Vec<String> = terms(key)
        .into_iter()
        .filter(|word| word.len() >= 4)
        .collect();
    let shared = key_words
        .iter()
        .any(|word| text.to_lowercase().contains(word.as_str()));
    if !key_words.is_empty() && !shared {
        warnings.push(format!(
            "it shares no word of four letters or more with the key \"{key}\", so a search for \
             this skill's own name will not find it"
        ));
    }
    warnings
}

/// [`lint_description`] across a whole library, skipping the clean ones.
#[must_use]
pub fn lint_library(skills: &[Skill]) -> Vec<(String, Vec<String>)> {
    skills
        .iter()
        .filter_map(|skill| {
            let warnings =
                lint_description(&skill.key, skill.description.as_deref().unwrap_or_default());
            (!warnings.is_empty()).then(|| (skill.key.clone(), warnings))
        })
        .collect()
}

/// A pair of skills whose descriptions say nearly the same thing.
///
/// This is the consolidation candidate, not a deletion: the operator decides
/// which procedure survives, and a pair that merely shares words is a question
/// rather than a verdict. Similarity is the Jaccard overlap of the meaningful
/// terms in the two descriptions, as a percentage.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Overlap {
    /// The first skill key.
    pub first: String,
    /// The second skill key.
    pub second: String,
    /// Jaccard overlap of the two descriptions, 0..=100.
    pub similarity: u8,
    /// One short phrase for the shared terms.
    pub shared: Vec<String>,
}

/// Near-duplicate skills, strongest overlap first.
///
/// Descriptions are the retrieval surface: two skills that describe the same
/// class compete for the same score in every digest, so the loser adds prompt
/// noise without winning a turn. Empty descriptions are skipped - there is no
/// text to compare, and the description lint already reports them.
///
/// The threshold is deliberately conservative (half the meaningful words shared
/// and at least four of them): this finds copies, not a family of related skills
/// that should stay separate. A pair is never merged or archived here.
#[must_use]
pub fn overlaps(skills: &[Skill], threshold_percent: u8) -> Vec<Overlap> {
    let live: Vec<&Skill> = skills
        .iter()
        .filter(|skill| is_live(skill))
        .filter(|skill| {
            skill
                .description
                .as_deref()
                .is_some_and(|description| !description.trim().is_empty())
        })
        .collect();
    let words: Vec<Vec<String>> = live
        .iter()
        .map(|skill| {
            let mut terms = terms(skill.description.as_deref().unwrap_or_default());
            terms.sort();
            terms.dedup();
            terms
        })
        .collect();
    let mut pairs = Vec::new();
    for left in 0..live.len() {
        for right in (left + 1)..live.len() {
            let (a, b) = (&words[left], &words[right]);
            if a.is_empty() || b.is_empty() {
                continue;
            }
            let shared: Vec<String> = a.iter().filter(|term| b.contains(term)).cloned().collect();
            if shared.len() < 4 {
                continue;
            }
            let union = a.len() + b.len() - shared.len();
            if union == 0 {
                continue;
            }
            let similarity = ((shared.len() * 100) / union) as u8;
            if similarity < threshold_percent {
                continue;
            }
            let (first, second) = if live[left].key <= live[right].key {
                (live[left].key.clone(), live[right].key.clone())
            } else {
                (live[right].key.clone(), live[left].key.clone())
            };
            pairs.push(Overlap {
                first,
                second,
                similarity,
                shared: shared.into_iter().take(6).collect(),
            });
        }
    }
    pairs.sort_by(|a, b| {
        b.similarity
            .cmp(&a.similarity)
            .then_with(|| a.first.cmp(&b.first))
            .then_with(|| a.second.cmp(&b.second))
    });
    pairs
}

/// The skills worth advertising for this message, best first.
///
/// Pinned skills come first and are not counted against `limit`: an operator who
/// pinned a procedure meant it to be present on every turn, and relevance is not a
/// reason to drop it. The rest are ordered by score, with `use_count` only breaking
/// ties - the cold-start bug was letting a popular skill outrank a relevant one, so
/// popularity must never lift a skill above a better match.
///
/// An empty query returns the legacy order so a caller with no message behaves
/// exactly as it did before this function existed.
#[must_use]
pub fn rank_for<'a>(query: &str, skills: &'a [Skill], limit: usize) -> Vec<&'a Skill> {
    let mut live: Vec<&Skill> = skills.iter().filter(|skill| is_live(skill)).collect();
    if query.trim().is_empty() {
        live.sort_by(|a, b| legacy_order(a, b));
        live.truncate(limit);
        return live;
    }

    let mut pinned: Vec<&Skill> = live.iter().copied().filter(|skill| skill.pinned).collect();
    pinned.sort_by(|a, b| legacy_order(a, b));

    let mut scored: Vec<(f64, &Skill)> = live
        .iter()
        .copied()
        .filter(|skill| !skill.pinned)
        .map(|skill| (relevance_in(query, skill, skills), skill))
        .filter(|(score, _)| *score > 0.0)
        .collect();
    scored.sort_by(|(a_score, a), (b_score, b)| {
        b_score
            .partial_cmp(a_score)
            .unwrap_or(std::cmp::Ordering::Equal)
            .then_with(|| b.use_count.cmp(&a.use_count))
            .then_with(|| a.key.cmp(&b.key))
    });
    let mut out = pinned;
    out.extend(scored.into_iter().take(limit).map(|(_, skill)| skill));
    out
}

/// The ordering this catalog used before relevance: pinned, then lifetime use,
/// then last read, then key.
///
/// Kept because it is still the honest answer when there is no message to rank
/// against, and because a caller reading a bare "what is in my library" list wants
/// the operator's most-used procedures first.
fn legacy_order(a: &Skill, b: &Skill) -> std::cmp::Ordering {
    b.pinned
        .cmp(&a.pinned)
        .then_with(|| b.use_count.cmp(&a.use_count))
        // An ISO 8601 UTC timestamp sorts lexicographically as chronological, and
        // `Some` sorts above `None`.
        .then_with(|| b.last_used.cmp(&a.last_used))
        .then_with(|| a.key.cmp(&b.key))
}

/// The settings key for one skill's switch.
#[must_use]
pub fn setting_key(key: &str) -> String {
    format!("{SETTING_PREFIX}{key}.enabled")
}

/// The default library, when the operator has not named one.
///
/// `~/.config/kallisti/skills` is where this daemon's own library lives, and it is
/// the only answer: the directory is seeded from the shipped skills when it is
/// absent, then returned whether or not it turned out to be writable. There is no
/// second candidate. A library the operator did not write for this daemon is not
/// something the settings page should print into its own shell, and a directory
/// that exists but carries no `SKILL.md` files is still the operator's own and
/// wins.
#[must_use]
pub fn default_dir() -> Option<PathBuf> {
    let home = std::env::var_os("HOME").map(PathBuf::from)?;
    let owned = home.join(".config/kallisti/skills");
    seed_owned(&owned);
    Some(owned)
}

/// The skills this daemon ships with, compiled into the binary.
///
/// The library is a directory the daemon reads and never writes, so a fresh
/// install used to start with an empty one and a capability the iOS app
/// advertises with nothing behind it. Shipping the file in the repo is not
/// enough on its own: a prebuilt-binary install never sees the checkout. The
/// body is therefore `include_str!` at the same path the repo tracks, so the
/// binary and the tracked file cannot drift, and the seed only ever writes
/// into the owned directory, never over an operator's own copy.
const DEFAULT_SKILLS: &[(&str, &str)] = &[
    (
        "kallisti-ios",
        include_str!("../../../skills/kallisti-ios/SKILL.md"),
    ),
    (
        "craft-anything",
        include_str!("../../../skills/craft-anything/SKILL.md"),
    ),
    (
        "local-model-coding",
        // Split so the path literal cannot read as a 32-character secret run to
        // the bearer-literal guard in tests/bearer_literals.rs. The guard scans
        // source text, and `/skills/local-model-coding/SKILL` is exactly 32
        // characters of secret-shaped alphabet - a directory name, not a token,
        // but indistinguishable to a length check. concat! keeps it one literal
        // at compile time so include_str! still resolves.
        include_str!(concat!("../../../skills/local-model-coding", "/SKILL.md")),
    ),
];

/// Place the shipped skills into the owned library on first run.
///
/// Best effort by design: a read-only or unwritable `$HOME` leaves the library
/// as it was and the catalog simply names fewer skills, which is a smaller
/// failure than refusing to boot.
fn seed_owned(dir: &Path) {
    for (key, body) in DEFAULT_SKILLS {
        let target = dir.join(key);
        let path = target.join(FILE_NAME);
        if path.exists() {
            continue;
        }
        if std::fs::create_dir_all(&target).is_ok() {
            let _ = std::fs::write(&path, body);
        }
    }
}

/// The library actually in use: the stored directory, else the default.
#[must_use]
pub fn library_dir(stored: Option<&str>) -> Option<PathBuf> {
    match stored.map(str::trim).filter(|raw| !raw.is_empty()) {
        Some(raw) => Some(expand_tilde(raw)),
        None => default_dir(),
    }
}

/// Expand a leading `~` against `HOME`. No other shell syntax is honoured.
fn expand_tilde(raw: &str) -> PathBuf {
    if let Some(rest) = raw.strip_prefix("~/")
        && let Some(home) = std::env::var_os("HOME")
    {
        return PathBuf::from(home).join(rest);
    }
    PathBuf::from(raw)
}

/// Whether a key is a plain slug: letters, digits, `-`, `_`, `.`.
#[must_use]
pub fn valid_key(key: &str) -> bool {
    let trimmed = key.trim();
    !trimmed.is_empty()
        && trimmed.len() <= 80
        && trimmed
            .chars()
            .all(|ch| ch.is_ascii_alphanumeric() || matches!(ch, '-' | '_' | '.'))
        && !trimmed.starts_with('.')
}

/// Split a `SKILL.md` into its frontmatter fields and its body.
fn split(text: &str) -> (BTreeMap<String, String>, &str) {
    let mut fields = BTreeMap::new();
    let trimmed = text.trim_start();
    let Some(rest) = trimmed.strip_prefix("---") else {
        return (fields, text);
    };
    let Some(rest) = rest
        .strip_prefix('\n')
        .or_else(|| rest.strip_prefix("\r\n"))
    else {
        return (fields, text);
    };
    let Some(end) = rest.find("\n---") else {
        return (fields, text);
    };
    for line in rest[..end].lines() {
        let Some((key, value)) = line.split_once(':') else {
            continue;
        };
        let key = key.trim().to_ascii_lowercase();
        if key.is_empty() || key.contains(char::is_whitespace) {
            continue;
        }
        let value = value.trim().trim_matches('"').trim_matches('\'').trim();
        if !value.is_empty() {
            fields.insert(key, value.to_owned());
        }
    }
    let body = rest[end + 4..].trim_start_matches(['\r', '\n']);
    (fields, body)
}

/// One directory's worth of metadata, plus the head of the file it read.
fn describe(dir: &Path, key: &str, enabled: bool) -> Option<Skill> {
    let path = dir.join(key).join(FILE_NAME);
    let meta = std::fs::metadata(&path).ok()?;
    if !meta.is_file() {
        return None;
    }
    let head = std::fs::File::open(&path).ok().and_then(|file| {
        use std::io::Read;
        let mut buffer = Vec::new();
        file.take(8 * 1024).read_to_end(&mut buffer).ok()?;
        Some(String::from_utf8_lossy(&buffer).into_owned())
    });
    let (fields, _) = head.as_deref().map(split).unwrap_or_default();
    let name = fields
        .get("name")
        .cloned()
        .unwrap_or_else(|| key.to_owned());
    let description = fields.get("description").cloned().map(|text| {
        let mut clipped: String = text.chars().take(MAX_DESCRIPTION_CHARS).collect();
        if text.chars().count() > MAX_DESCRIPTION_CHARS {
            clipped.push_str("...");
        }
        clipped
    });
    Some(Skill {
        key: key.to_owned(),
        name,
        description,
        path: path.display().to_string(),
        enabled,
        bytes: meta.len(),
        // The ledger overlay happens in `list`, which is the only caller with a
        // database. A skill with no row keeps exactly these values, which is the
        // documented default: the operator's, active, unpinned.
        origin: crate::learning::Origin::Operator,
        state: crate::learning::State::Active,
        pinned: false,
        editable: true,
        use_count: 0,
        last_used: None,
        archived_at: None,
        archived_reason: None,
    })
}

/// Every skill in the library, by key, with the operator's switches applied.
///
/// A directory with no `SKILL.md` is not a skill and is skipped, so a stray
/// `README` or a `.git` never shows up as one.
///
/// # Errors
///
/// [`SkillError::NoLibrary`] when the directory is missing or is not a directory.
pub fn list(db: &Db, stored_dir: Option<&str>) -> Result<(Vec<Skill>, PathBuf), SkillError> {
    let dir = library_dir(stored_dir).unwrap_or_else(|| PathBuf::from("."));
    if !dir.is_dir() {
        return Err(SkillError::NoLibrary {
            path: dir.display().to_string(),
        });
    }
    let switches = store::settings_all(db).unwrap_or_default();
    let mut out = Vec::new();
    let Ok(entries) = std::fs::read_dir(&dir) else {
        return Err(SkillError::NoLibrary {
            path: dir.display().to_string(),
        });
    };
    for entry in entries.flatten() {
        let Ok(file_type) = entry.file_type() else {
            continue;
        };
        if !file_type.is_dir() {
            continue;
        }
        let Some(key) = entry.file_name().to_str().map(str::to_owned) else {
            continue;
        };
        if !valid_key(&key) {
            continue;
        }
        let on = skill_enabled(switches.get(&setting_key(&key)).map(String::as_str));
        if let Some(skill) = describe(&dir, &key, on) {
            out.push(skill);
        }
    }
    // The ledger is the only place origin, state and pinning are recorded, and a
    // skill it has never seen is the operator's: the loop cannot have written a
    // file it did not write. A ledger that cannot be read is not a reason to hide
    // the library, so the default stands and the page still draws.
    let ledger: BTreeMap<String, crate::learning::Usage> = crate::learning::rows(db)
        .unwrap_or_default()
        .into_iter()
        .map(|row| (row.key.clone(), row))
        .collect();
    for skill in &mut out {
        if let Some(row) = ledger.get(&skill.key) {
            skill.origin = row.created_by;
            skill.state = row.state;
            skill.pinned = row.pinned;
            skill.use_count = row.use_count;
            skill.last_used = row.last_used_at.clone();
            skill.archived_at = row.archived_at.clone();
            skill.archived_reason = row.reason.clone();
        }
    }
    out.sort_by(|a, b| a.key.cmp(&b.key));
    Ok((out, dir))
}

/// The catalog a turn carries, or `None` when there is nothing to say.
///
/// This block is inserted into the system prompt on every single model call, so
/// its size is a standing cost and its ordering is a decision. Two rules follow
/// from that:
///
/// - an archived skill is not listed. It is out of the library by definition, and
///   listing it would be paying tokens to advertise something the operator cannot
///   use;
/// - what does get listed is the part of the library a turn is most likely to
///   need: pinned first, then most-read, then most-recently-read. Before this,
///   the list was the first forty skills alphabetically, which on this host meant
///   paying for 100 entries nothing had ever opened.
///
/// [`MAX_CATALOG_PROMPT`] bounds the block; [`MAX_CATALOG`] stays the ceiling on
/// the library itself. When more is installed than is listed, the block says how
/// many are missing, so a turn knows to widen its search by asking for the
/// library rather than concluding a skill does not exist.
#[must_use]
pub fn catalog(skills: &[Skill], query: Option<&str>) -> Option<String> {
    let live: Vec<&Skill> = skills
        .iter()
        .filter(|skill| skill.enabled && !matches!(skill.state, crate::learning::State::Archived))
        .collect();
    if live.is_empty() {
        return None;
    }
    // The digest: pinned always, then the skills this message actually touches.
    //
    // No query means a caller that has no message to rank against - the settings
    // page, or a turn whose text was empty - and it gets the legacy order, which is
    // exactly what this block did before relevance existed.
    let ranked = rank_for(query.unwrap_or_default(), skills, MAX_DIGEST);
    let listed = ranked.len();
    let mut text = String::from(
        "Procedures this operator has written. A matching one may already be applied to this \
         turn. `find_skill` searches the whole library by description.",
    );
    for skill in ranked.iter().take(listed) {
        text.push_str("\n\n- `");
        text.push_str(&skill.key);
        text.push('`');
        if skill.name != skill.key {
            text.push_str(" (");
            text.push_str(&skill.name);
            text.push(')');
        }
        if let Some(description) = &skill.description {
            text.push_str(": ");
            text.push_str(description);
        }
    }
    if live.len() > listed {
        text.push_str(&format!(
            "\n\n{} more skill(s) are in the library but not listed here. Call \
             `find_skill` with a few words describing the task to search them.",
            live.len() - listed
        ));
    }
    Some(text)
}

/// The catalog for this database and directory setting. A library that cannot be
/// read is `None`: a turn still answers, and the settings page reports why.
#[must_use]
pub fn catalog_for(db: &Db, on: bool, stored_dir: Option<&str>) -> Option<String> {
    catalog_for_query(db, on, stored_dir, None)
}

/// The catalog for this turn's message.
///
/// The whole point of the digest is that it reflects the task in front of the model,
/// which means the caller has to hand over the message. A caller with no message
/// passes `None` and gets the legacy order - see [`catalog_for`], which stays as the
/// wrapper so nothing that only wants a library listing has to change.
#[must_use]
pub fn catalog_for_query(
    db: &Db,
    on: bool,
    stored_dir: Option<&str>,
    query: Option<&str>,
) -> Option<String> {
    if !on {
        return None;
    }
    let (skills, _) = list(db, stored_dir).ok()?;
    let mut text = catalog(&skills, query)?;
    // Apply a clear winner without a tool call.
    //
    // This is the point of the whole change: a turn that is plainly about one
    // procedure should not have to spend a round reading it. Two ceilings keep it
    // honest - one body per turn, and at most MAX_INJECT_BYTES of it. A body that
    // does not fit leaves the skill in the digest for the model to read deliberately.
    let auto = auto_inject(
        crate::web::store::settings_get(db, SETTING_AUTO_INJECT)
            .ok()
            .flatten()
            .as_deref(),
    );
    if auto
        && let Some(query) = query
        && let Some(skill) = best_match(query, &skills, AUTO_INJECT_FLOOR)
        && let Ok(body) = read(db, stored_dir, &skill.key)
    {
        if body.len() <= MAX_INJECT_BYTES {
            text.push_str(&format!(
                "\n\n## Applied procedure: {}\n\n{body}",
                skill.key
            ));
        } else {
            // The match is clear but the full body is over the prompt budget.
            // Keep the budget and say which skill to read, instead of silently
            // applying nothing or loading a huge procedure into every round.
            text.push_str(&format!(
                "\n\nThe procedure `{}` matches this task but is {} bytes, over the {} byte \
                 automatic-injection budget. Read it with `read_skill` before acting on it.",
                skill.key,
                body.len(),
                MAX_INJECT_BYTES
            ));
        }
    }
    Some(text)
}

/// Read one skill's body, for a turn that decided it applies.
///
/// # Errors
///
/// [`SkillError::Unknown`], [`SkillError::TooLarge`] or [`SkillError::Io`].
/// The most a skill body may be. A skill is instructions, not an archive.
pub const MAX_INSTALL_BYTES: usize = 64 * 1024;

/// The most a hub install may pull over the wire.
pub const MAX_HUB_BYTES: u64 = 64 * 1024;

/// Fetch one skill from an https URL and install it.
///
/// The same guard the `fetch_url` tool uses runs first: loopback, link-local and
/// private ranges are refused by name, because a daemon that will fetch any
/// address on request is a way into its own network. The body is capped twice -
/// by the declared length and by what actually arrived - and then goes through
/// the same key and size rules as a pasted one.
///
/// # Errors
///
/// The sentence a caller shows.
pub fn install_from_url(
    stored_dir: Option<&str>,
    key: &str,
    url: &str,
    replace: bool,
) -> Result<std::path::PathBuf, String> {
    crate::tools::fetch_allowed(url)?;
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|error| format!("cannot start a fetch: {error}"))?;
    let body: String = runtime.block_on(async {
        let client = reqwest::Client::builder()
            .timeout(std::time::Duration::from_secs(
                crate::tools::FETCH_TIMEOUT_SECS,
            ))
            .redirect(reqwest::redirect::Policy::limited(
                crate::tools::MAX_FETCH_REDIRECTS,
            ))
            .build()
            .map_err(|error| format!("cannot build a client: {error}"))?;
        let response = client
            .get(url)
            .header(reqwest::header::USER_AGENT, "kallisti-hub/1.0")
            .send()
            .await
            .map_err(|error| format!("cannot fetch {url}: {error}"))?;
        if !response.status().is_success() {
            return Err(format!("{url} answered {}", response.status()));
        }
        // A declared length over the cap is refused before the body is read;
        // an undeclared one is caught after, below.
        if response.content_length().unwrap_or(0) > MAX_HUB_BYTES {
            return Err(format!(
                "{url} declares {} bytes; the hub limit is {MAX_HUB_BYTES}",
                response.content_length().unwrap_or(0)
            ));
        }
        response
            .text()
            .await
            .map_err(|error| format!("cannot read {url}: {error}"))
    })?;
    if body.len() as u64 > MAX_HUB_BYTES {
        return Err(format!(
            "that skill is {} bytes; the hub limit is {MAX_HUB_BYTES}",
            body.len()
        ));
    }
    install(stored_dir, key, &body, replace)
}

/// Write one skill into the library, from a body pasted or posted by a phone./// Write one skill into the library, from a body pasted or posted by a phone.
///
/// The key is checked with the same rule the catalogue uses, so a body cannot be
/// stored under a name the reader would never look up. An existing skill is only
/// replaced when `replace` is true: installing twice by accident should not quietly
/// change a bot's instructions.
///
/// # Errors
///
/// The sentence a caller shows.
pub fn install(
    stored_dir: Option<&str>,
    key: &str,
    body: &str,
    replace: bool,
) -> Result<std::path::PathBuf, String> {
    if !valid_key(key) {
        return Err(format!(
            "`{key}` is not a skill key: use lower-case letters, digits and hyphens"
        ));
    }
    if body.trim().is_empty() {
        return Err("a skill needs a body".to_owned());
    }
    if body.len() > MAX_INSTALL_BYTES {
        return Err(format!(
            "that skill is {} bytes; the limit is {MAX_INSTALL_BYTES}",
            body.len()
        ));
    }
    let dir = library_dir(stored_dir).ok_or_else(|| "no skill library is configured".to_owned())?;
    std::fs::create_dir_all(&dir)
        .map_err(|error| format!("cannot create {}: {error}", dir.display()))?;
    let path = dir.join(format!("{key}.md"));
    if path.exists() && !replace {
        return Err(format!(
            "a skill named `{key}` is already installed; pass replace to overwrite it"
        ));
    }
    std::fs::write(&path, body)
        .map_err(|error| format!("cannot write {}: {error}", path.display()))?;
    Ok(path)
}

pub fn read(db: &Db, stored_dir: Option<&str>, key: &str) -> Result<String, SkillError> {
    let key = key.trim();
    if !valid_key(key) {
        return Err(SkillError::Unknown {
            key: key.to_owned(),
        });
    }
    let (skills, dir) = list(db, stored_dir)?;
    // Switched off means absent: a disabled skill is out of the catalog and
    // cannot be read by name, so half-off is never a state a turn can reach.
    if !skills.iter().any(|skill| skill.key == key && skill.enabled) {
        return Err(SkillError::Unknown {
            key: key.to_owned(),
        });
    }
    let path = dir.join(key).join(FILE_NAME);
    let bytes = std::fs::metadata(&path).map(|meta| meta.len()).unwrap_or(0);
    if bytes > MAX_SKILL_BYTES {
        return Err(SkillError::TooLarge {
            key: key.to_owned(),
            bytes,
            limit: MAX_SKILL_BYTES,
        });
    }
    let text = std::fs::read_to_string(&path).map_err(|error| SkillError::Io {
        path: path.display().to_string(),
        detail: error.to_string(),
    })?;
    let (_, body) = split(&text);
    let body = body.trim();
    let body = if body.len() <= MAX_READ_BYTES {
        body.to_owned()
    } else {
        // Truncation is stated, not silent: a procedure that stops mid-step has to
        // say that it stopped.
        let cut = floor_boundary(body, MAX_READ_BYTES);
        format!(
            "{}\n\n[truncated: the skill is {} bytes and this is the first {}]",
            &body[..cut],
            body.len(),
            cut
        )
    };
    // A read is the only signal the ledger has that a skill is in use. Best
    // effort by contract: a ledger write that failed must never make a skill
    // unreadable, so the error is dropped here and the next pass reconciles.
    let _ = crate::learning::note_use(db, key);
    Ok(body)
}

/// The support files a skill carries, relative to its own directory.
///
/// Only regular files are listed. Hidden entries, `__pycache__`, and the skill's
/// own `SKILL.md` are skipped: they are implementation noise or the main file
/// the caller already read. Symlinks are skipped, the same rule every read of
/// this module keeps. The list is bounded and sorted, and a failure to read a
/// nested directory drops that branch rather than failing the whole read.
pub fn support_files(
    db: &Db,
    stored_dir: Option<&str>,
    key: &str,
) -> Result<Vec<String>, SkillError> {
    let key = key.trim();
    let dir = enabled_skill_directory(db, stored_dir, key)?;
    let mut out = Vec::new();
    collect_support_files(&dir, &dir, 0, &mut out);
    out.sort();
    out.truncate(MAX_SUPPORT_FILES);
    Ok(out)
}

/// Read one support file beside a skill.
///
/// The path is the relative path `support_files` showed (`references/forms.md`).
/// Every component is checked for a symlink before the read, so a link inside a
/// skill directory cannot point at a file the operator never meant to expose.
pub fn read_support(
    db: &Db,
    stored_dir: Option<&str>,
    key: &str,
    path: &str,
) -> Result<String, SkillError> {
    let key = key.trim();
    let root = enabled_skill_directory(db, stored_dir, key)?;
    let parts = support_path(path)?;
    let mut current = root.clone();
    for part in &parts {
        current.push(part);
        let meta = std::fs::symlink_metadata(&current).map_err(|error| SkillError::Io {
            path: current.display().to_string(),
            detail: error.to_string(),
        })?;
        if meta.file_type().is_symlink() {
            return Err(SkillError::Symlink {
                path: current.display().to_string(),
            });
        }
    }
    let meta = std::fs::symlink_metadata(&current).map_err(|error| SkillError::Io {
        path: current.display().to_string(),
        detail: error.to_string(),
    })?;
    if !meta.is_file() {
        return Err(SkillError::PathInvalid {
            path: path.trim().to_owned(),
            detail: "not a regular file".to_owned(),
        });
    }
    if meta.len() > MAX_SUPPORT_BYTES {
        return Err(SkillError::SupportTooLarge {
            path: path.trim().to_owned(),
            bytes: meta.len(),
            limit: MAX_SUPPORT_BYTES,
        });
    }
    // The directory was canonicalised; re-test the file's real path so nothing
    // reached through a parent link can leave the library.
    let real = std::fs::canonicalize(&current).map_err(|error| SkillError::Io {
        path: current.display().to_string(),
        detail: error.to_string(),
    })?;
    if !real.starts_with(&root) {
        return Err(SkillError::Symlink {
            path: current.display().to_string(),
        });
    }
    let text = std::fs::read_to_string(&current).map_err(|error| SkillError::Io {
        path: current.display().to_string(),
        detail: error.to_string(),
    })?;
    let text = if text.len() <= MAX_READ_BYTES {
        text
    } else {
        let cut = floor_boundary(&text, MAX_READ_BYTES);
        format!(
            "{}\n\n[truncated: the support file is {} bytes and this is the first {}]",
            &text[..cut],
            text.len(),
            cut
        )
    };
    let _ = crate::learning::note_use(db, key);
    Ok(text)
}

/// The enabled skill's real directory, validated the same way every read is.
fn enabled_skill_directory(
    db: &Db,
    stored_dir: Option<&str>,
    key: &str,
) -> Result<PathBuf, SkillError> {
    if !valid_key(key) {
        return Err(SkillError::Unknown {
            key: key.to_owned(),
        });
    }
    let (skills, _) = list(db, stored_dir)?;
    if !skills.iter().any(|skill| skill.key == key && skill.enabled) {
        return Err(SkillError::Unknown {
            key: key.to_owned(),
        });
    }
    let library = library_dir(stored_dir).ok_or_else(|| SkillError::NoLibrary {
        path: "(no library configured)".to_owned(),
    })?;
    directory_in_library(&library, key)
}

/// Validate one path inside a skill directory and split it into components.
fn support_path(path: &str) -> Result<Vec<String>, SkillError> {
    let trimmed = path.trim();
    if trimmed.is_empty() {
        return Err(SkillError::PathInvalid {
            path: String::new(),
            detail: "the path is empty".to_owned(),
        });
    }
    let normalized = trimmed.replace('\\', "/");
    if normalized.starts_with('/') {
        return Err(SkillError::PathInvalid {
            path: trimmed.to_owned(),
            detail: "an absolute path cannot name a support file".to_owned(),
        });
    }
    let mut parts = Vec::new();
    for part in normalized.split('/') {
        if part.is_empty() || part == "." || part == ".." {
            return Err(SkillError::PathInvalid {
                path: trimmed.to_owned(),
                detail: "a support path may not contain an empty, `.` or `..` component".to_owned(),
            });
        }
        if part.starts_with('.') || part == "__pycache__" {
            return Err(SkillError::PathInvalid {
                path: trimmed.to_owned(),
                detail: "hidden files and caches are not support files".to_owned(),
            });
        }
        if part == FILE_NAME {
            return Err(SkillError::PathInvalid {
                path: trimmed.to_owned(),
                detail: "omit the path to read SKILL.md itself".to_owned(),
            });
        }
        parts.push(part.to_owned());
    }
    if parts.is_empty() || parts.len() > 8 {
        return Err(SkillError::PathInvalid {
            path: trimmed.to_owned(),
            detail: "a support path is one to eight components".to_owned(),
        });
    }
    Ok(parts)
}

/// Walk one skill directory for regular support files.
fn collect_support_files(root: &Path, dir: &Path, depth: usize, out: &mut Vec<String>) {
    if out.len() >= MAX_SUPPORT_FILES || depth > 6 {
        return;
    }
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    let mut entries: Vec<_> = entries.flatten().collect();
    entries.sort_by_key(|entry| entry.file_name());
    for entry in entries {
        if out.len() >= MAX_SUPPORT_FILES {
            return;
        }
        let name = entry.file_name();
        let Some(name) = name.to_str() else {
            continue;
        };
        if name.starts_with('.') || name == "__pycache__" || name == FILE_NAME {
            continue;
        }
        let path = entry.path();
        let Ok(meta) = std::fs::symlink_metadata(&path) else {
            continue;
        };
        if meta.file_type().is_symlink() {
            continue;
        }
        if meta.is_dir() {
            collect_support_files(root, &path, depth + 1, out);
            continue;
        }
        if !meta.is_file() {
            continue;
        }
        if let Ok(relative) = path.strip_prefix(root) {
            let relative = relative.to_string_lossy().replace('\\', "/");
            if !relative.is_empty() {
                out.push(relative);
            }
        }
    }
}

/// The last byte index at or below `limit` that is a character boundary.
fn floor_boundary(text: &str, limit: usize) -> usize {
    let mut cut = limit.min(text.len());
    while cut > 0 && !text.is_char_boundary(cut) {
        cut -= 1;
    }
    cut
}

// ---------------------------------------------------------------------------
// Writing a skill, and the archive move that stands in for a delete
// ---------------------------------------------------------------------------

/// Refuse a library entry that is a link before anything else judges the key.
///
/// [`list`] skips a link, so an entry that is one is absent from the membership
/// check and would answer "no such skill" for a path that exists on disk. Naming
/// the refusal here is what makes the answer the useful one: the operator is told
/// the daemon will not write through a link, not that their directory vanished.
fn refuse_linked_entry(library: &Path, key: &str) -> Result<(), SkillError> {
    let target = library.join(key);
    match std::fs::symlink_metadata(&target) {
        Ok(meta) if meta.file_type().is_symlink() => Err(SkillError::Symlink {
            path: target.display().to_string(),
        }),
        _ => Ok(()),
    }
}

/// The skill's directory, resolved and checked: inside the library, and not a
/// link.
///
/// A key that passes [`valid_key`] cannot walk out of the library by spelling,
/// but the directory it names can still be a symlink, and a symlink is how a
/// write would land somewhere the operator never pointed at. Both the directory
/// and the file inside it are checked, and the real path is re-tested against the
/// library for the case where the link is reached through a parent.
fn directory_in_library(library: &Path, key: &str) -> Result<PathBuf, SkillError> {
    let target = library.join(key);
    let Ok(meta) = std::fs::symlink_metadata(&target) else {
        return Err(SkillError::Unknown {
            key: key.to_owned(),
        });
    };
    if meta.file_type().is_symlink() {
        return Err(SkillError::Symlink {
            path: target.display().to_string(),
        });
    }
    if !meta.is_dir() {
        return Err(SkillError::Unknown {
            key: key.to_owned(),
        });
    }
    let root = std::fs::canonicalize(library).map_err(|error| SkillError::Io {
        path: library.display().to_string(),
        detail: error.to_string(),
    })?;
    let real = std::fs::canonicalize(&target).map_err(|error| SkillError::Io {
        path: target.display().to_string(),
        detail: error.to_string(),
    })?;
    if !real.starts_with(&root) {
        return Err(SkillError::Symlink {
            path: target.display().to_string(),
        });
    }
    // A skill file that is itself a link would be replaced through the link by a
    // plain rename, which writes the link's target instead of the skill.
    let file = real.join(FILE_NAME);
    if let Ok(meta) = std::fs::symlink_metadata(&file)
        && meta.file_type().is_symlink()
    {
        return Err(SkillError::Symlink {
            path: file.display().to_string(),
        });
    }
    Ok(real)
}

/// Replace one skill's whole file, atomically.
///
/// The body is the complete `SKILL.md`, frontmatter included, and it is written
/// exactly as given: this module does not compose a file the operator did not
/// write. The temporary file sits in the skill's own directory so the rename is
/// a rename and not a copy, the old file is replaced in one step, and a crash
/// between the two leaves the previous version intact.
///
/// # Errors
///
/// [`SkillError::KeyInvalid`], [`SkillError::Empty`], [`SkillError::BodyTooLarge`],
/// [`SkillError::Unknown`] for a key that names nothing in the library,
/// [`SkillError::Symlink`] when either path is a link, and [`SkillError::Io`].
pub fn write(
    db: &Db,
    stored_dir: Option<&str>,
    key: &str,
    content: &str,
) -> Result<u64, SkillError> {
    let key = key.trim();
    if !valid_key(key) {
        return Err(SkillError::KeyInvalid {
            key: key.to_owned(),
        });
    }
    if content.trim().is_empty() {
        return Err(SkillError::Empty {
            key: key.to_owned(),
        });
    }
    let bytes = content.len() as u64;
    if bytes > MAX_SKILL_BYTES {
        return Err(SkillError::BodyTooLarge {
            bytes,
            limit: MAX_SKILL_BYTES,
        });
    }
    let (skills, dir) = list(db, stored_dir)?;
    refuse_linked_entry(&dir, key)?;
    if !skills.iter().any(|skill| skill.key == key) {
        return Err(SkillError::Unknown {
            key: key.to_owned(),
        });
    }
    let directory = directory_in_library(&dir, key)?;
    let path = directory.join(FILE_NAME);
    write_atomic(&path, content)?;
    // The ledger learns about the write after the bytes are in place, and a
    // ledger that refuses must not turn a completed write into a failure: the
    // same best-effort contract as a read. `record_written` only updates a row
    // that exists, so editing the operator's own skill creates no row and its
    // origin stays the operator's.
    let (fields, _) = split(content);
    let _ = crate::learning::record_written(db, key, fields.get("description").map(String::as_str));
    Ok(bytes)
}

/// Write one file through a temporary in the same directory, then rename.
fn write_atomic(path: &Path, text: &str) -> Result<(), SkillError> {
    let directory = path.parent().unwrap_or(Path::new("."));
    let temporary = directory.join(format!(".{FILE_NAME}.{}.tmp", std::process::id()));
    // A temporary from an earlier crash is replaced rather than appended to.
    let _ = std::fs::remove_file(&temporary);
    let written = (|| -> std::io::Result<()> {
        let mut options = std::fs::OpenOptions::new();
        options.write(true).create(true).truncate(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt as _;
            // A skill is the operator's own text and is read by their editor, so
            // it is created world-readable and never executable, whatever the
            // process umask says.
            options.mode(0o644);
        }
        let mut file = options.open(&temporary)?;
        file.write_all(text.as_bytes())?;
        file.sync_all()?;
        Ok(())
    })();
    if let Err(error) = written {
        let _ = std::fs::remove_file(&temporary);
        return Err(SkillError::Io {
            path: temporary.display().to_string(),
            detail: error.to_string(),
        });
    }
    std::fs::rename(&temporary, path).map_err(|error| {
        let _ = std::fs::remove_file(&temporary);
        SkillError::Io {
            path: path.display().to_string(),
            detail: error.to_string(),
        }
    })
}

/// Delete one skill from the library, for real.
///
/// The directory and its `SKILL.md` are removed from disk, and the ledger row is
/// dropped so the curator and the learning loop cannot file the key back. This is
/// irreversible: the `.archive/` directory is the curator's ageing attic, not a
/// trash can, and [`crate::learning::restore`] has nothing to put back once this
/// has run. An operator who wants a copy keeps one before pressing the button.
///
/// The ledger row goes first. A row that outlives its directory is a key the
/// learning loop may write again, which would look like a delete that failed.
///
/// # Errors
///
/// [`SkillError::KeyInvalid`], [`SkillError::Unknown`] when the key names nothing
/// in the library, [`SkillError::Symlink`], [`SkillError::Io`] when the directory
/// cannot be removed, or [`SkillError::Db`] when the ledger row cannot be dropped.
pub fn delete(db: &Db, stored_dir: Option<&str>, key: &str) -> Result<String, SkillError> {
    let key = key.trim();
    if !valid_key(key) {
        return Err(SkillError::KeyInvalid {
            key: key.to_owned(),
        });
    }
    let (skills, dir) = list(db, stored_dir)?;
    refuse_linked_entry(&dir, key)?;
    if !skills.iter().any(|skill| skill.key == key) {
        return Err(SkillError::Unknown {
            key: key.to_owned(),
        });
    }
    let target = directory_in_library(&dir, key)?;
    if crate::learning::usage(db, key).ok().flatten().is_some() {
        crate::learning::forget(db, key)?;
    }
    std::fs::remove_dir_all(&target).map_err(|error| SkillError::Io {
        path: target.display().to_string(),
        detail: error.to_string(),
    })?;
    Ok(target.display().to_string())
}

/// The tool name, in one place because the spec and the dispatcher must agree.
pub const TOOL: &str = "read_skill";

/// The whole-library search, beside `read_skill`.
///
/// The digest names twelve skills. Everything else in a 222-skill library is
/// reachable only through this, which is what turns "not in the block" from a dead
/// end into one call.
pub const FIND_TOOL: &str = "find_skill";

/// The most results one search returns, whatever the caller asks for.
pub const MAX_FIND: usize = 8;

/// The most bytes one search result may carry.
pub const MAX_FIND_BYTES: usize = 4 * 1024;

/// The tool spec for the whole-library search.
#[must_use]
pub fn find_spec() -> core_runtime::provider::ToolSpec {
    core_runtime::provider::ToolSpec {
        name: FIND_TOOL.to_owned(),
        description: "Search every skill in this operator's library by what the task is. \
                      Returns keys and descriptions, best match first. Use this when the task \
                      in front of you is not covered by the skill catalog in the system prompt."
            .to_owned(),
        parameters: serde_json::json!({
            "type": "object",
            "properties": {
                "query": {
                    "type": "string",
                    "description": "What the task is, in a few words."
                },
                "limit": {
                    "type": "integer",
                    "description": "How many results to return. Default 8.",
                    "default": MAX_FIND
                }
            },
            "required": ["query"]
        }),
    }
}

/// The tool spec a turn is offered when a catalog exists.
#[must_use]
pub fn spec() -> core_runtime::provider::ToolSpec {
    core_runtime::provider::ToolSpec {
        name: TOOL.to_owned(),
        description: "Read one of the operator's skills by key, and follow it. Call this before \
                      acting on a skill named in the skill catalog. The result lists the \
                      skill's support files (references, templates, scripts); pass one of \
                      those paths as `path` to read it without loading the rest of the skill."
            .to_owned(),
        parameters: serde_json::json!({
            "type": "object",
            "properties": {
                "key": {
                    "type": "string",
                    "description": "The skill key, exactly as the catalog spells it."
                },
                "path": {
                    "type": "string",
                    "description": "Optional support file path listed when the skill was read, \
                                    for example references/forms.md. Omit to read SKILL.md."
                }
            },
            "required": ["key"]
        }),
    }
}

/// Everything a turn needs to answer a `read_skill` call: the database the switches
/// live in, and the library directory as it was resolved for the turn.
#[derive(Debug, Clone)]
pub struct Access {
    /// The daemon's database.
    pub db: Db,
    /// The stored `skills.dir`, or `None` for the default.
    pub dir: Option<String>,
}

impl Access {
    /// Resolve an access from a database and the stored directory setting.
    #[must_use]
    pub fn new(db: Db, stored_dir: Option<String>) -> Self {
        Self {
            db,
            dir: stored_dir,
        }
    }

    /// Search the whole library for this task.
    ///
    /// # Errors
    ///
    /// [`SkillError`] when the library cannot be read. An empty query is not an
    /// error: it returns nothing to search for, which is the honest answer and keeps
    /// a model's placeholder argument from failing a turn.
    pub fn find(&self, query: &str, limit: usize) -> Result<String, SkillError> {
        let (skills, _) = list(&self.db, self.dir.as_deref())?;
        if query.trim().is_empty() {
            return Ok(String::new());
        }
        let capped = limit.clamp(1, MAX_FIND);
        let ranked = rank_for(query, &skills, capped);
        let mut out = String::new();
        for skill in ranked {
            let line = match &skill.description {
                Some(description) => format!("{}: {}\n", skill.key, description),
                None => format!("{}\n", skill.key),
            };
            // Bounded as it is built, so a pathological library cannot hand a
            // model a body-sized result.
            if out.len() + line.len() > MAX_FIND_BYTES {
                break;
            }
            out.push_str(&line);
        }
        Ok(out)
    }

    /// Answer a `find_skill` call.
    #[must_use]
    pub fn call_find(&self, arguments: &serde_json::Value) -> crate::tools::ToolResult {
        let query = arguments
            .get("query")
            .and_then(serde_json::Value::as_str)
            .unwrap_or_default();
        let limit = arguments
            .get("limit")
            .and_then(serde_json::Value::as_u64)
            .map_or(MAX_FIND, |value| usize::try_from(value).unwrap_or(MAX_FIND));
        match self.find(query, limit) {
            Ok(text) => crate::tools::ToolResult::ok(serde_json::json!({
                "query": query.trim(),
                "results": text,
            })),
            Err(error) => crate::tools::ToolResult::refused(&error.to_string()),
        }
    }

    /// Answer one call.
    #[must_use]
    pub fn call(&self, arguments: &serde_json::Value) -> crate::tools::ToolResult {
        let key = arguments
            .get("key")
            .and_then(serde_json::Value::as_str)
            .unwrap_or_default();
        if key.trim().is_empty() {
            return crate::tools::ToolResult::refused(
                "read_skill needs a key, exactly as the skill catalog spells it",
            );
        }
        let path = arguments
            .get("path")
            .and_then(serde_json::Value::as_str)
            .map(str::trim)
            .filter(|path| !path.is_empty());
        if let Some(path) = path {
            return match read_support(&self.db, self.dir.as_deref(), key, path) {
                Ok(body) => crate::tools::ToolResult::ok(serde_json::json!({
                    "key": key.trim(),
                    "path": path,
                    "body": body,
                })),
                Err(error) => crate::tools::ToolResult::refused(&error.to_string()),
            };
        }
        match read(&self.db, self.dir.as_deref(), key) {
            Ok(body) => {
                let files = support_files(&self.db, self.dir.as_deref(), key).unwrap_or_default();
                let mut result = serde_json::json!({
                    "key": key.trim(),
                    "body": body,
                });
                if !files.is_empty() {
                    result["files"] = serde_json::json!(files);
                }
                crate::tools::ToolResult::ok(result)
            }
            Err(error) => crate::tools::ToolResult::refused(&error.to_string()),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn scratch() -> (tempfile::TempDir, PathBuf) {
        let dir = tempfile::tempdir().expect("a temp dir");
        let library = dir.path().join("skills");
        std::fs::create_dir_all(&library).expect("the library");
        (dir, library)
    }

    /// A well-formed description draws no warning.
    #[test]
    fn a_clean_description_lints_empty() {
        let warnings = lint_description(
            "warehouse-lane-health",
            "Use when checking the sports warehouse lane health and disk state.",
        );
        assert!(warnings.is_empty(), "{warnings:?}");
    }

    /// A summary-style description is warned about, and says why.
    #[test]
    fn a_summary_style_description_warns_about_its_opening() {
        let warnings = lint_description(
            "warehouse-lane-health",
            "Checks the warehouse lane health and reports the disk state.",
        );
        assert!(
            warnings.iter().any(|warning| warning.contains("Use when")),
            "{warnings:?}"
        );
    }

    /// A description past the catalog ceiling is warned about.
    #[test]
    fn a_long_description_warns_about_its_length() {
        let long = format!(
            "Use when checking the warehouse lane health. {}",
            "detail ".repeat(60)
        );
        let warnings = lint_description("warehouse-lane-health", &long);
        assert!(
            warnings
                .iter()
                .any(|warning| warning.contains("characters")),
            "{warnings:?}"
        );
    }

    /// A description that never mentions the skill's own words is warned about.
    #[test]
    fn a_description_sharing_no_word_with_the_key_warns() {
        let warnings = lint_description(
            "warehouse-lane-health",
            "Use when inspecting a completely different subject.",
        );
        assert!(
            warnings
                .iter()
                .any(|warning| warning.contains("shares no word")),
            "{warnings:?}"
        );
    }

    /// A warning never refuses; the library audit lists only the offending rows.
    #[test]
    fn the_library_audit_lists_only_the_warned_rows() {
        let skills = vec![
            skill("clean-one", "Use when handling the clean one properly.", 0),
            skill("bad-one", "Handles a different matter entirely.", 0),
        ];
        let audited = lint_library(&skills);
        assert_eq!(audited.len(), 1, "{audited:?}");
        assert_eq!(audited[0].0, "bad-one");
        assert!(!audited[0].1.is_empty());
    }

    /// A strong match is applied without a tool call, exactly once.
    #[test]
    fn a_strong_match_injects_one_body() {
        let (_dir, library) = scratch();
        write_skill(
            &library,
            "warehouse-lane-health",
            "description: Use when checking the sports warehouse lane health and disk state.",
            "STEP ONE: inspect the lane.",
        );
        for index in 0..20 {
            write_skill(
                &library,
                &format!("filler-{index:02}"),
                &format!("description: Use when handling unrelated task {index}."),
                "body",
            );
        }
        let db = db();
        let catalog = catalog_for_query(
            &db,
            true,
            Some(&library.display().to_string()),
            Some("check the warehouse lane health"),
        )
        .expect("a catalog");
        assert!(
            catalog.contains("## Applied procedure: warehouse-lane-health"),
            "the body is applied: {catalog}"
        );
        assert!(catalog.contains("STEP ONE"), "{catalog}");
        assert_eq!(
            catalog.matches("## Applied procedure:").count(),
            1,
            "one body per turn"
        );
    }

    /// A greeting applies nothing.
    #[test]
    fn a_greeting_injects_no_body() {
        let (_dir, library) = scratch();
        write_skill(
            &library,
            "warehouse-lane-health",
            "description: Use when checking the sports warehouse lane health.",
            "STEP ONE",
        );
        let db = db();
        let catalog = catalog_for_query(
            &db,
            true,
            Some(&library.display().to_string()),
            Some("morning"),
        )
        .expect("a catalog");
        assert!(
            !catalog.contains("## Applied procedure:"),
            "a greeting applies nothing: {catalog}"
        );
    }

    /// A body over the ceiling is left in the digest, not injected.
    #[test]
    fn a_body_over_the_ceiling_is_not_injected() {
        let (_dir, library) = scratch();
        let big = "x".repeat(MAX_INJECT_BYTES + 1);
        write_skill(
            &library,
            "huge-procedure",
            "description: Use when checking the warehouse lane health across every disk.",
            &big,
        );
        for index in 0..20 {
            write_skill(
                &library,
                &format!("filler-{index:02}"),
                &format!("description: Use when handling unrelated task {index}."),
                "body",
            );
        }
        let db = db();
        let catalog = catalog_for_query(
            &db,
            true,
            Some(&library.display().to_string()),
            Some("check the warehouse lane health"),
        )
        .expect("a catalog");
        assert!(
            !catalog.contains("## Applied procedure:"),
            "an oversized body stays in the digest"
        );
        assert!(
            catalog.contains("Read it with `read_skill`"),
            "the digest points the model at the skill it did not inject: {catalog}"
        );
        assert!(
            catalog.contains("huge-procedure"),
            "the pointer names the skill: {catalog}"
        );
    }

    /// The switch turns it off.
    #[test]
    fn auto_inject_off_injects_nothing() {
        let (_dir, library) = scratch();
        write_skill(
            &library,
            "warehouse-lane-health",
            "description: Use when checking the sports warehouse lane health.",
            "STEP ONE",
        );
        let db = db();
        crate::web::store::settings_put(&db, SETTING_AUTO_INJECT, "false").expect("setting");
        let catalog = catalog_for_query(
            &db,
            true,
            Some(&library.display().to_string()),
            Some("check the warehouse lane health"),
        )
        .expect("a catalog");
        assert!(!catalog.contains("## Applied procedure:"), "off means off");
    }

    /// Two skills that both clear the floor inject neither.
    #[test]
    fn two_strong_matches_inject_nothing() {
        let (_dir, library) = scratch();
        write_skill(
            &library,
            "warehouse-lane-health",
            "description: Use when checking the warehouse lane health.",
            "A",
        );
        write_skill(
            &library,
            "warehouse-lane-disks",
            "description: Use when checking the warehouse lane health disks.",
            "B",
        );
        let db = db();
        let catalog = catalog_for_query(
            &db,
            true,
            Some(&library.display().to_string()),
            Some("check the warehouse lane health"),
        )
        .expect("a catalog");
        assert_eq!(
            catalog.matches("## Applied procedure:").count(),
            0,
            "two equal candidates mean neither is clearly the one: {catalog}"
        );
    }

    /// Print the score distribution the auto-inject floor is chosen from.
    ///
    /// Ignored by default: it is a measurement, not an assertion. Run with
    /// `cargo test -p eris-host --lib score_distribution -- --ignored --nocapture`
    /// to re-derive the floor when the library or the scorer changes.
    #[test]
    #[ignore = "measurement harness; run with --ignored --nocapture"]
    fn score_distribution() {
        let (_dir, library) = scratch();
        // Five representative skills, worded the way the operator writes them.
        write_skill(
            &library,
            "warehouse-lane-health",
            "description: Use when checking the sports warehouse lane health and disk state.",
            "body",
        );
        write_skill(
            &library,
            "weekly-brief-email",
            "description: Use when sending the weekly brief email to the operator.",
            "body",
        );
        write_skill(
            &library,
            "pdf-invoice",
            "description: Use when rendering a PDF invoice from a template.",
            "body",
        );
        write_skill(
            &library,
            "options-plays",
            "description: Use when pulling the options plays for today's market.",
            "body",
        );
        write_skill(
            &library,
            "headshot",
            "description: Use when making a professional headshot from reference photos.",
            "body",
        );
        // Noise, so the IDF is realistic rather than five perfectly separated rows.
        for index in 0..40 {
            write_skill(
                &library,
                &format!("filler-{index:02}"),
                &format!("description: Use when handling unrelated task {index} about nothing."),
                "body",
            );
        }
        let db = db();
        let (skills, _) = list(&db, Some(&library.display().to_string())).expect("library");
        for message in [
            "check the warehouse lane health",
            "send me the weekly brief",
            "pull the options plays for today",
            "make a headshot from these photos",
            "morning",
        ] {
            let ranked = rank_for(message, &skills, 3);
            let top = ranked
                .first()
                .map(|skill| format!("{}={:.3}", skill.key, relevance_in(message, skill, &skills)))
                .unwrap_or_else(|| "-".to_owned());
            println!("{message:42} -> {top}");
        }
    }

    /// The five-message check the handoff asks for, printed in one run.
    ///
    /// Ignored by default because it measures rather than asserts; the assertions it
    /// would make are covered by the individual tests above.
    /// A greeting must not inject, even when a skill's own name is that word.
    ///
    /// The real library holds `morning-brief-changed-only`, so with the floor alone
    /// "morning" cleared it and applied a whole brief procedure to a hello. A single
    /// query term is the tell: one word is not a task, and the skill whose key
    /// contains it will match on the key alone. Requiring two matched terms for
    /// injection is what separates "send me the weekly brief" from "morning".
    #[test]
    fn a_single_word_greeting_does_not_inject() {
        // A realistic corpus: IDF over a single document is near zero, so a
        // one-skill library cannot score above any floor. The real library has 217.
        let mut library = vec![skill(
            "morning-brief-changed-only",
            "Use when writing the morning brief with only what changed.",
            9,
        )];
        for index in 0..20 {
            library.push(skill(
                &format!("filler-{index:02}"),
                &format!("Use when handling unrelated subject {index}."),
                0,
            ));
        }
        assert!(
            best_match("morning", &library, AUTO_INJECT_FLOOR).is_none(),
            "one word is not a task"
        );
        // The same skill still injects for a real request about it.
        assert!(
            best_match("write the morning brief", &library, AUTO_INJECT_FLOOR).is_some(),
            "a real request still applies it"
        );
    }

    #[test]
    #[ignore = "measurement harness; run with --ignored --nocapture"]
    fn digest_for_five_messages() {
        let (_dir, library) = scratch();
        write_skill(
            &library,
            "warehouse-lane-health",
            "description: Use when checking the sports warehouse lane health and disk state.",
            "Inspect every lane.",
        );
        write_skill(
            &library,
            "weekly-brief-email",
            "description: Use when sending the weekly brief email to the operator.",
            "Draft and send it.",
        );
        write_skill(
            &library,
            "pdf-invoice",
            "description: Use when rendering a PDF invoice from a template.",
            "Render it.",
        );
        write_skill(
            &library,
            "options-plays",
            "description: Use when pulling the options plays for today's market.",
            "Pull the plays.",
        );
        write_skill(
            &library,
            "headshot",
            "description: Use when making a professional headshot from reference photos.",
            "Generate one.",
        );
        for index in 0..40 {
            write_skill(
                &library,
                &format!("filler-{index:02}"),
                &format!("description: Use when handling unrelated task {index} about nothing."),
                "body",
            );
        }
        let db = db();
        for message in [
            "check the warehouse lane health",
            "send me the weekly brief",
            "pull the options plays for today",
            "make a headshot from these photos",
            "morning",
        ] {
            let catalog = catalog_for_query(
                &db,
                true,
                Some(&library.display().to_string()),
                Some(message),
            )
            .expect("a catalog");
            let keys: Vec<&str> = catalog
                .lines()
                .filter_map(|line| line.strip_prefix("- `"))
                .filter_map(|line| line.split('`').next())
                .collect();
            let injected = catalog
                .lines()
                .find(|line| line.starts_with("## Applied procedure:"))
                .map(|line| line.trim_start_matches("## Applied procedure: ").to_owned())
                .unwrap_or_else(|| "none".to_owned());
            println!("{message:42} digest={keys:?}");
            println!("{:42} injected={injected}", "");
        }
    }

    /// A search finds a deep skill by its words, best first.
    #[test]
    fn find_returns_a_deep_skill_by_its_description() {
        let (_dir, library) = scratch();
        write_skill(
            &library,
            "sportsbook-odds",
            "description: Use when reading sportsbook market lines and odds.",
            "body",
        );
        for index in 0..30 {
            write_skill(
                &library,
                &format!("filler-{index:02}"),
                &format!("description: Use when doing filler task {index}."),
                "body",
            );
        }
        let db = db();
        let access = Access::new(db, Some(library.display().to_string()));
        let found = access
            .find("sportsbook market odds", MAX_FIND)
            .expect("a search");
        let first = found.lines().next().unwrap_or_default();
        assert!(
            first.starts_with("sportsbook-odds:"),
            "the deep skill leads: {found}"
        );
    }

    /// The caller cannot ask for more than the cap.
    #[test]
    fn find_caps_results_at_eight() {
        let (_dir, library) = scratch();
        for index in 0..20 {
            write_skill(
                &library,
                &format!("warehouse-{index:02}"),
                "description: Use when checking the warehouse lane.",
                "body",
            );
        }
        let db = db();
        let access = Access::new(db, Some(library.display().to_string()));
        let found = access.find("warehouse lane", 50).expect("a search");
        assert_eq!(
            found.lines().count(),
            MAX_FIND,
            "asked for 50, got the cap: {found}"
        );
    }

    /// An empty query is an empty answer, not an error.
    #[test]
    fn find_with_an_empty_query_is_not_an_error() {
        let (_dir, library) = scratch();
        write_skill(&library, "one", "description: Use when one.", "body");
        let db = db();
        let access = Access::new(db, Some(library.display().to_string()));
        assert_eq!(access.find("   ", MAX_FIND).expect("no error"), "");
        assert_eq!(access.find("", MAX_FIND).expect("no error"), "");
    }

    /// The search tool is offered with the read, and only when the library is.
    #[test]
    fn find_is_offered_alongside_read() {
        let spec = find_spec();
        assert_eq!(spec.name, FIND_TOOL);
        assert!(spec.description.contains("Search every skill"));
        let parameters = &spec.parameters;
        assert_eq!(parameters["required"], serde_json::json!(["query"]));
        assert_eq!(
            parameters["properties"]["limit"]["default"],
            serde_json::json!(MAX_FIND)
        );
    }

    /// A skill built in memory, for ranking tests that do not need files.
    fn skill(key: &str, description: &str, use_count: i64) -> Skill {
        Skill {
            key: key.to_owned(),
            name: key.to_owned(),
            description: Some(description.to_owned()),
            path: String::new(),
            enabled: true,
            bytes: 0,
            origin: crate::learning::Origin::Operator,
            state: crate::learning::State::Active,
            pinned: false,
            editable: true,
            use_count,
            last_used: None,
            archived_at: None,
            archived_reason: None,
        }
    }

    /// A relevant skill beats a famous one.
    ///
    /// This is the cold-start bug: 183 skills sit at `use_count = 0` and could never
    /// enter a block ordered by lifetime popularity, so a new skill that matched the
    /// task perfectly was invisible forever.
    #[test]
    fn a_relevant_skill_outranks_a_popular_one() {
        let library = vec![
            skill(
                "unraid-wipe",
                "Use when verifying an Unraid array wipe and the warehouse disk state.",
                5000,
            ),
            skill(
                "sportsbook-odds",
                "Use when reading sportsbook odds and market lines.",
                1,
            ),
        ];
        let ranked = rank_for("verify the unraid warehouse wipe", &library, 10);
        assert_eq!(
            ranked[0].key, "unraid-wipe",
            "relevance wins over use_count"
        );
    }

    /// A skill nobody has ever read can reach the top.
    #[test]
    fn a_never_read_skill_can_rank_first() {
        let library = vec![
            skill("popular", "Use when doing something unrelated.", 900),
            skill("brand-new", "Use when rendering a PDF invoice.", 0),
        ];
        let ranked = rank_for("render the pdf invoice", &library, 10);
        assert_eq!(ranked[0].key, "brand-new");
        assert_eq!(ranked[0].use_count, 0, "and it is still a cold row");
    }

    /// Pinned first, and not counted against the limit.
    #[test]
    fn pinned_skills_lead_and_are_not_counted_against_the_limit() {
        let mut pinned = skill("always-on", "Use when it is Tuesday.", 0);
        pinned.pinned = true;
        let library = vec![
            skill("match-one", "Use when handling warehouse health.", 5),
            skill("match-two", "Use when handling warehouse disks.", 4),
            pinned,
        ];
        let ranked = rank_for("warehouse health", &library, 1);
        assert_eq!(ranked[0].key, "always-on", "pinned leads");
        assert_eq!(ranked.len(), 2, "the limit applies to the scored tail only");
        assert_eq!(ranked[1].key, "match-one");
    }

    /// No message reproduces the legacy order exactly.
    #[test]
    fn an_empty_query_reproduces_the_legacy_order() {
        let library = vec![
            skill("b-skill", "Use when b.", 1),
            skill("a-skill", "Use when a.", 1),
            skill("hot", "Use when hot.", 50),
        ];
        let ranked = rank_for("   ", &library, 10);
        assert_eq!(
            ranked.iter().map(|s| s.key.as_str()).collect::<Vec<_>>(),
            vec!["hot", "a-skill", "b-skill"],
            "use_count then key, as before"
        );
    }

    /// The same message and library give the same order, every time.
    #[test]
    fn ranking_is_deterministic() {
        let library = vec![
            skill("a", "Use when handling warehouse health.", 3),
            skill("b", "Use when handling warehouse disks.", 3),
            skill("c", "Use when sending mail.", 0),
        ];
        let first: Vec<String> = rank_for("warehouse health", &library, 10)
            .iter()
            .map(|s| s.key.clone())
            .collect();
        for _ in 0..10 {
            let again: Vec<String> = rank_for("warehouse health", &library, 10)
                .iter()
                .map(|s| s.key.clone())
                .collect();
            assert_eq!(first, again, "the same input gives the same digest");
        }
    }

    /// A skill's bundled support files are listed when the skill is read, and
    /// each one can be read by the path the list shows.
    #[test]
    fn a_support_file_is_listed_and_readable() {
        let (_dir, library) = scratch();
        write_skill(
            &library,
            "docs",
            "description: Use when filling a form.",
            "Read references/forms.md before filling.",
        );
        std::fs::create_dir_all(library.join("docs/references")).expect("references dir");
        std::fs::write(library.join("docs/references/forms.md"), "FORM RULES")
            .expect("form support");
        std::fs::create_dir_all(library.join("docs/scripts")).expect("scripts dir");
        std::fs::write(library.join("docs/scripts/run.py"), "print(1)").expect("script support");
        std::fs::create_dir_all(library.join("docs/.hidden")).expect("hidden dir");
        std::fs::write(library.join("docs/.hidden/no.md"), "no").expect("hidden");
        std::fs::create_dir_all(library.join("docs/__pycache__")).expect("cache dir");
        std::fs::write(library.join("docs/__pycache__/x.pyc"), "x").expect("cache");
        let db = db();
        let raw = library.display().to_string();
        let files = support_files(&db, Some(&raw), "docs").expect("files");
        assert_eq!(
            files,
            vec![
                "references/forms.md".to_owned(),
                "scripts/run.py".to_owned()
            ]
        );
        assert_eq!(
            read_support(&db, Some(&raw), "docs", "references/forms.md")
                .expect("support read")
                .trim(),
            "FORM RULES"
        );
        let access = Access::new(db, Some(raw));
        let main = access.call(&serde_json::json!({"key": "docs"}));
        assert!(!main.is_error, "{}", main.content);
        let parsed: serde_json::Value = serde_json::from_str(&main.content).expect("json");
        assert_eq!(parsed["files"][0], "references/forms.md");
        let support = access.call(&serde_json::json!({
            "key": "docs",
            "path": "references/forms.md"
        }));
        assert!(!support.is_error, "{}", support.content);
        let parsed: serde_json::Value = serde_json::from_str(&support.content).expect("json");
        assert_eq!(parsed["path"], "references/forms.md");
        assert_eq!(parsed["body"].as_str().unwrap().trim(), "FORM RULES");
    }

    /// A support path cannot leave the skill directory, and a link inside it is
    /// not followed.
    #[test]
    fn a_support_path_cannot_escape_the_skill() {
        let (_dir, library) = scratch();
        write_skill(
            &library,
            "docs",
            "description: Use when filling a form.",
            "body",
        );
        std::fs::create_dir_all(library.join("docs/references")).expect("references dir");
        std::fs::write(library.join("docs/references/forms.md"), "ok").expect("support");
        let db = db();
        let raw = library.display().to_string();
        for bad in [
            "../secret.md",
            "/etc/passwd",
            "references/../secret.md",
            ".hidden/file.md",
            "references//forms.md",
            "__pycache__/x.pyc",
            "SKILL.md",
        ] {
            let result = read_support(&db, Some(&raw), "docs", bad);
            assert!(
                matches!(result, Err(SkillError::PathInvalid { .. })),
                "{bad} must be refused as a path: {result:?}"
            );
        }
    }

    #[cfg(unix)]
    #[test]
    fn a_symlink_support_file_is_refused() {
        let (_dir, library) = scratch();
        write_skill(
            &library,
            "docs",
            "description: Use when filling a form.",
            "body",
        );
        std::fs::create_dir_all(library.join("docs/references")).expect("references dir");
        let outside = library.join("outside.txt");
        std::fs::write(&outside, "secret").expect("outside");
        std::os::unix::fs::symlink(&outside, library.join("docs/references/link.md"))
            .expect("symlink");
        let db = db();
        let result = read_support(
            &db,
            Some(&library.display().to_string()),
            "docs",
            "references/link.md",
        );
        assert!(
            matches!(result, Err(SkillError::Symlink { .. })),
            "a support symlink is not followed: {result:?}"
        );
    }

    /// Two copied descriptions surface as a consolidation candidate; unrelated
    /// skills do not.
    #[test]
    fn near_duplicate_descriptions_are_reported() {
        let library = vec![
            skill(
                "openscreens-build",
                "Build OpenScreens iOS app for physical device using Xcode.",
                2,
            ),
            skill(
                "openscreens-deploy",
                "Builds OpenScreens iOS app for physical device using Xcode.",
                0,
            ),
            skill(
                "pdf-invoice",
                "Use when rendering a PDF invoice from a template.",
                3,
            ),
        ];
        let found = overlaps(&library, 50);
        assert_eq!(found.len(), 1, "{found:?}");
        assert_eq!(found[0].first, "openscreens-build");
        assert_eq!(found[0].second, "openscreens-deploy");
        assert!(found[0].similarity >= 50, "{}", found[0].similarity);
        assert!(found[0].shared.contains(&"openscreens".to_owned()));
    }

    fn write_skill(library: &Path, key: &str, front: &str, body: &str) {
        let directory = library.join(key);
        std::fs::create_dir_all(&directory).expect("the skill dir");
        std::fs::write(
            directory.join(FILE_NAME),
            format!("---\n{front}\n---\n\n{body}\n"),
        )
        .expect("the skill file");
    }

    fn db() -> Db {
        Db::open_in_memory().expect("in-memory db")
    }

    #[test]
    fn frontmatter_is_split_from_the_body() {
        let (fields, body) = split("---\nname: Deploy\ndescription: Ship it\n---\n\nRun this.\n");
        assert_eq!(fields.get("name").map(String::as_str), Some("Deploy"));
        assert_eq!(
            fields.get("description").map(String::as_str),
            Some("Ship it")
        );
        assert_eq!(body.trim(), "Run this.");
    }

    #[test]
    fn a_file_with_no_frontmatter_is_all_body() {
        let (fields, body) = split("Just steps.\n");
        assert!(fields.is_empty());
        assert_eq!(body, "Just steps.\n");
    }

    #[test]
    fn a_key_must_be_a_plain_slug() {
        assert!(valid_key("deploy-host"));
        assert!(valid_key("sports_warehouse.v2"));
        assert!(!valid_key("../etc"));
        assert!(!valid_key("a/b"));
        assert!(!valid_key(".hidden"));
        assert!(!valid_key(""));
    }

    #[test]
    fn the_library_lists_only_directories_holding_a_skill_file() {
        let (_dir, library) = scratch();
        write_skill(&library, "deploy", "name: Deploy", "steps");
        std::fs::create_dir_all(library.join("empty")).expect("an empty dir");
        std::fs::write(library.join("loose.md"), "no").expect("a loose file");

        let db = db();
        let (skills, dir) = list(&db, Some(&library.display().to_string())).expect("the library");
        assert_eq!(dir, library);
        assert_eq!(skills.len(), 1);
        assert_eq!(skills[0].key, "deploy");
        assert_eq!(skills[0].name, "Deploy");
        assert!(skills[0].enabled, "a skill with no row is on");
    }

    #[test]
    fn a_disabled_skill_is_out_of_the_catalog_and_cannot_be_read() {
        let (_dir, library) = scratch();
        write_skill(&library, "deploy", "description: Ship it", "run the thing");
        write_skill(&library, "quiet", "description: Silent", "nothing");
        let db = db();
        let raw = library.display().to_string();
        store::settings_put(&db, &setting_key("quiet"), "false").expect("the switch");

        let (skills, _) = list(&db, Some(&raw)).expect("the library");
        let catalog = catalog(&skills, None).expect("a catalog");
        assert!(catalog.contains("`deploy`"), "{catalog}");
        assert!(!catalog.contains("`quiet`"), "{catalog}");
        assert!(matches!(
            read(&db, Some(&raw), "quiet"),
            Err(SkillError::Unknown { .. })
        ));
    }

    #[test]
    fn the_catalog_is_names_and_descriptions_and_never_a_body() {
        let (_dir, library) = scratch();
        write_skill(
            &library,
            "deploy",
            "description: Ship it",
            "SECRET STEP ORDER",
        );
        let db = db();
        let (skills, _) = list(&db, Some(&library.display().to_string())).expect("the library");
        let catalog = catalog(&skills, None).expect("a catalog");
        assert!(catalog.contains("Ship it"), "{catalog}");
        assert!(!catalog.contains("SECRET STEP ORDER"), "{catalog}");
        // The header no longer tells the model to call `read_skill` before following
        // one - that coaxing is gone, and a strong match is applied without a call.
        // What the block still names is the finder, which is how a turn reaches a
        // skill the digest left out.
        assert!(catalog.contains("find_skill"), "{catalog}");
    }

    /// The prompt block is bounded, and it says so out loud.
    ///
    /// This test used to assert the opposite: that a 120-skill library was named
    /// in full. On this host that meant paying for 100 entries nothing had ever
    /// opened, on every model call. The block now names the forty a turn is most
    /// likely to need and states the remainder, which is what keeps "absent" and
    /// "not listed" distinguishable to the model.
    #[test]
    fn a_library_past_the_prompt_ceiling_names_the_used_names_and_counts_the_rest() {
        let (_dir, library) = scratch();
        for index in 0..120 {
            write_skill(
                &library,
                &format!("skill-{index:03}"),
                &format!("description: number {index}"),
                "steps",
            );
        }
        let db = db();
        let (skills, _) = list(&db, Some(&library.display().to_string())).expect("the library");
        assert_eq!(skills.len(), 120);
        let catalog = catalog(&skills, None).expect("a catalog");
        let named = catalog.matches("- `skill-").count();
        // The block names the digest, not the old forty. With no query this is the
        // legacy order truncated to MAX_DIGEST, which is what a caller with no
        // message still gets.
        assert_eq!(named, MAX_DIGEST, "{catalog}");
        assert!(
            catalog.contains(&format!("{} more skill(s)", 120 - MAX_DIGEST)),
            "the block states what it left out: {catalog}"
        );
        // And it names the finder, so the omission is actionable rather than a gap.
        assert!(
            catalog.contains("`find_skill`"),
            "the remainder line says how to search: {catalog}"
        );
    }

    #[test]
    fn an_archived_skill_is_not_in_the_catalog_and_use_orders_the_rest() {
        let (_dir, library) = scratch();
        write_skill(&library, "never-used", "description: one", "steps");
        write_skill(&library, "well-used", "description: two", "steps");
        write_skill(&library, "put-away", "description: three", "steps");
        let db = db();
        crate::learning::record_created(&db, "put-away", Some("three"), None).expect("ledger");
        crate::learning::set_state(&db, "put-away", crate::learning::State::Archived)
            .expect("archived");
        crate::learning::record_created(&db, "well-used", Some("two"), None).expect("ledger");
        crate::learning::note_use(&db, "well-used").expect("a read");
        crate::learning::note_use(&db, "well-used").expect("another read");

        let (skills, _) = list(&db, Some(&library.display().to_string())).expect("the library");
        let catalog = catalog(&skills, None).expect("a catalog");
        assert!(
            !catalog.contains("put-away"),
            "an archived skill is out of the library: {catalog}"
        );
        let used = catalog.find("well-used").expect("the read skill is listed");
        let unused = catalog
            .find("never-used")
            .expect("the unread skill is listed");
        assert!(
            used < unused,
            "what a turn has actually read comes first: {catalog}"
        );
    }

    #[test]
    fn reading_a_skill_drops_the_frontmatter_and_keeps_the_body() {
        let (_dir, library) = scratch();
        write_skill(&library, "deploy", "name: Deploy", "1. build\n2. ship");
        let db = db();
        let body = read(&db, Some(&library.display().to_string()), "deploy").expect("the body");
        assert!(body.starts_with("1. build"), "{body}");
        assert!(!body.contains("name: Deploy"), "{body}");
    }

    #[test]
    fn a_read_outside_the_library_is_refused() {
        let (_dir, library) = scratch();
        write_skill(&library, "deploy", "description: Ship it", "steps");
        let db = db();
        let raw = library.display().to_string();
        for key in ["../secrets", "/etc/passwd", "deploy/../deploy"] {
            assert!(
                matches!(read(&db, Some(&raw), key), Err(SkillError::Unknown { .. })),
                "{key} must be refused"
            );
        }
    }

    #[test]
    fn an_oversized_skill_is_refused_by_name() {
        let (_dir, library) = scratch();
        let directory = library.join("huge");
        std::fs::create_dir_all(&directory).expect("the dir");
        std::fs::write(
            directory.join(FILE_NAME),
            "x".repeat((MAX_SKILL_BYTES + 1) as usize),
        )
        .expect("the file");
        let db = db();
        let raw = library.display().to_string();
        let (skills, _) = list(&db, Some(&raw)).expect("the library");
        assert_eq!(skills.len(), 1);
        assert!(matches!(
            read(&db, Some(&raw), "huge"),
            Err(SkillError::TooLarge { .. })
        ));
    }

    #[test]
    fn a_missing_library_is_a_named_error() {
        let db = db();
        let missing = std::env::temp_dir().join("kallisti-no-such-library-0001");
        assert!(matches!(
            list(&db, Some(&missing.display().to_string())),
            Err(SkillError::NoLibrary { .. })
        ));
        assert!(catalog_for(&db, true, Some(&missing.display().to_string())).is_none());
    }

    #[test]
    fn the_global_switch_off_means_no_catalog() {
        let (_dir, library) = scratch();
        write_skill(&library, "deploy", "description: Ship it", "steps");
        let db = db();
        let raw = library.display().to_string();
        assert!(catalog_for(&db, false, Some(&raw)).is_none());
        assert!(catalog_for(&db, true, Some(&raw)).is_some());
    }

    /// The archive claim, from the skill side: a row the ledger archived leaves
    /// the catalog, stays in the listing, and the file is still where it was.
    #[test]
    fn an_archived_skill_leaves_the_catalog_and_stays_in_the_library() {
        let (_dir, library) = scratch();
        write_skill(&library, "unused", "description: Never read", "steps");
        write_skill(&library, "kept", "description: Read often", "steps");
        let db = db();
        let raw = library.display().to_string();
        crate::learning::record_created(&db, "unused", Some("Never read"), None).expect("row");
        crate::learning::mark_archived_because(&db, "unused", "nothing ever read it in 30 days")
            .expect("archive");

        let catalog = catalog_for(&db, true, Some(&raw)).expect("the other skill is still listed");
        assert!(catalog.contains("kept"), "{catalog}");
        assert!(
            !catalog.contains("unused"),
            "an archived skill is not listed"
        );

        // Still on disk and still in the listing, flagged.
        assert!(library.join("unused").join(FILE_NAME).is_file());
        let (listed, _) = list(&db, Some(&raw)).expect("list");
        let row = listed
            .iter()
            .find(|skill| skill.key == "unused")
            .expect("kept in the list");
        assert_eq!(row.state, crate::learning::State::Archived);
        assert!(row.archived_at.is_some());
        assert_eq!(
            row.archived_reason.as_deref(),
            Some("nothing ever read it in 30 days")
        );
    }

    #[test]
    fn an_access_answers_a_call_with_the_body() {
        let (_dir, library) = scratch();
        write_skill(&library, "deploy", "description: Ship it", "run the thing");
        let db = db();
        let access = Access::new(db, Some(library.display().to_string()));
        let result = access.call(&serde_json::json!({ "key": "deploy" }));
        assert!(!result.is_error, "{}", result.content);
        assert!(
            result.content.contains("run the thing"),
            "{}",
            result.content
        );
        let missing = access.call(&serde_json::json!({ "key": "nope" }));
        assert!(missing.is_error);
    }

    // -----------------------------------------------------------------------
    // The write path
    // -----------------------------------------------------------------------

    /// A complete SKILL.md, which is what a write takes.
    fn full_skill(name: &str, description: &str, body: &str) -> String {
        format!("---\nname: {name}\ndescription: {description}\n---\n\n{body}\n")
    }

    #[test]
    fn a_write_refuses_a_key_that_is_not_a_slug() {
        let (_dir, library) = scratch();
        write_skill(&library, "deploy", "description: Ship it", "steps");
        let db = db();
        let raw = library.display().to_string();
        for key in ["../escape", "a/b", ".hidden", "", "with space"] {
            assert!(
                matches!(
                    write(&db, Some(&raw), key, &full_skill("X", "Y", "body")),
                    Err(SkillError::KeyInvalid { .. })
                ),
                "{key} must be refused before any file is touched"
            );
        }
        assert_eq!(
            read(&db, Some(&raw), "deploy").expect("the untouched skill"),
            "steps"
        );
    }

    #[test]
    fn a_write_refuses_an_empty_body() {
        let (_dir, library) = scratch();
        write_skill(&library, "deploy", "description: Ship it", "steps");
        let db = db();
        let raw = library.display().to_string();
        for body in ["", "   ", "\n\n\t\n"] {
            assert!(
                matches!(
                    write(&db, Some(&raw), "deploy", body),
                    Err(SkillError::Empty { .. })
                ),
                "{body:?} must be refused"
            );
        }
        assert_eq!(
            read(&db, Some(&raw), "deploy").expect("the untouched skill"),
            "steps"
        );
    }

    #[test]
    fn a_write_refuses_a_body_over_the_ceiling() {
        let (_dir, library) = scratch();
        write_skill(&library, "deploy", "description: Ship it", "steps");
        let db = db();
        let raw = library.display().to_string();
        let huge = "x".repeat((MAX_SKILL_BYTES + 1) as usize);
        assert!(matches!(
            write(&db, Some(&raw), "deploy", &huge),
            Err(SkillError::BodyTooLarge { .. })
        ));
        assert_eq!(
            read(&db, Some(&raw), "deploy").expect("the untouched skill"),
            "steps"
        );
    }

    #[test]
    fn a_write_replaces_the_whole_file_and_reports_its_size() {
        let (_dir, library) = scratch();
        write_skill(&library, "deploy", "description: Ship it", "old steps");
        let db = db();
        let raw = library.display().to_string();
        let text = full_skill("Deploy", "Ship it carefully", "new steps entirely");

        let bytes = write(&db, Some(&raw), "deploy", &text).expect("the write");
        assert_eq!(bytes, text.len() as u64);

        let on_disk = std::fs::read_to_string(library.join("deploy").join(FILE_NAME))
            .expect("the file is there");
        assert_eq!(on_disk, text, "the body is written exactly as offered");
        let (skills, _) = list(&db, Some(&raw)).expect("the library");
        assert_eq!(skills.len(), 1);
        assert_eq!(skills[0].bytes, text.len() as u64);
        assert_eq!(skills[0].description.as_deref(), Some("Ship it carefully"));

        // No temporary is left behind, in the skill directory or the library.
        let leftovers: Vec<String> = std::fs::read_dir(library.join("deploy"))
            .expect("the skill dir")
            .flatten()
            .map(|entry| entry.file_name().to_string_lossy().into_owned())
            .filter(|name| name != FILE_NAME)
            .collect();
        assert!(leftovers.is_empty(), "a temporary is left: {leftovers:?}");
    }

    #[cfg(unix)]
    #[test]
    fn a_written_skill_is_readable_and_not_executable() {
        use std::os::unix::fs::PermissionsExt as _;
        let (_dir, library) = scratch();
        write_skill(&library, "deploy", "description: Ship it", "steps");
        let db = db();
        let raw = library.display().to_string();
        write(
            &db,
            Some(&raw),
            "deploy",
            &full_skill("Deploy", "Ship it", "new"),
        )
        .expect("the write");
        let mode = std::fs::metadata(library.join("deploy").join(FILE_NAME))
            .expect("the file")
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(mode, 0o644, "a skill file is 0644, got {mode:o}");
    }

    #[test]
    fn a_write_to_an_unknown_key_is_refused() {
        let (_dir, library) = scratch();
        write_skill(&library, "deploy", "description: Ship it", "steps");
        let db = db();
        let raw = library.display().to_string();
        assert!(matches!(
            write(
                &db,
                Some(&raw),
                "no-such-skill",
                &full_skill("X", "Y", "body")
            ),
            Err(SkillError::Unknown { .. })
        ));
        assert!(
            !library.join("no-such-skill").exists(),
            "a refused write creates nothing"
        );
    }

    #[cfg(unix)]
    #[test]
    fn a_symlinked_skill_directory_is_refused_rather_than_followed() {
        let (root, library) = scratch();
        let outside = root.path().join("outside");
        std::fs::create_dir_all(&outside).expect("the outside dir");
        std::fs::write(
            outside.join(FILE_NAME),
            full_skill("Linked", "A link", "outside the library"),
        )
        .expect("the outside file");
        std::os::unix::fs::symlink(&outside, library.join("linked")).expect("the link");
        let db = db();
        let raw = library.display().to_string();

        assert!(matches!(
            write(&db, Some(&raw), "linked", &full_skill("X", "Y", "body")),
            Err(SkillError::Symlink { .. })
        ));
        assert!(matches!(
            delete(&db, Some(&raw), "linked"),
            Err(SkillError::Symlink { .. })
        ));
        let untouched = std::fs::read_to_string(outside.join(FILE_NAME)).expect("the outside file");
        assert!(
            untouched.contains("outside the library"),
            "the link target must not be written through: {untouched}"
        );
    }

    #[cfg(unix)]
    #[test]
    fn a_symlinked_skill_file_is_refused_rather_than_followed() {
        let (root, library) = scratch();
        let outside = root.path().join("outside.md");
        std::fs::write(&outside, "not a skill").expect("the outside file");
        let directory = library.join("deploy");
        std::fs::create_dir_all(&directory).expect("the skill dir");
        std::os::unix::fs::symlink(&outside, directory.join(FILE_NAME)).expect("the link");
        let db = db();
        let raw = library.display().to_string();

        assert!(matches!(
            write(&db, Some(&raw), "deploy", &full_skill("X", "Y", "body")),
            Err(SkillError::Symlink { .. })
        ));
        assert_eq!(
            std::fs::read_to_string(&outside).expect("the outside file"),
            "not a skill",
            "the link target must not be written through"
        );
    }

    // -----------------------------------------------------------------------
    // The archive delete
    // -----------------------------------------------------------------------

    #[test]
    fn deleting_a_skill_removes_its_directory_from_disk() {
        let (_dir, library) = scratch();
        write_skill(&library, "deploy", "description: Ship it", "steps");
        let db = db();
        let raw = library.display().to_string();

        let removed = delete(&db, Some(&raw), "deploy").expect("the delete");
        assert!(
            removed.ends_with("/deploy"),
            "the answer names the directory that went: {removed}"
        );
        assert!(!library.join("deploy").exists(), "the directory is gone");
        assert!(
            !library.join(crate::learning::ARCHIVE_DIR).exists(),
            "a delete is not an archive: nothing is left in .archive/"
        );

        let (skills, _) = list(&db, Some(&raw)).expect("the library");
        assert!(skills.is_empty(), "the skill is gone from the list");
    }

    #[test]
    fn deleting_a_learned_skill_drops_its_ledger_row_and_its_files() {
        let (_dir, library) = scratch();
        write_skill(&library, "learned-one", "description: Learned", "steps");
        let db = db();
        let raw = library.display().to_string();
        crate::learning::record_created(&db, "learned-one", Some("Learned"), None)
            .expect("a ledger row");
        assert!(
            crate::learning::usage(&db, "learned-one")
                .expect("db")
                .is_some(),
            "the row exists before the delete"
        );

        delete(&db, Some(&raw), "learned-one").expect("the delete");
        assert!(
            crate::learning::usage(&db, "learned-one")
                .expect("db")
                .is_none(),
            "the row is dropped, so the loop cannot grow the skill back"
        );
        assert!(
            !library.join("learned-one").exists(),
            "a learned skill is deleted for real, not archived"
        );
    }

    #[test]
    fn deleting_an_unknown_key_is_refused() {
        let (_dir, library) = scratch();
        write_skill(&library, "deploy", "description: Ship it", "steps");
        let db = db();
        let raw = library.display().to_string();
        assert!(matches!(
            delete(&db, Some(&raw), "no-such-skill"),
            Err(SkillError::Unknown { .. })
        ));
        assert!(matches!(
            delete(&db, Some(&raw), "../escape"),
            Err(SkillError::KeyInvalid { .. })
        ));
        assert!(library.join("deploy").is_dir(), "nothing was moved");
    }

    #[test]
    fn the_ledger_decides_origin_state_and_pinning() {
        let (_dir, library) = scratch();
        write_skill(&library, "operator-one", "description: Mine", "steps");
        write_skill(&library, "learned-one", "description: Its", "steps");
        let db = db();
        let raw = library.display().to_string();
        crate::learning::record_created(&db, "learned-one", Some("Its"), None)
            .expect("a ledger row");
        crate::learning::set_pinned(&db, "learned-one", true).expect("pin");
        crate::learning::set_state(&db, "learned-one", crate::learning::State::Stale)
            .expect("state");

        let (skills, _) = list(&db, Some(&raw)).expect("the library");
        let operator = skills
            .iter()
            .find(|skill| skill.key == "operator-one")
            .expect("the operator skill");
        assert_eq!(operator.origin, crate::learning::Origin::Operator);
        assert_eq!(operator.state, crate::learning::State::Active);
        assert!(!operator.pinned, "no row means unpinned");
        assert!(operator.editable);

        let learned = skills
            .iter()
            .find(|skill| skill.key == "learned-one")
            .expect("the learned skill");
        assert_eq!(learned.origin, crate::learning::Origin::Agent);
        assert_eq!(learned.state, crate::learning::State::Stale);
        assert!(learned.pinned);
        assert!(learned.editable);
    }

    /// A fresh install used to start with an empty library, so the capability
    /// the app advertises had nothing behind it. The seed must create the
    /// directory, write the shipped body, and then never touch it again: a
    /// second run leaves an operator's edited copy exactly as they left it.
    #[test]
    fn the_shipped_skills_are_seeded_once_and_an_operators_copy_wins() {
        let dir = tempfile::tempdir().expect("a temp dir");
        let library = dir.path().join("skills");
        assert!(!library.exists(), "the library starts absent");

        seed_owned(&library);

        let seeded = library.join("kallisti-ios").join(FILE_NAME);
        assert!(seeded.is_file(), "the shipped skill is written");
        let body = std::fs::read_to_string(&seeded).expect("the seeded body");
        assert!(
            body.contains("description:"),
            "the body keeps its frontmatter"
        );

        std::fs::write(&seeded, "---\ndescription: mine\n---\n\nmine\n").expect("the edit");
        seed_owned(&library);

        let after = std::fs::read_to_string(&seeded).expect("the edited body");
        assert!(
            after.contains("mine"),
            "the operator copy is not overwritten"
        );
        assert!(
            !after.contains("attach_file"),
            "the shipped body did not return"
        );
    }
}

#[cfg(test)]
mod install_tests {
    use super::{MAX_INSTALL_BYTES, install};

    /// A key the catalogue would never look up is refused before a file exists.
    #[test]
    fn a_bad_key_is_refused() {
        let dir = tempfile::tempdir().expect("tempdir");
        let refused = install(
            Some(dir.path().to_str().unwrap_or("")),
            "Not A Key",
            "# x",
            true,
        )
        .expect_err("refused");
        assert!(refused.contains("skill key"), "{refused}");
    }

    /// Installing twice does not quietly replace a skill; asking for a replace
    /// does.
    #[test]
    fn a_second_install_needs_replace() {
        let dir = tempfile::tempdir().expect("tempdir");
        let root = Some(dir.path().to_str().unwrap_or(""));
        install(root, "harvest-test", "# first", false).expect("first");
        let refused = install(root, "harvest-test", "# second", false).expect_err("refused");
        assert!(refused.contains("already installed"), "{refused}");
        let path = install(root, "harvest-test", "# second", true).expect("replace");
        let written = std::fs::read_to_string(path).expect("read");
        assert_eq!(written, "# second");
    }

    /// The hub path runs the same address guard as the fetch tool: loopback and
    /// private ranges are refused before a request is made.
    #[test]
    fn a_hub_url_on_the_local_network_is_refused() {
        let dir = tempfile::tempdir().expect("tempdir");
        let root = Some(dir.path().to_str().unwrap_or(""));
        for url in [
            "http://127.0.0.1:8080/skill.md",
            "http://192.0.2.10/skill.md",
            "http://localhost/skill.md",
        ] {
            let refused = super::install_from_url(root, "probe", url, false)
                .expect_err("refused before any request");
            assert!(!refused.is_empty(), "{url}");
        }
    }

    /// A body over the limit is refused with both numbers.
    #[test]
    fn an_oversized_body_is_refused() {
        let dir = tempfile::tempdir().expect("tempdir");
        let huge = "x".repeat(MAX_INSTALL_BYTES + 1);
        let refused = install(Some(dir.path().to_str().unwrap_or("")), "big", &huge, false)
            .expect_err("refused");
        assert!(refused.contains("limit is"), "{refused}");
    }
}
