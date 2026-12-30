//! Keeping a local model's account of its own turn honest.
//!
//! The operator watched a Studio model report a placed bet, cite a screenshot
//! that was never taken and a directory that was never made, and only admit it
//! after being sworn at. Asking the operator to press harder is not a fix, so
//! the daemon does the pressing: it states the rule up front, restates the
//! request at the checkpoint instead of nudging the model to stop, and checks
//! the artifacts a final answer names against the disk and the tool results
//! before the answer is allowed through.
//!
//! Everything here is a pure function over text and a directory, so it is
//! tested without a model, and none of it applies to a frontier provider.

use std::path::{Path, PathBuf};

/// The standing rule appended to a local model's system prompt.
pub const LOCAL_GROUNDING: &str = "\
Grounding rules for this turn (they override your habit of sounding finished):\n\
- A file, screenshot, directory, process result, bet, send or any state change exists \
only if a tool result IN THIS TURN shows it. Otherwise it is not done.\n\
- Every \"done\" claim quotes its evidence: the path and the command that produced it.\n\
- If a step failed or was never run, say \"not done\" first and name the step.\n\
- Never present earlier turns' work as this turn's, and never name an artifact you did \
not read back.\n\
- Do the work with tools; do not describe work you have not performed.";

/// What a grounded turn needs to know about where it runs.
#[derive(Debug, Clone)]
pub struct Grounding {
    /// The sandbox workspace relative paths are resolved against.
    pub workspace: PathBuf,
}

/// Whether a base URL points at a machine the operator owns.
///
/// The rule lives with the registry, because a local model is both held to what a
/// tool result showed it and priced at zero, and both are the same question.
#[must_use]
pub fn is_local_endpoint(base_url: &str) -> bool {
    crate::providers::is_local_endpoint(base_url)
}

const EXTENSIONS: &[&str] = &[
    "png", "jpg", "jpeg", "gif", "heic", "webp", "pdf", "py", "rs", "sh", "md", "txt", "json",
    "csv", "xlsx", "docx", "pptx", "log", "toml", "yaml", "yml", "db", "sql", "html", "mp4", "wav",
    "mp3", "glb", "zip",
];

const NEGATIONS: &[&str] = &[
    " no ",
    "not ",
    "n't",
    "never",
    "invented",
    "made up",
    "made that up",
    "fabricat",
    "nonexistent",
    "non-existent",
    "missing",
    "does not exist",
    "did not exist",
];

fn is_path_char(c: char) -> bool {
    c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-' | '/' | '~' | '@' | '+')
}

/// The files and directories a reply names, outside code fences.
///
/// A line that is itself a denial ("No p4.png exists") is skipped, because the
/// honest retraction of a made-up file must not be flagged as a claim of it.
#[must_use]
pub fn claimed_paths(text: &str) -> Vec<String> {
    let mut found: Vec<String> = Vec::new();
    let mut fenced = false;
    for line in text.lines() {
        if line.trim_start().starts_with("```") {
            fenced = !fenced;
            continue;
        }
        if fenced {
            continue;
        }
        let lowered = format!(" {} ", line.to_ascii_lowercase());
        if NEGATIONS.iter().any(|mark| lowered.contains(mark)) {
            continue;
        }
        // A URL is a claim about the web, not the disk: drop it before reading paths.
        let without_urls = line
            .split_whitespace()
            .filter(|word| !word.contains("://"))
            .collect::<Vec<_>>()
            .join(" ");
        for raw in without_urls.split(|c: char| !is_path_char(c)) {
            let token = raw.trim_end_matches(['.', '-', '/']).to_owned();
            let is_dir =
                raw.ends_with('/') && raw.len() > 2 && token.chars().any(char::is_alphabetic);
            let is_file = token.rsplit_once('.').is_some_and(|(stem, ext)| {
                !stem.is_empty()
                    && !stem.ends_with('/')
                    && EXTENSIONS.contains(&ext.to_ascii_lowercase().as_str())
            });
            if !(is_dir || is_file) {
                continue;
            }
            let path = if is_dir { raw.to_owned() } else { token };
            if !found.contains(&path) {
                found.push(path);
            }
        }
    }
    found
}

fn exists(workspace: &Path, claimed: &str) -> bool {
    let expanded = match claimed.strip_prefix("~/") {
        Some(rest) => std::env::var_os("HOME")
            .map(|home| PathBuf::from(home).join(rest))
            .unwrap_or_else(|| PathBuf::from(claimed)),
        None => PathBuf::from(claimed),
    };
    if expanded.is_absolute() {
        expanded.exists()
    } else {
        workspace.join(&expanded).exists()
    }
}

/// The claimed artifacts that neither exist nor appeared in this turn's evidence.
///
/// `evidence` is what the model could legitimately have seen: tool arguments,
/// tool output, and what the operator typed. The model's own earlier prose and
/// the daemon's corrections are deliberately not evidence.
#[must_use]
pub fn unverified(text: &str, evidence: &[&str], workspace: &Path) -> Vec<String> {
    claimed_paths(text)
        .into_iter()
        .filter(|path| {
            let bare = path.trim_end_matches('/');
            !exists(workspace, path) && !evidence.iter().any(|seen| seen.contains(bare))
        })
        .collect()
}

/// The correction handed back to the model when its answer names missing things.
#[must_use]
pub fn correction(missing: &[String]) -> String {
    format!(
        "Check before you answer. You named: {}. No tool result in this turn and no file on \
         disk shows any of them. Verify each with a tool now (ls, cat, a fresh screenshot), \
         or retract it and say plainly what was not done. Do not name an artifact you have \
         not read back.",
        missing.join(", ")
    )
}

/// The line put on a reply that still names unverifiable things.
#[must_use]
pub fn warning(missing: &[String]) -> String {
    format!(
        "\u{26a0} unverified claims (no file or tool result backs these): {}",
        missing.join(", ")
    )
}

const OUTCOME_WORDS: &[&str] = &[
    "fixed",
    "cleared",
    "restarted",
    "deployed",
    "resolved",
    "working",
];

const MUTATING_COMMAND_TOKENS: &[&str] = &[
    "restart", "start", "stop", "rm", "mv", "cp", "sed -i", "tee", "post", "delete",
];

fn has_word(text: &str, word: &str) -> bool {
    let bytes = text.as_bytes();
    let word = word.as_bytes();
    bytes.windows(word.len()).enumerate().any(|(i, window)| {
        window.eq_ignore_ascii_case(word)
            && (i == 0 || !bytes[i - 1].is_ascii_alphanumeric())
            && (i + word.len() == bytes.len() || !bytes[i + word.len()].is_ascii_alphanumeric())
    })
}

fn is_mutating(name: &str, arguments: &str) -> bool {
    if name == "write_file" {
        return true;
    }
    if name != "run_command" {
        return false;
    }
    let command = arguments.to_ascii_lowercase();
    if MUTATING_COMMAND_TOKENS
        .iter()
        .any(|token| has_word(&command, token))
    {
        return true;
    }
    let bytes = command.as_bytes();
    bytes.iter().enumerate().any(|(i, &b)| {
        if b != b'>' {
            return false;
        }
        let rest = command[i + 1..].trim_start();
        !rest.is_empty() && !rest.starts_with('&')
    })
}

/// Whether a final answer claims a change happened without a check after it.
///
/// A line that denies the claim ("not fixed") is ignored. A mutating call is
/// `write_file` or a `run_command` that changes state; if there was none, or a
/// tool call followed the last one, the claim is unbacked.
#[must_use]
pub fn unverified_outcome(final_text: &str, tool_calls: &[(&str, &str)]) -> bool {
    let claims = final_text.lines().any(|line| {
        let lowered = line.to_ascii_lowercase();
        !has_word(&lowered, "not") && OUTCOME_WORDS.iter().any(|word| has_word(&lowered, word))
    });
    if !claims {
        return false;
    }
    let Some(last_mutating) = tool_calls
        .iter()
        .rposition(|(name, arguments)| is_mutating(name, arguments))
    else {
        return true;
    };
    last_mutating + 1 == tool_calls.len()
}

/// The correction for an outcome claim that no tool result backs.
#[must_use]
pub fn outcome_correction() -> String {
    "Run a check against the real target now and quote its output in your answer, or say \
     \"not verified\" plainly."
        .to_owned()
}

/// The warning put on a reply that still claims an unverified outcome.
#[must_use]
pub fn outcome_warning() -> String {
    "\u{26a0} unverified outcome: no tool result after the change confirms it".to_owned()
}

const EARLY_QUIT_PHRASES: &[&str] = &[
    "want me to",
    "shall i",
    "should i proceed",
    "next step",
    "you should run",
    "you can run",
    "let me know",
];

/// Whether the end of an answer asks the operator to take over or decide.
#[must_use]
pub fn early_quit(final_text: &str) -> bool {
    let skip = final_text.chars().count().saturating_sub(300);
    let tail = final_text
        .chars()
        .skip(skip)
        .collect::<String>()
        .to_ascii_lowercase();
    EARLY_QUIT_PHRASES
        .iter()
        .any(|phrase| tail.contains(phrase))
}

/// The correction for an answer that stopped to ask instead of continuing.
#[must_use]
pub fn early_quit_correction(original_request: &str) -> String {
    let request: String = original_request.trim().chars().take(600).collect();
    format!(
        "The operator's request was:\n> {request}\n\
         Continue and do it with tools now. Only stop if a missing credential or a \
         user-only decision truly blocks you, and then name it plainly."
    )
}

/// The checkpoint a local model gets in place of the stop-early nudge.
///
/// Restates the operator's request, because a weaker model read the generic
/// wording as a reason to stop or to declare the job complete, and it points at
/// proof rather than at finishing.
#[must_use]
pub fn local_checkpoint(rounds: usize, max_rounds: usize, original: &str) -> String {
    let request: String = original.trim().chars().take(600).collect();
    format!(
        "Checkpoint: {rounds} rounds spent of {max_rounds}. The operator's request was:\n\
         > {request}\n\
         For each part of that request, name the tool result from THIS turn that proves it is \
         done. Anything you cannot point to is NOT done: keep working on it, and if you stop \
         before it is finished say so plainly. Never claim a file, screenshot, send or state \
         change that no tool result showed."
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lan_tailnet_and_loopback_are_local_and_public_hosts_are_not() {
        assert!(is_local_endpoint("http://192.168.1.76:8080/v1"));
        assert!(is_local_endpoint("http://127.0.0.1:8081/v1"));
        assert!(is_local_endpoint(
            "http://fih-mac-studio.tail4d497d.ts.net:8080/v1"
        ));
        assert!(is_local_endpoint("http://172.20.0.5/v1"));
        assert!(!is_local_endpoint("https://api.commandcode.ai/provider/v1"));
        assert!(!is_local_endpoint("https://api.deepseek.com/v1"));
        assert!(!is_local_endpoint("https://8.8.8.8/v1"));
    }

    #[test]
    fn files_and_directories_are_extracted_and_urls_and_fences_are_not() {
        let text = "Saved p4.png and dk-runs/ plus /tmp/out/report.pdf.\n\
                    See https://example.com/a/b.png for more.\n\
                    ```\nexample.py\n```\nDone with 3.5 percent.";
        let paths = claimed_paths(text);
        assert_eq!(paths, vec!["p4.png", "dk-runs/", "/tmp/out/report.pdf"]);
    }

    #[test]
    fn a_retraction_is_not_a_claim() {
        assert!(claimed_paths("No p4.png exists. I made that screen up.").is_empty());
    }

    #[test]
    fn a_made_up_path_is_unverified_and_a_real_or_seen_one_passes() {
        let dir = std::env::temp_dir().join(format!("grounding-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("real.png"), b"x").unwrap();
        let text = "Screenshot real.png and p4.png and seen.log written.";
        let missing = unverified(text, &["ran: tail seen.log"], &dir);
        assert_eq!(missing, vec!["p4.png"]);
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn the_checkpoint_restates_the_request_and_asks_for_proof_not_for_a_stop() {
        let note = local_checkpoint(6, 40, "Place a $1 bet on the Raptors");
        assert!(note.contains("Place a $1 bet on the Raptors"));
        assert!(note.contains("proves it is done"));
        assert!(note.contains("NOT done"));
        assert!(!note.contains("stop calling tools"));
    }

    #[test]
    fn the_correction_names_every_missing_path() {
        let fix = correction(&["p4.png".into(), "dk-runs/".into()]);
        assert!(fix.contains("p4.png") && fix.contains("dk-runs/"));
        assert!(warning(&["p4.png".into()]).contains("unverified claims"));
    }

    #[test]
    fn an_outcome_claim_needs_a_check_after_the_mutating_call() {
        assert!(unverified_outcome("Service restarted.", &[]));
        assert!(unverified_outcome(
            "Service restarted.",
            &[("run_command", r#"{"command":"systemctl restart demo"}"#)]
        ));
        assert!(!unverified_outcome(
            "Service restarted.",
            &[
                ("run_command", r#"{"command":"systemctl restart demo"}"#),
                ("run_command", r#"{"command":"systemctl status demo"}"#)
            ]
        ));
        assert!(!unverified_outcome(
            "Service restarted and status shows active.",
            &[
                ("run_command", r#"{"command":"systemctl restart demo"}"#),
                ("run_command", r#"{"command":"systemctl status demo"}"#)
            ]
        ));
        assert!(unverified_outcome(
            "Service restarted.",
            &[
                ("run_command", r#"{"command":"systemctl status demo"}"#),
                ("run_command", r#"{"command":"systemctl restart demo"}"#)
            ]
        ));
        assert!(unverified_outcome(
            "Filed deployed, nothing shown.",
            &[("run_command", r#"{"command":"echo hi > out.log"}"#)]
        ));
    }

    #[test]
    fn negated_lines_and_non_claims_are_ignored() {
        assert!(!unverified_outcome("The service is not fixed yet.", &[]));
        assert!(!unverified_outcome("I checked the logs.", &[]));
        assert!(unverified_outcome(
            "The file is fixed.",
            &[("run_command", r#"{"command":"sed -i s/a/b/ f"}"#)]
        ));
        assert!(unverified_outcome(
            "Deployed.",
            &[("run_command", r#"{"command":"curl -X POST http://x"}"#)]
        ));
        assert!(unverified_outcome(
            "Cleared.",
            &[("write_file", r#"{"path":"a"}"#)]
        ));
    }

    #[test]
    fn early_quit_is_read_from_the_tail_only() {
        assert!(early_quit("Done for now. Want me to continue?"));
        assert!(early_quit("Let me know if you need more."));
        assert!(early_quit("The next step is to restart it."));
        assert!(!early_quit("All done and verified."));
        let long = format!("want me to continue {}", "x".repeat(400));
        assert!(!early_quit(&long));
        assert!(early_quit_correction("fix the service").contains("fix the service"));
    }
}

#[cfg(test)]
mod word_boundary_tests {
    #[test]
    fn read_only_check_with_format_flag_verifies_a_restart() {
        let calls = [
            ("run_command", r#"{"command":"docker restart app"}"#),
            (
                "run_command",
                r#"{"command":"docker ps --format '{{.Names}}' | grep postgres"}"#,
            ),
        ];
        assert!(!super::unverified_outcome("Restarted.", &calls));
    }
}
