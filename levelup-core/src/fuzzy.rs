//! Thin nucleo-matcher helpers shared by every picker's search. The per-tool
//! scoring loop stays in each tool (item types and tiebreaks differ); what's
//! shared is the matcher/pattern construction.

use nucleo_matcher::pattern::{CaseMatching, Normalization, Pattern};
use nucleo_matcher::{Config, Matcher};

/// A fresh matcher with fzf-style defaults. Reuse one across a scoring pass.
pub fn matcher() -> Matcher {
    Matcher::new(Config::DEFAULT)
}

/// Parse a query into a pattern (`CaseMatching::Smart` + `Normalization::Smart`,
/// the fzf defaults).
pub fn pattern(query: &str) -> Pattern {
    Pattern::parse(query, CaseMatching::Smart, Normalization::Smart)
}
