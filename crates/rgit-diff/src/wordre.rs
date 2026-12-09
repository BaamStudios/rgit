// SPDX-License-Identifier: MIT

//! Word patterns of the word diff with POSIX matching: the leftmost match,
//! and of the matches that start there the longest (git uses `regexec`).
//! The `regex` crate takes the first alternative that matches, so the
//! longest match at the start it finds is looked up in a second automaton.

use std::cell::RefCell;
use std::ops::Range;

use regex::bytes::{Regex, RegexBuilder};
use regex_automata::hybrid::dfa::{Cache, DFA};
use regex_automata::util::syntax;
use regex_automata::{Anchored, Input, MatchKind};

/// A compiled word pattern.
pub struct WordRegex {
    first: Regex,
    longest: Option<(DFA, RefCell<Cache>)>,
}

impl Clone for WordRegex {
    /// Shares the compiled automata; the copy gets its own scratch space.
    fn clone(&self) -> WordRegex {
        WordRegex {
            first: self.first.clone(),
            longest: self.longest.as_ref().map(|(dfa, _)| {
                let cache = dfa.create_cache();
                (dfa.clone(), RefCell::new(cache))
            }),
        }
    }
}

impl std::fmt::Debug for WordRegex {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "WordRegex({:?})", self.first.as_str())
    }
}

impl WordRegex {
    /// Compiles `pattern` (syntax of the `regex` crate, byte-wise).
    ///
    /// # Errors
    /// A pattern that does not compile.
    pub fn new(pattern: &str, case_insensitive: bool) -> Result<WordRegex, String> {
        let first = RegexBuilder::new(pattern)
            .unicode(false)
            .case_insensitive(case_insensitive)
            .build()
            .map_err(|e| e.to_string())?;
        let longest = DFA::builder()
            .syntax(
                syntax::Config::new()
                    .case_insensitive(case_insensitive)
                    .unicode(false)
                    .utf8(false),
            )
            .thompson(regex_automata::nfa::thompson::Config::new().utf8(false))
            .configure(DFA::config().match_kind(MatchKind::All))
            .build(pattern)
            .ok()
            .map(|dfa| {
                let cache = dfa.create_cache();
                (dfa, RefCell::new(cache))
            });
        Ok(WordRegex { first, longest })
    }

    /// The leftmost match starting at or after `at`, the longest one there.
    pub fn find_at(&self, text: &[u8], at: usize) -> Option<Range<usize>> {
        let m = self.first.find_at(text, at)?;
        let (start, mut end) = (m.start(), m.end());
        if let Some((dfa, cache)) = &self.longest {
            let input = Input::new(text).range(start..).anchored(Anchored::Yes);
            if let Ok(Some(hm)) = dfa.try_search_fwd(&mut cache.borrow_mut(), &input) {
                end = end.max(hm.offset());
            }
        }
        Some(start..end)
    }
}
