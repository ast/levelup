//! Shared TUI toolkit for the levelup pickers: `/dev/tty` terminal setup, the
//! Emacs-keyed query line and list navigation, the clipboard, match
//! highlighting, and the config primitives (named-ANSI palette, layout,
//! generic loader).
//!
//! A *toolkit*, not a framework: each picker keeps its own `State`, event loop
//! and row rendering — they just call these functions, so the divergent parts
//! (heimdall's table + detail strip, gorm's action rows) stay simple.

pub mod clipboard;
pub mod config;
pub mod editing;
pub mod highlight;
pub mod query;
pub mod terminal;
