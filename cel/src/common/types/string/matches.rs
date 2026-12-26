//! `string.matches(regex)`, which the interrupt handle can stop.
//!
//! [`Regex::is_match`] takes time in the size of the regex times the length
//! of the text, seconds for a few hundred bytes of CEL, and nothing can stop
//! it. So when there is a handle to poll, the text is matched one byte at a
//! time instead, by the automata that `regex` itself is built on. The result is
//! the same.

use super::String;
use crate::common::functions::{arg, take_args};
use crate::common::types::CelBool;
use crate::common::value::CowVal;
use crate::runtime::Poller;
use crate::ExecutionError;
use regex::{Regex, RegexBuilder};
use regex_automata::hybrid::{self, dfa::DFA};
use regex_automata::nfa::thompson::{self, State, WhichCaptures, NFA};
use regex_automata::{Input, MatchKind};

/// How many states of the regex's NFA are walked in about the time of one
/// step of a [`Poller`].
const NFA_STATES_PER_STEP: usize = 64;

/// The size, in bytes, that each of the NFAs made of a regex is limited to:
/// the default of [`Regex`], spelled out for the NFA made here to have the same.
const MAX_NFA: usize = 10 * (1 << 20);

/// Whether the regex, the second argument, matches anywhere in the first.
pub(super) fn matches<'b, 'v>(
    poller: &mut Poller<'_>,
    args: Vec<CowVal<'b, 'v>>,
) -> Result<CowVal<'b, 'v>, ExecutionError> {
    let [text, pattern] = take_args(args)?;
    let text = arg::<String>(text.as_ref())?.inner();
    let pattern = arg::<String>(pattern.as_ref())?.inner();
    let matched = Matcher::compile(poller, pattern)?.is_match(poller, text)?;
    Ok(CowVal::owned(CelBool::from(matched)))
}

/// Compiles `pattern`, which fails when any of the NFAs it takes is larger than
/// `max_nfa` bytes. It may not take any.
fn compile_regex(pattern: &str, max_nfa: usize) -> Result<Regex, ExecutionError> {
    RegexBuilder::new(pattern)
        .size_limit(max_nfa)
        .build()
        .map_err(|err| invalid(pattern, err))
}

fn invalid(pattern: &str, err: impl std::fmt::Display) -> ExecutionError {
    ExecutionError::function_error("matches", format!("'{pattern}' not a valid regex:\n{err}"))
}

/// A compiled regex, matching either directly via [`Regex`] (when unpolled or
/// literal-only) or byte-by-byte through an interruptible [`DFA`] with an NFA
/// walk fallback.
enum Matcher {
    /// Used when no interrupt handle is set, or when `Regex` handles the
    /// pattern with a literal search in a single pass without an NFA (whose
    /// NFA could otherwise exceed `MAX_NFA`, e.g. thousands of literals or a
    /// shadowed branch like `a|b|a\w{1000}`).
    Regex(Regex),
    /// Stepped through via [`step_through`], falling back to [`walk`] on its
    /// underlying NFA when the DFA quits.
    Automata(Box<DFA>),
}

impl Matcher {
    /// Compiles `pattern`, polling between expensive compilation phases when an
    /// interrupt handle is attached.
    fn compile(poller: &mut Poller<'_>, pattern: &str) -> Result<Self, ExecutionError> {
        if !poller.has_interrupt() {
            return Ok(Self::Regex(compile_regex(pattern, MAX_NFA)?));
        }
        // With no room for any NFA, this only succeeds if `Regex` handles the
        // pattern with a literal search.
        if let Ok(regex) = compile_regex(pattern, 0) {
            poller.poll()?;
            return Ok(Self::Regex(regex));
        }
        poller.poll()?;
        // Validate against `Regex`'s full size limit (including capture groups
        // and any auxiliary NFAs such as for `\p{gcb=LVT}`), then drop it ahead
        // of building the DFA so both aren't retained together.
        compile_regex(pattern, MAX_NFA)?;
        poller.poll()?;
        let dfa = build_dfa(pattern).map_err(|err| invalid(pattern, err))?;
        poller.poll()?;
        Ok(Self::Automata(Box::new(dfa)))
    }

    /// Whether this pattern matches anywhere in `text`, polling on the way.
    fn is_match(&self, poller: &mut Poller<'_>, text: &str) -> Result<bool, ExecutionError> {
        match self {
            Self::Regex(regex) => Ok(regex.is_match(text)),
            Self::Automata(dfa) => match step_through(poller, dfa, text)? {
                Some(matched) => Ok(matched),
                None => walk(poller, dfa.get_nfa(), text),
            },
        }
    }
}

/// Builds the capture-free hybrid [`DFA`] for `pattern`, for [`step_through`].
fn build_dfa(pattern: &str) -> Result<DFA, Box<hybrid::BuildError>> {
    DFA::builder()
        .thompson(
            thompson::Config::new()
                // Capture groups were already accounted for by `compile_regex`;
                // omitting them keeps the NFA smaller and faster to step/walk.
                .which_captures(WhichCaptures::None)
                .nfa_size_limit(Some(MAX_NFA)),
        )
        .configure(
            DFA::config()
                // Any match will do, not only the one `find` would return: the
                // search goes on past those that `step_through` turns down.
                .match_kind(MatchKind::All)
                .unicode_word_boundary(true)
                // A cache too small for the regex is cleared more often,
                // rather than an error.
                .skip_cache_capacity_check(true),
        )
        .build(pattern)
        .map_err(Box::new)
}

fn nfa_steps(states: usize) -> usize {
    states.div_ceil(NFA_STATES_PER_STEP)
}

/// Whether the regex matches anywhere in `text`, polling on the way.
///
/// `None` when the DFA gives up, for [`walk`] to tell: it doesn't support Unicode
/// word boundaries, `\b` and the like, in a text that isn't all ASCII.
fn step_through(
    poller: &mut Poller<'_>,
    dfa: &DFA,
    text: &str,
) -> Result<Option<bool>, ExecutionError> {
    let mut cache = dfa.create_cache();
    let Ok(mut state) = dfa.start_state_forward(&mut cache, &Input::new(text)) else {
        return Ok(None);
    };
    // Reaching a state that isn't in the cache takes a walk of the NFA. There
    // is no telling when that is, so every byte is counted as if it did.
    let steps = nfa_steps(dfa.get_nfa().states().len());
    for (at, &byte) in text.as_bytes().iter().enumerate() {
        poller.advance(steps)?;
        let Ok(next) = dfa.next_state(&mut cache, state, byte) else {
            return Ok(None);
        };
        state = next;
        if state.is_tagged() {
            // Matches are reported one byte late: this one ends at `at`. An
            // empty one may be within a code point, as `(?-u:\B)` is in `é`,
            // which `Regex` doesn't count as a match.
            if state.is_match() && text.is_char_boundary(at) {
                return Ok(Some(true));
            }
            if state.is_dead() {
                return Ok(Some(false));
            }
            if state.is_quit() {
                return Ok(None);
            }
        }
    }
    let end = dfa.next_eoi_state(&mut cache, state);
    Ok(end.ok().map(|state| state.is_match()))
}

/// Whether the regex matches anywhere in `text`, polling on the way.
///
/// It goes through every state that `nfa` can be in at each byte of the text.
/// That's slower than to [`step_through`] it, which remembers them, but it
/// supports any regex on any text.
fn walk(poller: &mut Poller<'_>, nfa: &NFA, text: &str) -> Result<bool, ExecutionError> {
    let bytes = text.as_bytes();
    // The states left to go through at this byte, and those to start the next.
    let mut states = vec![nfa.start_unanchored()];
    let mut next_states = Vec::new();
    // Where in the text each state was last gone through: nowhere to begin with.
    let mut last_at = vec![usize::MAX; nfa.states().len()];
    for at in 0..=bytes.len() {
        let mut walked = 0usize;
        while let Some(id) = states.pop() {
            walked += 1;
            if std::mem::replace(&mut last_at[id.as_usize()], at) == at {
                continue;
            }
            match nfa.state(id) {
                State::ByteRange { trans } => {
                    if trans.matches(bytes, at) {
                        next_states.push(trans.next);
                    }
                }
                State::Sparse(transitions) => next_states.extend(transitions.matches(bytes, at)),
                State::Dense(transitions) => next_states.extend(transitions.matches(bytes, at)),
                State::Look { look, next } => {
                    if nfa.look_matcher().matches(*look, bytes, at) {
                        states.push(*next);
                    }
                }
                State::Union { alternates } => states.extend_from_slice(alternates),
                State::BinaryUnion { alt1, alt2 } => states.extend([*alt1, *alt2]),
                State::Capture { next, .. } => states.push(*next),
                State::Fail => {}
                State::Match { .. } => {
                    // As in `step_through`, not if it's within a code point.
                    if text.is_char_boundary(at) {
                        return Ok(true);
                    }
                }
            }
        }
        if next_states.is_empty() {
            break;
        }
        std::mem::swap(&mut states, &mut next_states);
        poller.advance(nfa_steps(walked))?;
    }
    Ok(false)
}

#[cfg(test)]
mod tests {
    use super::{build_dfa, step_through, walk, Matcher};
    use crate::runtime::{Frame, Poller, RuntimeOptions};
    use crate::{Context, ExecutionError, Program, ResolveResult};
    use regex::Regex;
    use std::sync::atomic::{AtomicU64, Ordering};

    /// `Regex` takes no NFA for it, but its NFA is larger than any of those.
    const SHADOWED: &str = r"a|b|a\w{1000}";

    const TEXTS: [&str; 14] = [
        "", "a", "ab", "ba", "abab", "a b", "A", "\n", "a\nb", "é", "aé b", "aéb", "éab", "日本",
    ];

    /// `text.matches(pattern)`, with an interrupt handle that never trips or
    /// without any.
    fn matches(text: &str, pattern: &str, with_handle: bool) -> ResolveResult {
        if with_handle {
            matches_polled(text, pattern, u64::MAX).0
        } else {
            matches_in(&mut Context::default(), text, pattern)
        }
    }

    /// `text.matches(pattern)`, with an interrupt handle that trips on poll
    /// `trips_on`, and how many times it was polled.
    fn matches_polled(text: &str, pattern: &str, trips_on: u64) -> (ResolveResult, u64) {
        let polls = AtomicU64::new(0);
        let handle = || polls.fetch_add(1, Ordering::Relaxed) + 1 >= trips_on;
        let mut ctx = Context::default();
        ctx.set_interrupt(&handle);
        let result = matches_in(&mut ctx, text, pattern);
        (result, polls.load(Ordering::Relaxed))
    }

    fn matches_in(ctx: &mut Context, text: &str, pattern: &str) -> ResolveResult {
        ctx.add_variable("text", text).unwrap();
        ctx.add_variable("pattern", pattern).unwrap();
        Program::compile("text.matches(pattern)")
            .unwrap()
            .execute(ctx)
    }

    /// What it takes to [`step_through`] `text`, to [`walk`] it, and what
    /// `Regex` has to say.
    fn step(pattern: &str, text: &str) -> (Option<bool>, bool, bool) {
        let interrupt = || false;
        let frame = Frame::new(&RuntimeOptions::default(), Some(&interrupt));
        let mut poller = Poller::new(Some(&frame));
        // Not `Matcher::compile`, which uses `Regex` directly for literals.
        let dfa = build_dfa(pattern).unwrap();
        let stepped = step_through(&mut poller, &dfa, text).unwrap();
        let walked = walk(&mut poller, dfa.get_nfa(), text).unwrap();
        (stepped, walked, Regex::new(pattern).unwrap().is_match(text))
    }

    #[test]
    fn stepping_agrees_with_is_match() {
        for pattern in [
            "",
            "a",
            "b$",
            "^b",
            "^$",
            "^ab$",
            "(?i)a",
            "a|b",
            "(ab)+",
            "(ab){2}",
            "a.b",
            "(?s)a.b",
            "(?m)^b",
            "(?m)a$",
            "[^a]",
            ".",
            r"\w",
            r"^\w+$",
            r"\W",
            r"\d",
            r"\p{Han}",
            "é",
            "é$",
            "^.{2}$",
            r"(?-u:\b)a",
            // Matches within the code points that aren't ASCII too.
            r"(?-u:\B)",
            r"a(?-u:\B)",
            r"(?-u:\B)b",
            r"(?-u:\B)|b$",
            r"(?-u:\B)(?-u:\B)",
            "a*?",
            "(a|ab)(c|bcd)?$",
        ] {
            for text in TEXTS {
                let (stepped, walked, expected) = step(pattern, text);
                assert_eq!(stepped, Some(expected), "{pattern:?} on {text:?}");
                assert_eq!(walked, expected, "{pattern:?} on {text:?}");
            }
        }
    }

    #[test]
    fn unicode_word_boundaries_are_told_in_any_text() {
        for pattern in [
            r"\bb",
            r"a\b",
            r"\B",
            r"\bab\b",
            r"\b",
            r"^\b",
            r"\b$",
            r"\Bb|\ba$",
            r"\b{start}b",
            r"é\b{end}",
            r"\b{start-half}日",
            r"(\w+)\b\W\bb",
            // Never matches, whatever is between code points.
            r"\b\B",
        ] {
            for text in TEXTS {
                let (stepped, walked, expected) = step(pattern, text);
                if text.is_ascii() {
                    assert_eq!(stepped, Some(expected), "{pattern:?} on {text:?}");
                } else {
                    // Undecided, unless a match comes first.
                    assert!(
                        stepped.is_none_or(|matched| matched && expected),
                        "{pattern:?} on {text:?}"
                    );
                }
                assert_eq!(walked, expected, "{pattern:?} on {text:?}");
                assert_eq!(matches(text, pattern, false), Ok(expected.into()));
                assert_eq!(matches(text, pattern, true), Ok(expected.into()));
            }
        }
    }

    #[test]
    fn walking_an_nfa_is_polled_for() {
        // The `é` has the DFA give up at once.
        let text = "é".to_owned() + &"a ".repeat(50_000);
        let (result, polls) = matches_polled(&text, r"(?:\w{1,9}\b.){1,9}!", u64::MAX);
        assert_eq!(result, Ok(false.into()));
        assert!(polls > 100, "only {polls} polls");
        assert_eq!(
            matches_polled(&text, r"(?:\w{1,9}\b.){1,9}!", 100),
            (Err(ExecutionError::Interrupted), 100)
        );
    }

    /// Where the limit is depends on the version of `regex`, and on the width of
    /// a pointer: what matters is that it's the same with a handle.
    #[test]
    fn a_handle_makes_no_difference_to_which_regexes_are_valid() {
        for pattern in ["a", "(", r"\w{1,63}"] {
            let result = matches("a", pattern, false);
            assert_eq!(matches("a", pattern, true), result, "{pattern}");
        }
        for (pattern, repeats) in [
            (r"\w", [150, 250, 1000]),
            (r"\d", [1900, 2200, 9000]),
            // Capture groups count too.
            ("(?:((((((((a)))))))))", [18_000, 20_000, 80_000]),
            // Small in the NFA made here, but not in all of those of `Regex`.
            (r"\p{gcb=LVT}", [100, 550, 5_000]),
        ] {
            let valid = repeats.map(|n| {
                let pattern = format!("{pattern}{{{n}}}");
                let result = matches("a", &pattern, false);
                assert_eq!(matches("a", &pattern, true), result, "{pattern}");
                result.is_ok()
            });
            assert!(valid[0] && !valid[2], "{pattern} is never near the limit");
        }
    }

    /// `Regex` accepts these however large their NFA would be, as it takes none.
    #[test]
    fn a_search_for_literals_is_left_to_regex() {
        // Without a prefix in common, which `regex` would match on its own.
        let literals: Vec<String> = (0..20_000u128)
            .map(|i| format!("{:032x}", i.wrapping_mul(u128::MAX / 20_000)))
            .collect();
        let interrupt = || false;
        let frame = Frame::new(&RuntimeOptions::default(), Some(&interrupt));
        let mut poller = Poller::new(Some(&frame));
        for (pattern, found) in [
            (&*literals.join("|"), &*literals[19_999]),
            (SHADOWED, "b"),
            ("xyz", "wxyz"),
            ("foo|bar", "a bar"),
        ] {
            assert!(matches!(
                Matcher::compile(&mut poller, pattern),
                Ok(Matcher::Regex(_))
            ));
            for (text, expected) in [(found, true), ("0", false)] {
                assert_eq!(matches(text, pattern, false), Ok(expected.into()));
                assert_eq!(matches(text, pattern, true), Ok(expected.into()));
            }
        }
    }

    /// With a text that takes no time to go over.
    #[test]
    fn each_step_of_compiling_a_regex_is_polled_after() {
        for (pattern, polls) in [
            // As evaluation starts, ahead of the call, and once compiled.
            ("a", 3),
            (SHADOWED, 3),
            // Once it's known to take an NFA, and to be valid, too.
            (r"\w{150}", 5),
        ] {
            assert_eq!(
                matches_polled("", pattern, u64::MAX),
                (Ok(false.into()), polls),
                "{pattern}"
            );
            for trips_on in 1..=polls {
                assert_eq!(
                    matches_polled("", pattern, trips_on),
                    (Err(ExecutionError::Interrupted), trips_on),
                    "{pattern}"
                );
            }
        }
    }
}
