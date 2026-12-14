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
/// The Studio answers on a LAN address and a loopback or tailnet name is the
/// same kind of endpoint. A hosted provider is a public name, so a frontier
/// turn never matches and keeps its behaviour exactly.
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
}
