//! Alternate-screen terminal setup/teardown on `/dev/tty`.

use std::fs::File;
use std::io::Write;
use std::sync::Once;

use anyhow::{Context, Result};
use crossterm::cursor::Show;
use crossterm::event::{
    KeyboardEnhancementFlags, PopKeyboardEnhancementFlags, PushKeyboardEnhancementFlags,
};
use crossterm::execute;
use crossterm::terminal::{
    EnterAlternateScreen, LeaveAlternateScreen, disable_raw_mode, enable_raw_mode,
    supports_keyboard_enhancement,
};
use ratatui::Terminal;
use ratatui::backend::CrosstermBackend;

fn open_tty() -> std::io::Result<File> {
    File::options().read(true).write(true).open("/dev/tty")
}

/// Set up a full-screen picker rendered to `/dev/tty` (NOT stdout), so the
/// alternate screen never lands on stdout and piped output (`scan`, `init`,
/// `completions`) stays clean. crossterm reads key events from `/dev/tty` too.
///
/// Mouse capture is deliberately not enabled: no picker handles mouse events,
/// and capturing them would take away the terminal's own text selection.
///
/// The first call installs a panic hook that tears the terminal down before
/// the panic message prints, so a panic can't strand the user in raw mode on
/// the alternate screen.
pub fn setup() -> Result<Terminal<CrosstermBackend<File>>> {
    install_panic_hook();
    let mut tty = open_tty().context("open /dev/tty")?;
    enable_raw_mode().context("enable raw mode")?;
    let entered = execute!(tty, EnterAlternateScreen)
        .context("enter alternate screen")
        .and_then(|()| Terminal::new(CrosstermBackend::new(tty)).context("create terminal"));
    if entered.is_err() {
        emergency_restore();
    }
    entered
}

fn install_panic_hook() {
    static HOOK: Once = Once::new();
    HOOK.call_once(|| {
        let previous = std::panic::take_hook();
        std::panic::set_hook(Box::new(move |info| {
            emergency_restore();
            previous(info);
        }));
    });
}

/// Best-effort teardown that needs no `Terminal` handle: used from the panic
/// hook and when `setup` fails half-way. Popping the keyboard-enhancement
/// stack is harmless when nothing was pushed.
fn emergency_restore() {
    let _ = disable_raw_mode();
    if let Ok(mut tty) = open_tty() {
        let _ = execute!(tty, PopKeyboardEnhancementFlags, LeaveAlternateScreen, Show);
    }
}

/// Negotiate the Kitty keyboard protocol so held keys report real
/// press/repeat/**release** events — what a steady, jitter-free hold-to-confirm
/// meter needs (terminals' classic protocol reports no key-up, forcing a
/// flicker-prone repeat-timeout heuristic). Returns whether it was enabled, so
/// callers know to trust release events; `false` on terminals without support,
/// where the caller falls back to the timeout. We push `DISAMBIGUATE_ESCAPE_CODES`
/// (so modified keys like Alt-K arrive as CSI-u carrying an event type) plus
/// `REPORT_EVENT_TYPES`. Pair with [`disable_keyboard_enhancement`] on teardown.
pub fn enable_keyboard_enhancement<W: Write>(term: &mut Terminal<CrosstermBackend<W>>) -> bool {
    if matches!(supports_keyboard_enhancement(), Ok(true)) {
        let flags = KeyboardEnhancementFlags::DISAMBIGUATE_ESCAPE_CODES
            | KeyboardEnhancementFlags::REPORT_EVENT_TYPES;
        if execute!(term.backend_mut(), PushKeyboardEnhancementFlags(flags)).is_ok() {
            return true;
        }
    }
    false
}

/// Pop the flags pushed by [`enable_keyboard_enhancement`] (only when `enabled`),
/// so the terminal isn't left in enhanced mode.
pub fn disable_keyboard_enhancement<W: Write>(
    term: &mut Terminal<CrosstermBackend<W>>,
    enabled: bool,
) {
    if enabled {
        let _ = execute!(term.backend_mut(), PopKeyboardEnhancementFlags);
    }
}

/// Tear the alternate screen down and restore the cursor. Every step runs even
/// if an earlier one fails; the first error is returned.
pub fn restore<W: Write>(term: &mut Terminal<CrosstermBackend<W>>) -> Result<()> {
    let raw = disable_raw_mode().context("disable raw mode");
    let screen =
        execute!(term.backend_mut(), LeaveAlternateScreen).context("leave alternate screen");
    let cursor = term.show_cursor().context("show cursor");
    raw.and(screen).and(cursor)
}
