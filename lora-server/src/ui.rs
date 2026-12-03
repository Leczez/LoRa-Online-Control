// lora-server/src/ui.rs

use std::time::{Duration, Instant};
use crossterm::{
    event::{self, DisableMouseCapture, EnableMouseCapture, Event, KeyCode, KeyEventKind},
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
use crate::app::{App, LogEntry};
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
    "  /help                                show this text",
    "  anything else is sent as a raw payload to the current /dest",
];

pub fn render(frame: &mut Frame, app: &App) {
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
    let block = Block::default()
        .borders(Borders::ALL)
        .border_type(BorderType::Rounded)
        .border_style(Style::default().fg(Color::White))
        .title(" Send ");

    let text = format!("> {}_", app.input);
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
    execute!(stdout, EnterAlternateScreen, EnableMouseCapture)?;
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
                if key.kind == KeyEventKind::Press {
                    match key.code {
                        KeyCode::Esc | KeyCode::Char('q') => {
                            app.should_quit = true;
                        }
                        KeyCode::Enter => {
                            if !app.input.is_empty() {
                                let msg = std::mem::take(&mut app.input);
                                let ts = timestamp();
                                if let Some(val) = msg.strip_prefix("/dest ") {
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
        DisableMouseCapture,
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
