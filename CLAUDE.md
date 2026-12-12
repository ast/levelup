# CLAUDE.md

This file provides guidance to Claude Code (claude.ai/code) when working with code in this repository.

## Project vision

A small Rust workspace of two live device pickers for a Linux desktop, plus two shared library crates they build on. Norse names; Jef Raskin (*The Humane Interface*) + Don Norman lineage in the picker design (modeless, type-to-filter, no modal dialogs).

**Tools** (one binary each):

- **heimdall** — rootless, presence-first LAN device finder: concurrent ARP-sweep + mDNS + SSDP, live picker. No persistent storage — a purely live, in-memory presence view (who's up *now*); relaunch rediscovers from scratch.
- **gorm** — rootless Bluetooth device manager over BlueZ (D-Bus, via `bluer`): connect, pair, trust, block, forget from a live picker. Keeps no shadow state — BlueZ is the only source of truth.

**Shared library crates:**

- **levelup-core** — leaf helpers with no TUI deps: `init_tracing`, `sanitize_display`, `fuzzy` (nucleo matcher/pattern), `xdg` (config path), `completions` (shared `clap_complete` subcommand plumbing).
- **levelup-tui** — picker building blocks: `config` (ANSI palette / layout enums + TOML loader), `editing` (readline cursor/kill helpers), `highlight` (fuzzy-match spans for a table cell), `terminal` (`/dev/tty` alternate-screen setup/teardown).

## Workspace shape

Edition `2024`, resolver `"3"`. The workspace `Cargo.toml` at the repo root pins shared dependency versions; members inherit them with `.workspace = true`. Members: `levelup-core`, `levelup-tui`, `heimdall`, `gorm`. The repo root is the git repository; the authoritative lockfile is `./Cargo.lock`.

Each binary embeds its git commit in `--version` via a per-crate `build.rs` (`cargo:rustc-env=GIT_COMMIT` → `VERSION = concat!(env!("CARGO_PKG_VERSION"), " (", env!("GIT_COMMIT"), ")")`), falling back to `unknown` when git or `.git` is absent (always the case in the Nix build).

Nix: `flake.nix` exposes the package, an overlay and a dev shell; `nix/package.nix` builds the whole workspace as one derivation from an explicit `lib.fileset` allow-list — **a new crate directory must be added there** or the Nix build won't see it. gorm needs `dbus` + `pkg-config` at build time.

## Common commands

Run all from the workspace root (or use the `justfile` recipes).

```sh
cargo check  --workspace
cargo build  --workspace                        # debug
cargo build  --workspace --release
cargo test   --workspace
cargo clippy --workspace --all-targets -- -D warnings
cargo fmt --all

cargo run -p heimdall                           # live picker
cargo run -p heimdall -- scan                   # one-shot dump
cargo run -p gorm -- scan
```

## Shared crates (levelup-core / levelup-tui)

A **toolkit, not a framework** — shared *leaf helpers and types*, while each tool keeps its own `State`, event loop, and render code. Deliberate: heimdall's one-way discovery feed and gorm's bidirectional command/prompt flow don't fit one generic `Picker` abstraction.

- **levelup-core** — no ratatui/crossterm deps.
  - `fuzzy::{matcher, pattern}` — nucleo with fzf defaults (`CaseMatching::Smart` + `Normalization::Smart`). Each tool runs its own scoring loop; per-cell highlighting is `levelup_tui::highlight::highlight_cell`.
  - `xdg::{config_home, config_file}` — `config_file(app)` → `Option<PathBuf>` for `<config_home>/<app>/config.toml`; `None` degrades to defaults.
  - `completions::{print, detect_shell}` + re-exported `Shell` — both CLIs declare `Completions { shell: Option<Shell> }` (alias `comp`) and call `completions::print(&mut Cli::command(), bin, shell)`; `SHELL` defaults to `$SHELL`'s basename, erroring if undetectable.
  - `init_tracing(env_var)` — stderr subscriber, EnvFilter syntax, default `info`.
  - `sanitize_display` — neutralises control bytes so device-supplied strings (hostnames, Bluetooth names, mDNS/SSDP text) can't drive the terminal. **Every externally-sourced string must pass through it before rendering.**
- **levelup-tui** — depends on levelup-core + ratatui/crossterm.
  - `config::{ColorName, Layout, load}` — named-ANSI palette, layout enum, generic `load::<T>(Option<PathBuf>) -> (T, Option<String>)` loader: defaults on a missing or bad file, plus a one-line problem message the picker shows in its status line at startup (a typo must not silently reset every setting). Each tool's `config.rs` is a thin shim: `pub use` the enums, declare its own `Config`/`Colors`, call the loader.
  - `highlight::highlight_cell(text, pattern, matcher, base, matched_style)` — sanitises the text, then styles the fuzzy-matched characters. It matches over a `char` slice (`Utf32Str::Unicode`), **not** `Utf32Str::new`, which indexes non-ASCII text by grapheme and would misalign the highlight.
  - `editing::{prev_offset, next_offset, delete_back, delete_forward, kill_to_end, kill_line, delete_word}` — operate on a `String` + byte-offset cursor kept on a UTF-8 char boundary; return `bool` (changed?).
  - `terminal::{setup, restore, enable_keyboard_enhancement, disable_keyboard_enhancement}` — `setup` opens `/dev/tty` (not stdout) and returns a `File`-backed terminal, so the alternate screen never lands on stdout and piped output stays clean. The keyboard-enhancement pair turns on the Kitty protocol where supported (gorm uses it for real key-release events).

## heimdall architecture

**Process model.** Single foreground binary, no daemon, no storage. `heimdall` → live picker; `heimdall scan` → one-shot dump (`discover::scan`); `init` prints `alias ht='heimdall'`.

**Discovery** (`src/discover/`), all rootless:
- `subnet` — local IPv4 subnets via `if-addrs` (loopback, virtual/container/VPN interfaces and /31–/32 skipped). Each `LocalNet` knows its interface and a sweep window capped at `MAX_HOSTS` (1024, matching the kernel's default neighbour-table limit): a /22 or smaller is swept whole; anything larger gets a 1024-address window centred on our own address and a `(partial)` suffix in its displayed CIDR.
- `arp` — TCP-connect sweep to make the kernel resolve MACs, then read `/proc/net/arp`. No raw sockets. `discover::sweep_and_read` is the one ARP cycle both `scan` and the live engine use. **The ARP cache is machine-wide, so results are filtered to the swept interfaces and networks** (`LocalNet::owns`) — an unfiltered read reports neighbours on `docker0`/VM bridges forever, since nothing probes them and their entries never fail. On a partial network, known neighbours outside the window are probed too, so they stay listed while alive and expire when gone.
- `mdns` (UDP 5353, `mdns-sd`) and `ssdp` (UDP multicast 1900) — hostnames and services.
- `oui` — MAC → vendor from the bundled `mac_oui` database; `src/mac.rs` holds the MAC bit semantics (locally-administered / randomised addresses).
- `engine` — three background threads (ARP sweep loop every 12 s, continuous mDNS browse, SSDP poll every 20 s) streaming `Seen` facts over `std::sync::mpsc`. Threads exit when the receiver is dropped. The ARP thread owns its own tokio runtime for the async connects.

**TUI** (`src/tui.rs`). Sync ratatui loop, 100 ms tick; drains the engine channel each tick and merges devices by IP (a `Seen` carries the `Instant` it was observed, so ages stay right even when the loop was blocked in ssh; a new MAC on an IP resets the row). mDNS and SSDP hits are only accepted for addresses on a local network (`discover::on_local_net`), SSDP only from HTTP 200 replies, with label length and per-device service count capped. Presence-first: each row shows last-seen age, dims after `WARN_SECS` (25 s), and is dropped after `DROP` (120 s). Actions (`src/actions.rs`): Enter opens `http://IP` (`xdg-open`), Ctrl-S ssh (tears down the terminal, runs ssh, calls `terminal::setup` again), Ctrl-Y copies the IP (`wl-copy`/`xclip`), Tab runs an on-demand TCP port scan (one in flight per device; the result is reported in the status line), Ctrl-V toggles the detail strip.

## gorm architecture

**Process model.** Single foreground binary. `gorm` → live picker; `gorm scan` → one-shot dump (`engine::scan_once`); `init` prints `alias gm='gorm'`.

**Engine** (`src/engine.rs`). A background thread owning a tokio runtime + `bluer` session. It polls the adapter every second and streams full-snapshot `Fact`s to the TUI, and takes `Cmd`s back (connect, pair, trust, block, forget). Polling rather than event subscription is deliberate: device counts are small and a re-read is simpler and robust. Discovery is kept alive by *holding* the stream `Adapter::discover_devices` returns — dropping it stops the scan. The stream is drained in the `select!` loop (events discarded): its end is the only signal that BlueZ stopped discovering (adapter reset, suspend/resume), after which the next tick starts a new session. A startup failure (no bluetoothd, no adapter) is sent as `Fact::Fatal`, which the TUI shows permanently in the status line; a disconnected fact channel or a failed command send is treated the same way. It also registers a BlueZ pairing agent; a pending passkey/confirmation is a `Prompt` answered through a single in-flight reply slot (pairing is sequential).

**Pairing agent invariants** (load-bearing — gorm is the session's *default* agent while open, so every incoming request reaches it):
- **Only solicited requests are served.** `Wanted` holds the addresses with a gorm-initiated `Connect`/`Pair` in flight (`WantedGuard`, counted, dropped when the action's task ends). Every agent handler rejects a request for any other device and reports it in the status line. `authorize_service` additionally allows already-paired devices; it never auto-accepts a stranger.
- **Prompts have identity.** `Prompt.id` travels with `Cmd::AnswerPrompt(id, reply)`; the engine only fulfils the slot when the id matches, so an answer can't reach a different prompt. A second prompt while one is pending is refused, not swapped in.
- **Cancellation is observed.** bluer *drops* the request future when BlueZ cancels or times out; `PromptGuard`'s `Drop` frees the slot and sends `Fact::PromptClosed(id)`, which is the only thing that dismisses a prompt in the TUI (not `ActionResult`).
- The slot and `Wanted` are `std::sync::Mutex` (needed in `Drop`); never hold them across an `.await`.

**TUI** (`src/tui.rs`). Same shape as heimdall's. `State.bluez` is replaced wholesale on each snapshot. Connected and in-range devices rank first; known-but-silent ones dim. Actions: Enter connect/disconnect, Alt-P pair, Ctrl-T trust, Alt-B block, **hold** Alt-U (650 ms) to forget — the hold is the confirmation. The gesture is the `Hold` state machine in `src/hold.rs` (clock passed in, unit-tested); its guarantees are load-bearing: a tap never fires (firing needs at least one key auto-repeat, so a lost key-release can't trigger it), it only forgets the device it was armed on (a selection change cancels and latches until release), and one hold forgets one device. Release is detected by a Kitty key-up event when available and by a gap in auto-repeats everywhere. Rows within a rank tier sort by signal *bars*, not raw RSSI, so they don't reshuffle on every poll. Pairing prompts render inline in the status line (not a modal), answered with Enter/Esc. A new prompt ignores accepting keys for `PROMPT_GRACE` (600 ms) so a keystroke already in flight can't confirm an unread passkey; Esc rejects immediately.

## Conventions shared by both pickers

- **Readline keymap** in the query prompt: Left/Right/Ctrl-B/Ctrl-F, Home/End/Ctrl-A/Ctrl-E, Backspace/Ctrl-H, Ctrl-W (word), Ctrl-U (line); Up/Down/Ctrl-P/Ctrl-N/PageUp/PageDown move the selection; Esc/Ctrl-C/Ctrl-G quit, Ctrl-D quits on an empty query.
- **Config** at `$XDG_CONFIG_HOME/<tool>/config.toml`: `limit` (max rows), `layout` (`bottom` default, fzf-style | `top` — where the prompt and status line sit), `preview`, `[colors]` (`selection_fg`, `selection_bg`, `match_fg`, `prompt_fg`, `status_fg`, `warn_fg`). All optional; bad TOML warns and falls back — never refuse to open the picker over a config error.
- **Logging**: `tracing` → stderr via `HEIMDALL_LOG` / `GORM_LOG`. Only the `scan` subcommands install the subscriber — stderr output under the live picker would corrupt the screen.
- **Recompute only when dirty.** `State::refresh` (clone, score, sort) runs only when `state.dirty` is set — by new engine data, a dropped device, or any key. The frame is still drawn every tick, because ages, the hold meter and status expiry are time-driven. New code that changes what the list shows must set `dirty`.
- **No blocking in the TUI loop**: network and D-Bus work lives on engine threads and reaches the UI over channels.
