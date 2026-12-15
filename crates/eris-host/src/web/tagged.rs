//! Tool calls that arrived as text, in the tagged spelling.
//!
//! The DSML recovery in [`crate::web::dsml`] reads back one spelling of a tool
//! call written as prose. Another family of models writes a different one - a
//! Studio model asked to build a driver answered with the whole call spelled
//! out:
//!
//! ```text
//! <tool_call>
//! <function=run_command>
//! <parameter=command>
//! cd /home/fihadmin/kallisti-workspace && ls -la
//! </parameter>
//! </function>
//! </tool_call>
//! ```
//!
//! So nothing ran, and the model then described work it had not done. The
//! grounding guard caught the false claim, but a guard that says "that did not
//! happen" is not a repair: the call was there, spelled out, and the daemon did
//! not run it.
//!
//! So the markup is read back into a real call. The daemon runs it, the tool
//! result comes back, and the model continues from a tool result instead of
//! from its own imagination.
//!
//! The JSON spelling is understood too, because another model family writes
//! `<tool_call>{"name": "run_command", "arguments": {...}}</tool_call>`.
//!
//! Nothing here guesses. A block with no name is not a call, and the markup is
//! removed from the answer either way, so what the operator reads is the model's
//! prose and not its plumbing.

use serde_json::{Map, Value};

use crate::web::dsml::Recovered;

/// The markup that opens a tool call, in the spellings the models use.
///
/// The zero-width space is in some of them: a model that emits `<tool_call>`
/// with an invisible character between the bracket and the word is still
/// writing a tool call, and refusing to read it is how a turn ends with the work
/// described instead of done.
const OPENERS: &[&str] = &["<tool_call>", "<tool_call>", "<tool_call>", "<tool_call>"];

/// The markup that closes one.
const CLOSERS: &[&str] = &[
    "</tool_call>",
    "</tool_call>",
    "</tool_call>",
    "</tool_call>",
];

/// Whether the text holds a tool call written as prose.
#[must_use]
pub fn has_tool_call(text: &str) -> bool {
    OPENERS.iter().any(|opener| text.contains(opener))
}

/// The calls the text holds, and the text with the markup removed.
///
/// `None` when there is no markup at all, so a caller can tell "no call here"
/// from "a call here that could not be read".
#[must_use]
pub fn recover(text: &str) -> Option<Recovered> {
    if !has_tool_call(text) {
        return None;
    }
    let mut visible = String::with_capacity(text.len());
    let mut calls = Vec::new();
    let mut rest = text;
    loop {
        let Some((before, after)) = split_at_first(rest, OPENERS) else {
            visible.push_str(rest);
            break;
        };
        visible.push_str(before);
        let (body, tail) = match split_at_first(after, CLOSERS) {
            Some((body, tail)) => (body, tail),
            // An opener with no closer: the model was cut off mid-call. The
            // block is still read, because a truncated call is better than none.
            None => (after, ""),
        };
        if let Some(call) = parse_block(body, calls.len()) {
            calls.push(call);
        }
        rest = tail;
        if rest.is_empty() {
            break;
        }
    }
    Some(Recovered {
        text: visible.trim().to_owned(),
        calls,
    })
}

/// The first place one of the needles appears, and what is around it.
fn split_at_first<'a>(text: &'a str, needles: &[&str]) -> Option<(&'a str, &'a str)> {
    let mut best: Option<(usize, usize)> = None;
    for needle in needles {
        if let Some(at) = text.find(needle)
            && best.is_none_or(|(best_at, _)| at < best_at)
        {
            best = Some((at, needle.len()));
        }
    }
    let (at, len) = best?;
    Some((&text[..at], &text[at + len..]))
}

/// One call, from one block of markup.
fn parse_block(block: &str, index: usize) -> Option<core_domain::ToolCall> {
    let trimmed = block.trim();
    // The JSON spelling: the whole body is one object.
    if trimmed.starts_with('{') {
        return parse_json_block(trimmed, index);
    }
    // The tagged spelling: `<function=NAME>` then `<parameter=NAME>` blocks.
    let name = tagged_function_name(block)?;
    let arguments = tagged_parameters(block);
    core_domain::ToolCall::new(
        u32::try_from(index).ok()?,
        format!("tagged-{index}"),
        name.trim(),
        arguments,
    )
    .ok()
}

/// The function name from `<function=NAME>`.
fn tagged_function_name(block: &str) -> Option<String> {
    let at = block.find("<function=")?;
    let rest = &block[at + "<function=".len()..];
    let end = rest.find(['>', '\n']).unwrap_or(rest.len());
    let name = rest[..end].trim().trim_matches('"').trim();
    (!name.is_empty()).then(|| name.to_owned())
}

/// The parameters from `<parameter=NAME>value</parameter>` blocks.
///
/// A parameter whose value is not valid JSON is kept as a string, because a
/// shell command is not JSON and the model wrote it the way a command is
/// written. A parameter that IS JSON is kept as JSON, so a number or an object
/// arrives as the tool asked for it.
fn tagged_parameters(block: &str) -> Value {
    let mut map = Map::new();
    let mut cursor = 0usize;
    while let Some(at) = block[cursor..].find("<parameter=") {
        let start = cursor + at;
        let after = &block[start + "<parameter=".len()..];
        let name_end = after.find(['>', '\n']).unwrap_or(after.len());
        let name = after[..name_end].trim().trim_matches('"').trim().to_owned();
        let tail = &after[name_end..];
        let body = tail.strip_prefix('>').unwrap_or(tail);
        let (value, consumed) = match body.find("</parameter>") {
            Some(end) => (&body[..end], end + "</parameter>".len()),
            None => (body, body.len()),
        };
        if !name.is_empty() {
            map.insert(name, parameter_value(value.trim()));
        }
        cursor = start + "<parameter=".len() + name_end + consumed;
        if cursor >= block.len() {
            break;
        }
    }
    Value::Object(map)
}

/// A parameter's value, as JSON when it is JSON and as a string when it is not.
fn parameter_value(value: &str) -> Value {
    if value.is_empty() {
        return Value::String(String::new());
    }
    match serde_json::from_str::<Value>(value) {
        Ok(parsed) => parsed,
        Err(_) => Value::String(value.to_owned()),
    }
}

/// The JSON spelling: `{"name": "...", "arguments": {...}}`.
fn parse_json_block(block: &str, index: usize) -> Option<core_domain::ToolCall> {
    let parsed: Value = serde_json::from_str(block).ok()?;
    let name = parsed.get("name")?.as_str()?.to_owned();
    let arguments = parsed
        .get("arguments")
        .cloned()
        .unwrap_or_else(|| Value::Object(Map::new()));
    core_domain::ToolCall::new(
        u32::try_from(index).ok()?,
        format!("tagged-{index}"),
        name.trim(),
        arguments,
    )
    .ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The exact markup a Studio model produced when it wrote its tool call as
    /// prose instead of as a call.
    const REAL: &str = "\
<tool_call>
<function=run_command>
<parameter=command>
cd /home/fihadmin/kallisti-workspace && echo \"=== workspace md ===\" && ls -la IPHONE-STEALTH-WDA.md 2>&1
</parameter>
</function>
</tool_call>";

    #[test]
    fn a_tool_call_written_as_prose_is_read_back() {
        let recovered = recover(REAL).expect("the markup was read");
        assert_eq!(recovered.calls.len(), 1, "one call was written");
        assert_eq!(recovered.calls[0].name, "run_command");
        let command = recovered.calls[0].arguments["command"]
            .as_str()
            .expect("a command");
        assert!(
            command.contains("IPHONE-STEALTH-WDA.md"),
            "the command came through whole: {command}"
        );
    }

    #[test]
    fn the_markup_stops_being_the_answer() {
        let recovered = recover(REAL).expect("the markup was read");
        assert!(
            !recovered.text.contains("tool_call"),
            "the operator reads prose, not plumbing: {}",
            recovered.text
        );
        assert!(
            !recovered.text.contains("function="),
            "the operator reads prose, not plumbing: {}",
            recovered.text
        );
    }

    #[test]
    fn the_json_spelling_is_read_back_too() {
        let text =
            r#"<tool_call>{"name": "run_command", "arguments": {"command": "ls -la"}}</tool_call>"#;
        let recovered = recover(text).expect("the markup was read");
        assert_eq!(recovered.calls.len(), 1, "one call was written");
        assert_eq!(recovered.calls[0].name, "run_command");
        assert_eq!(recovered.calls[0].arguments["command"], "ls -la");
    }

    #[test]
    fn a_turn_with_no_markup_produces_no_call() {
        assert!(recover("I wrote the file and it is there.").is_none());
        assert!(!has_tool_call("I wrote the file and it is there."));
    }

    #[test]
    fn a_command_that_is_not_json_arrives_as_a_string() {
        let text = "<tool_call>\n<function=run_command>\n<parameter=command>\nls -la | head\n</parameter>\n</tool_call>";
        let recovered = recover(text).expect("the markup was read");
        assert_eq!(recovered.calls[0].arguments["command"], "ls -la | head");
    }

    #[test]
    fn a_parameter_that_is_json_arrives_as_json() {
        let text = "<tool_call>\n<function=write_file>\n<parameter=content>\n{\"a\": 1}\n</parameter>\n</tool_call>";
        let recovered = recover(text).expect("the markup was read");
        assert_eq!(recovered.calls[0].arguments["content"]["a"], 1);
    }

    #[test]
    fn several_calls_are_all_read() {
        let text = "<tool_call>\n<function=run_command>\n<parameter=command>\nls\n</parameter>\n</tool_call>\nsomething\n<tool_call>\n<function=read_file>\n<parameter=path>\n/tmp/x\n</parameter>\n</tool_call>";
        let recovered = recover(text).expect("the markup was read");
        assert_eq!(recovered.calls.len(), 2, "both calls were written");
        assert_eq!(recovered.calls[0].name, "run_command");
        assert_eq!(recovered.calls[1].name, "read_file");
    }

    #[test]
    fn prose_around_the_markup_is_kept() {
        let text = "I will do this now.\n<tool_call>\n<function=run_command>\n<parameter=command>\nls\n</parameter>\n</tool_call>\nThen I will report.";
        let recovered = recover(text).expect("the markup was read");
        assert!(
            recovered.text.contains("I will do this now."),
            "the prose around it is the answer: {}",
            recovered.text
        );
        assert!(
            recovered.text.contains("Then I will report."),
            "the prose around it is the answer: {}",
            recovered.text
        );
    }
}
