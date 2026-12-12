//! The system clipboard, through `wl-copy`/`wl-paste` (Wayland) with an
//! `xclip` fallback. Shelling out keeps the pickers free of a display-server
//! dependency; both calls only happen on an explicit keypress.

use std::io::{Read, Write};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

/// How long a paste may take. The clipboard's contents are served by whichever
/// application owns the selection; if that application is hung, we give up
/// rather than freeze the picker.
const PASTE_TIMEOUT: Duration = Duration::from_millis(500);

/// Copy `text` to the clipboard. Returns whether a helper actually accepted
/// it: a helper that is installed but fails (`wl-copy` under X11, say) falls
/// through to the next one rather than being reported as a successful copy.
pub fn copy(text: &str) -> bool {
    for (cmd, args) in [
        ("wl-copy", &[][..]),
        ("xclip", &["-selection", "clipboard"][..]),
    ] {
        // Null stdout/stderr: a helper's complaint must not paint over the TUI.
        let Ok(mut child) = Command::new(cmd)
            .args(args)
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
        else {
            continue;
        };
        let wrote = child
            .stdin
            .take()
            .is_some_and(|mut stdin| stdin.write_all(text.as_bytes()).is_ok());
        let exited_ok = child.wait().is_ok_and(|status| status.success());
        if wrote && exited_ok {
            return true;
        }
    }
    false
}

/// The clipboard's text, or `None` if it is empty, not text, or no helper
/// could read it in time.
pub fn paste() -> Option<String> {
    for (cmd, args) in [
        ("wl-paste", &["--no-newline"][..]),
        ("xclip", &["-selection", "clipboard", "-o"][..]),
    ] {
        let Ok(mut child) = Command::new(cmd)
            .args(args)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
        else {
            continue;
        };
        let deadline = Instant::now() + PASTE_TIMEOUT;
        let status = loop {
            match child.try_wait() {
                Ok(Some(status)) => break Some(status),
                Ok(None) if Instant::now() < deadline => {
                    std::thread::sleep(Duration::from_millis(5));
                }
                _ => {
                    let _ = child.kill();
                    let _ = child.wait();
                    break None;
                }
            }
        };
        if !status.is_some_and(|s| s.success()) {
            continue;
        }
        // The child has exited, so its stdout is complete. A clipboard larger
        // than the pipe buffer would have blocked the child and timed out
        // above — fine: nobody yanks 64 KiB into a search prompt.
        let mut text = String::new();
        if let Some(mut out) = child.stdout.take()
            && out.read_to_string(&mut text).is_ok()
            && !text.is_empty()
        {
            return Some(text);
        }
    }
    None
}
