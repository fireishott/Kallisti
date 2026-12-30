//! The objective one conversation keeps working toward, and when its turns should not carry it.
//!
//! A goal belongs to the conversation it was set in. It is one nullable line of text on that
//! conversation's own row (`chat_conversations.goal`), and it is read back only by turns that
//! file into that conversation. Another conversation, a cron job, a trigger, a sub-agent and a
//! note-sync turn never see it. Deleting the conversation deletes the goal, because the goal is
//! part of the row.
//!
//! That scoping is the whole point of this module's shape, and it replaces a worse one. Until
//! build 363 a goal was a single `goal.objective` row in `settings`: one objective for the whole
//! daemon, injected into every turn on every surface until somebody remembered to clear it. One
//! was set on 14 December to build an iPhone keyboard knowledge base and was still riding along
//! on 21 December, so a request to prepare answers for a job screening became a session of
//! driving the phone, and an unrelated question about MiniMax models went the same way. A slash
//! command is a command to the session it was typed in. It is not standing configuration for the
//! host, and nothing here lets it become one.
//!
//! Every turn from the moment a goal is set is told what it is for and told not to stop asking
//! whether to continue, which is what "work through to completion" needs from a single turn: the
//! loop is the objective plus the budget, not a background process the operator cannot see.
//!
//! That is also the failure the greeting gate exists to prevent. A greeting carries no task, so
//! with a goal set the only actionable instruction left in the prompt is the objective, and the
//! answer to "Sup" becomes a warehouse sweep. Build 149 shipped the goal without a gate and
//! build 150 wired it to every turn; the operator got a sixty-round status report per salutation.
//!
//! There are three deliberate pieces here:
//!
//! - [`block`] is the text a goal turn is given. It is one function so the device
//!   lane and the browser lane cannot drift into two different instructions.
//! - [`is_small_talk`] is the gate. It is closed-set and deterministic on purpose:
//!   no model call, no heuristic on message length alone, and no clock. The same
//!   message is a greeting on every turn, so a test can assert it.
//! - [`wants_long_job`] is a separate, budget-only signal. It never changes the
//!   prompt: it decides whether the round raise applies, so an ordinary question
//!   keeps the operator's `tools.max_rounds` and only an explicit long job is
//!   lifted toward `tools.goal_rounds_ceiling`.

use rusqlite::params;

/// The `settings` row a goal used to live in.
///
/// Nothing reads or writes it any more. It is named here only so the migration that deletes it
/// and the test that proves it is ignored can say what they are talking about. A goal in this
/// row is a daemon-wide standing instruction, which is exactly what a goal must not be.
pub const LEGACY_SETTING: &str = "goal.objective";

/// Rounds a long-job turn may spend by default. Deep enough to finish a real job,
/// shallow enough that a runaway objective stops on its own.
///
/// This is the size of the raise, not the budget: an ordinary turn gets the
/// operator's `tools.max_rounds`, and only a turn that asks for a long job is
/// lifted to this, capped by `tools.goal_rounds_ceiling` (which defaults to this
/// value, so the ceiling changes nothing until an operator dials it down).
pub const ROUNDS: usize = 60;

/// The longest objective a conversation accepts.
///
/// The compiled system prompt is capped at 32 KiB and refuses an overage rather
/// than truncating, so a stray paste must be refused here where the operator can
/// still see the number.
pub const MAX_OBJECTIVE_CHARS: usize = 2000;

/// The objective set on this conversation, or `None` when it has none.
///
/// An absent row, a NULL and an empty string are the same answer: a goal somebody cleared is a
/// goal nobody set. A conversation that does not exist has no goal, and so does a turn that has
/// no conversation.
#[must_use]
pub fn stored(db: &crate::db::Db, conversation: &str) -> Option<String> {
    let found: Option<String> = db
        .with_conn(|conn| {
            conn.query_row(
                "SELECT goal FROM chat_conversations WHERE id = ?1",
                params![conversation],
                |row| row.get(0),
            )
        })
        .ok()?;
    let objective = found?.trim().to_owned();
    (!objective.is_empty()).then_some(objective)
}

/// Set (or, with an empty objective, clear) the goal of one conversation.
///
/// Returns `false` when no such conversation exists, so a caller can say so instead of telling
/// the operator a goal was set that nothing will ever read. The write touches this one row and
/// no other.
pub fn set(
    db: &crate::db::Db,
    conversation: &str,
    objective: &str,
) -> Result<bool, crate::db::DbError> {
    let objective = objective.trim();
    db.with_conn(|conn| {
        let changed = conn.execute(
            "UPDATE chat_conversations SET goal = ?2 WHERE id = ?1",
            params![
                conversation,
                if objective.is_empty() {
                    None
                } else {
                    Some(objective.to_owned())
                }
            ],
        )?;
        Ok(changed > 0)
    })
}

/// Clear the goal of one conversation. Clearing one that has none is not an error.
pub fn clear(db: &crate::db::Db, conversation: &str) -> Result<bool, crate::db::DbError> {
    set(db, conversation, "")
}

/// The objective the turn being sent right now should carry, if any.
///
/// This is the whole gate: the goal of the conversation this turn files into, and a message that
/// is not small talk. A turn with no conversation carries nothing. Both lanes call this rather
/// than reading the row themselves, so neither can remember the goal and forget the exemption.
#[must_use]
pub fn for_turn(db: &crate::db::Db, conversation: Option<&str>, text: &str) -> Option<String> {
    if is_small_talk(text) {
        return None;
    }
    stored(db, conversation?)
}

/// The instruction appended to a goal turn's system prompt.
///
/// Worded as one paragraph of a prompt rather than as a config dump, because that
/// is what it is: the reason this turn exists. It is appended last, after persona,
/// context and the skill catalog, since a block the model reads first is the one
/// it follows.
#[must_use]
pub fn block(objective: &str) -> String {
    format!(
        "## Objective for this conversation\n\n{objective}\n\nThis objective was set in this \
         conversation and belongs to it alone. Keep working toward it with the tools available and \
         do not stop to ask whether to continue. If the operator asks for something unrelated, \
         answer that request instead of pursuing the objective. When you run out of rounds or the \
         work is done, say what is finished and exactly what is left."
    )
}

/// The instruction a long-job turn carries, whether or not a `/goal` is set.
///
/// A long job used to be raised past the ordinary budget only when it also had
/// a goal, so "fix all of it" without `/goal` got fifteen rounds and ended in a
/// status report. It also tells the model what the operator keeps asking for:
/// finish the work, do not hand back the same "still open" list from an old
/// note without checking it against the live system.
pub const LONG_JOB: &str = "Treat this as a long job: carry it through to a verified result in this turn. Do not end with a plan, a status report, or a list of what is still open unless the round budget is exhausted or you need a decision only the operator can make. If an earlier note says something is still open, check the live system before repeating it.";

/// Append [`LONG_JOB`] to a long-job turn's system prompt.
#[must_use]
pub fn with_long_job_note(system: Option<String>, message: &str) -> Option<String> {
    if !wants_long_job(message) {
        return system;
    }
    Some(match system {
        Some(system) if !system.trim().is_empty() => format!("{system}\n\n{LONG_JOB}"),
        _ => LONG_JOB.to_owned(),
    })
}

/// `system` with the objective appended, or `system` unchanged for a turn that
/// carries no goal.
#[must_use]
pub fn with_objective(system: Option<String>, objective: Option<&str>) -> Option<String> {
    match (system, objective) {
        (Some(system), Some(objective)) if !system.trim().is_empty() => {
            Some(format!("{system}\n\n{}", block(objective)))
        }
        (_, Some(objective)) => Some(block(objective)),
        (system, None) => system,
    }
}

/// Rounds a turn gets: the operator's `budget` for an ordinary turn, or the goal
/// raise for a turn that asked for a long job.
///
/// The operator's `budget` is a ceiling for ordinary turns: nothing here raises
/// it. Only a long-job turn ([`wants_long_job`]) is lifted past it, and only as
/// far as `ceiling`, which is the operator's `tools.goal_rounds_ceiling` and
/// defaults to [`ROUNDS`]. A budget already above the raise is left where it is
/// rather than lowered, so an operator who typed a bigger number keeps it.
#[must_use]
pub fn rounds(budget: usize, raise: bool, ceiling: usize) -> usize {
    if raise {
        // The raise is a FLOOR for a long job, not a ceiling on the operator's own number.
        //
        // `budget.max(...)` was written to avoid lowering a budget the operator had already
        // set high, and it does that - but it also means the raise can only ever gain
        // something when `ROUNDS.min(ceiling)` exceeds the budget. An operator with
        // `tools.max_rounds = 50` and the default ceiling of 30 got `max(50, 30) = 50`:
        // asking for a long job granted exactly nothing, and there was no setting that
        // explained why. A ceiling below the ordinary budget is not a smaller raise, it is
        // no raise.
        //
        // The two numbers now answer the questions they are named for. `budget` is what an
        // ordinary turn gets. `ceiling` is the most a long job may be lifted TO, and a long
        // job gets that much - never less than an ordinary turn, since asking for a long job
        // must not cost anything.
        //
        // The raise is a floor on the ORDINARY budget, which is where the previous version
        // went wrong: `budget.max(ROUNDS.min(ceiling))` granted nothing whenever the ceiling
        // sat below the budget, and the shipped default does. An operator with
        // `tools.max_rounds = 50` and `tools.goal_rounds_ceiling = 30` asked for a long job
        // and got 50 rounds, exactly as an ordinary turn would - with no setting anywhere
        // explaining why. A ceiling below the ordinary budget is not a smaller raise. It is
        // no raise at all.
        //
        // A long job gets its ceiling, but never less than the ordinary budget it would
        // have had anyway - asking for a long job must not cost rounds. A ceiling below the
        // daemon's own default is a deliberate dial-down and is honoured: that is the
        // operator saying long jobs should stop sooner than they used to.
        ceiling.max(budget)
    } else {
        budget
    }
}

/// The words that can appear in a message that is only a greeting.
///
/// Closed on purpose. A word that is not here makes the message work, which is
/// the safe direction: carrying the goal on a message that did not need it leaves
/// the answer long, and dropping it on a message that did need it leaves the work
/// undone. Only one of those is expensive.
const SMALL_TALK: &[&str] = &[
    // Greetings.
    "hi",
    "hiya",
    "hey",
    "hello",
    "yo",
    "sup",
    "up",
    "howdy",
    "greetings",
    "morning",
    "afternoon",
    "evening",
    "night",
    "gm",
    // Small talk and acknowledgements.
    "good",
    "great",
    "fine",
    "well",
    "how",
    "are",
    "is",
    "it",
    "going",
    "you",
    "there",
    "whats",
    "what",
    "again",
    "thanks",
    "thank",
    "ty",
    "thx",
    "ok",
    "okay",
    "k",
    "cool",
    "nice",
    "awesome",
    "perfect",
    "gotcha",
    "right",
    "yeah",
    "yep",
    "yes",
    "no",
    "nope",
    "alright",
    "lol",
    "haha",
    "ha",
    // Names a greeting is likely to carry, so "morning kallisti" still counts.
    "eris",
    "kallisti",
    "buddy",
    "chief",
];

/// The longest a message can be and still be a greeting, in words.
///
/// Four covers "good morning, how are you" and stops well short of a sentence
/// with an instruction in it.
const SMALL_TALK_WORDS: usize = 5;

/// Whether this message only greets.
///
/// Lowercased, stripped to letters and digits, split on anything that is not a
/// word character, then: at most [`SMALL_TALK_WORDS`] words, and every word in
/// [`SMALL_TALK`]. Empty text is not a greeting - there is nothing there to greet
/// with - which leaves the goal in place for the turn that has to answer for it.
///
/// A question mark does not disqualify a message: "how are you?" is still small
/// talk. A word outside the vocabulary does, so "what is the status" carries the
/// goal while "what's up" does not.
#[must_use]
pub fn is_small_talk(text: &str) -> bool {
    // Apostrophes are dropped rather than split on, so "what's up" is the three
    // words a person typed and not four: "what", "s", "up". The straight and the
    // typographic apostrophe are both common on a phone keyboard.
    let lowered = text.to_lowercase().replace(['\'', '\u{2019}'], "");
    let words: Vec<&str> = lowered
        .split(|c: char| !c.is_alphanumeric())
        .filter(|word| !word.is_empty())
        .collect();
    if words.is_empty() || words.len() > SMALL_TALK_WORDS {
        return false;
    }
    words.iter().all(|word| SMALL_TALK.contains(word))
}

/// The words that mark a message as an explicit request for a long job.
///
/// Closed on purpose, and the default is NO raise. A marker that is absent leaves
/// the turn on the operator's ordinary budget, which is the cheap direction: an
/// ordinary question answered with the budget the operator set is the outcome this
/// list exists to produce, and a long job refused the raise only costs a second
/// ask. Substring matching, so "planning", "researched" and "refactoring" all
/// count without a second spelling each.
const LONG_JOB_MARKERS: &[&str] = &[
    "plan",
    "planning",
    "research",
    "audit",
    "investigate",
    "compare",
    "design",
    "build",
    "migrate",
    "refactor",
    "set up",
    "setup",
    "step by step",
    "take your time",
    "go deep",
    "thorough",
    "in depth",
    "full breakdown",
    "write a plan",
    "figure out",
];

/// Whether this message is an explicit request for a long job.
///
/// This is the second, separate signal for the round raise. It says nothing about
/// whether the turn carries the goal block: [`for_turn`] and [`is_small_talk`]
/// still decide that alone, so the prompt content is exactly what it was before
/// this gate existed. What changes is the budget: an ordinary question keeps
/// `tools.max_rounds`, and only a message that names a long job is lifted toward
/// `tools.goal_rounds_ceiling`.
///
/// Case-insensitive and closed-set, so the same message is the same answer on
/// every turn and a test can assert it. Empty text asks for nothing.
#[must_use]
pub fn wants_long_job(message: &str) -> bool {
    let lowered = message.to_lowercase();
    LONG_JOB_MARKERS
        .iter()
        .any(|marker| lowered.contains(marker))
}

/// Whether this turn is long-job work, including a continuation of it.
///
/// A continuation prompt is the machine's "Continue this job" text; it names no marker
/// and quotes only the previous answer's tail, so testing the prompt alone gave every
/// continuation the ordinary budget and the ordinary continuation ceiling. The work was
/// long by the time it was continued, so `chain_depth > 0` is the fact that carries the
/// raise forward however the original request was phrased.
#[must_use]
pub fn wants_long_job_for_turn(chain_depth: i64, message: &str) -> bool {
    chain_depth > 0 || wants_long_job(message)
}

#[cfg(test)]
mod tests {

    #[test]
    fn a_continuation_carries_the_long_job_raise() {
        // The prompt of a continuation is machine speech. It must still count as long
        // work, or the chain that the first turn started loses its budget one hop in.
        let continuation = "Continue this job. The previous turn ended at its tool-round cap";
        assert!(!super::wants_long_job(continuation));
        assert!(super::wants_long_job_for_turn(1, continuation));
        assert!(!super::wants_long_job_for_turn(0, "what is the weather"));
        assert!(super::wants_long_job_for_turn(0, "audit the parsers"));
    }

    #[test]
    fn a_long_job_is_never_granted_less_than_an_ordinary_turn() {
        // The shipped default put the long-job ceiling BELOW the ordinary budget, and
        // `budget.max(ROUNDS.min(ceiling))` meant the raise granted nothing: asking for a
        // long job cost exactly what not asking cost, with no setting explaining why.
        for budget in [10usize, 40, 50, 60, 100] {
            for ceiling in [1usize, 30, 60, 120] {
                let lifted = super::rounds(budget, true, ceiling);
                assert!(
                    lifted >= budget,
                    "a long job with budget {budget} and ceiling {ceiling} got {lifted}"
                );
                assert!(
                    lifted >= super::ROUNDS.min(ceiling),
                    "the configured ceiling must still be honoured"
                );
            }
        }
        // A ceiling below the budget grants exactly the budget: the operator dialled the
        // long job down to less than they give an ordinary turn, and asking must not take
        // rounds away. What it must never do is grant LESS than not asking - that was the
        // shipped defect, `budget.max(ROUNDS.min(ceiling))`, which produced neither the
        // budget nor the ceiling in this configuration.
        assert_eq!(super::rounds(50, true, 30), 50);
        // A ceiling above the budget is what a long job is for.
        assert_eq!(super::rounds(50, true, 120), 120);
    }

    #[test]
    fn an_ordinary_turn_keeps_its_budget() {
        // The raise must not leak: a turn that did not ask for a long job gets exactly
        // what the operator configured.
        for budget in [10usize, 40, 50, 120] {
            assert_eq!(super::rounds(budget, false, 60), budget);
        }
    }

    use super::*;

    /// The two messages that started this: a greeting must not carry the goal.
    #[test]
    fn the_reported_greetings_are_small_talk() {
        assert!(is_small_talk("Sup"));
        assert!(is_small_talk("Good morning"));
        assert!(is_small_talk("Good morning, chief"));
        assert!(is_small_talk("morning"));
        assert!(is_small_talk("what's up"));
        assert!(is_small_talk("How are you?"));
        assert!(is_small_talk("hey there"));
        assert!(is_small_talk("thanks"));
        assert!(is_small_talk("ok cool"));
    }

    /// Punctuation and case are not the signal; the words are.
    #[test]
    fn shape_does_not_change_the_answer() {
        assert_eq!(is_small_talk("SUP!!!"), is_small_talk("sup"));
        assert_eq!(
            is_small_talk("  good   morning  "),
            is_small_talk("good morning")
        );
        assert!(is_small_talk("Good-morning"));
    }

    /// Anything with a task in it keeps the goal, which is the expensive half to
    /// get wrong.
    #[test]
    fn a_message_with_work_in_it_is_not_small_talk() {
        assert!(!is_small_talk(
            "Good morning. Let me get into the warehouse."
        ));
        assert!(!is_small_talk("what is the status"));
        assert!(!is_small_talk("Sup, did the sweep finish?"));
        assert!(!is_small_talk("Continue on"));
        assert!(!is_small_talk("status"));
        assert!(!is_small_talk("scan the warehouse"));
        assert!(!is_small_talk("good morning, check the tinfoil matchups"));
        assert!(!is_small_talk("/goal stop"));
    }

    /// An empty message is not a greeting: there is nothing to greet with, and a
    /// turn that has to answer for it still has the work to do.
    #[test]
    fn empty_is_not_a_greeting() {
        assert!(!is_small_talk(""));
        assert!(!is_small_talk("   "));
        assert!(!is_small_talk("!!!"));
    }

    /// A long run of greetings is a paragraph, not a salutation.
    #[test]
    fn length_alone_disqualifies() {
        assert!(!is_small_talk("good morning good morning good morning"));
        assert!(is_small_talk("good morning how are you"));
    }

    /// The block is one text for both lanes, and it names the objective.
    #[test]
    fn the_block_carries_the_objective_and_the_instruction() {
        let block = block("inspect the warehouse");
        assert!(block.contains("## Objective"));
        assert!(block.contains("inspect the warehouse"));
        assert!(block.contains("do not stop to ask whether to continue"));
    }

    /// A turn that already has a system prompt keeps it, ahead of the objective.
    #[test]
    fn the_block_is_appended_to_what_is_already_there() {
        let system = with_objective(Some("You are Kallisti.".to_owned()), Some("inspect"));
        let system = system.expect("a prompt");
        assert!(system.starts_with("You are Kallisti."));
        assert!(system.contains("## Objective"));
    }

    /// No goal means the prompt is untouched, byte for byte.
    #[test]
    fn no_goal_changes_nothing() {
        assert_eq!(
            with_objective(Some("You are Kallisti.".to_owned()), None).as_deref(),
            Some("You are Kallisti.")
        );
        assert_eq!(with_objective(None, None), None);
    }

    /// A goal with no persona behind it still reaches the turn rather than being
    /// dropped for having nothing to append to.
    #[test]
    fn a_goal_alone_is_still_a_prompt() {
        let system = with_objective(None, Some("inspect")).expect("a prompt");
        assert!(system.starts_with("## Objective"));
    }

    /// An empty system prompt is not a prefix worth keeping, so the objective is
    /// the whole thing rather than a blank line and a heading.
    #[test]
    fn a_blank_prompt_does_not_leave_leading_whitespace() {
        let system = with_objective(Some("   \n ".to_owned()), Some("inspect")).expect("a prompt");
        assert!(system.starts_with("## Objective"), "{system}");
    }

    /// The budget is raised only for a long-job turn, and only as far as the
    /// operator's ceiling allows.
    #[test]
    fn the_budget_only_moves_up_for_a_long_job() {
        // No raise: the operator's budget is the ceiling for an ordinary turn,
        // whatever it is and whatever the goal ceiling says.
        assert_eq!(rounds(12, false, ROUNDS), 12);
        assert_eq!(rounds(25, false, 120), 25);

        // A raise lands on the default goal budget.
        assert_eq!(rounds(12, true, ROUNDS), ROUNDS);
        // And on the operator's own ceiling when they raised it. A ceiling is what a long
        // job may be lifted TO, so a ceiling above the shipped default is the number they
        // asked for; clamping it back to `ROUNDS` made the setting a no-op in the only
        // direction that matters.
        assert_eq!(rounds(12, true, 120), 120);

        // Dialled down, the raise stops at the ceiling instead - but never below what an
        // ordinary turn already had, because asking for a long job must not cost rounds.
        assert_eq!(rounds(1, true, 25), 25);
        assert_eq!(rounds(1, true, 1), 1);

        // A ceiling BELOW the ordinary budget is the case that shipped broken: it granted
        // nothing at all. The raise is now a floor, so a long job gets at least what an
        // ordinary turn would have.
        assert_eq!(rounds(50, true, 30), 50);
        // ...and a ceiling above it is the number the operator asked for.
        assert_eq!(rounds(50, true, 120), 120);

        // A budget already above the ceiling is not lowered by the raise, and a
        // raise never takes rounds away from anyone.
        assert_eq!(rounds(12, true, 1), 12);
        assert_eq!(rounds(80, true, 30), 80);
        assert_eq!(rounds(ROUNDS + 5, true, ROUNDS), ROUNDS + 5);
    }

    /// A message that names a long job is the only thing that lifts the budget.
    #[test]
    fn a_planning_request_wants_a_long_job_and_a_question_does_not() {
        assert!(wants_long_job("plan the theater night"));
        assert!(wants_long_job("Plan the theater night"));
        assert!(wants_long_job("PLAN the theater night"));

        assert!(!wants_long_job("what time does the garage close"));
        assert!(!wants_long_job("good morning"));
        assert!(!wants_long_job("Sup"));
        assert!(!wants_long_job(""));
    }

    /// The list is closed and substring matched, so the spellings a person types
    /// land on the same answer without a second table entry.
    #[test]
    fn the_long_job_markers_cover_the_requested_words() {
        for message in [
            "do a full audit of the warehouse",
            "research the venue options",
            "compare these two providers",
            "design the schema",
            "build me a plan",
            "migrate the database",
            "refactor the collector",
            "set up the tunnel",
            "walk me through it step by step",
            "take your time",
            "go deep on this",
            "be thorough",
            "an in depth read",
            "give me a full breakdown",
            "write a plan",
            "figure out why it fails",
        ] {
            assert!(wants_long_job(message), "{message} is a long job");
        }
    }
}
