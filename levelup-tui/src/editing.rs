//! Cursor arithmetic for a one-line query: byte offsets that always land on a
//! UTF-8 char boundary. [`crate::query::QueryLine`] builds the Emacs editing
//! commands on top of these.

/// Byte offset of the char boundary just before `pos` (0 if already at start).
pub fn prev_offset(s: &str, pos: usize) -> usize {
    s[..pos]
        .char_indices()
        .next_back()
        .map(|(i, _)| i)
        .unwrap_or(0)
}

/// Byte offset of the char boundary just after `pos` (len if already at end).
pub fn next_offset(s: &str, pos: usize) -> usize {
    s[pos..]
        .chars()
        .next()
        .map(|c| pos + c.len_utf8())
        .unwrap_or(s.len())
}

/// Emacs `backward-word`: skip non-word chars, then the word before them.
/// A word is a run of alphanumerics, so `192.168.1.|` → `192.168.|1.`.
pub fn word_start(s: &str, pos: usize) -> usize {
    let mut chars = s[..pos].char_indices().rev().peekable();
    while chars.next_if(|(_, c)| !c.is_alphanumeric()).is_some() {}
    let mut start = chars.peek().map(|(i, c)| i + c.len_utf8()).unwrap_or(0);
    while let Some((i, _)) = chars.next_if(|(_, c)| c.is_alphanumeric()) {
        start = i;
    }
    start
}

/// Emacs `forward-word`: skip non-word chars, then to the end of the word
/// after them.
pub fn word_end(s: &str, pos: usize) -> usize {
    let mut chars = s[pos..].char_indices().peekable();
    while chars.next_if(|(_, c)| !c.is_alphanumeric()).is_some() {}
    let mut end = chars.peek().map(|(i, _)| pos + i).unwrap_or(s.len());
    while let Some((i, c)) = chars.next_if(|(_, c)| c.is_alphanumeric()) {
        end = pos + i + c.len_utf8();
    }
    end
}

/// Readline `unix-word-rubout` (C-w): back over trailing whitespace, then to
/// the start of the whitespace-delimited word — so one C-w removes a whole
/// IP or MAC address, where the alphanumeric [`word_start`] stops at each
/// dot or colon.
pub fn whitespace_word_start(s: &str, pos: usize) -> usize {
    let trimmed = s[..pos].trim_end();
    // Step past the whitespace char by its own width: it may be multi-byte
    // (NBSP, U+3000), and `i + 1` would land inside it.
    trimmed
        .char_indices()
        .rev()
        .find(|(_, c)| c.is_whitespace())
        .map(|(i, c)| i + c.len_utf8())
        .unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn char_offsets_are_multibyte_safe() {
        let s = "café";
        assert_eq!(prev_offset(s, s.len()), 3); // before 'é' (2 bytes)
        assert_eq!(next_offset(s, 3), s.len());
        assert_eq!(prev_offset(s, 0), 0);
        assert_eq!(next_offset(s, s.len()), s.len());
    }

    #[test]
    fn emacs_words_stop_at_punctuation() {
        let s = "192.168.1.20";
        assert_eq!(word_start(s, s.len()), 10); // |20
        assert_eq!(word_start(s, 10), 8); // |1.
        assert_eq!(word_end(s, 0), 3); // 192|
        assert_eq!(word_end(s, 3), 7); // .168|
        assert_eq!(word_start(s, 0), 0);
        assert_eq!(word_end(s, s.len()), s.len());
    }

    #[test]
    fn emacs_words_are_multibyte_safe() {
        let s = "héllo wörld";
        let space = s.find(' ').unwrap();
        assert_eq!(word_end(s, 0), space);
        assert_eq!(word_start(s, s.len()), space + 1);
    }

    #[test]
    fn whitespace_word_takes_the_whole_token() {
        let s = "foo 192.168.1.20 ";
        assert_eq!(whitespace_word_start(s, s.len()), 4);
        assert_eq!(whitespace_word_start("foo", 3), 0);
        // Multi-byte whitespace (U+3000) before the word must not split a char.
        let s = "a\u{3000}b";
        assert_eq!(whitespace_word_start(s, s.len()), "a\u{3000}".len());
    }
}
