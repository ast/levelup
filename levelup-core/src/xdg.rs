//! XDG base-directory resolution — one place for the `$XDG_*` / `$HOME`
//! fallbacks.

use std::path::PathBuf;

/// `$XDG_CONFIG_HOME`, falling back to `$HOME/.config`. `None` when neither
/// variable is set.
pub fn config_home() -> Option<PathBuf> {
    std::env::var_os("XDG_CONFIG_HOME")
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".config")))
}

/// `<config_home>/<app>/config.toml`. `None` when neither `$XDG_CONFIG_HOME`
/// nor `$HOME` is set (config loading degrades to defaults, never an error).
pub fn config_file(app: &str) -> Option<PathBuf> {
    config_home().map(|b| b.join(app).join("config.toml"))
}
