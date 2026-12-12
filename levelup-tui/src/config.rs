//! Shared config primitives: the named-ANSI colour palette, the layout enum,
//! and a generic loader. Each tool keeps its own `Config`/`Colors` struct
//! (their fields may differ) but reuses these.

use std::path::PathBuf;

use serde::Deserialize;
use serde::de::DeserializeOwned;
use tracing::warn;

/// Where the prompt sits: `"bottom"` (fzf-style) or `"top"`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Layout {
    Bottom,
    Top,
}

/// A subset of ANSI colour names.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ColorName {
    Black,
    Red,
    Green,
    Yellow,
    Blue,
    Magenta,
    Cyan,
    White,
    Gray,
    DarkGray,
    LightRed,
    LightGreen,
    LightYellow,
    LightBlue,
    LightMagenta,
    LightCyan,
}

impl ColorName {
    pub fn to_ratatui(self) -> ratatui::style::Color {
        use ratatui::style::Color::*;
        match self {
            Self::Black => Black,
            Self::Red => Red,
            Self::Green => Green,
            Self::Yellow => Yellow,
            Self::Blue => Blue,
            Self::Magenta => Magenta,
            Self::Cyan => Cyan,
            Self::White => White,
            Self::Gray => Gray,
            Self::DarkGray => DarkGray,
            Self::LightRed => LightRed,
            Self::LightGreen => LightGreen,
            Self::LightYellow => LightYellow,
            Self::LightBlue => LightBlue,
            Self::LightMagenta => LightMagenta,
            Self::LightCyan => LightCyan,
        }
    }
}

/// Load a tool's config from `path` (usually `levelup_core::xdg::config_file`).
/// Missing file → defaults; unreadable file or bad TOML → defaults plus a
/// one-line problem description. We never refuse to open the picker over a
/// config error — but the picker shows the message, because a typo that
/// silently resets every setting is baffling. (A `tracing` warning is logged
/// too, though under a picker no subscriber is installed to print it.)
pub fn load<T: Default + DeserializeOwned>(path: Option<PathBuf>) -> (T, Option<String>) {
    let Some(path) = path else {
        return (T::default(), None);
    };
    let raw = match std::fs::read_to_string(&path) {
        Ok(s) => s,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return (T::default(), None),
        Err(e) => {
            warn!(error = %e, path = %path.display(), "config read failed; using defaults");
            return (T::default(), Some(problem(&path, &e.to_string())));
        }
    };
    match toml::from_str(&raw) {
        Ok(c) => (c, None),
        Err(e) => {
            warn!(error = %e, path = %path.display(), "config parse failed; using defaults");
            // toml's `message()` is the one-line cause, without the multi-line
            // source excerpt its `Display` adds.
            (T::default(), Some(problem(&path, e.message())))
        }
    }
}

fn problem(path: &std::path::Path, cause: &str) -> String {
    format!("config ignored ({}): {cause}", path.display())
}
