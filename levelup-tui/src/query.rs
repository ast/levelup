//! The one-line query prompt and list navigation, with Emacs key bindings —
//! shared so every picker behaves identically. Each tool handles its own
//! action keys first, then offers the key to [`list_motion`] and finally to
//! [`QueryLine::handle_key`].
//!
//! # Bindings
//!
//! Editing (`QueryLine`):
//!
//! | Key | Command |
//! |---|---|
//! | `C-b` / `C-f`, Left / Right | char back / forward |
//! | `M-b` / `M-f`, `C-Left` / `C-Right` | word back / forward |
//! | `C-a` / `C-e`, Home / End | line start / end |
//! | `C-d`, Delete | delete char forward |
//! | Backspace, `C-h` | delete char back |
//! | `M-d` | kill word forward |
//! | `M-Backspace` | kill word back |
//! | `C-w` | kill back to whitespace |
//! | `C-k` | kill to end of line |
//! | `C-u` | kill to start of line |
//! | `C-y` | yank |
//!
//! `C-h` is delete-back rather than Emacs' help because many terminals send it
//! for Backspace, and `C-w`/`C-u` follow readline — the same choices a shell
//! in Emacs mode makes.
//!
//! Kills go to the system clipboard as well as an internal slot, and `C-y`
//! yanks the clipboard — as GUI Emacs does — so killing, copying a device with
//! `M-w`, and yanking all work on one clipboard, shared with other programs.
//!
//! Navigation ([`list_motion`]):
//!
//! | Key | Motion |
//! |---|---|
//! | `C-p` / `C-n`, Up / Down, `C-r` / `C-s` | previous / next row |
//! | `M-v` / `C-v`, PageUp / PageDown | page up / down |
//! | `M-<` / `M->` | first / last row |

use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};

use crate::{clipboard, editing};

/// A yank is clipped to this many chars: the query is a search prompt.
const MAX_YANK_CHARS: usize = 256;

/// What a key did to the query.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Outcome {
    /// Not a query key; the caller may try other bindings.
    Ignored,
    /// Consumed; the text is unchanged (cursor motion, or a no-op edit).
    Unchanged,
    /// Consumed; the text changed, so the results must be recomputed.
    Edited,
}

/// The query text, its cursor, and the last kill.
#[derive(Debug, Default)]
pub struct QueryLine {
    text: String,
    /// Byte offset into `text`, always on a char boundary.
    cursor: usize,
    /// The last killed/copied text — what `C-y` yanks when the system
    /// clipboard can't be read.
    kill: Option<String>,
}

impl QueryLine {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn text(&self) -> &str {
        &self.text
    }

    pub fn is_empty(&self) -> bool {
        self.text.is_empty()
    }

    /// The cursor's position in chars, for placing the terminal cursor.
    pub fn cursor_chars(&self) -> usize {
        self.text[..self.cursor].chars().count()
    }

    /// `M-w` in a picker: put `text` (the selected item's identifier) on the
    /// clipboard and in the kill slot, so a following `C-y` yanks it. Returns
    /// whether the system clipboard accepted it.
    pub fn copy(&mut self, text: &str) -> bool {
        self.kill = Some(text.to_string());
        clipboard::copy(text)
    }

    /// Apply an editing key. Pure with respect to the terminal; `C-y` and the
    /// kill commands talk to the system clipboard.
    pub fn handle_key(&mut self, key: KeyEvent) -> Outcome {
        self.apply(key, &mut SystemClipboard)
    }

    fn apply(&mut self, key: KeyEvent, clip: &mut dyn Clip) -> Outcome {
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        let alt = key.modifiers.contains(KeyModifiers::ALT);
        // Exactly one of the two: Ctrl+Alt chords belong to the tools.
        let c_only = ctrl && !alt;
        let m_only = alt && !ctrl;
        let plain = !ctrl && !alt;
        let end = self.text.len();

        match key.code {
            // ---- motion ----
            KeyCode::Char('b') if c_only => {
                self.move_to(editing::prev_offset(&self.text, self.cursor))
            }
            KeyCode::Char('f') if c_only => {
                self.move_to(editing::next_offset(&self.text, self.cursor))
            }
            KeyCode::Left if plain => self.move_to(editing::prev_offset(&self.text, self.cursor)),
            KeyCode::Right if plain => self.move_to(editing::next_offset(&self.text, self.cursor)),
            KeyCode::Char('b') if m_only => {
                self.move_to(editing::word_start(&self.text, self.cursor))
            }
            KeyCode::Char('f') if m_only => {
                self.move_to(editing::word_end(&self.text, self.cursor))
            }
            KeyCode::Left if ctrl || alt => {
                self.move_to(editing::word_start(&self.text, self.cursor))
            }
            KeyCode::Right if ctrl || alt => {
                self.move_to(editing::word_end(&self.text, self.cursor))
            }
            KeyCode::Char('a') if c_only => self.move_to(0),
            KeyCode::Char('e') if c_only => self.move_to(end),
            KeyCode::Home => self.move_to(0),
            KeyCode::End => self.move_to(end),

            // ---- delete (not saved) ----
            KeyCode::Char('d') if c_only => {
                self.delete(self.cursor, editing::next_offset(&self.text, self.cursor))
            }
            KeyCode::Delete if plain => {
                self.delete(self.cursor, editing::next_offset(&self.text, self.cursor))
            }
            KeyCode::Char('h') if c_only => {
                self.delete(editing::prev_offset(&self.text, self.cursor), self.cursor)
            }
            KeyCode::Backspace if plain => {
                self.delete(editing::prev_offset(&self.text, self.cursor), self.cursor)
            }

            // ---- kill (saved for C-y) ----
            KeyCode::Char('d') if m_only => self.kill(
                self.cursor,
                editing::word_end(&self.text, self.cursor),
                clip,
            ),
            KeyCode::Backspace if alt || ctrl => self.kill(
                editing::word_start(&self.text, self.cursor),
                self.cursor,
                clip,
            ),
            KeyCode::Char('w') if c_only => self.kill(
                editing::whitespace_word_start(&self.text, self.cursor),
                self.cursor,
                clip,
            ),
            KeyCode::Char('k') if c_only => self.kill(self.cursor, end, clip),
            KeyCode::Char('u') if c_only => self.kill(0, self.cursor, clip),

            // ---- yank ----
            KeyCode::Char('y') if c_only => {
                let text = clip.paste().or_else(|| self.kill.clone());
                match text.as_deref().map(yankable) {
                    Some(t) if !t.is_empty() => self.insert(&t),
                    _ => Outcome::Unchanged,
                }
            }

            // ---- self-insert ----
            KeyCode::Char(c) if plain => {
                let mut buf = [0u8; 4];
                self.insert(c.encode_utf8(&mut buf))
            }
            _ => Outcome::Ignored,
        }
    }

    fn move_to(&mut self, pos: usize) -> Outcome {
        self.cursor = pos;
        Outcome::Unchanged
    }

    fn insert(&mut self, s: &str) -> Outcome {
        self.text.insert_str(self.cursor, s);
        self.cursor += s.len();
        Outcome::Edited
    }

    /// Remove `from..to`, leaving the cursor at `from`.
    fn delete(&mut self, from: usize, to: usize) -> Outcome {
        if from >= to {
            return Outcome::Unchanged;
        }
        self.text.replace_range(from..to, "");
        self.cursor = from;
        Outcome::Edited
    }

    /// [`Self::delete`], saving the removed text for `C-y`.
    fn kill(&mut self, from: usize, to: usize, clip: &mut dyn Clip) -> Outcome {
        if from >= to {
            return Outcome::Unchanged;
        }
        let killed = self.text[from..to].to_string();
        clip.copy(&killed);
        self.kill = Some(killed);
        self.delete(from, to)
    }
}

/// Clipboard text made fit for a one-line prompt: line breaks and tabs become
/// spaces, other control characters are dropped, and the length is capped.
fn yankable(s: &str) -> String {
    s.trim()
        .chars()
        .filter_map(|c| match c {
            '\n' | '\r' | '\t' => Some(' '),
            c if c.is_control() => None,
            c => Some(c),
        })
        .take(MAX_YANK_CHARS)
        .collect()
}

/// The clipboard as the editor sees it — a seam so the tests don't touch the
/// real one.
trait Clip {
    fn copy(&mut self, text: &str);
    fn paste(&mut self) -> Option<String>;
}

struct SystemClipboard;

impl Clip for SystemClipboard {
    fn copy(&mut self, text: &str) {
        clipboard::copy(text);
    }
    fn paste(&mut self) -> Option<String> {
        clipboard::paste()
    }
}

/// A move of the list selection.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Motion {
    Up,
    Down,
    PageUp,
    PageDown,
    First,
    Last,
}

impl Motion {
    /// The selection index after this motion, in a list of `len` rows where
    /// `current` is selected and a page is `page` rows. `None` for an empty
    /// list.
    pub fn apply(self, current: Option<usize>, len: usize, page: usize) -> Option<usize> {
        let last = len.checked_sub(1)?;
        let cur = current.unwrap_or(0);
        let page = page.max(1);
        Some(match self {
            Self::Up => cur.saturating_sub(1),
            Self::Down => (cur + 1).min(last),
            Self::PageUp => cur.saturating_sub(page),
            Self::PageDown => (cur + page).min(last),
            Self::First => 0,
            Self::Last => last,
        })
    }
}

/// The list motion a key stands for, if any.
pub fn list_motion(key: KeyEvent) -> Option<Motion> {
    let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
    let alt = key.modifiers.contains(KeyModifiers::ALT);
    let c_only = ctrl && !alt;
    let m_only = alt && !ctrl;
    Some(match key.code {
        KeyCode::Up => Motion::Up,
        KeyCode::Down => Motion::Down,
        KeyCode::PageUp => Motion::PageUp,
        KeyCode::PageDown => Motion::PageDown,
        // C-r / C-s: previous / next match, as in Emacs' completion UIs.
        KeyCode::Char('p' | 'r') if c_only => Motion::Up,
        KeyCode::Char('n' | 's') if c_only => Motion::Down,
        KeyCode::Char('v') if c_only => Motion::PageDown,
        KeyCode::Char('v') if m_only => Motion::PageUp,
        KeyCode::Char('<') if m_only => Motion::First,
        KeyCode::Char('>') if m_only => Motion::Last,
        _ => return None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// An in-memory clipboard.
    #[derive(Default)]
    struct Fake(Option<String>);

    impl Clip for Fake {
        fn copy(&mut self, text: &str) {
            self.0 = Some(text.to_string());
        }
        fn paste(&mut self) -> Option<String> {
            self.0.clone()
        }
    }

    /// A clipboard that can't be reached (no helper installed).
    struct Broken;

    impl Clip for Broken {
        fn copy(&mut self, _: &str) {}
        fn paste(&mut self) -> Option<String> {
            None
        }
    }

    fn key(code: KeyCode, mods: KeyModifiers) -> KeyEvent {
        KeyEvent::new(code, mods)
    }
    fn ctrl(c: char) -> KeyEvent {
        key(KeyCode::Char(c), KeyModifiers::CONTROL)
    }
    fn meta(c: char) -> KeyEvent {
        key(KeyCode::Char(c), KeyModifiers::ALT)
    }

    fn line(text: &str, clip: &mut dyn Clip) -> QueryLine {
        let mut q = QueryLine::new();
        for c in text.chars() {
            q.apply(key(KeyCode::Char(c), KeyModifiers::NONE), clip);
        }
        q
    }

    #[test]
    fn typing_inserts_at_the_cursor() {
        let mut clip = Fake::default();
        let mut q = line("ac", &mut clip);
        assert_eq!(q.apply(ctrl('b'), &mut clip), Outcome::Unchanged);
        assert_eq!(
            q.apply(key(KeyCode::Char('b'), KeyModifiers::NONE), &mut clip),
            Outcome::Edited
        );
        assert_eq!(q.text(), "abc");
        assert_eq!(q.cursor_chars(), 2);
    }

    #[test]
    fn kill_then_yank_round_trips() {
        let mut clip = Fake::default();
        let mut q = line("hello world", &mut clip);
        assert_eq!(q.apply(ctrl('w'), &mut clip), Outcome::Edited);
        assert_eq!(q.text(), "hello ");
        assert_eq!(clip.0.as_deref(), Some("world"));
        q.apply(ctrl('a'), &mut clip);
        assert_eq!(q.apply(ctrl('y'), &mut clip), Outcome::Edited);
        assert_eq!(q.text(), "worldhello ");
    }

    #[test]
    fn yank_takes_what_another_program_copied() {
        let mut clip = Fake(Some("aa:bb:cc".into()));
        let mut q = line("", &mut clip);
        q.apply(ctrl('y'), &mut clip);
        assert_eq!(q.text(), "aa:bb:cc");
    }

    #[test]
    fn yank_falls_back_to_the_last_kill_without_a_clipboard() {
        let mut clip = Broken;
        let mut q = line("abc def", &mut clip);
        q.apply(ctrl('u'), &mut clip);
        assert_eq!(q.text(), "");
        q.apply(ctrl('y'), &mut clip);
        assert_eq!(q.text(), "abc def");
        // Nothing to yank at all → consumed, unchanged.
        let mut empty = QueryLine::new();
        assert_eq!(empty.apply(ctrl('y'), &mut Broken), Outcome::Unchanged);
    }

    #[test]
    fn yank_is_made_single_line_and_safe() {
        let mut clip = Fake(Some("  one\ntwo\x1b[31m\tthree \n".into()));
        let mut q = line("", &mut clip);
        q.apply(ctrl('y'), &mut clip);
        assert_eq!(q.text(), "one two[31m three");
    }

    #[test]
    fn word_commands_follow_emacs() {
        let mut clip = Fake::default();
        let mut q = line("192.168.1.20", &mut clip);
        q.apply(meta('b'), &mut clip);
        assert_eq!(q.cursor_chars(), 10);
        // M-Backspace kills the word before the cursor.
        q.apply(key(KeyCode::Backspace, KeyModifiers::ALT), &mut clip);
        assert_eq!(q.text(), "192.168.20");
        assert_eq!(clip.0.as_deref(), Some("1."));
        // M-d kills the word after it.
        q.apply(meta('d'), &mut clip);
        assert_eq!(q.text(), "192.168.");
        // C-k at end of line is a no-op and must not clobber the clipboard.
        assert_eq!(q.apply(ctrl('k'), &mut clip), Outcome::Unchanged);
        assert_eq!(clip.0.as_deref(), Some("20"));
    }

    #[test]
    fn deletes_are_not_saved() {
        let mut clip = Fake::default();
        let mut q = line("abc", &mut clip);
        q.apply(key(KeyCode::Backspace, KeyModifiers::NONE), &mut clip);
        q.apply(ctrl('a'), &mut clip);
        q.apply(ctrl('d'), &mut clip);
        assert_eq!(q.text(), "b");
        assert_eq!(clip.0, None);
    }

    #[test]
    fn ctrl_alt_chords_and_unbound_keys_are_left_to_the_tool() {
        let mut clip = Fake::default();
        let mut q = line("abc", &mut clip);
        let cm = KeyModifiers::CONTROL | KeyModifiers::ALT;
        for c in ['b', 'd', 'u', 'p', 't', 's'] {
            assert_eq!(
                q.apply(key(KeyCode::Char(c), cm), &mut clip),
                Outcome::Ignored
            );
        }
        assert_eq!(q.apply(meta('w'), &mut clip), Outcome::Ignored);
        assert_eq!(
            q.apply(key(KeyCode::Enter, KeyModifiers::NONE), &mut clip),
            Outcome::Ignored
        );
        assert_eq!(q.text(), "abc");
    }

    #[test]
    fn list_motions() {
        assert_eq!(list_motion(ctrl('n')), Some(Motion::Down));
        assert_eq!(list_motion(ctrl('s')), Some(Motion::Down));
        assert_eq!(list_motion(ctrl('r')), Some(Motion::Up));
        assert_eq!(list_motion(ctrl('v')), Some(Motion::PageDown));
        assert_eq!(list_motion(meta('v')), Some(Motion::PageUp));
        assert_eq!(list_motion(meta('<')), Some(Motion::First));
        assert_eq!(list_motion(meta('>')), Some(Motion::Last));
        // Ctrl+Alt chords are not navigation.
        let cm = KeyModifiers::CONTROL | KeyModifiers::ALT;
        assert_eq!(list_motion(key(KeyCode::Char('p'), cm)), None);
        assert_eq!(list_motion(ctrl('y')), None);

        assert_eq!(Motion::Down.apply(Some(2), 3, 10), Some(2));
        assert_eq!(Motion::PageDown.apply(Some(0), 25, 10), Some(10));
        assert_eq!(Motion::PageUp.apply(Some(4), 25, 10), Some(0));
        assert_eq!(Motion::Last.apply(None, 25, 10), Some(24));
        assert_eq!(Motion::First.apply(Some(7), 25, 10), Some(0));
        assert_eq!(Motion::Down.apply(None, 0, 10), None);
    }
}
