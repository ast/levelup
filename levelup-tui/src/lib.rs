//! Shared TUI toolkit for the levelup pickers: `/dev/tty` terminal setup, the
//! readline query-editing helpers, match highlighting, and the config
//! primitives (named-ANSI palette, layout, generic loader).
//!
//! A *toolkit*, not a framework: each picker keeps its own `State`, event loop
//! and row rendering — they just call these functions, so the divergent parts
//! (heimdall's table + detail strip, gorm's action rows) stay simple.

pub mod config;
pub mod editing;
pub mod highlight;
pub mod terminal;
