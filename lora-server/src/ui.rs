// lora-server/src/ui.rs

use std::time::{Duration, Instant};
use crossterm::{
    event::{self, Event, KeyCode, KeyEventKind},
    execute,
    terminal::{disable_raw_mode, enable_raw_mode, EnterAlternateScreen, LeaveAlternateScreen},
};
use ratatui::{
    backend::CrosstermBackend,
    layout::{Constraint, Direction, Layout},
    style::{Color, Modifier, Style},
    text::{Line, Span},
    widgets::{Block, BorderType, Borders, List, ListItem, Paragraph},
    Frame, Terminal,
};
use crate::app::{App, LogEntry, View};
use crate::tui_view;
use monitor_rules::rules::Level;
use ratatui::widgets::{Cell, Row, Table, TableState};
use crate::backend::Radio;

/// Printed by /help, one entry per line. Kept next to the command dispatch
/// below so a new command and its help line don't drift apart.
const HELP_TEXT: &[&str] = &[
    "commands:",
    "  /dest <addr>                        change the address sent traffic targets",
    "  /addr <addr>                        change this session's own displayed address",
    "  /cmd <target-addr> <heartbeat-secs>  ask a node to change its heartbeat interval",
    "  /settingsmode <target-addr> on|off   enter/exit settings mode on a node (exiting reboots it)",
    "  /setcfg <target-addr> <key>=<val>    stage a config field while a node is in settings mode",
    "    keys: addr, dest, freq_hz, sync_word, sf, bw_hz, cr, tx_power_dbm",
    "  /queryversion <target-addr>          ask a node to report its firmware version",
    "  /competitionid <id>                  change the competition id pushed to roc-server",
    "  /testpunch <card_id> <station> <time_s>  inject a synthetic test punch",
    "  /clearpunch <id>                     abandon one stuck unsent local punch",
    "  /clearpunches                        abandon every stuck unsent local punch",
    "  /expected <a,b,...>                  nodes the status line should expect (empty: off)",
    "  /testcard <card>                     card number test punches use (empty: none)",
    "  /nodetestpunch <addr> [control]      make a node send a test punch over LoRa",
    "  /testpunch <card> <control> <HH:MM:SS>  same as above, time may also be seconds",
    "  /askconfig <addr>  /askstatus <addr> ask a node for its settings / status",
    "  /ping <addr> [via <a,b,...>]         ping a node, optionally along a path",
    "  /reboot <addr>                       restart a node (asks y/n)",
    "  /update <addr|all> [force]           update node firmware over Wi-Fi (asks y/n)",
    "  /settime <addr|all>                  set the SI master's clock from the node's synced time (asks y/n)",
    "  /basepower <dBm>                     this base station's transmit power, 2-20 (10 = legal max)",
    "  keys (attached, nothing typed): Tab or 1/2 switch views; in Nodes: ↑↓ select,",
    "    c ask config, s ask status, p ping, t test punch, r reboot, u update, k set SI clock; q or Esc quits",
    "  /help                                show this text",
    "  anything else is sent as a raw payload to the current /dest",
];

pub fn render(frame: &mut Frame, app: &App) {
    if app.snapshot.is_some() {
        return render_attached(frame, app);
    }
    let chunks = Layout::default()
        .direction(Direction::Vertical)
        .constraints([
            Constraint::Length(3),
            Constraint::Min(5),
            Constraint::Length(3),
        ])
        .split(frame.area());

    let middle = Layout::default()
        .direction(Direction::Horizontal)
        .constraints([Constraint::Percentage(70), Constraint::Percentage(30)])
        .split(chunks[1]);

    render_config(frame, app, chunks[0]);
    render_log(frame, app, middle[0]);
    render_nodes(frame, app, middle[1]);
    render_input(frame, app, chunks[2]);
}

/// Attached to lora-server: status, Nodes/Traffic views, Send line.
fn render_attached(frame: &mut Frame, app: &App) {
    let rows = Layout::default()
        .direction(Direction::Vertical)
        .constraints([Constraint::Length(4), Constraint::Length(1), Constraint::Min(5), Constraint::Length(3)])
        .split(frame.area());
    render_status(frame, app, rows[0]);
    render_tabs(frame, app, rows[1]);
    match app.view {
        View::Traffic => render_log(frame, app, rows[2]),
        View::Nodes => {
            // The details pane grows with its lines (borders + up to 10),
            // so reboot/update lines aren't cut off below the pings.
            let detail_lines = app
                .snapshot
                .as_ref()
                .zip(selected_node(app))
                .map_or(0, |((snap, _), a)| tui_view::node_details(snap, a).len());
            let parts = Layout::default()
                .direction(Direction::Vertical)
                .constraints([Constraint::Min(4), Constraint::Length((detail_lines as u16 + 2).clamp(7, 12))])
                .split(rows[2]);
            render_node_table(frame, app, parts[0]);
            render_details(frame, app, parts[1]);
        }
    }
    render_input(frame, app, rows[3]);
}

fn level_color(level: Option<Level>) -> Color {
    tone_color(tui_view::Tone::of(level))
}

fn tone_color(tone: tui_view::Tone) -> Color {
    match tone {
        tui_view::Tone::Good => Color::Green,
        tui_view::Tone::Warn => Color::Yellow,
        tui_view::Tone::Bad => Color::LightRed,
        tui_view::Tone::Dim => Color::DarkGray,
        tui_view::Tone::Plain => Color::White,
    }
}

fn render_status(frame: &mut Frame, app: &App, area: ratatui::layout::Rect) {
    let s = tui_view::status_line(app.snapshot.as_ref(), Instant::now());
    // "label value" pairs separated by two spaces; colour each value.
    let mut summary = Vec::new();
    for (i, part) in s.summary.split("  ").enumerate() {
        if i > 0 {
            summary.push(Span::raw("   "));
        }
        let (label, value) = part.rsplit_once(' ').unwrap_or((part, ""));
        let value_style = match (label, value) {
            (_, "✓") => Style::default().fg(Color::Green).add_modifier(Modifier::BOLD),
            (_, "✗") => Style::default().fg(Color::LightRed).add_modifier(Modifier::BOLD),
            (_, "?") => Style::default().fg(Color::DarkGray),
            ("competition", _) => Style::default().fg(Color::Cyan).add_modifier(Modifier::BOLD),
            ("waiting", "0") => Style::default().fg(Color::Green),
            ("waiting", _) => Style::default().fg(Color::Yellow).add_modifier(Modifier::BOLD),
            _ => Style::default().fg(Color::White).add_modifier(Modifier::BOLD),
        };
        summary.push(Span::styled(format!("{label} "), Style::default().fg(Color::Gray)));
        summary.push(Span::styled(value.to_string(), value_style));
    }
    let mut lines = vec![Line::from(summary)];
    let problem_line = if let Some(age) = s.disconnected {
        Line::from(Span::styled(
            format!("lora-server not answering — showing data from {age} s ago"),
            Style::default().fg(Color::Red).add_modifier(Modifier::BOLD),
        ))
    } else if s.problems.is_empty() {
        Line::from(Span::styled("All OK", Style::default().fg(Color::Green).add_modifier(Modifier::BOLD)))
    } else {
        let mut spans = vec![Span::styled(
            format!("{} problem{}: ", s.problems.len(), if s.problems.len() == 1 { "" } else { "s" }),
            Style::default().add_modifier(Modifier::BOLD),
        )];
        for (i, (level, msg)) in s.problems.iter().enumerate() {
            if i > 0 {
                spans.push(Span::raw("  |  "));
            }
            spans.push(Span::styled(msg.clone(), Style::default().fg(level_color(Some(*level)))));
        }
        Line::from(spans)
    };
    lines.push(problem_line);
    let border = if s.disconnected.is_some() || s.problems.iter().any(|(l, _)| *l == Level::Alarm) {
        Color::LightRed
    } else if s.problems.is_empty() {
        Color::Green
    } else {
        Color::Yellow
    };
    let block = Block::default()
        .borders(Borders::ALL)
        .border_type(BorderType::Rounded)
        .border_style(Style::default().fg(border))
        .title(Span::styled(" lora-server ", Style::default().fg(border).add_modifier(Modifier::BOLD)));
    frame.render_widget(Paragraph::new(lines).block(block), area);
}

fn render_tabs(frame: &mut Frame, app: &App, area: ratatui::layout::Rect) {
    let tab = |name: &'static str, on: bool| {
        if on {
            Span::styled(format!(" {name} "), Style::default().fg(Color::Black).bg(Color::Cyan).add_modifier(Modifier::BOLD))
        } else {
            Span::styled(format!(" {name} "), Style::default().fg(Color::Gray))
        }
    };
    let hint = match app.view {
        View::Nodes => "  ↑↓ select  c config  s status  p ping  t test  r reboot  u update  k SI clock  Tab /help",
        View::Traffic => "  ↑↓ scroll  Tab /help",
    };
    let line = Line::from(vec![
        tab("1 Nodes", app.view == View::Nodes),
        tab("2 Traffic", app.view == View::Traffic),
        Span::styled(hint, Style::default().fg(Color::DarkGray)),
    ]);
    frame.render_widget(Paragraph::new(line), area);
}

fn render_node_table(frame: &mut Frame, app: &App, area: ratatui::layout::Rect) {
    let Some((snap, _)) = &app.snapshot else { return };
    let rows = tui_view::node_rows(snap);
    let block = Block::default().borders(Borders::ALL).border_type(BorderType::Rounded).title(" Nodes ");
    if rows.is_empty() {
        let p = Paragraph::new("No nodes heard yet. Add the ones you expect: /expected 10,11,12")
            .style(Style::default().fg(Color::DarkGray))
            .block(block);
        frame.render_widget(p, area);
        return;
    }
    let header = Row::new(tui_view::NODE_COLUMNS.iter().map(|c| Cell::from(*c)))
        .style(Style::default().fg(Color::Cyan).add_modifier(Modifier::BOLD));
    let body: Vec<Row> = rows
        .iter()
        .map(|r| {
            Row::new(r.cells.iter().enumerate().map(|(i, c)| {
                let mut style = Style::default().fg(tone_color(tui_view::cell_tone(r, i)));
                if i == 0 {
                    style = style.add_modifier(Modifier::BOLD);
                }
                Cell::from(c.clone()).style(style)
            }))
        })
        .collect();
    let widths = [
        Constraint::Length(5), Constraint::Length(14), Constraint::Length(9), Constraint::Length(5),
        Constraint::Length(3), Constraint::Length(9), Constraint::Length(8), Constraint::Min(8), Constraint::Length(11),
    ];
    let table = Table::new(body, widths)
        .header(header)
        .block(block)
        // Reverse video keeps each cell's own colour readable on the
        // selected row (a grey background washed the text out).
        .highlight_style(Style::default().add_modifier(Modifier::REVERSED | Modifier::BOLD))
        .highlight_symbol("▶ ");
    let mut state = TableState::default();
    state.select(app.selected.and_then(|a| rows.iter().position(|r| r.addr == a)).or(Some(0)));
    frame.render_stateful_widget(table, area, &mut state);
}

fn render_details(frame: &mut Frame, app: &App, area: ratatui::layout::Rect) {
    let Some((snap, _)) = &app.snapshot else { return };
    let addr = selected_node(app);
    let title = addr.map_or(" Details ".to_string(), |a| format!(" Node {a} "));
    let lines: Vec<Line> = addr
        .map(|a| tui_view::node_details(snap, a))
        .unwrap_or_default()
        .into_iter()
        .map(|l| {
            let color = tone_color(tui_view::detail_tone(&l));
            // "config 3 min ago: …" → label in cyan, the rest by its tone.
            match l.split_once(": ") {
                Some((label, rest)) => Line::from(vec![
                    Span::styled(format!("{label}: "), Style::default().fg(Color::Cyan)),
                    Span::styled(rest.to_string(), Style::default().fg(color)),
                ]),
                None => Line::from(Span::styled(l, Style::default().fg(Color::DarkGray))),
            }
        })
        .collect();
    let block = Block::default()
        .borders(Borders::ALL)
        .border_type(BorderType::Rounded)
        .border_style(Style::default().fg(Color::Cyan))
        .title(Span::styled(title, Style::default().fg(Color::Cyan).add_modifier(Modifier::BOLD)));
    frame.render_widget(Paragraph::new(lines).block(block), area);
}

/// The selected node, defaulting to the first row.
fn selected_node(app: &App) -> Option<u16> {
    let (snap, _) = app.snapshot.as_ref()?;
    let rows = tui_view::node_rows(snap);
    app.selected.filter(|a| rows.iter().any(|r| r.addr == *a)).or_else(|| rows.first().map(|r| r.addr))
}

/// Moves the selection one row up (-1) or down (+1).
fn move_selection(app: &mut App, delta: i32) {
    let Some((snap, _)) = app.snapshot.as_ref() else { return };
    let rows = tui_view::node_rows(snap);
    if rows.is_empty() {
        return;
    }
    let cur = selected_node(app).and_then(|a| rows.iter().position(|r| r.addr == a)).unwrap_or(0) as i32;
    let next = (cur + delta).clamp(0, rows.len() as i32 - 1) as usize;
    app.selected = Some(rows[next].addr);
}

/// Sends a configuration/query command to lora-server and reports back.
fn run_tui_command(app: &mut App, radio: &dyn Radio, cmd: &tui_view::TuiCommand) {
    let (route, form) = cmd.route_and_form();
    let form_refs: Vec<(&str, &str)> = form.iter().map(|(k, v)| (*k, v.as_str())).collect();
    let ts = timestamp();
    match radio.post_form(route, &form_refs) {
        Ok(_) => {
            let msg = format!("{route} {}: sent", form.iter().map(|(_, v)| v.as_str()).collect::<Vec<_>>().join(" "));
            app.flash = Some((msg.clone(), true));
            app.push_log(LogEntry::Info { timestamp: ts, message: msg });
        }
        Err(e) => {
            app.flash = Some((e.to_string(), false));
            app.push_log(LogEntry::Error { timestamp: ts, message: e.to_string() });
        }
    }
}

fn render_nodes(frame: &mut Frame, app: &App, area: ratatui::layout::Rect) {
    let block = Block::default()
        .borders(Borders::ALL)
        .border_type(BorderType::Rounded)
        .title(" Nodes ");

    let mut addrs: Vec<u16> = app.nodes.keys().copied().collect();
    addrs.sort();

    let items: Vec<ListItem> = if addrs.is_empty() {
        vec![ListItem::new(Line::from(Span::styled(
            "no heartbeats yet",
            Style::default().fg(Color::DarkGray),
        )))]
    } else {
        addrs
            .iter()
            .map(|addr| {
                let status = &app.nodes[addr];
                let ago = status.last_heartbeat.map(|t| t.elapsed().as_secs());
                let ago_color = match ago {
                    Some(s) if s < 120 => Color::Green,
                    Some(_) => Color::Yellow, // heard from before, but a while ago
                    None => Color::DarkGray,
                };
                let battery = match (status.battery_pct, status.battery_mv) {
                    (Some(pct), Some(mv)) => format!("{pct}% ({mv}mV)"),
                    _ => "-".to_string(),
                };
                let (si_text, si_color) = match status.si_present {
                    Some(true) => ("SI ok", Color::Green),
                    Some(false) => ("no SI", Color::Red),
                    None => ("", Color::DarkGray), // never reported — not every node has an SI reader
                };
                Line::from(vec![
                    Span::styled(format!("{:#06x}  ", addr), Style::default().fg(Color::White)),
                    Span::styled(
                        ago.map(|s| format!("{s}s ago")).unwrap_or_else(|| "-".to_string()),
                        Style::default().fg(ago_color),
                    ),
                    Span::styled(format!("  {battery}"), Style::default().fg(Color::Cyan)),
                    Span::styled(format!("  {si_text}"), Style::default().fg(si_color)),
                    Span::styled(format!("  {} punch(es)", status.punch_count), Style::default().fg(Color::Magenta)),
                    Span::styled(
                        format!("  {}", status.version.as_deref().unwrap_or("-")),
                        Style::default().fg(Color::DarkGray),
                    ),
                ])
                .into()
            })
            .collect()
    };

    let list = List::new(items).block(block);
    frame.render_widget(list, area);
}

fn render_config(frame: &mut Frame, app: &App, area: ratatui::layout::Rect) {
    let block = Block::default()
        .borders(Borders::ALL)
        .border_type(BorderType::Rounded)
        .title(" Config ");

    let text = Line::from(vec![
        Span::styled(app.config_line(), Style::default().fg(Color::Yellow)),
    ]);

    let para = Paragraph::new(text).block(block);
    frame.render_widget(para, area);
}

fn render_log(frame: &mut Frame, app: &App, area: ratatui::layout::Rect) {
    let inner_height = area.height.saturating_sub(2) as usize;
    let total = app.log.len();

    let max_scroll = total.saturating_sub(inner_height);
    let scroll = app.scroll_offset.min(max_scroll);

    let end = total.saturating_sub(scroll);
    let start = end.saturating_sub(inner_height);

    let title = if scroll > 0 {
        format!(" Traffic [+{}↓ to follow] ", scroll)
    } else {
        " Traffic ".to_string()
    };

    let block = Block::default()
        .borders(Borders::ALL)
        .border_type(BorderType::Rounded)
        .title(title);

    let items: Vec<ListItem> = app
        .log
        .range(start..end)
        .map(|entry| ListItem::new(format_entry(entry)))
        .collect();

    let list = List::new(items).block(block);
    frame.render_widget(list, area);
}

fn render_input(frame: &mut Frame, app: &App, area: ratatui::layout::Rect) {
    let confirming = app.confirm_reboot.is_some() || app.confirm_update.is_some() || app.confirm_settime.is_some();
    let (title, color) = match (confirming, &app.flash) {
        (true, _) => (" Confirm ".to_string(), Color::Yellow),
        (false, Some((msg, ok))) => (format!(" {msg} "), if *ok { Color::Green } else { Color::Red }),
        (false, None) => (" Send ".to_string(), Color::White),
    };
    let block = Block::default()
        .borders(Borders::ALL)
        .border_type(BorderType::Rounded)
        .border_style(Style::default().fg(color))
        .title(title);

    let force = |f: bool| if f { " (forced)" } else { "" };
    let text = match (app.confirm_reboot, app.confirm_update) {
        (Some(a), _) => format!("Reboot node {a}? It drops out for about 30 s. y/n"),
        (None, Some((Some(a), f))) => format!("Update node {a} over Wi-Fi{}? y/n", force(f)),
        (None, Some((None, f))) => format!("Update all nodes over Wi-Fi{}? y/n", force(f)),
        (None, None) => match app.confirm_settime {
            Some(Some(a)) => format!("Set the SI master's clock on node {a} from its synced time? y/n"),
            Some(None) => "Set the SI master's clock on all nodes from their synced time? y/n".to_string(),
            None => format!("> {}_", app.input),
        },
    };
    let para = Paragraph::new(text).block(block);
    frame.render_widget(para, area);
}

fn format_entry(entry: &LogEntry) -> Line<'static> {
    match entry {
        LogEntry::Rx { timestamp, src_addr, payload, rssi } => {
            let mut spans = vec![
                Span::styled(
                    format!("[{}] ", timestamp),
                    Style::default().fg(Color::DarkGray).add_modifier(Modifier::DIM),
                ),
                Span::styled(
                    format!("RX from {:5}  ", src_addr),
                    Style::default().fg(Color::Green),
                ),
                Span::styled(
                    format!("{}", payload),
                    Style::default().fg(Color::Green),
                ),
            ];
            if let Some(dbm) = rssi {
                let rssi_color = rssi_color(*dbm);
                spans.push(Span::styled(
                    format!("   RSSI: {}dBm", dbm),
                    Style::default().fg(rssi_color),
                ));
            }
            Line::from(spans)
        }
        LogEntry::Tx { timestamp, dest_addr, payload } => Line::from(vec![
            Span::styled(
                format!("[{}] ", timestamp),
                Style::default().fg(Color::DarkGray).add_modifier(Modifier::DIM),
            ),
            Span::styled(
                format!("TX to   {:5}  {}", dest_addr, payload),
                Style::default().fg(Color::Cyan),
            ),
        ]),
        LogEntry::Heartbeat { timestamp, dest_addr } => Line::from(vec![
            Span::styled(
                format!("[{}] ", timestamp),
                Style::default().fg(Color::DarkGray).add_modifier(Modifier::DIM),
            ),
            Span::styled(
                format!("HB to   {:5}", dest_addr),
                Style::default().fg(Color::DarkGray),
            ),
        ]),
        LogEntry::Error { timestamp, message } => Line::from(vec![
            Span::styled(
                format!("[{}] ", timestamp),
                Style::default().fg(Color::DarkGray).add_modifier(Modifier::DIM),
            ),
            Span::styled(
                format!("ERR  {}", message),
                Style::default().fg(Color::Red),
            ),
        ]),
        LogEntry::SiPunch { timestamp, card_id, punches } => {
            let punch_str = punches.iter()
                .map(|(s, t)| format!("{}@{:02}:{:02}:{:02}", s, t / 3600, (t % 3600) / 60, t % 60))
                .collect::<Vec<_>>()
                .join(" ");
            Line::from(vec![
                Span::styled(
                    format!("[{}] ", timestamp),
                    Style::default().fg(Color::DarkGray).add_modifier(Modifier::DIM),
                ),
                Span::styled(
                    format!("SI  card {:>7}  {}", card_id, punch_str),
                    Style::default().fg(Color::Magenta),
                ),
            ])
        }
        LogEntry::CmdResult { timestamp, target, message, ok } => Line::from(vec![
            Span::styled(
                format!("[{}] ", timestamp),
                Style::default().fg(Color::DarkGray).add_modifier(Modifier::DIM),
            ),
            Span::styled(
                format!("CMD  {:5}  {}", target, message),
                Style::default().fg(if *ok { Color::Green } else { Color::Red }),
            ),
        ]),
        LogEntry::TestPunchResult { timestamp, card_id, station, time_s } => Line::from(vec![
            Span::styled(
                format!("[{}] ", timestamp),
                Style::default().fg(Color::DarkGray).add_modifier(Modifier::DIM),
            ),
            Span::styled(
                format!(
                    "TEST card {:>7}  {}@{:02}:{:02}:{:02}",
                    card_id, station, time_s / 3600, (time_s % 3600) / 60, time_s % 60
                ),
                Style::default().fg(Color::Magenta).add_modifier(Modifier::ITALIC),
            ),
        ]),
        LogEntry::ClearPunchResult { timestamp, message } => Line::from(vec![
            Span::styled(
                format!("[{}] ", timestamp),
                Style::default().fg(Color::DarkGray).add_modifier(Modifier::DIM),
            ),
            Span::styled(
                format!("CLEAR {}", message),
                Style::default().fg(Color::Yellow).add_modifier(Modifier::ITALIC),
            ),
        ]),
        LogEntry::Info { timestamp, message } => Line::from(vec![
            Span::styled(
                format!("[{}] ", timestamp),
                Style::default().fg(Color::DarkGray).add_modifier(Modifier::DIM),
            ),
            Span::styled(message.clone(), Style::default().fg(Color::White)),
        ]),
        LogEntry::PunchAcked { timestamp, card_id, acked_by } => Line::from(vec![
            Span::styled(
                format!("[{}] ", timestamp),
                Style::default().fg(Color::DarkGray).add_modifier(Modifier::DIM),
            ),
            Span::styled(
                format!("ACK  card {:>7}  acked by {:#06x}", card_id, acked_by),
                Style::default().fg(Color::Green),
            ),
        ]),
        LogEntry::CmdApplied { timestamp, commander, message } => Line::from(vec![
            Span::styled(
                format!("[{}] ", timestamp),
                Style::default().fg(Color::DarkGray).add_modifier(Modifier::DIM),
            ),
            Span::styled(
                format!("ACK  cmd from {:#06x}  applied: {}", commander, message),
                Style::default().fg(Color::Green),
            ),
        ]),
        LogEntry::VersionRx { timestamp, origin, version } => Line::from(vec![
            Span::styled(
                format!("[{}] ", timestamp),
                Style::default().fg(Color::DarkGray).add_modifier(Modifier::DIM),
            ),
            Span::styled(
                format!("VER  node {:#06x}  running {}", origin, version),
                Style::default().fg(Color::Green),
            ),
        ]),
    }
}

fn rssi_color(dbm: i16) -> Color {
    if dbm > -90 {
        Color::Green
    } else if dbm >= -110 {
        Color::Yellow
    } else {
        Color::Red
    }
}

pub fn run_app(
    port_info: String,
    addr: u16,
    dest_addr: u16,
    mut radio: Box<dyn Radio>,
    heartbeat_interval: u64,
    si_rx: std::sync::mpsc::Receiver<crate::sportident::CardReadout>,
) -> anyhow::Result<()> {
    enable_raw_mode()?;
    let mut stdout = std::io::stdout();
    // No mouse capture: lora-tui has no mouse controls, and a terminal left
    // in mouse-tracking mode (lora-tui killed, SSH dropped) prints raw codes
    // like `35;71;15M` on every mouse move. Without it, text selection works.
    execute!(stdout, EnterAlternateScreen)?;
    // On a panic, give the terminal back before the message is printed.
    let default_hook = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        let _ = disable_raw_mode();
        let _ = execute!(std::io::stdout(), LeaveAlternateScreen);
        default_hook(info);
    }));
    let backend = CrosstermBackend::new(stdout);
    let mut terminal = Terminal::new(backend)?;

    let mut app = crate::app::App::new(port_info, addr, dest_addr);

    let tick_rate = Duration::from_millis(100);
    let mut last_tick = Instant::now();
    let heartbeat_period = (heartbeat_interval > 0).then(|| Duration::from_secs(heartbeat_interval));
    let mut last_heartbeat = Instant::now();

    // Run the event loop in a closure so a mid-loop I/O error still reaches the
    // terminal-restore step below, instead of leaving the shell in raw/alt-screen mode.
    let result: anyhow::Result<()> = (|| {
    loop {
        app.snapshot = radio.snapshot();
        terminal.draw(|f| render(f, &app))?;

        let timeout = tick_rate.saturating_sub(last_tick.elapsed());
        if event::poll(timeout)? {
            if let Event::Key(key) = event::read()? {
                if key.kind == KeyEventKind::Press && app.confirm_settime.is_some() {
                    let target = app.confirm_settime.take().unwrap();
                    if matches!(key.code, KeyCode::Char('y') | KeyCode::Char('Y')) {
                        run_tui_command(&mut app, radio.as_ref(), &tui_view::TuiCommand::SetTime(target));
                    } else {
                        app.flash = Some(("SI clock not changed".to_string(), true));
                    }
                } else if key.kind == KeyEventKind::Press && app.confirm_update.is_some() {
                    // Waiting for y/n on an update: anything but y cancels.
                    let (target, force) = app.confirm_update.take().unwrap();
                    if matches!(key.code, KeyCode::Char('y') | KeyCode::Char('Y')) {
                        run_tui_command(&mut app, radio.as_ref(), &tui_view::TuiCommand::Update { target, force });
                    } else {
                        app.flash = Some(("update cancelled".to_string(), true));
                    }
                } else if key.kind == KeyEventKind::Press && app.confirm_reboot.is_some() {
                    // Waiting for y/n on a reboot: anything but y cancels.
                    let addr = app.confirm_reboot.take().unwrap();
                    if matches!(key.code, KeyCode::Char('y') | KeyCode::Char('Y')) {
                        run_tui_command(&mut app, radio.as_ref(), &tui_view::TuiCommand::Reboot(addr));
                    } else {
                        app.flash = Some((format!("reboot of node {addr} cancelled"), true));
                    }
                } else if key.kind == KeyEventKind::Press && app.input.is_empty() && app.snapshot.is_some() && matches!(
                    key.code,
                    KeyCode::Tab | KeyCode::Char('1') | KeyCode::Char('2') | KeyCode::Char('c') | KeyCode::Char('s')
                        | KeyCode::Char('p') | KeyCode::Char('t') | KeyCode::Char('r') | KeyCode::Char('u') | KeyCode::Char('k')
                ) || (key.kind == KeyEventKind::Press && app.input.is_empty() && app.snapshot.is_some() && app.view == View::Nodes
                    && matches!(key.code, KeyCode::Up | KeyCode::Down))
                {
                    // Attached, nothing typed: keys act on views and the selected node.
                    let node = selected_node(&app);
                    match (key.code, app.view) {
                        (KeyCode::Tab, View::Nodes) | (KeyCode::Char('2'), _) => app.view = View::Traffic,
                        (KeyCode::Tab, View::Traffic) | (KeyCode::Char('1'), _) => app.view = View::Nodes,
                        (KeyCode::Up, View::Nodes) => move_selection(&mut app, -1),
                        (KeyCode::Down, View::Nodes) => move_selection(&mut app, 1),
                        (code, View::Nodes) => {
                            if let Some(a) = node {
                                match code {
                                    KeyCode::Char('c') => run_tui_command(&mut app, radio.as_ref(), &tui_view::TuiCommand::AskConfig(a)),
                                    KeyCode::Char('s') => run_tui_command(&mut app, radio.as_ref(), &tui_view::TuiCommand::AskStatus(a)),
                                    KeyCode::Char('p') => run_tui_command(&mut app, radio.as_ref(), &tui_view::TuiCommand::Ping { target: a, via: vec![] }),
                                    KeyCode::Char('t') => run_tui_command(
                                        &mut app, radio.as_ref(), &tui_view::TuiCommand::NodeTestPunch { addr: a, station: None },
                                    ),
                                    KeyCode::Char('r') => app.confirm_reboot = Some(a),
                                    KeyCode::Char('u') => app.confirm_update = Some((Some(a), false)),
                                    KeyCode::Char('k') => app.confirm_settime = Some(Some(a)),
                                    _ => {}
                                }
                            }
                        }
                        // Letters in the Traffic view start typing instead.
                        (KeyCode::Char(c), View::Traffic) => app.input.push(c),
                        _ => {}
                    }
                } else if key.kind == KeyEventKind::Press {
                    match key.code {
                        KeyCode::Esc => {
                            if app.input.is_empty() {
                                app.should_quit = true;
                            } else {
                                app.input.clear();
                            }
                        }
                        KeyCode::Char('q') if app.input.is_empty() => {
                            app.should_quit = true;
                        }
                        KeyCode::Enter => {
                            if !app.input.is_empty() {
                                let msg = std::mem::take(&mut app.input);
                                let ts = timestamp();
                                app.flash = None;
                                if let Some(parsed) = tui_view::parse_command(&msg) {
                                    match parsed {
                                        Ok(tui_view::TuiCommand::Reboot(a)) => app.confirm_reboot = Some(a),
                                        Ok(tui_view::TuiCommand::SetTime(target)) => app.confirm_settime = Some(target),
                                        Ok(tui_view::TuiCommand::Update { target, force }) => {
                                            app.confirm_update = Some((target, force))
                                        }
                                        Ok(cmd) => run_tui_command(&mut app, radio.as_ref(), &cmd),
                                        Err(e) => {
                                            app.flash = Some((e.clone(), false));
                                            app.push_log(LogEntry::Error { timestamp: ts, message: e });
                                        }
                                    }
                                } else if let Some(val) = msg.strip_prefix("/dest ") {
                                    match val.trim().parse::<u16>() {
                                        Ok(n) => {
                                            let _ = radio.set_dest(n);
                                            app.dest = n;
                                        }
                                        Err(_) => app.push_log(LogEntry::Error {
                                            timestamp: ts,
                                            message: format!("invalid address: {}", val.trim()),
                                        }),
                                    }
                                } else if let Some(val) = msg.strip_prefix("/addr ") {
                                    match val.trim().parse::<u16>() {
                                        Ok(n) => app.addr = n,
                                        Err(_) => app.push_log(LogEntry::Error {
                                            timestamp: ts,
                                            message: format!("invalid address: {}", val.trim()),
                                        }),
                                    }
                                } else if let Some(val) = msg.strip_prefix("/cmd ") {
                                    let mut parts = val.trim().splitn(2, ' ');
                                    let parsed = parts.next().zip(parts.next())
                                        .and_then(|(t, s)| Some((t.parse::<u16>().ok()?, s.parse::<u32>().ok()?)));
                                    match parsed {
                                        Some((target, secs)) => match radio.send_command(app.addr, target, secs) {
                                            Ok(()) => app.push_log(LogEntry::Tx {
                                                timestamp: ts,
                                                dest_addr: target,
                                                payload: format!("CMD hb_interval={}", secs),
                                            }),
                                            Err(e) => app.push_log(LogEntry::Error { timestamp: ts, message: e.to_string() }),
                                        },
                                        None => app.push_log(LogEntry::Error {
                                            timestamp: ts,
                                            message: "usage: /cmd <target-addr> <heartbeat-secs>".to_string(),
                                        }),
                                    }
                                } else if let Some(val) = msg.strip_prefix("/settingsmode ") {
                                    let mut parts = val.trim().splitn(2, ' ');
                                    let parsed = parts.next().zip(parts.next()).and_then(|(t, onoff)| {
                                        let enable = match onoff {
                                            "on" => Some(true),
                                            "off" => Some(false),
                                            _ => None,
                                        }?;
                                        Some((t.parse::<u16>().ok()?, enable))
                                    });
                                    match parsed {
                                        Some((target, enable)) => {
                                            let setting = crate::protocol::Setting::SettingsMode(enable);
                                            match radio.send_setting(app.addr, target, setting) {
                                                Ok(()) => app.push_log(LogEntry::Tx {
                                                    timestamp: ts, dest_addr: target, payload: setting.encode(),
                                                }),
                                                Err(e) => app.push_log(LogEntry::Error { timestamp: ts, message: e.to_string() }),
                                            }
                                        }
                                        None => app.push_log(LogEntry::Error {
                                            timestamp: ts,
                                            message: "usage: /settingsmode <target-addr> on|off".to_string(),
                                        }),
                                    }
                                } else if let Some(val) = msg.strip_prefix("/setcfg ") {
                                    let mut parts = val.trim().splitn(2, ' ');
                                    let parsed = parts.next().zip(parts.next())
                                        .and_then(|(t, kv)| Some((t.parse::<u16>().ok()?, crate::protocol::Setting::parse(kv)?)));
                                    match parsed {
                                        Some((target, setting)) => match radio.send_setting(app.addr, target, setting) {
                                            Ok(()) => app.push_log(LogEntry::Tx {
                                                timestamp: ts, dest_addr: target, payload: setting.encode(),
                                            }),
                                            Err(e) => app.push_log(LogEntry::Error { timestamp: ts, message: e.to_string() }),
                                        },
                                        None => app.push_log(LogEntry::Error {
                                            timestamp: ts,
                                            message: "usage: /setcfg <target-addr> <key>=<val> (addr, dest, freq_hz, sync_word, sf, bw_hz, cr, tx_power_dbm)".to_string(),
                                        }),
                                    }
                                } else if let Some(val) = msg.strip_prefix("/queryversion ") {
                                    match val.trim().parse::<u16>() {
                                        Ok(target) => match radio.query_version(target) {
                                            Ok(()) => app.push_log(LogEntry::Tx {
                                                timestamp: ts,
                                                dest_addr: target,
                                                payload: "VQUERY".to_string(),
                                            }),
                                            Err(e) => app.push_log(LogEntry::Error { timestamp: ts, message: e.to_string() }),
                                        },
                                        Err(_) => app.push_log(LogEntry::Error {
                                            timestamp: ts,
                                            message: "usage: /queryversion <target-addr>".to_string(),
                                        }),
                                    }
                                } else if let Some(val) = msg.strip_prefix("/competitionid ") {
                                    let id = val.trim();
                                    if id.is_empty() {
                                        app.push_log(LogEntry::Error {
                                            timestamp: ts,
                                            message: "usage: /competitionid <id>".to_string(),
                                        });
                                    } else {
                                        match radio.set_competition_id(id) {
                                            Ok(()) => app.push_log(LogEntry::Info {
                                                timestamp: ts,
                                                message: format!("competition id set to {id:?}"),
                                            }),
                                            Err(e) => app.push_log(LogEntry::Error { timestamp: ts, message: e.to_string() }),
                                        }
                                    }
                                } else if let Some(val) = msg.strip_prefix("/testpunch ") {
                                    let mut parts = val.trim().splitn(3, ' ');
                                    let parsed = (parts.next(), parts.next(), parts.next());
                                    match parsed {
                                        (Some(c), Some(s), Some(t)) => {
                                            match (c.parse::<u32>(), s.parse::<u8>(), t.parse::<u32>()) {
                                                (Ok(card_id), Ok(station), Ok(time_s)) => {
                                                    match radio.send_test_punch(card_id, station, time_s) {
                                                        Ok(()) => {} // confirmed later via TESTPUNCHOK, not here
                                                        Err(e) => app.push_log(LogEntry::Error { timestamp: ts, message: e.to_string() }),
                                                    }
                                                }
                                                _ => app.push_log(LogEntry::Error {
                                                    timestamp: ts,
                                                    message: "usage: /testpunch <card_id> <station> <time_s>".to_string(),
                                                }),
                                            }
                                        }
                                        _ => app.push_log(LogEntry::Error {
                                            timestamp: ts,
                                            message: "usage: /testpunch <card_id> <station> <time_s>".to_string(),
                                        }),
                                    }
                                } else if let Some(val) = msg.strip_prefix("/clearpunch ") {
                                    match val.trim().parse::<i64>() {
                                        Ok(id) => match radio.clear_punch(id) {
                                            Ok(()) => {} // confirmed later via CLEARPUNCHOK, not here
                                            Err(e) => app.push_log(LogEntry::Error { timestamp: ts, message: e.to_string() }),
                                        },
                                        Err(_) => app.push_log(LogEntry::Error {
                                            timestamp: ts,
                                            message: "usage: /clearpunch <id>".to_string(),
                                        }),
                                    }
                                } else if msg.trim() == "/clearpunches" {
                                    match radio.clear_all_punches() {
                                        Ok(()) => {} // confirmed later via CLEARPUNCHESOK, not here
                                        Err(e) => app.push_log(LogEntry::Error { timestamp: ts, message: e.to_string() }),
                                    }
                                } else if msg.trim() == "/help" {
                                    for line in HELP_TEXT {
                                        app.push_log(LogEntry::Info { timestamp: ts.clone(), message: line.to_string() });
                                    }
                                } else {
                                    match radio.send(app.dest, msg.as_bytes()) {
                                        Ok(()) => app.push_log(LogEntry::Tx { timestamp: ts, dest_addr: app.dest, payload: msg }),
                                        Err(e) => app.push_log(LogEntry::Error { timestamp: ts, message: e.to_string() }),
                                    }
                                }
                            }
                        }
                        KeyCode::Up => {
                            app.scroll_up();
                        }
                        KeyCode::Down => {
                            app.scroll_down();
                        }
                        KeyCode::Backspace => {
                            app.input.pop();
                        }
                        KeyCode::Char(c) => {
                            app.input.push(c);
                        }
                        _ => {}
                    }
                }
            }
        }

        if let Some(period) = heartbeat_period {
            if last_heartbeat.elapsed() >= period {
                last_heartbeat = Instant::now();
                let ts = timestamp();
                let dest = app.dest;
                match radio.send(dest, &crate::backend::encode_heartbeat(None, None)) {
                    Ok(()) => app.push_log(LogEntry::Heartbeat { timestamp: ts, dest_addr: dest }),
                    Err(e) => app.push_log(LogEntry::Error { timestamp: ts, message: e.to_string() }),
                }
            }
        }

        while let Ok(readout) = si_rx.try_recv() {
            let ts = timestamp();
            let payload = readout.to_payload(app.addr, app.dest);
            if let Err(e) = radio.send(app.dest, &payload) {
                app.push_log(LogEntry::Error {
                    timestamp: ts.clone(),
                    message: format!("SI TX failed: {}", e),
                });
            }
            app.push_log(crate::app::LogEntry::SiPunch {
                timestamp: ts,
                card_id: readout.card_id,
                punches: readout.punches.iter().map(|p| (p.station, p.time_s)).collect(),
            });
        }

        if last_tick.elapsed() >= tick_rate {
            match radio.receive() {
                Ok(Some(pkt)) => {
                    // describe_payload decodes the binary hot-path frames
                    // (PUNCH/PACK/HB) into readable text for display — see
                    // its doc comment in backend.rs. Anything else (the
                    // plain-text control frames) it just returns as-is.
                    let payload = crate::backend::describe_payload(&pkt.payload);
                    app.push_log(LogEntry::Rx {
                        timestamp: timestamp(),
                        src_addr: pkt.src_addr,
                        payload,
                        rssi: pkt.rssi,
                    });
                }
                Ok(None) => {}
                Err(e) => app.push_log(LogEntry::Error {
                    timestamp: timestamp(),
                    message: e.to_string(),
                }),
            }

            for evt in radio.poll_status() {
                match evt {
                    crate::backend::StatusEvent::Heartbeat { dest } => {
                        app.push_log(LogEntry::Heartbeat { timestamp: timestamp(), dest_addr: dest });
                    }
                    crate::backend::StatusEvent::Tx { dest, payload } => {
                        app.push_log(LogEntry::Tx { timestamp: timestamp(), dest_addr: dest, payload });
                    }
                    crate::backend::StatusEvent::Err(message) => {
                        app.push_log(LogEntry::Error { timestamp: timestamp(), message });
                    }
                    crate::backend::StatusEvent::CmdOk { target, setting } => {
                        app.push_log(LogEntry::CmdResult {
                            timestamp: timestamp(),
                            target,
                            message: format!("acked: {}", setting.encode()),
                            ok: true,
                        });
                    }
                    crate::backend::StatusEvent::CmdErr { target, setting } => {
                        app.push_log(LogEntry::CmdResult {
                            timestamp: timestamp(),
                            target,
                            message: format!("no ack: {}", setting.encode()),
                            ok: false,
                        });
                    }
                    crate::backend::StatusEvent::HeartbeatRx { node, battery, si_present } => {
                        app.record_heartbeat(node, battery, si_present);
                    }
                    crate::backend::StatusEvent::TestPunchOk { card_id, station, time_s } => {
                        app.push_log(LogEntry::TestPunchResult {
                            timestamp: timestamp(), card_id, station, time_s,
                        });
                    }
                    crate::backend::StatusEvent::ClearPunchOk { id } => {
                        app.push_log(LogEntry::ClearPunchResult {
                            timestamp: timestamp(), message: format!("cleared punch {id}"),
                        });
                    }
                    crate::backend::StatusEvent::ClearPunchesOk { count } => {
                        app.push_log(LogEntry::ClearPunchResult {
                            timestamp: timestamp(), message: format!("cleared {count} punch(es)"),
                        });
                    }
                    crate::backend::StatusEvent::PunchAckOk { card_id, acked_by } => {
                        app.push_log(LogEntry::PunchAcked { timestamp: timestamp(), card_id, acked_by });
                    }
                    crate::backend::StatusEvent::CmdApplied { commander, setting } => {
                        app.push_log(LogEntry::CmdApplied {
                            timestamp: timestamp(), commander, message: setting.encode(),
                        });
                    }
                    crate::backend::StatusEvent::PunchRx { origin, .. } => {
                        // No separate log entry — the punch itself already
                        // shows up via the generic Rx entry above; this just
                        // updates the node panel's running count.
                        app.record_punch(origin);
                    }
                    crate::backend::StatusEvent::VersionRx { origin, version } => {
                        app.record_version(origin, version.clone());
                        app.push_log(LogEntry::VersionRx { timestamp: timestamp(), origin, version });
                    }
                }
            }
            last_tick = Instant::now();
        }

        if app.should_quit {
            break;
        }
    }
    Ok(())
    })();

    disable_raw_mode()?;
    execute!(
        terminal.backend_mut(),
        LeaveAlternateScreen,
    )?;
    terminal.show_cursor()?;

    result
}

/// This machine's local wall-clock time — chrono::Local reads the system's
/// actual configured timezone, unlike a hand-rolled `SystemTime`/`UNIX_EPOCH`
/// calculation (which is always UTC, since std has no timezone support of
/// its own). Matters for lora-tui specifically since it's usually run
/// interactively by a person watching the clock on the wall, not just
/// logged/compared programmatically.
fn timestamp() -> String {
    chrono::Local::now().format("%H:%M:%S").to_string()
}
