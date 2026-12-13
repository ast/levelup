//! Fuzzy-match highlighting for one table cell.

use levelup_core::sanitize_display;
use nucleo_matcher::pattern::Pattern;
use nucleo_matcher::{Matcher, Utf32Str};
use ratatui::style::Style;
use ratatui::text::{Line, Span};

/// Render `text` as a line with the characters matched by `pattern` in
/// `matched_style` and the rest in `base`. The text is passed through
/// [`sanitize_display`] first, so device-supplied strings are safe to show.
/// `None` pattern (empty query) or no match → the whole text in `base`.
pub fn highlight_cell(
    text: &str,
    pattern: Option<&Pattern>,
    matcher: &mut Matcher,
    base: Style,
    matched_style: Style,
) -> Line<'static> {
    let text = sanitize_display(text);
    let Some(pattern) = pattern else {
        return Line::from(Span::styled(text, base));
    };
    // Match over a `char` slice, not `Utf32Str::new(&text, ..)`: that
    // constructor indexes non-ASCII text by grapheme cluster, so its match
    // indices would not line up with the `chars()` walk below and the
    // highlight would drift on names with combining marks or emoji.
    let chars: Vec<char> = text.chars().collect();
    let mut idx = Vec::new();
    if pattern
        .indices(Utf32Str::Unicode(&chars), matcher, &mut idx)
        .is_none()
    {
        return Line::from(Span::styled(text, base));
    }
    idx.sort_unstable();
    idx.dedup();

    let mut spans = Vec::new();
    let mut run = String::new();
    let mut run_match = false;
    let mut it = idx.iter().copied().peekable();
    for (i, &c) in chars.iter().enumerate() {
        let is_match = it.peek() == Some(&(i as u32));
        if is_match {
            it.next();
        }
        if is_match != run_match && !run.is_empty() {
            let style = if run_match { matched_style } else { base };
            spans.push(Span::styled(std::mem::take(&mut run), style));
        }
        run_match = is_match;
        run.push(c);
    }
    if !run.is_empty() {
        spans.push(Span::styled(
            run,
            if run_match { matched_style } else { base },
        ));
    }
    Line::from(spans)
}

#[cfg(test)]
mod tests {
    use super::*;
    use ratatui::style::Color;

    fn matched(text: &str, query: &str) -> String {
        let base = Style::default();
        let hit = Style::default().fg(Color::Yellow);
        let pattern = levelup_core::fuzzy::pattern(query);
        let mut matcher = levelup_core::fuzzy::matcher();
        highlight_cell(text, Some(&pattern), &mut matcher, base, hit)
            .spans
            .into_iter()
            .filter(|s| s.style == hit)
            .map(|s| s.content.into_owned())
            .collect()
    }

    #[test]
    fn highlights_the_matched_characters() {
        assert_eq!(matched("living-room", "room"), "room");
    }

    #[test]
    fn stays_aligned_after_a_combining_mark() {
        // "e" + U+0301 is one grapheme but two chars; the match that follows
        // it must still land on "tv".
        assert_eq!(matched("cafe\u{301} tv", "tv"), "tv");
    }

    #[test]
    fn no_pattern_or_no_match_is_plain() {
        let base = Style::default();
        let mut matcher = levelup_core::fuzzy::matcher();
        let line = highlight_cell("abc", None, &mut matcher, base, base);
        assert_eq!(line.spans.len(), 1);
        assert_eq!(matched("abc", "zzz"), "");
    }
}
