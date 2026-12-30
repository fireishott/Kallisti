//! The on-demand skill-library audit: one report with a consolidation plan and
//! a cleanup plan, written into a new conversation.
//!
//! The audit is deterministic and read-only. It does not call a model and it
//! does not change a skill file; acting on the plan remains a separate request.

use std::collections::HashMap;
use std::fmt::Write as _;

use time::OffsetDateTime;

use crate::db::Db;
use crate::learning::{self, State, Usage};
use crate::skills::{self, Skill};

/// The most rows a plan section lists inline before saying how many remain.
const MAX_PLAN_ROWS: usize = 25;

/// The handful of numbers a caller wants before reading the whole report.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct AuditSummary {
    /// Every skill directory the library lists.
    pub total: usize,
    /// Active rows.
    pub active: usize,
    /// Stale rows.
    pub stale: usize,
    /// Archived rows.
    pub archived: usize,
    /// Pinned rows.
    pub pinned: usize,
    /// Live skills with no recorded read.
    pub never_used: usize,
    /// Near-duplicate description pairs found.
    pub duplicates: usize,
    /// Live bodies over the automatic-injection budget.
    pub oversized: usize,
    /// Description lint warnings across live skills.
    pub lint_warnings: usize,
}

/// One generated audit, ready to put into a conversation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AuditReport {
    /// A readable conversation title, including the generation time.
    pub title: String,
    /// The Markdown report.
    pub report: String,
    /// The counts repeated in a compact form.
    pub summary: AuditSummary,
}

/// Build the audit report for the library behind `stored_dir`.
///
/// # Errors
///
/// [`skills::SkillError`] when the library cannot be listed.
pub fn build(db: &Db, stored_dir: Option<&str>) -> Result<AuditReport, skills::SkillError> {
    let (skills, dir) = skills::list(db, stored_dir)?;
    let ledger: HashMap<String, Usage> = learning::rows(db)
        .unwrap_or_default()
        .into_iter()
        .map(|row| (row.key.clone(), row))
        .collect();
    let now = OffsetDateTime::now_utc();
    let generated = learning::now();
    let timestamp = generated.get(..16).unwrap_or(&generated).replace('T', " ");
    let title = format!("Skill audit - {timestamp} UTC");

    let active = skills
        .iter()
        .filter(|skill| skill.state == State::Active)
        .count();
    let stale = skills
        .iter()
        .filter(|skill| skill.state == State::Stale)
        .count();
    let archived = skills
        .iter()
        .filter(|skill| skill.state == State::Archived)
        .count();
    let pinned = skills.iter().filter(|skill| skill.pinned).count();
    let disabled = skills.iter().filter(|skill| !skill.enabled).count();
    let live: Vec<Skill> = skills
        .iter()
        .filter(|skill| skill.enabled && !matches!(skill.state, State::Archived))
        .cloned()
        .collect();
    let never_used = live.iter().filter(|skill| skill.use_count == 0).count();
    let used = live.len() - never_used;
    let total_bytes: usize = live.iter().map(|skill| skill.bytes as usize).sum();
    let average_bytes = if live.is_empty() {
        0
    } else {
        total_bytes / live.len()
    };
    let mut oversized: Vec<&Skill> = live
        .iter()
        .filter(|skill| skill.bytes as usize > skills::MAX_INJECT_BYTES)
        .collect();
    oversized.sort_by(|left, right| {
        right
            .bytes
            .cmp(&left.bytes)
            .then_with(|| left.key.cmp(&right.key))
    });
    let overlaps = skills::overlaps(&skills, 50);
    let lint = skills::lint_library(&live);
    let unused_days = learning::unused_days(db);
    let stale_days = learning::stale_days(db);
    let archive_days = learning::archive_days(db);

    let mut eligible_prune: Vec<(i64, &str)> = Vec::new();
    for skill in &live {
        if skill.use_count != 0 {
            continue;
        }
        let Some(row) = ledger.get(&skill.key) else {
            continue;
        };
        let anchor =
            learning::parse_timestamp(row.last_activity_at.as_deref().unwrap_or(&row.created_at));
        if let Some(anchor) = anchor {
            let age = (now - anchor).whole_days();
            if age >= unused_days {
                eligible_prune.push((age, skill.key.as_str()));
            }
        }
    }
    eligible_prune.sort_by(|left, right| right.0.cmp(&left.0).then_with(|| left.1.cmp(right.1)));
    let stale_skills: Vec<&str> = live
        .iter()
        .filter(|skill| skill.state == State::Stale)
        .map(|skill| skill.key.as_str())
        .collect();

    let summary = AuditSummary {
        total: skills.len(),
        active,
        stale,
        archived,
        pinned,
        never_used,
        duplicates: overlaps.len(),
        oversized: oversized.len(),
        lint_warnings: lint.len(),
    };

    let mut report = String::new();
    writeln!(report, "# Skill library audit").unwrap();
    writeln!(report).unwrap();
    writeln!(
        report,
        "Generated {generated} from `{}`. This is a read-only audit: no skill file was changed.",
        dir.display()
    )
    .unwrap();
    writeln!(report).unwrap();
    writeln!(report, "## Summary").unwrap();
    writeln!(
        report,
        "- {} skill(s) on disk: {} active, {} stale, {} archived; {} pinned, {} disabled.",
        summary.total, summary.active, summary.stale, summary.archived, summary.pinned, disabled
    )
    .unwrap();
    writeln!(
        report,
        "- {} skill(s) in the live catalog: {} never read, {} read at least once.",
        live.len(),
        never_used,
        used
    )
    .unwrap();
    writeln!(
        report,
        "- Live bodies total {} bytes, average {} bytes; {} over the {} byte automatic-injection budget.",
        total_bytes,
        average_bytes,
        oversized.len(),
        skills::MAX_INJECT_BYTES
    )
    .unwrap();
    writeln!(
        report,
        "- Consolidation: {} near-duplicate description pair(s) at 50% overlap.",
        overlaps.len()
    )
    .unwrap();
    writeln!(
        report,
        "- Description lint: {} live skill(s) with at least one warning.",
        summary.lint_warnings
    )
    .unwrap();
    match learning::last_curator(db) {
        Ok(Some(last)) => writeln!(
            report,
            "- Last maintenance pass {}: checked {}, stale {}, archived {}, reactivated {}; consolidation looked at {} pair(s), merged {}, archived {}.",
            last.started_at,
            last.checked,
            last.marked_stale,
            last.archived,
            last.reactivated,
            last.consolidated_candidates,
            last.consolidated_merged,
            last.consolidated_archived
        )
        .unwrap(),
        Ok(None) => writeln!(report, "- No maintenance pass has run yet.").unwrap(),
        Err(error) => writeln!(report, "- Could not read the maintenance history: {error}.").unwrap(),
    }
    writeln!(report).unwrap();

    writeln!(report, "## Consolidation plan").unwrap();
    if overlaps.is_empty() {
        writeln!(
            report,
            "No live skill descriptions overlap at the 50% threshold. Nothing to consolidate."
        )
        .unwrap();
    } else {
        writeln!(
            report,
            "Pairs ordered by shared description terms. A plan is a proposal, not a merge: the survivor gains the weaker copy's unique rules and the weaker copy is archived (never deleted). Operator-owned files are not rewritten by automatic work; pinned skills are never archived."
        )
        .unwrap();
        writeln!(report).unwrap();
        for (index, overlap) in overlaps.iter().take(MAX_PLAN_ROWS).enumerate() {
            let Some(first) = skills.iter().find(|skill| skill.key == overlap.first) else {
                continue;
            };
            let Some(second) = skills.iter().find(|skill| skill.key == overlap.second) else {
                continue;
            };
            let (survivor, weaker, both_pinned) = if first.pinned && !second.pinned {
                (first, second, false)
            } else if second.pinned && !first.pinned {
                (second, first, false)
            } else if first.pinned && second.pinned {
                (first, second, true)
            } else if first.use_count > second.use_count {
                (first, second, false)
            } else if second.use_count > first.use_count {
                (second, first, false)
            } else {
                (first, second, false)
            };
            let shared = overlap.shared.join(", ");
            if both_pinned {
                writeln!(
                    report,
                    "{}. `{}` and `{}` share {}% of description terms ({}). Both are pinned, so leave both alone.",
                    index + 1,
                    overlap.first,
                    overlap.second,
                    overlap.similarity,
                    shared
                )
                .unwrap();
                continue;
            }
            let mode = if survivor.origin == learning::Origin::Agent {
                "merge the unique rules into the survivor, then archive the weaker copy"
            } else {
                "archive the weaker copy; the survivor is operator-owned, so do not rewrite it"
            };
            writeln!(
                report,
                "{}. Keep `{}` ({} read(s), {}), fold `{}` ({} read(s), {}) in: {} ({}% shared terms: {}).",
                index + 1,
                survivor.key,
                survivor.use_count,
                if survivor.pinned { "pinned" } else { origin_label(survivor) },
                weaker.key,
                weaker.use_count,
                origin_label(weaker),
                mode,
                overlap.similarity,
                shared
            )
            .unwrap();
        }
        if overlaps.len() > MAX_PLAN_ROWS {
            writeln!(
                report,
                "\n{} more near-duplicate pair(s) not listed here.",
                overlaps.len() - MAX_PLAN_ROWS
            )
            .unwrap();
        }
    }
    writeln!(report).unwrap();

    writeln!(report, "## Cleanup plan").unwrap();
    writeln!(
        report,
        "Current aging windows: never-read prunes after {} days, stale after {} days, idle archive after {} days. Pinned skills are exempt; archiving hides a skill from the catalog but keeps its file on disk for restore.",
        unused_days, stale_days, archive_days
    )
    .unwrap();
    writeln!(report).unwrap();
    writeln!(report, "### Never-read skills eligible for pruning now").unwrap();
    if eligible_prune.is_empty() {
        writeln!(
            report,
            "None. Every live never-read skill is newer than the {}-day window, or has no ledger age.",
            unused_days
        )
        .unwrap();
    } else {
        writeln!(
            report,
            "{} live never-read skill(s) are past the {}-day window and can be archived now:",
            eligible_prune.len(),
            unused_days
        )
        .unwrap();
        for (age, key) in eligible_prune.iter().take(MAX_PLAN_ROWS) {
            writeln!(report, "- `{key}` ({age} days)").unwrap();
        }
        if eligible_prune.len() > MAX_PLAN_ROWS {
            writeln!(
                report,
                "- ... and {} more.",
                eligible_prune.len() - MAX_PLAN_ROWS
            )
            .unwrap();
        }
    }
    writeln!(report).unwrap();
    writeln!(report, "### Stale skills").unwrap();
    if stale_skills.is_empty() {
        writeln!(report, "None.").unwrap();
    } else {
        writeln!(
            report,
            "{} live skill(s) are marked stale:",
            stale_skills.len()
        )
        .unwrap();
        for key in stale_skills.iter().take(MAX_PLAN_ROWS) {
            writeln!(report, "- `{key}`").unwrap();
        }
        if stale_skills.len() > MAX_PLAN_ROWS {
            writeln!(
                report,
                "- ... and {} more.",
                stale_skills.len() - MAX_PLAN_ROWS
            )
            .unwrap();
        }
    }
    writeln!(report).unwrap();
    writeln!(
        report,
        "### Bodies over the {}-byte auto-inject budget",
        skills::MAX_INJECT_BYTES
    )
    .unwrap();
    if oversized.is_empty() {
        writeln!(report, "None.").unwrap();
    } else {
        writeln!(
            report,
            "{} live skill(s) are too large to auto-inject; they are already redirected to `read_skill`, and splitting their reference detail into support files keeps the main procedure small:",
            oversized.len()
        )
        .unwrap();
        for skill in oversized.iter().take(MAX_PLAN_ROWS) {
            writeln!(report, "- `{}` ({} bytes)", skill.key, skill.bytes).unwrap();
        }
        if oversized.len() > MAX_PLAN_ROWS {
            writeln!(
                report,
                "- ... and {} more.",
                oversized.len() - MAX_PLAN_ROWS
            )
            .unwrap();
        }
    }
    writeln!(report).unwrap();
    writeln!(report, "### Description lint").unwrap();
    if lint.is_empty() {
        writeln!(report, "No warnings.").unwrap();
    } else {
        writeln!(
            report,
            "{} live skill description(s) have a retrieval warning; rewrite each to start with \"Use when\" or \"Use for\", stay under {} characters, and share a word with its key:",
            lint.len(),
            skills::MAX_DESCRIPTION_CHARS
        )
        .unwrap();
        for (key, warnings) in lint.iter().take(MAX_PLAN_ROWS) {
            let first = warnings.first().map_or("warning", String::as_str);
            writeln!(report, "- `{key}`: {first}").unwrap();
        }
        if lint.len() > MAX_PLAN_ROWS {
            writeln!(report, "- ... and {} more.", lint.len() - MAX_PLAN_ROWS).unwrap();
        }
    }
    writeln!(report).unwrap();
    writeln!(report, "## Applying the plan").unwrap();
    writeln!(
        report,
        "This audit changed nothing. Reply with the items to apply, or use the maintenance action on the Skills page to run pruning and the bounded consolidation review. Consolidation never rewrites an operator skill and never archives a pinned one."
    )
    .unwrap();

    Ok(AuditReport {
        title,
        report,
        summary,
    })
}

fn origin_label(skill: &Skill) -> &'static str {
    match skill.origin {
        learning::Origin::Agent => "learned",
        learning::Origin::Operator => "operator",
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::skills::FILE_NAME;

    fn write_skill(library: &std::path::Path, key: &str, description: &str, body: &str) {
        let directory = library.join(key);
        std::fs::create_dir_all(&directory).expect("skill dir");
        std::fs::write(
            directory.join(FILE_NAME),
            format!("---\nname: {key}\ndescription: {description}\n---\n\n{body}\n"),
        )
        .expect("skill file");
    }

    #[test]
    fn the_audit_reports_duplicates_cleanup_candidates_and_lint() {
        let dir = tempfile::tempdir().expect("temp dir");
        let library = dir.path().join("skills");
        write_skill(
            &library,
            "openscreens-build",
            "Build the OpenScreens iOS app for a physical device using Xcode.",
            &"x".repeat(9_000),
        );
        write_skill(
            &library,
            "openscreens-deploy",
            "Builds the OpenScreens iOS app for a physical device using Xcode.",
            "short body",
        );
        write_skill(
            &library,
            "old-skill",
            "Use when handling legacy things.",
            "short body",
        );
        let db = Db::open_in_memory().expect("db");
        learning::sync_library(&db, &library).expect("ledger");
        db.with_conn(|conn| {
            conn.execute(
                "UPDATE skill_usage SET use_count = 3 WHERE key = 'openscreens-build'",
                [],
            )?;
            conn.execute(
                "UPDATE skill_usage SET created_at = strftime('%Y-%m-%dT%H:%M:%fZ','now','-40 days'), \
                 last_activity_at = strftime('%Y-%m-%dT%H:%M:%fZ','now','-40 days') \
                  WHERE key = 'old-skill'",
                [],
            )?;
            Ok(())
        })
        .expect("ages");

        let report = build(&db, Some(&library.to_string_lossy())).expect("audit");
        assert_eq!(report.summary.total, 3);
        assert_eq!(report.summary.active, 3);
        assert_eq!(report.summary.duplicates, 1);
        assert_eq!(report.summary.oversized, 1);
        assert_eq!(
            report.summary.never_used, 2,
            "old-skill and openscreens-deploy"
        );
        assert!(report.summary.lint_warnings >= 2);
        assert!(
            report.title.starts_with("Skill audit - "),
            "{}",
            report.title
        );
        let text = &report.report;
        assert!(text.contains("# Skill library audit"), "{text}");
        assert!(text.contains("## Consolidation plan"), "{text}");
        assert!(text.contains("openscreens-build"), "{text}");
        assert!(text.contains("openscreens-deploy"), "{text}");
        assert!(
            text.contains("archive the weaker copy; the survivor is operator-owned"),
            "{text}"
        );
        assert!(text.contains("## Cleanup plan"), "{text}");
        assert!(text.contains("old-skill"), "{text}");
        assert!(
            text.contains("Bodies over the 8192-byte auto-inject budget"),
            "{text}"
        );
        assert!(
            text.contains("`openscreens-build` (") && text.contains("bytes)"),
            "{text}"
        );
        assert!(text.contains("## Description lint"), "{text}");
        assert!(text.contains("Applying the plan"), "{text}");
    }

    #[test]
    fn an_empty_library_reports_no_candidates_without_error() {
        let dir = tempfile::tempdir().expect("temp dir");
        let library = dir.path().join("skills");
        std::fs::create_dir_all(&library).expect("library");
        let db = Db::open_in_memory().expect("db");
        let report = build(&db, Some(&library.to_string_lossy())).expect("audit");
        assert_eq!(report.summary.total, 0);
        assert!(
            report.report.contains("Nothing to consolidate"),
            "{}",
            report.report
        );
        assert!(
            report.report.contains("No maintenance pass has run yet."),
            "{}",
            report.report
        );
    }

    #[test]
    fn an_audit_does_not_change_a_skill_file() {
        let dir = tempfile::tempdir().expect("temp dir");
        let library = dir.path().join("skills");
        write_skill(
            &library,
            "openscreens-build",
            "Build the OpenScreens iOS app for a physical device using Xcode.",
            "body",
        );
        write_skill(
            &library,
            "openscreens-deploy",
            "Builds the OpenScreens iOS app for a physical device using Xcode.",
            "body",
        );
        let before = std::fs::read_to_string(library.join("openscreens-build").join(FILE_NAME))
            .expect("file");
        let db = Db::open_in_memory().expect("db");
        let report = build(&db, Some(&library.to_string_lossy())).expect("audit");
        assert_eq!(report.summary.duplicates, 1);
        assert_eq!(
            std::fs::read_to_string(library.join("openscreens-build").join(FILE_NAME))
                .expect("file"),
            before
        );
        assert!(library.join("openscreens-deploy").exists());
    }
}
