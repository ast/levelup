//! The live device picker: a `/dev/tty` picker (event
//! loop, readline query keymap, fzf-style list, horizontal detail strip). What's
//! new: it drains the discovery engine's channel each tick and merges devices by
//! IP, so the list fills in live; each device shows its last-seen age and **dims
//! when it goes quiet, dropping after a timeout** — the view is who's up *now*.

use std::collections::{BTreeMap, HashSet};
use std::fs::File;
use std::net::Ipv4Addr;
use std::sync::mpsc::{self, Receiver, Sender};
use std::time::{Duration, Instant};

use anyhow::Result;
use crossterm::event::{self, Event, KeyCode, KeyEvent, KeyEventKind, KeyModifiers};
use levelup_core::sanitize_display;
use levelup_tui::highlight::highlight_cell;
use levelup_tui::{editing, terminal};
use ratatui::Terminal;
use ratatui::backend::CrosstermBackend;
use ratatui::layout::{Constraint, Direction, Layout as LayoutWidget, Rect};
use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, Borders, Cell, Paragraph, Row as TableRow, Table, TableState};

use crate::actions;
use crate::config::{self, Config, Layout};
use crate::device::{Device, Seen};
use crate::discover::{self, engine, engine::Engine};

const TICK: Duration = Duration::from_millis(100);
/// Dim a device once it hasn't been re-seen for this long (going quiet).
const WARN_SECS: u64 = 25;
/// Drop a device entirely after this long (offline).
const DROP: Duration = Duration::from_secs(120);

struct Entry {
    device: Device,
    last_seen: Instant,
}

struct Row {
    device: Device,
    last_seen: Instant,
}

struct State {
    query: String,
    cursor: usize,
    engine: Engine,
    devices: BTreeMap<Ipv4Addr, Entry>,
    results: Vec<Row>,
    table_state: TableState,
    cidrs: String,
    /// Results of on-demand port scans flow back here.
    ports_tx: Sender<(Ipv4Addr, Vec<u16>)>,
    ports_rx: Receiver<(Ipv4Addr, Vec<u16>)>,
    /// Devices with a port scan in flight, so a held Tab can't stack scans.
    scanning: HashSet<Ipv4Addr>,
    /// Transient action feedback (message + when set).
    status: Option<(String, Instant)>,
    /// Detail strip visible? Toggled with Ctrl-V; seeded from `cfg.preview`.
    show_detail: bool,
    /// `cfg.limit`: the most rows `results` will hold.
    limit: usize,
    /// Set when `devices` or the query changed, so `refresh` (clone, score,
    /// sort) runs only then rather than on every tick.
    dirty: bool,
}

/// What the run loop must do after a key (most actions handle themselves; ssh
/// needs the terminal suspended, which only the loop can do).
enum Step {
    Continue,
    Quit,
    Ssh(Ipv4Addr),
}

/// How long an action message lingers.
const STATUS_LINGER: Duration = Duration::from_secs(4);

pub fn run() -> Result<()> {
    let (cfg, config_problem) = config::load();
    let cidrs = discover::local_cidrs().join(", ");
    let engine = engine::spawn();
    let mut term = terminal::setup()?;
    let result = run_loop(&mut term, engine, cidrs, &cfg, config_problem);
    terminal::restore(&mut term).ok();
    result
}

fn run_loop(
    term: &mut Terminal<CrosstermBackend<File>>,
    engine: Engine,
    cidrs: String,
    cfg: &Config,
    config_problem: Option<String>,
) -> Result<()> {
    let (ports_tx, ports_rx) = mpsc::channel();
    let mut state = State {
        query: String::new(),
        cursor: 0,
        engine,
        devices: BTreeMap::new(),
        results: Vec::new(),
        table_state: TableState::default(),
        cidrs,
        ports_tx,
        ports_rx,
        scanning: HashSet::new(),
        status: config_problem.map(|msg| (msg, Instant::now())),
        show_detail: cfg.preview,
        limit: cfg.limit,
        dirty: true,
    };

    loop {
        // Drain everything the engine has discovered since last tick.
        while let Ok(seen) = state.engine.rx.try_recv() {
            state.merge(seen);
            state.dirty = true;
        }
        // Apply any finished port scans.
        while let Ok((ip, ports)) = state.ports_rx.try_recv() {
            state.scanning.remove(&ip);
            state.dirty = true;
            // Say what was found: without this, "scanned, nothing open" looks
            // exactly like "never scanned".
            state.set_status(if ports.is_empty() {
                format!("{ip}: no common ports open")
            } else {
                let list: Vec<String> = ports.iter().map(u16::to_string).collect();
                format!("{ip}: open {}", list.join(", "))
            });
            if let Some(e) = state.devices.get_mut(&ip) {
                e.device.open_ports = ports;
            }
        }
        // Drop devices that have gone offline.
        let now = Instant::now();
        let before = state.devices.len();
        state
            .devices
            .retain(|_, e| now.duration_since(e.last_seen) < DROP);
        state.dirty |= state.devices.len() != before;
        if std::mem::take(&mut state.dirty) {
            state.refresh();
        }

        term.draw(|f| render(f, &mut state, cfg))?;

        if event::poll(TICK)?
            && let Event::Key(key) = event::read()?
            && key.kind == KeyEventKind::Press
        {
            match handle_key(key, &mut state) {
                Step::Continue => {}
                Step::Quit => return Ok(()),
                Step::Ssh(ip) => {
                    // ssh takes over the terminal: drop the alternate screen,
                    // run it in the foreground, then re-enter the picker.
                    terminal::restore(term).ok();
                    let outcome = std::process::Command::new("ssh")
                        .arg(ip.to_string())
                        .status();
                    *term = terminal::setup()?;
                    let _ = term.clear();
                    // ssh's own error scrolled away with the primary screen,
                    // so carry the outcome into the status line.
                    state.set_status(match outcome {
                        Ok(s) if s.success() => format!("returned from ssh {ip}"),
                        Ok(s) => match s.code() {
                            Some(255) => format!("ssh {ip} failed (could not connect)"),
                            Some(code) => format!("ssh {ip} exited with status {code}"),
                            None => format!("ssh {ip} was killed by a signal"),
                        },
                        Err(e) => format!("could not run ssh: {e}"),
                    });
                }
            }
        }
    }
}

impl State {
    fn merge(&mut self, seen: Seen) {
        // Age from when the engine observed it, not from when we drained it.
        let e = self.devices.entry(seen.ip).or_insert_with(|| Entry {
            device: Device::new(seen.ip),
            last_seen: seen.at,
        });
        e.last_seen = e.last_seen.max(seen.at);
        if let Some(m) = seen.mac {
            // A different MAC on the same IP is a different device (DHCP lease
            // reuse): don't let it inherit the old hostname/services/ports.
            if e.device.mac.as_ref().is_some_and(|old| *old != m) {
                e.device = Device::new(seen.ip);
            }
            e.device.mac = Some(m);
            e.device.vendor = seen.vendor;
        } else if let Some(v) = seen.vendor {
            e.device.vendor = Some(v);
        }
        if let Some(h) = seen.hostname
            && e.device.hostname.is_none()
        {
            e.device.hostname = Some(h);
        }
        if let Some(s) = seen.service {
            e.device.add_service(&s);
        }
    }

    fn selected_ip(&self) -> Option<Ipv4Addr> {
        self.table_state
            .selected()
            .and_then(|i| self.results.get(i))
            .map(|r| r.device.ip)
    }

    fn selected(&self) -> Option<&Row> {
        self.table_state
            .selected()
            .and_then(|i| self.results.get(i))
    }

    fn move_selection(&mut self, delta: isize) {
        if self.results.is_empty() {
            self.table_state.select(None);
            return;
        }
        let len = self.results.len() as isize;
        let cur = self.table_state.selected().unwrap_or(0) as isize;
        self.table_state
            .select(Some((cur + delta).clamp(0, len - 1) as usize));
    }

    fn set_status(&mut self, msg: String) {
        self.status = Some((msg, Instant::now()));
    }

    /// Rebuild the ranked view from the device map, keeping the selection on the
    /// same IP across the live churn.
    fn refresh(&mut self) {
        let keep = self.selected_ip();
        let q = self.query.trim();
        let mut rows: Vec<Row> = if q.is_empty() {
            self.devices
                .values()
                .map(|e| Row {
                    device: e.device.clone(),
                    last_seen: e.last_seen,
                })
                .collect()
        } else {
            let mut matcher = levelup_core::fuzzy::matcher();
            let pattern = levelup_core::fuzzy::pattern(q);
            let mut buf = Vec::new();
            let mut scored: Vec<(u32, Row)> = Vec::new();
            for e in self.devices.values() {
                let hay = e.device.haystack();
                let h = nucleo_matcher::Utf32Str::new(&hay, &mut buf);
                if let Some(score) = pattern.score(h, &mut matcher) {
                    scored.push((
                        score,
                        Row {
                            device: e.device.clone(),
                            last_seen: e.last_seen,
                        },
                    ));
                }
            }
            scored.sort_by(|a, b| b.0.cmp(&a.0).then(a.1.device.ip.cmp(&b.1.device.ip)));
            scored.into_iter().map(|(_, r)| r).collect()
        };
        // (No sort needed without a query: the map is already in IP order.)
        rows.truncate(self.limit);
        self.results = rows;

        let idx = keep
            .and_then(|ip| self.results.iter().position(|r| r.device.ip == ip))
            .or(if self.results.is_empty() {
                None
            } else {
                Some(0)
            });
        self.table_state.select(idx);
    }
}

fn handle_key(key: KeyEvent, state: &mut State) -> Step {
    // Any key may edit the query or act on the data: recompute the view.
    state.dirty = true;
    let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
    match key.code {
        // ---- quit -------------------------------------------------------
        KeyCode::Esc => return Step::Quit,
        KeyCode::Char('c') | KeyCode::Char('g') if ctrl => return Step::Quit,
        KeyCode::Char('d') if ctrl && state.query.is_empty() => return Step::Quit,

        // ---- actions (non-letter, so they don't collide with the query) -
        // Enter → open the device's web UI; the common "go look at it".
        KeyCode::Enter => {
            if let Some(ip) = state.selected_ip() {
                actions::open_url(&format!("http://{ip}"));
                state.set_status(format!("opening http://{ip}"));
            }
        }
        // Ctrl-S → ssh (the loop suspends the terminal to run it).
        KeyCode::Char('s') if ctrl => {
            if let Some(ip) = state.selected_ip() {
                return Step::Ssh(ip);
            }
        }
        // Ctrl-Y → yank the IP to the clipboard.
        KeyCode::Char('y') if ctrl => {
            if let Some(ip) = state.selected_ip() {
                let msg = if actions::copy(&ip.to_string()) {
                    format!("copied {ip}")
                } else {
                    "no clipboard helper (wl-copy/xclip)".to_string()
                };
                state.set_status(msg);
            }
        }
        // Tab → on-demand TCP port scan of the selected device.
        KeyCode::Tab => {
            if let Some(ip) = state.selected_ip() {
                if !state.scanning.insert(ip) {
                    state.set_status(format!("already scanning {ip}…"));
                } else if let Err(e) = actions::scan_ports(ip, state.ports_tx.clone()) {
                    state.scanning.remove(&ip);
                    state.set_status(format!("could not start port scan: {e}"));
                } else {
                    state.set_status(format!("scanning ports on {ip}…"));
                }
            }
        }
        // Ctrl-V → show/hide the detail strip.
        KeyCode::Char('v') if ctrl => state.show_detail = !state.show_detail,

        // ---- list navigation -------------------------------------------
        KeyCode::Up => state.move_selection(-1),
        KeyCode::Down => state.move_selection(1),
        KeyCode::Char('p') if ctrl => state.move_selection(-1),
        KeyCode::Char('n') if ctrl => state.move_selection(1),
        KeyCode::PageUp => state.move_selection(-10),
        KeyCode::PageDown => state.move_selection(10),

        // ---- query editing (readline subset) ---------------------------
        KeyCode::Left => state.cursor = prev_off(&state.query, state.cursor),
        KeyCode::Right => state.cursor = next_off(&state.query, state.cursor),
        KeyCode::Char('b') if ctrl => state.cursor = prev_off(&state.query, state.cursor),
        KeyCode::Char('f') if ctrl => state.cursor = next_off(&state.query, state.cursor),
        KeyCode::Char('a') if ctrl => state.cursor = 0,
        KeyCode::Char('e') if ctrl => state.cursor = state.query.len(),
        KeyCode::Home => state.cursor = 0,
        KeyCode::End => state.cursor = state.query.len(),
        KeyCode::Backspace => delete_back(state),
        KeyCode::Char('h') if ctrl => delete_back(state),
        KeyCode::Char('u') if ctrl => {
            state.query.clear();
            state.cursor = 0;
        }
        KeyCode::Char('w') if ctrl => delete_word(state),

        // ---- typed char → query ----------------------------------------
        KeyCode::Char(c) if !ctrl => {
            state.query.insert(state.cursor, c);
            state.cursor += c.len_utf8();
        }
        _ => {}
    }
    Step::Continue
}

fn prev_off(s: &str, pos: usize) -> usize {
    editing::prev_offset(s, pos)
}
fn next_off(s: &str, pos: usize) -> usize {
    editing::next_offset(s, pos)
}
fn delete_back(state: &mut State) {
    editing::delete_back(&mut state.query, &mut state.cursor);
}
fn delete_word(state: &mut State) {
    editing::delete_word(&mut state.query, &mut state.cursor);
}

// ---- rendering ------------------------------------------------------------

fn render(f: &mut ratatui::Frame<'_>, state: &mut State, cfg: &Config) {
    let area = f.area();
    let detail_h = if state.show_detail { 4 } else { 0 };
    // The list and its detail strip stay together; `layout` decides whether
    // the status line and prompt sit below them (fzf-style) or above.
    let (list, detail, status, prompt) = if cfg.layout == Layout::Bottom {
        let c = LayoutWidget::default()
            .direction(Direction::Vertical)
            .constraints([
                Constraint::Min(1),
                Constraint::Length(detail_h),
                Constraint::Length(1),
                Constraint::Length(1),
            ])
            .split(area);
        (c[0], c[1], c[2], c[3])
    } else {
        let c = LayoutWidget::default()
            .direction(Direction::Vertical)
            .constraints([
                Constraint::Length(1),
                Constraint::Length(1),
                Constraint::Min(1),
                Constraint::Length(detail_h),
            ])
            .split(area);
        (c[2], c[3], c[1], c[0])
    };
    render_list(f, state, cfg, list);
    if detail_h > 0 {
        render_detail(f, state, cfg, detail);
    }
    render_status(f, state, cfg, status);
    render_prompt(f, state, cfg, prompt);
    // Scroll cues last, so they overlay the list's header / divider edges.
    // The detail strip's top border (when shown) is the natural bottom edge.
    let divider_y = (detail_h > 0).then_some(detail.y);
    render_scroll_cues(f, state, cfg, list, divider_y);
}

/// Unobtrusive "there's more" cues: a dim `▲ N` at the list header's right edge
/// when rows are hidden above, and `▼ N` at the bottom edge (the detail divider,
/// or the list's last row) when hidden below. Present only when clipped — no
/// persistent scrollbar (the Raskin objection).
fn render_scroll_cues(
    f: &mut ratatui::Frame<'_>,
    state: &State,
    cfg: &Config,
    list: Rect,
    divider_y: Option<u16>,
) {
    let dim = Style::default().fg(cfg.colors.status_fg.to_ratatui());
    let total = state.results.len();
    let offset = state.table_state.offset();
    // The table reserves one row for the header; the rest holds data rows.
    let body = list.height.saturating_sub(1) as usize;

    let put = |f: &mut ratatui::Frame<'_>, y: u16, s: String| {
        // On a very short terminal the cue row can fall outside the frame.
        if y >= f.area().bottom() {
            return;
        }
        let w = s.chars().count() as u16;
        let x = list.x + list.width.saturating_sub(w);
        f.buffer_mut().set_string(x, y, s, dim);
    };

    if offset > 0 {
        put(f, list.y, format!("▲ {offset} "));
    }
    let below = total.saturating_sub(offset + body);
    if below > 0 {
        let y = divider_y.unwrap_or_else(|| list.y + list.height.saturating_sub(1));
        put(f, y, format!(" ▼ {below} "));
    }
}

fn render_prompt(f: &mut ratatui::Frame<'_>, state: &State, cfg: &Config, area: Rect) {
    let line = Line::from(vec![
        Span::styled(
            "› ",
            Style::default()
                .fg(cfg.colors.prompt_fg.to_ratatui())
                .add_modifier(Modifier::BOLD),
        ),
        Span::raw(state.query.clone()),
    ]);
    f.render_widget(Paragraph::new(line), area);
    if area.width > 0 {
        let chars_before = state.query[..state.cursor].chars().count() as u16;
        let cursor_x = (area.x + 2).saturating_add(chars_before);
        let max_x = area.x.saturating_add(area.width).saturating_sub(1);
        f.set_cursor_position((cursor_x.min(max_x), area.y));
    }
}

fn render_status(f: &mut ratatui::Frame<'_>, state: &State, cfg: &Config, area: Rect) {
    // A recent action message takes the line; otherwise the live summary + keys.
    let line = match &state.status {
        Some((msg, at)) if at.elapsed() < STATUS_LINGER => Line::from(Span::styled(
            format!(" {msg}"),
            Style::default().fg(cfg.colors.warn_fg.to_ratatui()),
        )),
        _ => Line::from(Span::styled(
            format!(
                " {n} online · {cidrs} · Enter open · ^S ssh · ^Y copy · Tab port-scan · ^V detail · Esc",
                n = state.results.len(),
                cidrs = state.cidrs,
            ),
            Style::default().fg(cfg.colors.status_fg.to_ratatui()),
        )),
    };
    f.render_widget(Paragraph::new(line), area);
}

/// A flexible table: IP/MAC are fixed-width; VENDOR/HOST/SERVICES share the
/// remaining width (so they expand on a wide terminal and truncate on a narrow
/// one). A row dims once the device goes quiet, and fuzzy-matched characters in
/// each cell are highlighted in the match colour — the same search feel as the
/// sibling tools.
fn render_list(f: &mut ratatui::Frame<'_>, state: &mut State, cfg: &Config, area: Rect) {
    let now = Instant::now();
    let dim = cfg.colors.status_fg.to_ratatui();
    let matched_style = Style::default()
        .fg(cfg.colors.match_fg.to_ratatui())
        .add_modifier(Modifier::BOLD);

    let q = state.query.trim();
    let pattern = (!q.is_empty()).then(|| levelup_core::fuzzy::pattern(q));
    let mut matcher = levelup_core::fuzzy::matcher();

    let header = TableRow::new(["IP", "MAC", "VENDOR", "HOST", "SERVICES"])
        .style(Style::default().fg(dim).add_modifier(Modifier::BOLD));

    let rows: Vec<TableRow> = state
        .results
        .iter()
        .map(|r| {
            let d = &r.device;
            let quiet = now.duration_since(r.last_seen).as_secs() > WARN_SECS;
            let base = if quiet {
                Style::default().fg(dim)
            } else {
                Style::default()
            };
            let texts = [
                d.ip.to_string(),
                d.mac.clone().unwrap_or_else(|| "-".into()),
                d.vendor_label().into_owned(),
                d.hostname.clone().unwrap_or_else(|| "-".into()),
                d.services.join(", "),
            ];
            let cells: Vec<Cell> = texts
                .iter()
                .enumerate()
                .map(|(i, t)| {
                    // The VENDOR cell (index 2) is dimmed + italicised when it's
                    // a synthesized note (`random`/`multicast`/`?`) rather than a
                    // real OUI manufacturer, so it reads as metadata.
                    let cell_base = if i == 2 && d.vendor.is_none() {
                        base.add_modifier(Modifier::DIM | Modifier::ITALIC)
                    } else {
                        base
                    };
                    Cell::from(highlight_cell(
                        t,
                        pattern.as_ref(),
                        &mut matcher,
                        cell_base,
                        matched_style,
                    ))
                })
                .collect();
            TableRow::new(cells)
        })
        .collect();

    let widths = [
        Constraint::Length(15),
        Constraint::Length(17),
        Constraint::Fill(2),
        Constraint::Fill(2),
        Constraint::Fill(3),
    ];
    let table = Table::new(rows, widths)
        .header(header)
        .column_spacing(1)
        .row_highlight_style(
            Style::default()
                .fg(cfg.colors.selection_fg.to_ratatui())
                .bg(cfg.colors.selection_bg.to_ratatui())
                .add_modifier(Modifier::BOLD),
        )
        .highlight_symbol("> ");
    f.render_stateful_widget(table, area, &mut state.table_state);
}

/// Horizontal detail strip (bottom): everything Heimdall knows about the
/// selected device. Knowledge at the locus of attention.
fn render_detail(f: &mut ratatui::Frame<'_>, state: &State, cfg: &Config, area: Rect) {
    let dim = Style::default().fg(cfg.colors.status_fg.to_ratatui());
    let block = Block::default().borders(Borders::TOP).border_style(dim);
    let inner = block.inner(area);
    f.render_widget(block, area);

    let Some(r) = state.selected() else {
        return;
    };
    let d = &r.device;
    let age = Instant::now().duration_since(r.last_seen).as_secs();
    let ports = d
        .open_ports
        .iter()
        .map(|p| format!(":{p}"))
        .collect::<Vec<_>>()
        .join(" ");
    let services = d.services.join(" ");

    // Two fixed columns of aligned `label value` pairs, so every field sits in
    // the same spot regardless of device; an unknown value is just left blank
    // (no placeholder glyph). `lw` pads the label so values line up.
    let row = |label: &str, lw: usize, value: &str| -> Line<'static> {
        Line::from(vec![
            Span::styled(format!("{label:<lw$} "), dim),
            Span::raw(sanitize_display(value)),
        ])
    };
    let cols = LayoutWidget::default()
        .direction(Direction::Horizontal)
        .constraints([Constraint::Percentage(50), Constraint::Percentage(50)])
        .split(inner);

    let left = Paragraph::new(vec![
        row("ip", 6, &d.ip.to_string()),
        row("mac", 6, d.mac.as_deref().unwrap_or("")),
        row("vendor", 6, d.vendor.as_deref().unwrap_or("")),
    ]);
    let right = Paragraph::new(vec![
        row("host", 8, d.hostname.as_deref().unwrap_or("")),
        row("services", 8, &services),
        Line::from(vec![
            Span::styled(format!("{:<8} ", "ports"), dim),
            Span::raw(sanitize_display(&ports)),
            Span::styled("   seen ", dim),
            Span::raw(format!("{age}s ago")),
        ]),
    ]);
    f.render_widget(left, cols[0]);
    f.render_widget(right, cols[1]);
}
