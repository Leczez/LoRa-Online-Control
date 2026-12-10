// lora-server/src/web.rs
//
// This IS lora-tui's transport, not just a browser dashboard: GET
// /status.json (radio/roc-server reachability, node health table, recent
// packet log with monotonic seq numbers for polling clients) plus GET / for
// a browser view of the same data. POST /send, /setdest, /cmd, /testpunch
// all forward to the daemon's own command channel (cmd_tx, read by
// run_daemon_loop in backend.rs) — lora-tui's HttpRadio (backend.rs) and a
// human using the HTML form are just two more callers of the same commands.

use std::collections::HashMap;
use std::sync::atomic::Ordering;
use std::sync::mpsc::Sender;
use std::time::SystemTime;

use serde::Serialize;
use tiny_http::{Header, Method, Response, Server};

use crate::backend::SharedCompetitionId;
use crate::daemon_state::SharedState;
use crate::meos::store::Store;

/// Whether the radio module answered (false while the daemon still waits
/// for it at start-up).
pub type RadioReady = Arc<std::sync::atomic::AtomicBool>;
use crate::settings::SharedSettings;
use std::sync::Arc;

#[derive(Serialize)]
struct NodeView {
    addr: u16,
    last_heartbeat_secs_ago: Option<u64>,
    battery_pct: Option<u8>,
    battery_mv: Option<u16>,
    /// See daemon_state::NodeStatus::si_present — null means never reported
    /// (not every node has an SI reader), distinct from `false`.
    si_present: Option<bool>,
    last_punch_secs_ago: Option<u64>,
    last_rssi: Option<i16>,
    /// Heartbeat or punch, whichever is newer.
    last_heard_secs_ago: Option<u64>,
    punch_count: u64,
    /// The node's chip temperature (°C) from its last heartbeat.
    chip_temp_c: Option<i8>,
    /// Its battery temperature (°C), when the power module reports one.
    battery_temp_c: Option<i8>,
    /// The node's last answer to "ask config".
    config: Option<ConfigView>,
    /// The node's last answer to "ask status".
    status: Option<NodeStatusView>,
    /// The latest ping per path ending at this node.
    pings: Vec<PingView>,
    /// The last reboot requested and how far it got.
    reboot: Option<RebootView>,
    /// The last firmware update requested and how far it got.
    update: Option<UpdateView>,
    /// How far the node's SI master clock is off (s), when the node knows.
    si_clock_offset_s: Option<i16>,
    /// The last "set SI clock" command and its result.
    si_clock_set: Option<SiClockView>,
    /// See daemon_state::NodeStatus::version — null until this node has
    /// reported at least once (boot announcement or a /queryversion reply).
    version: Option<String>,
}

#[derive(Serialize)]
struct ConfigView {
    secs_ago: u64,
    /// addr, dest, freq_hz, sf, bw_hz, cr, sync_word, tx_power_dbm, hb_interval
    fields: std::collections::BTreeMap<String, String>,
}

#[derive(Serialize)]
struct NodeStatusView {
    secs_ago: u64,
    /// Punches the node still holds.
    queue: u32,
    uptime_s: u64,
}

#[derive(Serialize)]
struct PingView {
    /// This station first, the node last.
    path: Vec<u16>,
    /// "pending" | "answered" | "no_answer"
    state: &'static str,
    /// dBm per hop received, out then back (null = no reading).
    rssis: Vec<Option<i16>>,
    rtt_ms: Option<u64>,
    secs_ago: u64,
}

#[derive(Serialize)]
struct UpdateView {
    /// See daemon_state::UpdateState::as_str.
    state: &'static str,
    /// Failure reason, or the server's version when up to date.
    detail: Option<String>,
    /// The version the node said it was downloading.
    target_version: Option<String>,
    secs_ago: u64,
}

#[derive(Serialize)]
struct SiClockView {
    /// See daemon_state::SiClockState::as_str.
    state: &'static str,
    offset_s: Option<i32>,
    secs_ago: u64,
}

#[derive(Serialize)]
struct BaseTimeView {
    /// This base station's clock (what its beacon sends to the nodes).
    unix_s: i64,
    utc_offset_s: i32,
}

#[derive(Serialize)]
struct FirmwareView {
    version: String,
}

#[derive(Serialize)]
struct RebootView {
    /// "requested" | "acked" | "rebooted" | "no_answer"
    state: &'static str,
    secs_ago: u64,
}

fn ping_view(p: &crate::daemon_state::PingResult) -> PingView {
    use crate::daemon_state::PingOutcome;
    let (state, rssis, rtt_ms) = match &p.outcome {
        PingOutcome::Pending => ("pending", Vec::new(), None),
        PingOutcome::Answered { rssis, rtt_ms } => ("answered", rssis.clone(), Some(*rtt_ms)),
        PingOutcome::NoAnswer => ("no_answer", Vec::new(), None),
    };
    PingView { path: p.path.clone(), state, rssis, rtt_ms, secs_ago: secs_ago(p.sent) }
}

#[derive(Serialize)]
struct LogLineView {
    /// See daemon_state::LogEntry::seq — lora-tui's HttpRadio polls this
    /// endpoint and uses seq to tell which lines are new since its last
    /// poll, since `line` text alone repeats and secs_ago changes every call.
    seq: u64,
    secs_ago: u64,
    line: String,
}

#[derive(Serialize)]
struct StatusView {
    /// This daemon's own configured LoRa address — lets a polling client
    /// (lora-tui's HttpRadio) discover it authoritatively instead of
    /// relying on its own possibly-stale/mismatched CLI default (see
    /// backend.rs::attach's doc comment).
    own_addr: u16,
    /// `<semver>+<git-sha>[.dirty]` — see version.rs. Lets an operator (or a
    /// deploy script) confirm a redeploy actually took by comparing this
    /// against the commit they just pushed, without SSHing in.
    version: &'static str,
    /// The competition ID currently being sent with every pushed punch (see
    /// pusher.rs) — runtime-changeable via POST /setcompetitionid, so this
    /// is the live value, not necessarily what --competition-id was set to
    /// at boot.
    competition_id: String,
    radio_ready: bool,
    nodes: Vec<NodeView>,
    log: Vec<LogLineView>,
    /// Seconds since this daemon started (the dashboard's grace period for
    /// expected nodes not heard yet).
    started_secs_ago: u64,
    /// The heartbeat interval nodes are expected to keep (this daemon's own
    /// configured value).
    heartbeat_interval_secs: u64,
    /// Nodes the dashboard expects to hear from (empty = not configured).
    expected_nodes: Vec<u16>,
    /// Card number test punches use; null = test punches refused.
    test_card_id: Option<u32>,
    /// This base station's transmit power in dBm.
    base_tx_power_dbm: u8,
    /// This base station's own clock, as sent to the nodes.
    base_time: BaseTimeView,
    /// The latest test punch commanded per node and how far it got.
    node_test_punches: Vec<NodeTestPunchView>,
    /// This base station's CPU temperature in °C (one decimal), if readable.
    base_temp_c: Option<f64>,
    /// The esp32-node build published for OTA updates, per board (null =
    /// none published for that board).
    firmware: std::collections::BTreeMap<&'static str, Option<FirmwareView>>,
    /// What MeOS reads (null without a database).
    meos: Option<crate::meos_web::MeosStatusView>,
    /// The LoRa gateways that have synced since the server started.
    gateways: Vec<crate::gateways::GatewayStatus>,
    /// A relay is configured (the page shows its Clear button).
    relay: bool,
    /// What is wrong with the relay link now, if anything.
    relay_error: Option<String>,
    /// The Monitor's warnings and alarms, alarms first.
    problems: Vec<monitor_rules::rules::Problem>,
}

#[derive(Serialize)]
struct NodeTestPunchView {
    addr: u16,
    card_id: u32,
    station: u8,
    time_s: u32,
    /// "commanded" | "acked" | "received" | "failed"
    state: &'static str,
    secs_ago: u64,
}

/// Daemon command text for POST /nodetestpunch: "NODETESTPUNCH <addr>
/// <station> <card>". Station defaults to the node's address (a node
/// doesn't know which control it stands at), so it must fit a u8.
fn node_test_punch_command(form: &HashMap<&str, &str>, test_card: Option<u32>) -> Result<String, String> {
    let card = test_card.ok_or_else(|| "set a test card number first".to_string())?;
    let addr: u16 = form.get("addr").and_then(|s| s.trim().parse().ok()).ok_or_else(|| "missing/invalid addr".to_string())?;
    let station: u8 = match form.get("station").map(|s| s.trim()).filter(|s| !s.is_empty()) {
        Some(s) => s.parse().map_err(|_| format!("station must be 0-255: {s}"))?,
        None => u8::try_from(addr).map_err(|_| format!("node {addr} needs an explicit station (0-255)"))?,
    };
    Ok(format!("NODETESTPUNCH {addr} {station} {card}"))
}


/// Everything the web server needs from the daemon.
pub struct WebContext {
    pub own_addr: u16,
    pub state: SharedState,
    pub radio_ready: RadioReady,
    pub cmd_tx: Sender<String>,
    pub competition_id: SharedCompetitionId,
    /// None when the daemon runs without a punch buffer (tests).
    pub store: Option<Arc<Store>>,
    /// MeOS polls and the MeOS log (meos::activity).
    pub activity: crate::meos::activity::SharedActivity,
    /// The LoRa gateways (None in tests that don't need them).
    pub gateways: Option<Arc<crate::gateways::GatewayHub>>,
    /// The relay on the VPS ("" = none).
    pub relay_url: String,
    /// What is wrong with the relay link now (None = fine), for the page.
    pub relay_status: crate::relay_client::RelayStatus,
    /// Limits for the Monitor's problems.
    pub thresholds: monitor_rules::rules::Thresholds,
    pub heartbeat_interval_secs: u64,
    pub settings: SharedSettings,
    /// Where this machine's CPU temperature is read (millidegrees °C), e.g.
    /// /sys/class/thermal/thermal_zone0/temp on a Pi. None = don't report.
    pub thermal_path: Option<std::path::PathBuf>,
    /// Where the published esp32-node firmware lives (see firmware.rs).
    /// None = no firmware is served.
    pub firmware_dir: Option<std::path::PathBuf>,
}

/// A sysfs thermal reading ("45123" = 45.1 °C).
fn read_temp_c(path: &std::path::Path) -> Option<f64> {
    let milli: f64 = std::fs::read_to_string(path).ok()?.trim().parse().ok()?;
    Some((milli / 100.0).round() / 10.0)
}



fn secs_ago(t: SystemTime) -> u64 {
    SystemTime::now().duration_since(t).unwrap_or_default().as_secs()
}

/// Checks roc-server live, on each page load, rather than caching a
/// background checker thread's state here too — avoids two different
/// notions of "reachable" needing to agree, at the cost of a sub-second
/// HTTP round trip per dashboard load.
fn build_status(ctx: &WebContext) -> StatusView {
    let mut v = build_status_without_problems(ctx);
    let lora = serde_json::to_value(&v).ok().and_then(|j| serde_json::from_value::<monitor_rules::status::LoraStatus>(j).ok());
    let roc = v.meos.as_ref().and_then(|m| serde_json::to_value(m).ok())
        .and_then(|j| serde_json::from_value::<monitor_rules::status::RocStatus>(j).ok());
    if let Some(lora) = lora {
        v.problems = monitor_rules::rules::problems(Ok(&lora), roc.as_ref().map(Ok), &ctx.thresholds);
    }
    v
}

/// Where punches came from, per node, for the MeOS page.
fn punch_sources(state: &SharedState) -> Vec<crate::meos_web::SourceView> {
    let guard = state.lock().unwrap();
    let mut out: Vec<_> = guard
        .nodes
        .iter()
        .filter(|(_, n)| n.punch_count > 0)
        .map(|(addr, n)| crate::meos_web::SourceView {
            source: addr.to_string(),
            last_seen_secs_ago: n.last_punch.map(secs_ago),
            punch_count: n.punch_count,
        })
        .collect();
    out.sort_by(|a, b| a.source.cmp(&b.source));
    out
}

fn build_status_without_problems(ctx: &WebContext) -> StatusView {
    let WebContext { own_addr, state, radio_ready, competition_id, .. } = ctx;
    let own_addr = *own_addr;
    let guard = state.lock().unwrap();
    let started_secs_ago = secs_ago(guard.started);
    let mut node_test_punches: Vec<NodeTestPunchView> = guard
        .node_test_punches
        .iter()
        .map(|(&addr, t)| NodeTestPunchView {
            addr,
            card_id: t.card_id,
            station: t.station,
            time_s: t.time_s,
            state: t.state.as_str(),
            secs_ago: secs_ago(t.at),
        })
        .collect();
    node_test_punches.sort_by_key(|t| t.addr);
    let mut nodes: Vec<NodeView> = guard
        .nodes
        .iter()
        .map(|(&addr, s)| NodeView {
            addr,
            last_heartbeat_secs_ago: s.last_heartbeat.map(secs_ago),
            battery_pct: s.battery_pct,
            battery_mv: s.battery_mv,
            si_present: s.si_present,
            last_punch_secs_ago: s.last_punch.map(secs_ago),
            last_rssi: s.last_rssi,
            last_heard_secs_ago: s.last_heard().map(secs_ago),
            chip_temp_c: s.chip_temp_c,
            battery_temp_c: s.battery_temp_c,
            config: s.config.as_ref().map(|(at, f)| ConfigView { secs_ago: secs_ago(*at), fields: f.iter().cloned().collect() }),
            status: s.status.map(|(at, queue, uptime_s)| NodeStatusView { secs_ago: secs_ago(at), queue, uptime_s }),
            pings: s.pings.iter().map(ping_view).collect(),
            reboot: s.reboot.map(|(at, r)| RebootView { state: r.as_str(), secs_ago: secs_ago(at) }),
            si_clock_offset_s: s.si_clock_offset_s,
            si_clock_set: s.si_clock_set.as_ref().map(|c| SiClockView {
                state: c.state.as_str(),
                offset_s: c.offset_s,
                secs_ago: secs_ago(c.at),
            }),
            update: s.update.as_ref().map(|u| UpdateView {
                state: u.state.as_str(),
                detail: u.detail.clone(),
                target_version: u.target_version.clone(),
                secs_ago: secs_ago(u.at),
            }),
            version: s.version.clone(),
            punch_count: s.punch_count,
        })
        .collect();
    nodes.sort_by_key(|n| n.addr);

    let log: Vec<LogLineView> = guard
        .log
        .iter()
        .rev()
        .map(|e| LogLineView { seq: e.seq, secs_ago: secs_ago(e.at), line: e.line.clone() })
        .collect();
    drop(guard);


    // One lock, taken before the struct literal: a guard created inside it
    // would live to the end of the statement and deadlock a second lock.
    let settings = ctx.settings.lock().unwrap().clone();
    let meos = ctx.store.as_ref().map(|store| {
        let cid = competition_id.lock().unwrap().clone();
        crate::meos_web::build_meos_status(&ctx.activity, store, &cid, punch_sources(state))
    });
    StatusView {
        own_addr,
        version: crate::version::VERSION,
        competition_id: competition_id.lock().unwrap().clone(),
        // "Radio" = a gateway synced in the last 30 s.
        radio_ready: match &ctx.gateways {
            Some(hub) => hub.any_connected(),
            None => radio_ready.load(Ordering::SeqCst),
        },
        nodes,
        log,
        started_secs_ago,
        heartbeat_interval_secs: ctx.heartbeat_interval_secs,
        expected_nodes: settings.expected_nodes,
        test_card_id: settings.test_card_id,
        base_tx_power_dbm: settings.base_tx_power_dbm,
        base_time: {
            let now = chrono::Local::now();
            BaseTimeView { unix_s: now.timestamp(), utc_offset_s: now.offset().local_minus_utc() }
        },
        node_test_punches,
        base_temp_c: ctx.thermal_path.as_deref().and_then(read_temp_c),
        firmware: crate::firmware::BOARDS
            .iter()
            .map(|(board, _)| {
                let meta = ctx.firmware_dir.as_deref().and_then(|dir| crate::firmware::load(dir, board));
                (*board, meta.map(|m| FirmwareView { version: m.version }))
            })
            .collect(),
        meos,
        gateways: ctx.gateways.as_ref().map(|h| h.status()).unwrap_or_default(),
        relay: !ctx.relay_url.is_empty(),
        relay_error: ctx.relay_status.lock().unwrap().clone(),
        problems: Vec::new(),
    }
}

/// GET /api/status: what the competition monitor page reads — the same
/// shape the separate dashboard service served.
#[derive(Serialize)]
struct ApiStatus {
    version: &'static str,
    lora: serde_json::Value,
    roc: Option<serde_json::Value>,
    problems: Vec<monitor_rules::rules::Problem>,
    /// Unix seconds when this was built.
    fetched_at: u64,
}

fn api_status(ctx: &WebContext) -> ApiStatus {
    let mut v = build_status(ctx);
    let problems = std::mem::take(&mut v.problems);
    let roc = v.meos.as_ref().and_then(|m| serde_json::to_value(m).ok());
    ApiStatus {
        version: crate::version::VERSION,
        lora: serde_json::to_value(&v).unwrap_or_default(),
        roc,
        problems,
        fetched_at: SystemTime::now().duration_since(SystemTime::UNIX_EPOCH).unwrap_or_default().as_secs(),
    }
}

fn json_response(body: String) -> Response<std::io::Cursor<Vec<u8>>> {
    Response::from_string(body)
        .with_header(Header::from_bytes(&b"Content-Type"[..], &b"application/json"[..]).unwrap())
        .with_header(Header::from_bytes(&b"Cache-Control"[..], &b"no-store"[..]).unwrap())
}

fn html_response(body: &'static str) -> Response<std::io::Cursor<Vec<u8>>> {
    Response::from_string(body).with_header(Header::from_bytes(&b"Content-Type"[..], &b"text/html; charset=utf-8"[..]).unwrap())
}

/// Saves and applies a new competition ID (both pages and the monitor).
fn set_competition_id(ctx: &WebContext, id: &str) -> Result<(), String> {
    if let Some(store) = &ctx.store {
        store.set_setting(crate::settings::KEY_COMPETITION_ID, id).map_err(|e| format!("failed to save: {e}"))?;
    }
    *ctx.competition_id.lock().unwrap() = id.to_string();
    ctx.activity.lock().unwrap().push_log(format!("competition ID changed to {id:?}"));
    log::info!("competition id changed to {:?}", id);
    Ok(())
}

/// Saves one operator setting, then applies it via `apply`, then sends the
/// browser back to the page (303). Without a punch database the value is
/// applied for this run only.
fn save_setting(ctx: &WebContext, key: &str, value: &str, apply: impl FnOnce()) -> Response<std::io::Cursor<Vec<u8>>> {
    if let Some(buffer) = &ctx.store {
        if let Err(e) = buffer.set_setting(key, value) {
            log::error!("failed to save setting {key}: {e}");
            return Response::from_string(format!("failed to save: {e}")).with_status_code(500);
        }
    }
    apply();
    log::info!("setting {key} changed to {value:?}");
    redirect_home()
}

fn redirect_home() -> Response<std::io::Cursor<Vec<u8>>> {
    Response::from_string("")
        .with_status_code(303)
        .with_header(Header::from_bytes(&b"Location"[..], &b"/"[..]).unwrap())
}


/// The status page: static, renders itself from /status.json (no full-page
/// refresh, so a half-typed form survives).
const PAGE_HTML: &str = include_str!("page.html");
/// What MeOS reads: punches, MeOS polls, stored competitions.
const MEOS_PAGE_HTML: &str = include_str!("meos_page.html");
/// The competition monitor: problems, nodes and MeOS at a glance.
const MONITOR_PAGE_HTML: &str = include_str!("monitor_page.html");

/// "HH:MM:SS" or "H:MM" -> seconds since midnight.
pub(crate) fn parse_hms(s: &str) -> Option<u32> {
    let parts: Vec<&str> = s.trim().split(':').collect();
    if !(2..=3).contains(&parts.len()) {
        return None;
    }
    let n: Vec<u32> = parts.iter().map(|p| p.parse().ok()).collect::<Option<_>>()?;
    let (h, m, sec) = (n[0], n[1], n.get(2).copied().unwrap_or(0));
    (h < 24 && m < 60 && sec < 60).then_some(h * 3600 + m * 60 + sec)
}

/// (card, station, time_s) from a /testpunch form: time as `time_s`
/// (lora-tui) or `time` = HH:MM[:SS] (the status page).
fn testpunch_fields(form: &HashMap<&str, &str>) -> Option<(u32, u8, u32)> {
    let card = form.get("card_id")?.trim().parse().ok()?;
    let station = form.get("station")?.trim().parse().ok()?;
    let time_s = match form.get("time_s") {
        Some(t) => t.trim().parse().ok()?,
        None => parse_hms(&url_decode(form.get("time")?))?,
    };
    Some((card, station, time_s))
}

/// Daemon command for POST /ping: form `path` = the stations after this
/// one, target last ("12", "10,12" or "10 12"), 1-4 hops.
fn ping_command(form: &HashMap<&str, &str>) -> Result<String, String> {
    let raw = url_decode(form.get("path").copied().unwrap_or(""));
    let hops: Vec<&str> = raw.split(|c: char| c == ',' || c.is_whitespace()).filter(|t| !t.is_empty()).collect();
    if hops.is_empty() || hops.len() > crate::protocol::MAX_PING_PATH - 1 {
        return Err(format!("path needs 1-{} node addresses, e.g. 12 or 10,12", crate::protocol::MAX_PING_PATH - 1));
    }
    let addrs: Vec<u16> = hops.iter().map(|h| h.parse().map_err(|_| format!("not a node address: {h}"))).collect::<Result<_, _>>()?;
    Ok(format!("PING {}", addrs.iter().map(|a| a.to_string()).collect::<Vec<_>>().join(",")))
}

/// Daemon command "<verb> <addr>" from form `addr`.
fn addr_command(form: &HashMap<&str, &str>, verb: &str) -> Result<String, String> {
    let addr: u16 = form
        .get("addr")
        .and_then(|a| a.trim().parse().ok())
        .ok_or_else(|| "missing/invalid addr".to_string())?;
    Ok(format!("{verb} {addr}"))
}

/// Decodes one application/x-www-form-urlencoded value ('+' = space,
/// %XX = byte). parse_form() leaves values raw; fields a person types
/// freely (lists with commas and spaces) go through this.
fn url_decode(s: &str) -> String {
    let bytes = s.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        match bytes[i] {
            b'+' => out.push(b' '),
            b'%' if i + 2 < bytes.len() => {
                match std::str::from_utf8(&bytes[i + 1..i + 3]).ok().and_then(|h| u8::from_str_radix(h, 16).ok()) {
                    Some(b) => {
                        out.push(b);
                        i += 2;
                    }
                    None => out.push(b'%'),
                }
            }
            b => out.push(b),
        }
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// `POST /update` form → daemon command: `addr` = a node or `all` (needs at
/// least one known node), `force=1` optional.
fn update_command(form: &HashMap<&str, &str>, state: &SharedState) -> Result<String, String> {
    let who = match form.get("addr").map(|a| a.trim()) {
        Some("all") if state.lock().unwrap().nodes.is_empty() => return Err("no known nodes".to_string()),
        Some("all") => "all".to_string(),
        _ => addr_command(form, "")?.trim().to_string(),
    };
    let force = if form.get("force").is_some_and(|f| *f == "1") { " force" } else { "" };
    Ok(format!("UPDATE {who}{force}"))
}

fn parse_form(body: &str) -> HashMap<&str, &str> {
    body.split('&').filter_map(|pair| pair.split_once('=')).collect()
}

/// The command channel's only failure mode is the daemon loop's receiver
/// having been dropped, i.e. run_daemon_loop panicked or exited — the
/// command was NOT applied. Callers must not report success in that case,
/// even though the send() itself "succeeded" from cmd_tx's point of view.
fn command_channel_down() -> Response<std::io::Cursor<Vec<u8>>> {
    log::error!("dropped a command: daemon command channel receiver is gone");
    Response::from_string("daemon command loop is not running").with_status_code(503)
}

/// Spawns the web server on one address.
pub fn spawn_server(listen: String, ctx: WebContext) {
    spawn_servers(listen, None, ctx).expect("web server failed to start");
}

/// Spawns the web server (pages, API, `/roc`, `/mip`, firmware) on `listen`
/// and, when given, the same on `legacy` — the 0.4.x port that un-updated
/// lora-tui and nodes in the field (their firmware update address) still
/// use. The main port failing to bind is an error (the program stops and
/// its container restarts it: MeOS reads through this port); the legacy
/// one is logged, not fatal.
pub fn spawn_servers(listen: String, legacy: Option<String>, ctx: WebContext) -> anyhow::Result<()> {
    let main = Server::http(&listen).map_err(|e| anyhow::anyhow!("web server can't listen on {listen}: {e}"))?;
    let mut servers = vec![(listen, main)];
    if let Some(addr) = legacy {
        match Server::http(&addr) {
            Ok(s) => servers.push((addr, s)),
            Err(e) => log::warn!("legacy web server can't listen on {addr}: {e}"),
        }
    }
    let ctx = Arc::new(ctx);
    for (addr, server) in servers {
        let ctx = Arc::clone(&ctx);
        std::thread::Builder::new()
            .name(format!("web {addr}"))
            .spawn(move || run_listener(addr, server, ctx))
            .expect("failed to spawn web server thread");
    }
    Ok(())
}

/// `POST /relayclear`: clears this competition's punches held by the relay.
fn relay_clear(mut request: tiny_http::Request, ctx: &WebContext) {
    let mut body = String::new();
    let _ = request.as_reader().read_to_string(&mut body);
    let response = if ctx.relay_url.is_empty() {
        Response::from_string("no relay configured").with_status_code(503)
    } else {
        let cid = ctx.competition_id.lock().unwrap().clone();
        let mut link = crate::relay_client::HttpRelay { url: ctx.relay_url.clone() };
        match crate::relay_client::RelayLink::clear(&mut link, &cid) {
            Ok(done) => json_response(serde_json::to_string(&done).unwrap_or_default()),
            Err(e) => Response::from_string(format!("the relay didn't clear: {e}")).with_status_code(502),
        }
    };
    let _ = request.respond(response);
}

/// `POST /gateway/sync`: answers one gateway's sync.
fn gateway_sync(mut request: tiny_http::Request, ctx: &WebContext) {
    let key = request
        .headers()
        .iter()
        .find(|h| h.field.equiv("X-Gateway-Key"))
        .map(|h| h.value.as_str().to_string())
        .unwrap_or_default();
    let mut body = String::new();
    let _ = request.as_reader().read_to_string(&mut body);
    let response = match (&ctx.gateways, serde_json::from_str::<loc_gateway_core::sync::SyncRequest>(&body)) {
        (None, _) => Response::from_string("no gateways").with_status_code(503),
        (Some(_), Err(e)) if !key.is_empty() => Response::from_string(format!("bad sync: {e}")).with_status_code(400),
        (Some(hub), Ok(req)) => match hub.sync(&key, req) {
            Ok(reply) => json_response(serde_json::to_string(&reply).unwrap_or_default()),
            Err(crate::gateways::SyncError::Unauthorized) => Response::from_string("wrong gateway key").with_status_code(401),
        },
        (Some(_), Err(_)) => Response::from_string("wrong gateway key").with_status_code(401),
    };
    let _ = request.respond(response);
}

fn run_listener(listen: String, server: Server, ctx: Arc<WebContext>) {
    let cmd_tx = ctx.cmd_tx.clone();
    let competition_id = Arc::clone(&ctx.competition_id);
    {
        {
            log::info!("web server listening on {}", listen);

            for mut request in server.incoming_requests() {
                let method = request.method().clone();
                let url = request.url().to_string();
                let path = url.split('?').next().unwrap_or("").to_string();

                // A LoRa gateway's once-a-second sync (gateways.rs) can wait
                // up to half a second for its punches to be stored: on its own
                // thread, so it doesn't hold up MeOS's requests behind it.
                if method == Method::Post && path == "/gateway/sync" {
                    let ctx = Arc::clone(&ctx);
                    std::thread::spawn(move || gateway_sync(request, &ctx));
                    continue;
                }
                // Clearing the relay's punches waits for the relay (up to its
                // timeout): not on the listener either.
                if method == Method::Post && path == "/relayclear" {
                    let ctx = Arc::clone(&ctx);
                    std::thread::spawn(move || relay_clear(request, &ctx));
                    continue;
                }

                let response = match (&method, path.as_str()) {
                    (Method::Get, "/health") => Response::from_string("ok"),
                    // Update or restart a gateway (applied at its next sync).
                    (Method::Post, route @ ("/gatewayupdate" | "/gatewayreboot")) => {
                        let mut body = String::new();
                        let _ = request.as_reader().read_to_string(&mut body);
                        let form = parse_form(&body);
                        match (form.get("id").and_then(|v| v.parse::<u16>().ok()), &ctx.gateways) {
                            (Some(id), Some(hub)) => {
                                use loc_gateway_core::sync::GatewayCommand;
                                let cmd = if route == "/gatewayreboot" {
                                    GatewayCommand::Reboot
                                } else {
                                    GatewayCommand::Update { force: form.get("force").is_some_and(|f| *f == "1") }
                                };
                                hub.gateway_command(id, cmd);
                                Response::from_string("ok")
                            }
                            (None, _) => Response::from_string("missing/invalid id").with_status_code(400),
                            (_, None) => Response::from_string("no gateways").with_status_code(503),
                        }
                    }
                    (Method::Get, "/meos") => html_response(MEOS_PAGE_HTML),
                    (Method::Get, "/monitor") => html_response(MONITOR_PAGE_HTML),
                    (Method::Get, "/roc") => match &ctx.store {
                        Some(store) => {
                            let cid = competition_id.lock().unwrap().clone();
                            crate::meos_web::handle_roc(&url, store, &ctx.activity, &cid)
                        }
                        None => Response::from_string("no database").with_status_code(503),
                    },
                    (Method::Get, "/mip") => match &ctx.store {
                        Some(store) => {
                            let cid = competition_id.lock().unwrap().clone();
                            crate::meos_web::handle_mip(&request, &url, store, &ctx.activity, &cid)
                        }
                        None => Response::from_string("no database").with_status_code(503),
                    },
                    (Method::Post, "/clearcompetition" | "/api/competitions/clear") => {
                        let mut body = String::new();
                        let _ = request.as_reader().read_to_string(&mut body);
                        match &ctx.store {
                            Some(store) => crate::meos_web::handle_clear_competition(&body, store, &ctx.activity),
                            None => Response::from_string("no database").with_status_code(503),
                        }
                    }
                    (Method::Get, "/api/status") => json_response(serde_json::to_string(&api_status(&ctx)).unwrap_or_else(|_| "{}".into())),
                    // The monitor's "set competition": one program now, so
                    // both of its old per-service results are null on success.
                    (Method::Post, "/api/competition") => {
                        let mut body = String::new();
                        let _ = request.as_reader().read_to_string(&mut body);
                        let form = parse_form(&body);
                        let id = url_decode(form.get("competition_id").copied().unwrap_or("")).trim().to_string();
                        if id.is_empty() {
                            Response::from_string("missing/empty competition_id").with_status_code(400)
                        } else {
                            match set_competition_id(&ctx, &id) {
                                Ok(()) => json_response(r#"{"lora":null,"roc":null}"#.to_string()),
                                Err(e) => json_response(serde_json::json!({"lora": e, "roc": null}).to_string()).with_status_code(500),
                            }
                        }
                    }
                    (Method::Get, "/status.json") => {
                        let v = build_status(&ctx);
                        let body = serde_json::to_string_pretty(&v).unwrap_or_else(|_| "{}".to_string());
                        let header = Header::from_bytes(&b"Content-Type"[..], &b"application/json"[..]).unwrap();
                        Response::from_string(body).with_header(header)
                    }
                    // The published esp32-node build for OTA updates (see
                    // firmware.rs): its version line, and the image itself.
                    // The esp32-node image for one board, for OTA updates
                    // (see firmware.rs): `/firmware/esp32-node-<board>` is its
                    // version line, `…<board>.bin` the image. Only while some
                    // node is updating: the image holds the home Wi-Fi
                    // password (see docs/devices/esp32-s3/ota-updates.md).
                    (Method::Get, p) if p.starts_with("/firmware/") => {
                        let wanted = p.strip_prefix("/firmware/esp32-node-").map(|rest| match rest.strip_suffix(".bin") {
                            Some(board) => (board, true),
                            None => (rest, false),
                        });
                        let found = wanted
                            .filter(|(board, _)| crate::firmware::is_board(board))
                            .filter(|_| ctx.state.lock().unwrap().update_in_progress())
                            .and_then(|(board, bin)| {
                                let dir = ctx.firmware_dir.as_deref()?;
                                crate::firmware::load(dir, board).map(|m| (m, dir.join(crate::firmware::bin_file(board)), bin))
                            });
                        match found {
                            Some((meta, _, false)) => Response::from_string(meta.line()),
                            Some((_, path, true)) => match std::fs::File::open(path) {
                                Ok(file) => {
                                    // On its own thread: a node writes flash as it
                                    // reads, and a stalled one mustn't block the page,
                                    // lora-tui or other nodes.
                                    let header = Header::from_bytes(&b"Content-Type"[..], &b"application/octet-stream"[..]).unwrap();
                                    let spawned = std::thread::Builder::new().name("firmware-download".into()).spawn(move || {
                                        if let Err(e) = request.respond(Response::from_file(file).with_header(header)) {
                                            log::warn!("firmware download failed: {}", e);
                                        }
                                    });
                                    if let Err(e) = spawned {
                                        log::error!("couldn't start firmware download thread: {}", e);
                                    }
                                    continue;
                                }
                                Err(_) => Response::from_string("no firmware published").with_status_code(404),
                            },
                            None => Response::from_string("no firmware for that board, or no update in progress").with_status_code(404),
                        }
                    }
                    // The node sets its SI master's clock (`SETTIME`).
                    (Method::Post, "/settime" | "/api/settime") => {
                        let mut body = String::new();
                        let _ = request.as_reader().read_to_string(&mut body);
                        let form = parse_form(&body);
                        let cmd = match form.get("addr").map(|a| a.trim()) {
                            Some("all") if ctx.state.lock().unwrap().nodes.is_empty() => Err("no known nodes".to_string()),
                            Some("all") => Ok("SETTIME all".to_string()),
                            _ => addr_command(&form, "SETTIME"),
                        };
                        match cmd {
                            Ok(cmd) => match cmd_tx.send(cmd) {
                                Ok(()) => Response::from_string("ok"),
                                Err(_) => command_channel_down(),
                            },
                            Err(e) => Response::from_string(e).with_status_code(400),
                        }
                    }
                    (Method::Post, "/update") => {
                        let mut body = String::new();
                        let _ = request.as_reader().read_to_string(&mut body);
                        let form = parse_form(&body);
                        match update_command(&form, &ctx.state) {
                            Ok(cmd) => match cmd_tx.send(cmd) {
                                Ok(()) => Response::from_string("ok"),
                                Err(_) => command_channel_down(),
                            },
                            Err(e) => Response::from_string(e).with_status_code(400),
                        }
                    }
                    (Method::Get, "/") => {
                        let header = Header::from_bytes(&b"Content-Type"[..], &b"text/html; charset=utf-8"[..]).unwrap();
                        Response::from_string(PAGE_HTML).with_header(header)
                    }
                    // Runtime-changeable without a restart, unlike most of
                    // this daemon's other settings — see
                    // backend::SharedCompetitionId's doc comment for why
                    // this writes straight to the shared value instead of
                    // going through cmd_tx like /setdest, /cmd, etc.
                    (Method::Post, "/setcompetitionid") => {
                        let mut body = String::new();
                        let _ = request.as_reader().read_to_string(&mut body);
                        let form = parse_form(&body);
                        let id = url_decode(form.get("competition_id").copied().unwrap_or("")).trim().to_string();
                        match Some(id).filter(|s| !s.is_empty()) {
                            Some(id) => match set_competition_id(&ctx, &id) {
                                Ok(()) => {
                                    let header = Header::from_bytes(&b"Content-Type"[..], &b"text/html; charset=utf-8"[..]).unwrap();
                                    Response::from_string("<html><body>Saved. <a href=\"/\">Back</a></body></html>").with_header(header)
                                }
                                Err(e) => Response::from_string(e).with_status_code(500),
                            },
                            None => Response::from_string("missing/empty competition_id").with_status_code(400),
                        }
                    }
                    // Saved to the punch database first, then made live —
                    // nothing changes if the value doesn't parse or the
                    // save fails.
                    (Method::Post, "/setexpectednodes") => {
                        let mut body = String::new();
                        let _ = request.as_reader().read_to_string(&mut body);
                        let form = parse_form(&body);
                        match crate::settings::parse_expected_nodes(&url_decode(form.get("expected_nodes").copied().unwrap_or(""))) {
                            Ok(nodes) => save_setting(&ctx, crate::settings::KEY_EXPECTED_NODES, &crate::settings::format_expected_nodes(&nodes), || {
                                ctx.settings.lock().unwrap().expected_nodes = nodes.clone();
                            }),
                            Err(e) => Response::from_string(e).with_status_code(400),
                        }
                    }
                    // This base station's transmit power: applied right away
                    // and saved, so it wins over LORA_POWER after a restart.
                    (Method::Post, "/setbasepower") => {
                        let mut body = String::new();
                        let _ = request.as_reader().read_to_string(&mut body);
                        let form = parse_form(&body);
                        match crate::settings::parse_base_power(form.get("tx_power_dbm").copied().unwrap_or("")) {
                            Ok(dbm) => match cmd_tx.send(format!("SETPOWER {dbm}")) {
                                Ok(()) => save_setting(&ctx, crate::settings::KEY_BASE_TX_POWER, &dbm.to_string(), || {
                                    ctx.settings.lock().unwrap().base_tx_power_dbm = dbm;
                                }),
                                Err(_) => command_channel_down(),
                            },
                            Err(e) => Response::from_string(e).with_status_code(400),
                        }
                    }
                    (Method::Post, "/settestcard") => {
                        let mut body = String::new();
                        let _ = request.as_reader().read_to_string(&mut body);
                        let form = parse_form(&body);
                        match crate::settings::parse_test_card(&url_decode(form.get("test_card_id").copied().unwrap_or(""))) {
                            Ok(card) => save_setting(&ctx, crate::settings::KEY_TEST_CARD_ID, &card.map(|c| c.to_string()).unwrap_or_default(), || {
                                ctx.settings.lock().unwrap().test_card_id = card;
                            }),
                            Err(e) => Response::from_string(e).with_status_code(400),
                        }
                    }
                    // Node queries: answers show up in /status.json's nodes.
                    (Method::Post, route @ ("/askconfig" | "/askstatus" | "/ping" | "/reboot")) => {
                        let mut body = String::new();
                        let _ = request.as_reader().read_to_string(&mut body);
                        let form = parse_form(&body);
                        let cmd = match route {
                            "/askconfig" => addr_command(&form, "CFGQUERY"),
                            "/askstatus" => addr_command(&form, "STATQUERY"),
                            "/reboot" => addr_command(&form, "REBOOT"),
                            _ => ping_command(&form),
                        };
                        match cmd {
                            Ok(cmd) => match cmd_tx.send(cmd) {
                                Ok(()) => Response::from_string("ok"),
                                Err(_) => command_channel_down(),
                            },
                            Err(e) => Response::from_string(e).with_status_code(400),
                        }
                    }
                    // Asks a node to send a test punch over LoRa; progress
                    // shows in /status.json's node_test_punches.
                    (Method::Post, "/nodetestpunch") => {
                        let mut body = String::new();
                        let _ = request.as_reader().read_to_string(&mut body);
                        let form = parse_form(&body);
                        let test_card = ctx.settings.lock().unwrap().test_card_id;
                        match node_test_punch_command(&form, test_card) {
                            Ok(cmd) => match cmd_tx.send(cmd) {
                                Ok(()) => Response::from_string("ok"),
                                Err(_) => command_channel_down(),
                            },
                            Err(e) => Response::from_string(e).with_status_code(400),
                        }
                    }
                    (Method::Post, "/testpunch") => {
                        let mut body = String::new();
                        let _ = request.as_reader().read_to_string(&mut body);
                        let form = parse_form(&body);
                        match testpunch_fields(&form) {
                            Some((c, s, t)) => {
                                match cmd_tx.send(format!("TESTPUNCH {} {} {}", c, s, t)) {
                                    Ok(()) => {
                                        let header = Header::from_bytes(&b"Content-Type"[..], &b"text/html; charset=utf-8"[..]).unwrap();
                                        Response::from_string("<html><body>Sent. <a href=\"/\">Back</a></body></html>").with_header(header)
                                    }
                                    Err(_) => command_channel_down(),
                                }
                            }
                            None => Response::from_string("missing/invalid card_id, station, or time_s/time").with_status_code(400),
                        }
                    }
                    // Raw text body, not form-encoded — a radio payload can
                    // contain '&'/'=' that the naive parse_form() splitter
                    // (used everywhere else here) would mangle.
                    (Method::Post, "/send") => {
                        let mut body = String::new();
                        let _ = request.as_reader().read_to_string(&mut body);
                        let payload = body.trim_end_matches(['\r', '\n']);
                        if payload.is_empty() {
                            Response::from_string("empty payload").with_status_code(400)
                        } else {
                            match cmd_tx.send(format!("SEND {}", payload)) {
                                Ok(()) => Response::from_string("ok"),
                                Err(_) => command_channel_down(),
                            }
                        }
                    }
                    // Hex-encoded body — byte-safe counterpart to /send,
                    // used internally by HttpRadio::send (see backend.rs)
                    // rather than by a human operator: a payload here can
                    // be one of the binary hot-path frames (PUNCH/PACK/HB),
                    // which /send's plain-text contract can't carry without
                    // corrupting it. Validated as hex here so a malformed
                    // body 400s immediately instead of silently failing
                    // deeper in the daemon loop.
                    (Method::Post, "/sendbin") => {
                        let mut body = String::new();
                        let _ = request.as_reader().read_to_string(&mut body);
                        let hex = body.trim();
                        if hex.is_empty() || crate::backend::from_hex(hex).is_none() {
                            Response::from_string("empty or invalid hex payload").with_status_code(400)
                        } else {
                            match cmd_tx.send(format!("SENDBIN {}", hex)) {
                                Ok(()) => Response::from_string("ok"),
                                Err(_) => command_channel_down(),
                            }
                        }
                    }
                    (Method::Post, "/setdest") => {
                        let mut body = String::new();
                        let _ = request.as_reader().read_to_string(&mut body);
                        let form = parse_form(&body);
                        match form.get("dest").and_then(|s| s.parse::<u16>().ok()) {
                            Some(dest) => match cmd_tx.send(format!("SET_DEST {}", dest)) {
                                Ok(()) => Response::from_string("ok"),
                                Err(_) => command_channel_down(),
                            },
                            None => Response::from_string("missing/invalid dest").with_status_code(400),
                        }
                    }
                    (Method::Post, "/cmd") => {
                        let mut body = String::new();
                        let _ = request.as_reader().read_to_string(&mut body);
                        let form = parse_form(&body);
                        match (
                            form.get("target").and_then(|s| s.parse::<u16>().ok()),
                            form.get("heartbeat_interval_secs").and_then(|s| s.parse::<u32>().ok()),
                        ) {
                            (Some(target), Some(secs)) => match cmd_tx.send(format!("CMD {} {}", target, secs)) {
                                Ok(()) => Response::from_string("ok"),
                                Err(_) => command_channel_down(),
                            },
                            _ => Response::from_string("missing/invalid target/heartbeat_interval_secs").with_status_code(400),
                        }
                    }
                    // Generic counterpart to /cmd for any Setting (see
                    // protocol.rs) — form field `setting` is the same
                    // key=value text Setting::encode() produces (e.g.
                    // "sf=11", "settings_mode=1"), validated here so a typo
                    // 400s immediately instead of silently vanishing into
                    // the command channel with no feedback.
                    (Method::Post, "/setcfg") => {
                        let mut body = String::new();
                        let _ = request.as_reader().read_to_string(&mut body);
                        let form = parse_form(&body);
                        match (
                            form.get("target").and_then(|s| s.parse::<u16>().ok()),
                            form.get("setting").and_then(|s| crate::protocol::Setting::parse(s)),
                        ) {
                            (Some(target), Some(setting)) => {
                                match cmd_tx.send(format!("SETCFG {} {}", target, setting.encode())) {
                                    Ok(()) => Response::from_string("ok"),
                                    Err(_) => command_channel_down(),
                                }
                            }
                            _ => Response::from_string("missing/invalid target/setting").with_status_code(400),
                        }
                    }
                    // Returns the same small "Sent. Back" HTML as /testpunch
                    // (not a bare "ok" like /setdest, /cmd, etc.) since this
                    // is driven by an actual browser form submission in the
                    // dashboard, not just an API caller.
                    (Method::Post, "/queryversion") => {
                        let mut body = String::new();
                        let _ = request.as_reader().read_to_string(&mut body);
                        let form = parse_form(&body);
                        match form.get("target").and_then(|s| s.parse::<u16>().ok()) {
                            Some(target) => match cmd_tx.send(format!("QUERYVERSION {}", target)) {
                                Ok(()) => {
                                    let header = Header::from_bytes(&b"Content-Type"[..], &b"text/html; charset=utf-8"[..]).unwrap();
                                    Response::from_string("<html><body>Sent. <a href=\"/\">Back</a></body></html>").with_header(header)
                                }
                                Err(_) => command_channel_down(),
                            },
                            None => Response::from_string("missing/invalid target").with_status_code(400),
                        }
                    }
                    _ => Response::from_string("not found").with_status_code(404),
                };

                if let Err(e) = request.respond(response) {
                    log::warn!("failed to respond to web request: {}", e);
                }
            }
        }
    }
}

/// A WebContext with no punch buffer and competition ID "evt-1", for tests
/// here and in backend.rs.
#[cfg(test)]
pub(crate) fn test_context(own_addr: u16, state: SharedState, radio_ready: RadioReady, cmd_tx: Sender<String>) -> WebContext {
    WebContext {
        own_addr,
        state,
        radio_ready,
        cmd_tx,
        competition_id: Arc::new(std::sync::Mutex::new("evt-1".to_string())),
        store: None,
        activity: crate::meos::activity::new_shared(),
        gateways: None,
        relay_url: String::new(),
        relay_status: Default::default(),
        thresholds: Default::default(),
        heartbeat_interval_secs: 60,
        settings: Default::default(),
        thermal_path: None,
        firmware_dir: None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::TcpListener;
    use std::time::Duration;
    use std::sync::atomic::AtomicBool;
    use std::sync::{mpsc, Arc};

    fn free_listen_addr() -> String {
        let port = TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap().port();
        format!("127.0.0.1:{port}")
    }

    /// Blocks until the test server answers, so the first request can't
    /// race its startup (that made some tests fail now and then).
    fn wait_up(listen: &str) {
        let deadline = std::time::Instant::now() + Duration::from_secs(2);
        while ureq::get(&format!("http://{listen}/status.json")).call().is_err() {
            assert!(std::time::Instant::now() < deadline, "server never came up");
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    fn test_ctx(state: SharedState, radio_ready: RadioReady, cmd_tx: mpsc::Sender<String>) -> WebContext {
        test_context(10, state, radio_ready, cmd_tx)
    }
    #[test]
    fn settime_route_and_status_fields() {
        let state = crate::daemon_state::new_shared();
        state.lock().unwrap().record_heartbeat(10, None, None, None);
        state.lock().unwrap().record_si_clock_offset(10, Some(-200));
        let (cmd_tx, cmd_rx) = mpsc::channel::<String>();
        let base = serve(test_ctx(Arc::clone(&state), Arc::new(AtomicBool::new(true)), cmd_tx));
        for (body, want) in [("addr=10", "SETTIME 10"), ("addr=all", "SETTIME all")] {
            ureq::post(&format!("{base}/settime")).send_string(body).unwrap();
            assert_eq!(cmd_rx.recv_timeout(Duration::from_secs(2)).unwrap(), want);
        }
        assert!(matches!(ureq::post(&format!("{base}/settime")).send_string("addr=x"), Err(ureq::Error::Status(400, _))));
        state.lock().unwrap().set_si_clock(10, crate::daemon_state::SiClockState::Requested);
        let v: serde_json::Value = serde_json::from_str(&ureq::get(&format!("{base}/status.json")).call().unwrap().into_string().unwrap()).unwrap();
        assert_eq!(v["nodes"][0]["si_clock_offset_s"], -200);
        assert_eq!(v["nodes"][0]["si_clock_set"]["state"], "requested");
        assert!(v["base_time"]["unix_s"].as_u64().unwrap() > 1_700_000_000);
        assert!(v["base_time"]["utc_offset_s"].is_i64());
    }

    #[test]
    fn settime_all_without_nodes_is_refused() {
        let (cmd_tx, cmd_rx) = mpsc::channel::<String>();
        let base = serve(test_ctx(crate::daemon_state::new_shared(), Arc::new(AtomicBool::new(true)), cmd_tx));
        assert!(matches!(ureq::post(&format!("{base}/settime")).send_string("addr=all"), Err(ureq::Error::Status(400, _))));
        assert!(cmd_rx.try_recv().is_err());
    }

    #[test]
    fn base_power_saved_applied_and_shown() {
        let (cmd_tx, cmd_rx) = mpsc::channel::<String>();
        let buffer = Arc::new(Store::open(":memory:").unwrap());
        let mut ctx = test_ctx(crate::daemon_state::new_shared(), Arc::new(AtomicBool::new(true)), cmd_tx);
        ctx.store = Some(Arc::clone(&buffer));
        let listen = free_listen_addr();
        spawn_server(listen.clone(), ctx);
        wait_up(&listen);
        let base = format!("http://{listen}");
        let no_redirect = ureq::AgentBuilder::new().redirects(0).build();
        let ok = no_redirect.post(&format!("{base}/setbasepower")).send_form(&[("tx_power_dbm", "14")]).unwrap();
        assert_eq!(ok.status(), 303);
        assert_eq!(cmd_rx.recv_timeout(Duration::from_secs(2)).unwrap(), "SETPOWER 14");
        assert_eq!(buffer.get_setting(crate::settings::KEY_BASE_TX_POWER).unwrap().as_deref(), Some("14"));
        let v: serde_json::Value = serde_json::from_str(&ureq::get(&format!("{base}/status.json")).call().unwrap().into_string().unwrap()).unwrap();
        assert_eq!(v["base_tx_power_dbm"], 14);
        for bad in ["1", "21", "x"] {
            assert!(matches!(no_redirect.post(&format!("{base}/setbasepower")).send_form(&[("tx_power_dbm", bad)]), Err(ureq::Error::Status(400, _))), "{bad}");
        }
        assert!(cmd_rx.try_recv().is_err(), "nothing sent for invalid values");
    }

    #[test]
    fn test_set_expected_nodes_and_test_card_saved_and_shown() {
        let state = crate::daemon_state::new_shared();
        let (cmd_tx, _cmd_rx) = mpsc::channel::<String>();
        let listen = free_listen_addr();
        let buffer = Arc::new(Store::open(":memory:").unwrap());
        let mut ctx = test_ctx(state, Arc::new(AtomicBool::new(true)), cmd_tx);
        ctx.store = Some(Arc::clone(&buffer));
        spawn_server(listen.clone(), ctx);
        let base = format!("http://{listen}");
        let deadline = std::time::Instant::now() + Duration::from_secs(2);
        while ureq::get(&format!("{base}/status.json")).call().is_err() {
            assert!(std::time::Instant::now() < deadline, "server never came up");
            std::thread::sleep(Duration::from_millis(20));
        }
        let no_redirect = ureq::AgentBuilder::new().redirects(0).build();
        let ok = no_redirect.post(&format!("{base}/setexpectednodes")).send_form(&[("expected_nodes", "12, 10")]).unwrap();
        assert_eq!(ok.status(), 303);
        let bad = no_redirect.post(&format!("{base}/setexpectednodes")).send_form(&[("expected_nodes", "10 x")]);
        match bad {
            Err(ureq::Error::Status(400, resp)) => assert!(resp.into_string().unwrap().contains("x")),
            other => panic!("expected 400, got {other:?}"),
        }
        no_redirect.post(&format!("{base}/settestcard")).send_form(&[("test_card_id", "511764")]).unwrap();
        let json = ureq::get(&format!("{base}/status.json")).call().unwrap().into_string().unwrap();
        let v: serde_json::Value = serde_json::from_str(&json).unwrap();
        assert_eq!(v["expected_nodes"], serde_json::json!([10, 12]));
        assert_eq!(v["test_card_id"], serde_json::json!(511764));
        assert_eq!(buffer.get_setting(crate::settings::KEY_EXPECTED_NODES).unwrap().as_deref(), Some("10, 12"));
    }

    #[test]
    fn url_decode_handles_plus_percent_and_bad_escapes() {
        assert_eq!(url_decode("10%2C+12"), "10, 12");
        assert_eq!(url_decode("a%zz"), "a%zz");
        assert_eq!(url_decode("50%"), "50%");
        assert_eq!(url_decode("%C3%A5"), "å");
    }

    fn form<'a>(pairs: &[(&'a str, &'a str)]) -> HashMap<&'a str, &'a str> {
        pairs.iter().copied().collect()
    }

    #[test]
    fn node_test_punch_refused_without_test_card() {
        let err = node_test_punch_command(&form(&[("addr", "10")]), None).unwrap_err();
        assert_eq!(err, "set a test card number first");
    }

    #[test]
    fn node_test_punch_station_defaults_to_addr() {
        assert_eq!(node_test_punch_command(&form(&[("addr", "10")]), Some(511764)), Ok("NODETESTPUNCH 10 10 511764".to_string()));
        assert_eq!(
            node_test_punch_command(&form(&[("addr", "10"), ("station", "31")]), Some(511764)),
            Ok("NODETESTPUNCH 10 31 511764".to_string())
        );
        // An empty station field (form left blank) also means "default".
        assert_eq!(
            node_test_punch_command(&form(&[("addr", "10"), ("station", "")]), Some(511764)),
            Ok("NODETESTPUNCH 10 10 511764".to_string())
        );
    }

    #[test]
    fn node_test_punch_rejects_station_over_255() {
        assert!(node_test_punch_command(&form(&[("addr", "10"), ("station", "256")]), Some(1)).is_err());
        assert!(node_test_punch_command(&form(&[("addr", "300")]), Some(1)).is_err(), "addr 300 can't default a u8 station");
        assert!(node_test_punch_command(&form(&[]), Some(1)).is_err());
    }

    #[test]
    fn parse_hms_accepts_hms_and_hm() {
        assert_eq!(parse_hms("14:32:05"), Some(52325));
        assert_eq!(parse_hms("7:05"), Some(25500));
        assert_eq!(parse_hms("00:00:00"), Some(0));
        assert_eq!(parse_hms(" 23:59:59 "), Some(86399));
    }

    #[test]
    fn parse_hms_rejects_out_of_range() {
        assert_eq!(parse_hms("24:00:00"), None);
        assert_eq!(parse_hms("12:60:00"), None);
        assert_eq!(parse_hms("12:00:60"), None);
        assert_eq!(parse_hms(""), None);
        assert_eq!(parse_hms("12"), None);
        assert_eq!(parse_hms("a:b"), None);
    }

    #[test]
    fn testpunch_form_accepts_time_field() {
        assert_eq!(testpunch_fields(&form(&[("card_id", "1"), ("station", "31"), ("time", "14%3A32%3A05")])), Some((1, 31, 52325)));
        assert_eq!(testpunch_fields(&form(&[("card_id", "1"), ("station", "31"), ("time_s", "100")])), Some((1, 31, 100)));
        assert_eq!(testpunch_fields(&form(&[("card_id", "1"), ("station", "31")])), None);
        assert_eq!(testpunch_fields(&form(&[("card_id", "x"), ("station", "31"), ("time_s", "1")])), None);
    }

    #[test]
    fn page_is_static_and_does_not_meta_refresh() {
        assert!(PAGE_HTML.contains("<title>LoRa Online Control server — Radio</title>"));
        assert!(!PAGE_HTML.contains("http-equiv=\"refresh\""));
        assert!(PAGE_HTML.contains("/status.json"));
    }

    #[test]
    fn set_competition_id_is_decoded_and_saved() {
        let state = crate::daemon_state::new_shared();
        let (cmd_tx, _cmd_rx) = mpsc::channel::<String>();
        let listen = free_listen_addr();
        let buffer = Arc::new(Store::open(":memory:").unwrap());
        let mut ctx = test_ctx(state, Arc::new(AtomicBool::new(true)), cmd_tx);
        ctx.store = Some(Arc::clone(&buffer));
        let competition_id = Arc::clone(&ctx.competition_id);
        spawn_server(listen.clone(), ctx);
        let base = format!("http://{listen}");
        let deadline = std::time::Instant::now() + Duration::from_secs(2);
        while ureq::get(&format!("{base}/status.json")).call().is_err() {
            assert!(std::time::Instant::now() < deadline, "server never came up");
            std::thread::sleep(Duration::from_millis(20));
        }
        ureq::post(&format!("{base}/setcompetitionid")).send_form(&[("competition_id", "spring cup")]).unwrap();
        assert_eq!(*competition_id.lock().unwrap(), "spring cup");
        assert_eq!(buffer.get_setting(crate::settings::KEY_COMPETITION_ID).unwrap().as_deref(), Some("spring cup"));
    }

    #[test]
    fn ping_command_accepts_direct_and_via() {
        assert_eq!(ping_command(&form(&[("path", "12")])), Ok("PING 12".to_string()));
        assert_eq!(ping_command(&form(&[("path", "10%2C+12")])), Ok("PING 10,12".to_string()));
        assert_eq!(ping_command(&form(&[("path", "10+12")])), Ok("PING 10,12".to_string()));
    }

    #[test]
    fn ping_command_rejects_too_many_hops_and_garbage() {
        assert!(ping_command(&form(&[("path", "1,2,3,4,5")])).is_err());
        assert!(ping_command(&form(&[("path", "x")])).is_err());
        assert!(ping_command(&form(&[("path", "")])).is_err());
        assert!(ping_command(&form(&[])).is_err());
    }

    #[test]
    fn addr_command_builds_and_rejects() {
        assert_eq!(addr_command(&form(&[("addr", "10")]), "REBOOT"), Ok("REBOOT 10".to_string()));
        assert!(addr_command(&form(&[("addr", "x")]), "CFGQUERY").is_err());
        assert!(addr_command(&form(&[]), "STATQUERY").is_err());
    }

    const FW_SHA: &str = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";

    /// A firmware dir holding a published 5-byte proto build "0.4.0+a1b2c3d4".
    fn firmware_dir(name: &str, with_build: bool) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!("webfw-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        if with_build {
            std::fs::write(dir.join(crate::firmware::bin_file("proto")), b"\x01\x02abc").unwrap();
            std::fs::write(dir.join(crate::firmware::version_file("proto")), format!("0.4.0+a1b2c3d4 5 {FW_SHA} proto\n")).unwrap();
        }
        dir
    }

    /// A test server with a store holding one punch of competition "evt-1".
    fn serve_with_punch() -> (String, Arc<Store>) {
        let store = Arc::new(Store::open(":memory:").unwrap());
        store.record(1234, 31, 36000, "10", "evt-1").unwrap();
        let (cmd_tx, _cmd_rx) = mpsc::channel::<String>();
        std::mem::forget(_cmd_rx);
        let mut ctx = test_ctx(crate::daemon_state::new_shared(), Arc::new(AtomicBool::new(true)), cmd_tx);
        ctx.store = Some(Arc::clone(&store));
        (serve(ctx), store)
    }

    #[test]
    fn roc_and_mip_match_roc_server() {
        let (base, store) = serve_with_punch();
        let punches = store.since(0, "evt-1").unwrap();
        let roc = ureq::get(&format!("{base}/roc?unitId=evt-1&lastId=0")).call().unwrap().into_string().unwrap();
        assert_eq!(roc, crate::meos::roc::render_roc_text(&punches, &store.today().unwrap()));
        let mip = ureq::get(&format!("{base}/mip?lastid=0")).set("competition", "evt-1").call().unwrap().into_string().unwrap();
        assert_eq!(mip, crate::meos::mip::render_mip_xml(punches[0].id, &punches));
    }

    #[test]
    fn roc_rejects_other_competition_id() {
        let (base, _store) = serve_with_punch();
        assert!(matches!(ureq::get(&format!("{base}/roc?unitId=other&lastId=0")).call(), Err(ureq::Error::Status(403, _))));
        assert!(matches!(ureq::get(&format!("{base}/mip?lastid=0")).call(), Err(ureq::Error::Status(403, _))));
        let v: serde_json::Value = serde_json::from_str(&ureq::get(&format!("{base}/status.json")).call().unwrap().into_string().unwrap()).unwrap();
        assert_eq!(v["meos"]["meos"]["last_rejected_competition_id"], "");
    }

    #[test]
    fn pages_and_nav() {
        let (base, _store) = serve_with_punch();
        for page in ["/", "/meos", "/monitor"] {
            let html = ureq::get(&format!("{base}{page}")).call().unwrap().into_string().unwrap();
            for link in ["href=\"/\"", "href=\"/meos\"", "href=\"/monitor\""] {
                assert!(html.contains(link), "{page} lacks {link}");
            }
        }
    }

    #[test]
    fn status_has_meos_and_problems() {
        let (cmd_tx, _cmd_rx) = mpsc::channel::<String>();
        let state = crate::daemon_state::new_shared();
        state.lock().unwrap().started = SystemTime::now() - Duration::from_secs(400);
        let mut ctx = test_ctx(Arc::clone(&state), Arc::new(AtomicBool::new(true)), cmd_tx);
        ctx.store = Some(Arc::new(Store::open(":memory:").unwrap()));
        ctx.settings.lock().unwrap().expected_nodes = vec![11];
        let base = serve(ctx);
        let v: serde_json::Value = serde_json::from_str(&ureq::get(&format!("{base}/status.json")).call().unwrap().into_string().unwrap()).unwrap();
        assert_eq!(v["problems"][0]["level"], "alarm");
        assert_eq!(v["problems"][0]["key"], "node:11");
        assert!(v["meos"]["store"].is_object(), "{v}");
        assert!(v.get("roc_reachable").is_none() && v.get("push").is_none());
        let api: serde_json::Value = serde_json::from_str(&ureq::get(&format!("{base}/api/status")).call().unwrap().into_string().unwrap()).unwrap();
        assert_eq!(api["problems"], v["problems"]);
        assert_eq!(api["roc"]["competition_id"], "evt-1");
        assert_eq!(api["lora"]["own_addr"], 10);
    }

    #[test]
    fn set_competition_id_once() {
        let (base, store) = serve_with_punch();
        let agent = ureq::AgentBuilder::new().redirects(0).build();
        let r = agent.post(&format!("{base}/setcompetitionid")).send_form(&[("competition_id", "spring cup")]);
        assert!(matches!(r, Ok(_) | Err(ureq::Error::Status(303, _))));
        assert_eq!(store.get_setting("competition_id").unwrap().as_deref(), Some("spring cup"));
        let v: serde_json::Value = serde_json::from_str(&ureq::get(&format!("{base}/status.json")).call().unwrap().into_string().unwrap()).unwrap();
        assert_eq!(v["competition_id"], "spring cup");
        assert_eq!(v["meos"]["competition_id"], "spring cup");
        assert!(ureq::get(&format!("{base}/roc?unitId=spring%20cup&lastId=0")).call().is_ok());
        let api = ureq::post(&format!("{base}/api/competition")).send_form(&[("competition_id", "autumn")]).unwrap();
        assert_eq!(api.into_string().unwrap(), r#"{"lora":null,"roc":null}"#);
        assert_eq!(store.get_setting("competition_id").unwrap().as_deref(), Some("autumn"));
    }

    #[test]
    fn clearcompetition_requires_typed_confirmation() {
        let (base, store) = serve_with_punch();
        assert!(matches!(
            ureq::post(&format!("{base}/clearcompetition")).send_form(&[("competition_id", "evt-1"), ("confirm", "evt")]),
            Err(ureq::Error::Status(400, _))
        ));
        let r = ureq::post(&format!("{base}/api/competitions/clear")).send_form(&[("competition_id", "evt-1"), ("confirm", "evt-1")]).unwrap();
        assert_eq!(r.into_string().unwrap(), r#"{"deleted": 1}"#);
        assert!(store.since(0, "evt-1").unwrap().is_empty());
    }

    #[test]
    fn legacy_listener_serves_the_same() {
        let (cmd_tx, _cmd_rx) = mpsc::channel::<String>();
        let (main, legacy) = (free_listen_addr(), free_listen_addr());
        spawn_servers(main.clone(), Some(legacy.clone()), test_ctx(crate::daemon_state::new_shared(), Arc::new(AtomicBool::new(true)), cmd_tx)).unwrap();
        wait_up(&main);
        wait_up(&legacy);
        let get = |l: &str| ureq::get(&format!("http://{l}/health")).call().unwrap().into_string().unwrap();
        assert_eq!(get(&main), "ok");
        assert_eq!(get(&legacy), "ok");
    }

    fn sync_body() -> String {
        serde_json::json!({"gateway": 1, "version": "0.6.0", "battery_pct": 77, "punches": [], "frames": [], "last_command": 0}).to_string()
    }

    #[test]
    fn gateway_sync_over_http() {
        let (cmd_tx, _cmd_rx) = mpsc::channel::<String>();
        let mut ctx = test_ctx(crate::daemon_state::new_shared(), Arc::new(AtomicBool::new(false)), cmd_tx);
        let hub = crate::gateways::GatewayHub::new("k".into());
        ctx.gateways = Some(Arc::clone(&hub));
        let base = serve(ctx);
        assert!(matches!(ureq::post(&format!("{base}/gateway/sync")).send_string(&sync_body()), Err(ureq::Error::Status(401, _))));
        assert!(matches!(
            ureq::post(&format!("{base}/gateway/sync")).set("X-Gateway-Key", "k").send_string("{"),
            Err(ureq::Error::Status(400, _))
        ));
        let reply: serde_json::Value = serde_json::from_str(
            &ureq::post(&format!("{base}/gateway/sync")).set("X-Gateway-Key", "k").send_string(&sync_body()).unwrap().into_string().unwrap(),
        )
        .unwrap();
        assert!(reply["stored"].is_array() && reply["unix_ms"].as_i64().unwrap() > 0);
        let v: serde_json::Value = serde_json::from_str(&ureq::get(&format!("{base}/status.json")).call().unwrap().into_string().unwrap()).unwrap();
        assert_eq!(v["gateways"][0]["id"], 1);
        assert_eq!(v["gateways"][0]["battery_pct"], 77);
        assert_eq!(v["radio_ready"], true, "a gateway synced");
    }

    #[test]
    fn a_waiting_sync_doesnt_hold_up_meos() {
        let (cmd_tx, _cmd_rx) = mpsc::channel::<String>();
        let mut ctx = test_ctx(crate::daemon_state::new_shared(), Arc::new(AtomicBool::new(false)), cmd_tx);
        ctx.gateways = Some(crate::gateways::GatewayHub::new("k".into()));
        let base = serve(ctx);
        // A sync with a punch nobody stores waits for it (up to 0.5 s)...
        let body = serde_json::json!({"gateway": 1, "version": "x", "battery_pct": null, "last_command": 0, "frames": [],
            "punches": [{"seq": 1, "src": 10, "rssi": null, "age_ms": 0, "hex": "01000a0001000004d2011f00008ca0"}]}).to_string();
        let b2 = base.clone();
        let t = std::thread::spawn(move || ureq::post(&format!("{b2}/gateway/sync")).set("X-Gateway-Key", "k").send_string(&body));
        std::thread::sleep(Duration::from_millis(50));
        // ...while other requests are answered at once.
        let started = std::time::Instant::now();
        ureq::get(&format!("{base}/health")).call().unwrap();
        assert!(started.elapsed() < Duration::from_millis(300), "{:?}", started.elapsed());
        t.join().unwrap().unwrap();
    }

    #[test]
    fn a_stuck_relay_doesnt_block_the_other_pages() {
        // A relay that accepts the connection and never answers.
        let silent = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = silent.local_addr().unwrap();
        std::thread::spawn(move || {
            let held: Vec<_> = silent.incoming().filter_map(Result::ok).collect();
            std::thread::sleep(Duration::from_secs(30));
            drop(held);
        });
        let (cmd_tx, _cmd_rx) = mpsc::channel::<String>();
        let mut ctx = test_ctx(crate::daemon_state::new_shared(), Arc::new(AtomicBool::new(false)), cmd_tx);
        ctx.relay_url = format!("http://{addr}");
        let base = serve(ctx);
        let b2 = base.clone();
        std::thread::spawn(move || {
            let _ = ureq::post(&format!("{b2}/relayclear")).send_string("");
        });
        std::thread::sleep(Duration::from_millis(300));
        let started = std::time::Instant::now();
        ureq::get(&format!("{base}/health")).call().unwrap();
        assert!(started.elapsed() < Duration::from_millis(500), "{:?}: the clear request is holding the listener", started.elapsed());
    }

    #[test]
    fn relayclear_route() {
        use loc_gateway_core::sync::{QueuedPunch, SyncRequest};
        let (cmd_tx, _cmd_rx) = mpsc::channel::<String>();
        let base = serve(test_ctx(crate::daemon_state::new_shared(), Arc::new(AtomicBool::new(false)), cmd_tx));
        assert!(matches!(ureq::post(&format!("{base}/relayclear")).send_string(""), Err(ureq::Error::Status(503, _))), "no relay configured");
        // A real relay holding one punch for this server's competition (evt-1).
        let relay = Arc::new(loc_relay::relay::Relay::open_memory());
        let req = SyncRequest {
            gateway: 1,
            version: "x".into(),
            battery_pct: None,
            punches: vec![QueuedPunch { seq: 1, src: 10, rssi: None, age_ms: 0, hex: "01".into() }],
            frames: vec![],
            last_command: 0,
            epoch: None,
        };
        relay.sync("evt-1", req.clone(), 1_765_219_445_000).unwrap();
        relay.sync("other", req, 1_765_219_445_000).unwrap();
        let server = tiny_http::Server::http("127.0.0.1:0").unwrap();
        let addr = server.server_addr().to_ip().unwrap();
        let r2 = Arc::clone(&relay);
        std::thread::spawn(move || loc_relay::web::serve_on(server, r2));
        let (cmd_tx, _cmd_rx) = mpsc::channel::<String>();
        let mut ctx = test_ctx(crate::daemon_state::new_shared(), Arc::new(AtomicBool::new(false)), cmd_tx);
        ctx.relay_url = format!("http://{addr}");
        let base = serve(ctx);
        let body = ureq::post(&format!("{base}/relayclear")).send_string("").unwrap().into_string().unwrap();
        assert!(body.contains("\"punches\":1"), "{body}");
        assert_eq!(relay.clear_status("evt-1", 1_765_219_445_000).unwrap().punches, 0);
        assert_eq!(relay.clear_status("other", 1_765_219_445_000).unwrap().punches, 1, "only this competition's");
        let v: serde_json::Value = serde_json::from_str(&ureq::get(&format!("{base}/status.json")).call().unwrap().into_string().unwrap()).unwrap();
        assert_eq!(v["relay"], true);
    }

    #[test]
    fn gateway_actions() {
        let (cmd_tx, _cmd_rx) = mpsc::channel::<String>();
        let mut ctx = test_ctx(crate::daemon_state::new_shared(), Arc::new(AtomicBool::new(false)), cmd_tx);
        let hub = crate::gateways::GatewayHub::new("k".into());
        ctx.gateways = Some(Arc::clone(&hub));
        let base = serve(ctx);
        hub.sync("k", serde_json::from_str(&sync_body()).unwrap()).ok().unwrap();
        ureq::post(&format!("{base}/gatewayupdate")).send_form(&[("id", "1"), ("force", "1")]).unwrap();
        ureq::post(&format!("{base}/gatewayreboot")).send_form(&[("id", "1")]).unwrap();
        assert!(matches!(ureq::post(&format!("{base}/gatewayreboot")).send_form(&[("id", "x")]), Err(ureq::Error::Status(400, _))));
        let r = hub.sync("k", serde_json::from_str(&sync_body()).unwrap()).ok().unwrap();
        use loc_gateway_core::sync::GatewayCommand;
        assert_eq!(r.gateway, vec![GatewayCommand::Update { force: true }, GatewayCommand::Reboot]);
    }

    #[test]
    fn main_listener_busy_is_an_error() {
        // MeOS reads through this port: the program must stop (the container
        // restarts it) rather than keep acking punches nobody can fetch.
        let (cmd_tx, _cmd_rx) = mpsc::channel::<String>();
        let busy = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = busy.local_addr().unwrap().to_string();
        let r = spawn_servers(addr, None, test_ctx(crate::daemon_state::new_shared(), Arc::new(AtomicBool::new(true)), cmd_tx));
        assert!(r.is_err());
    }

    #[test]
    fn legacy_listener_busy_is_not_fatal() {
        let (cmd_tx, _cmd_rx) = mpsc::channel::<String>();
        let busy = TcpListener::bind("127.0.0.1:0").unwrap();
        let busy_addr = busy.local_addr().unwrap().to_string();
        let main = free_listen_addr();
        spawn_servers(main.clone(), Some(busy_addr), test_ctx(crate::daemon_state::new_shared(), Arc::new(AtomicBool::new(true)), cmd_tx)).unwrap();
        wait_up(&main);
        drop(busy);
    }

    fn serve(ctx: WebContext) -> String {
        let listen = free_listen_addr();
        spawn_server(listen.clone(), ctx);
        wait_up(&listen);
        format!("http://{listen}")
    }

    #[test]
    fn firmware_routes_serve_published_build() {
        let dir = firmware_dir("serve", true);
        let (cmd_tx, _cmd_rx) = mpsc::channel::<String>();
        let state = crate::daemon_state::new_shared();
        state.lock().unwrap().set_update(10, crate::daemon_state::UpdateState::Requested);
        let mut ctx = test_ctx(state, Arc::new(AtomicBool::new(true)), cmd_tx);
        ctx.firmware_dir = Some(dir.clone());
        let base = serve(ctx);
        let meta = ureq::get(&format!("{base}/firmware/esp32-node-proto")).call().unwrap().into_string().unwrap();
        assert_eq!(meta, format!("0.4.0+a1b2c3d4 5 {FW_SHA} proto\n"));
        let resp = ureq::get(&format!("{base}/firmware/esp32-node-proto.bin")).call().unwrap();
        assert_eq!(resp.header("Content-Length"), Some("5"));
        let mut body = Vec::new();
        std::io::Read::read_to_end(&mut resp.into_reader(), &mut body).unwrap();
        assert_eq!(body, b"\x01\x02abc");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    #[allow(clippy::result_large_err)] // ureq::Error in a test helper closure
    fn firmware_served_only_while_an_update_runs() {
        use crate::daemon_state::UpdateState;
        let dir = firmware_dir("gate", true);
        let state = crate::daemon_state::new_shared();
        let (cmd_tx, _cmd_rx) = mpsc::channel::<String>();
        let mut ctx = test_ctx(Arc::clone(&state), Arc::new(AtomicBool::new(true)), cmd_tx);
        ctx.firmware_dir = Some(dir.clone());
        let base = serve(ctx);
        let get = |route: &str| ureq::get(&format!("{base}/{route}")).call();
        // The image holds the Wi-Fi password: not served when nobody updates.
        assert!(matches!(get("firmware/esp32-node-proto.bin"), Err(ureq::Error::Status(404, _))));
        assert!(matches!(get("firmware/esp32-node-proto"), Err(ureq::Error::Status(404, _))));
        for running in [UpdateState::Requested, UpdateState::Acked, UpdateState::Checking, UpdateState::Downloading] {
            state.lock().unwrap().set_update(10, running);
            assert!(get("firmware/esp32-node-proto.bin").is_ok(), "{running:?}");
        }
        state.lock().unwrap().set_update(10, UpdateState::Updated);
        assert!(matches!(get("firmware/esp32-node-proto.bin"), Err(ureq::Error::Status(404, _))));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn status_answers_while_a_firmware_download_is_stuck() {
        let dir = firmware_dir("slow", false);
        let size = 16 * 1024 * 1024;
        std::fs::write(dir.join(crate::firmware::bin_file("proto")), vec![0u8; size]).unwrap();
        std::fs::write(dir.join(crate::firmware::version_file("proto")), format!("0.4.0+a {size} {FW_SHA} proto\n")).unwrap();
        let state = crate::daemon_state::new_shared();
        state.lock().unwrap().set_update(10, crate::daemon_state::UpdateState::Downloading);
        let (cmd_tx, _cmd_rx) = mpsc::channel::<String>();
        let mut ctx = test_ctx(state, Arc::new(AtomicBool::new(true)), cmd_tx);
        ctx.firmware_dir = Some(dir.clone());
        let base = serve(ctx);
        // A node that asked for the image and then stopped reading.
        let mut stuck = std::net::TcpStream::connect(base.trim_start_matches("http://")).unwrap();
        std::io::Write::write_all(&mut stuck, b"GET /firmware/esp32-node-proto.bin HTTP/1.1\r\nHost: x\r\n\r\n").unwrap();
        std::thread::sleep(Duration::from_millis(300));
        let started = std::time::Instant::now();
        let ok = ureq::get(&format!("{base}/status.json")).timeout(Duration::from_secs(3)).call().is_ok();
        assert!(ok && started.elapsed() < Duration::from_secs(3), "status.json blocked behind the download");
        drop(stuck);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    #[allow(clippy::result_large_err)] // ureq::Error in a test helper closure
    fn firmware_routes_per_board_and_unknown_404() {
        let dir = firmware_dir("boards", true);
        std::fs::write(dir.join(crate::firmware::bin_file("pcb-v1")), b"pcb").unwrap();
        std::fs::write(dir.join(crate::firmware::version_file("pcb-v1")), format!("0.4.0+b 3 {FW_SHA} pcb-v1\n")).unwrap();
        let state = crate::daemon_state::new_shared();
        state.lock().unwrap().set_update(10, crate::daemon_state::UpdateState::Requested);
        let (cmd_tx, _cmd_rx) = mpsc::channel::<String>();
        let mut ctx = test_ctx(state, Arc::new(AtomicBool::new(true)), cmd_tx);
        ctx.firmware_dir = Some(dir.clone());
        let base = serve(ctx);
        let get = |route: &str| ureq::get(&format!("{base}/{route}")).call();
        assert_eq!(get("firmware/esp32-node-pcb-v1").unwrap().into_string().unwrap(), format!("0.4.0+b 3 {FW_SHA} pcb-v1\n"));
        assert_eq!(get("firmware/esp32-node-pcb-v1.bin").unwrap().into_string().unwrap(), "pcb");
        for missing in ["firmware/esp32-node-x", "firmware/esp32-node-x.bin", "firmware/esp32-node", "firmware/esp32-node.bin"] {
            assert!(matches!(get(missing), Err(ureq::Error::Status(404, _))), "{missing}");
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn firmware_routes_404_without_build() {
        let dir = firmware_dir("empty", false);
        for fw in [Some(dir.clone()), None] {
            let (cmd_tx, _cmd_rx) = mpsc::channel::<String>();
            let mut ctx = test_ctx(crate::daemon_state::new_shared(), Arc::new(AtomicBool::new(true)), cmd_tx);
            ctx.firmware_dir = fw;
            let base = serve(ctx);
            for route in ["firmware/esp32-node-proto", "firmware/esp32-node-proto.bin"] {
                assert!(matches!(ureq::get(&format!("{base}/{route}")).call(), Err(ureq::Error::Status(404, _))), "{route}");
            }
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn status_json_firmware_field() {
        let dir = firmware_dir("status", true);
        let (cmd_tx, _cmd_rx) = mpsc::channel::<String>();
        let mut ctx = test_ctx(crate::daemon_state::new_shared(), Arc::new(AtomicBool::new(true)), cmd_tx);
        ctx.firmware_dir = Some(dir.clone());
        let v: serde_json::Value = serde_json::to_value(build_status(&ctx)).unwrap();
        assert_eq!(v["firmware"], serde_json::json!({"proto": {"version": "0.4.0+a1b2c3d4"}, "pcb-v1": null}));
        ctx.firmware_dir = None;
        let v: serde_json::Value = serde_json::to_value(build_status(&ctx)).unwrap();
        assert_eq!(v["firmware"], serde_json::json!({"proto": null, "pcb-v1": null}), "{v}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn status_json_node_update_field() {
        let state = crate::daemon_state::new_shared();
        state.lock().unwrap().record_heartbeat(10, None, None, None);
        let (cmd_tx, _cmd_rx) = mpsc::channel::<String>();
        let ctx = test_ctx(Arc::clone(&state), Arc::new(AtomicBool::new(true)), cmd_tx);
        let v: serde_json::Value = serde_json::to_value(build_status(&ctx)).unwrap();
        assert!(v["nodes"][0]["update"].is_null());
        state.lock().unwrap().record_ota(10, &crate::protocol::OtaProgress::Downloading("0.4.1+x".into()));
        let v: serde_json::Value = serde_json::to_value(build_status(&ctx)).unwrap();
        let u = &v["nodes"][0]["update"];
        assert_eq!(u["state"], "downloading");
        assert_eq!(u["target_version"], "0.4.1+x");
        assert!(u["detail"].is_null());
        assert!(u["secs_ago"].is_u64());
    }

    #[test]
    fn update_route_sends_command() {
        let state = crate::daemon_state::new_shared();
        state.lock().unwrap().record_heartbeat(10, None, None, None);
        let (cmd_tx, cmd_rx) = mpsc::channel::<String>();
        let base = serve(test_ctx(state, Arc::new(AtomicBool::new(true)), cmd_tx));
        for (body, want) in [("addr=10", "UPDATE 10"), ("addr=10&force=1", "UPDATE 10 force"), ("addr=all", "UPDATE all")] {
            ureq::post(&format!("{base}/update")).send_string(body).unwrap();
            assert_eq!(cmd_rx.recv_timeout(Duration::from_secs(2)).unwrap(), want);
        }
    }

    #[test]
    fn update_route_rejects() {
        let (cmd_tx, cmd_rx) = mpsc::channel::<String>();
        let base = serve(test_ctx(crate::daemon_state::new_shared(), Arc::new(AtomicBool::new(true)), cmd_tx));
        assert!(matches!(ureq::post(&format!("{base}/update")).send_string("addr=x"), Err(ureq::Error::Status(400, _))));
        match ureq::post(&format!("{base}/update")).send_string("addr=all") {
            Err(ureq::Error::Status(400, r)) => assert_eq!(r.into_string().unwrap(), "no known nodes"),
            other => panic!("expected 400, got {other:?}"),
        }
        assert!(cmd_rx.try_recv().is_err(), "nothing may be sent");
    }

    #[test]
    fn query_routes_reach_the_daemon() {
        let state = crate::daemon_state::new_shared();
        let (cmd_tx, cmd_rx) = mpsc::channel::<String>();
        let listen = free_listen_addr();
        spawn_server(listen.clone(), test_ctx(state, Arc::new(AtomicBool::new(true)), cmd_tx));
        let base = format!("http://{listen}");
        let deadline = std::time::Instant::now() + Duration::from_secs(2);
        while ureq::get(&format!("{base}/status.json")).call().is_err() {
            assert!(std::time::Instant::now() < deadline, "server never came up");
            std::thread::sleep(Duration::from_millis(20));
        }
        for (route, body, want) in [
            ("askconfig", "addr=10", "CFGQUERY 10"),
            ("askstatus", "addr=10", "STATQUERY 10"),
            ("ping", "path=10%2C12", "PING 10,12"),
            ("reboot", "addr=10", "REBOOT 10"),
        ] {
            ureq::post(&format!("{base}/{route}")).send_string(body).unwrap();
            assert_eq!(cmd_rx.recv_timeout(Duration::from_secs(2)).unwrap(), want);
        }
        assert!(matches!(ureq::post(&format!("{base}/ping")).send_string("path=x"), Err(ureq::Error::Status(400, _))));
    }

    #[test]
    fn status_reports_node_and_base_station_temperatures() {
        let dir = std::env::temp_dir().join(format!("thermal-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let thermal = dir.join("temp");
        std::fs::write(&thermal, "45123\n").unwrap();

        let state = crate::daemon_state::new_shared();
        state.lock().unwrap().record_heartbeat(10, None, None, None);
        state.lock().unwrap().record_temps(10, Some(41), Some(-3));
        let (cmd_tx, _cmd_rx) = mpsc::channel::<String>();
        let mut ctx = test_ctx(state, Arc::new(AtomicBool::new(true)), cmd_tx);
        ctx.thermal_path = Some(thermal.clone());
        let v: serde_json::Value = serde_json::to_value(build_status(&ctx)).unwrap();
        assert_eq!(v["base_temp_c"], 45.1);
        assert_eq!(v["nodes"][0]["chip_temp_c"], 41);
        assert_eq!(v["nodes"][0]["battery_temp_c"], -3);

        ctx.thermal_path = Some(dir.join("missing"));
        let v: serde_json::Value = serde_json::to_value(build_status(&ctx)).unwrap();
        assert!(v["base_temp_c"].is_null());
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Real spawn_server() against real HTTP requests: confirms node data
    /// recorded via daemon_state actually surfaces through /status.json,
    /// and that /testpunch really drives the command channel run_daemon_loop
    /// reads TESTPUNCH from — not just that this all compiles.
    #[test]
    fn test_status_json_and_testpunch_against_real_server() {
        let state = crate::daemon_state::new_shared();
        state.lock().unwrap().record_heartbeat(10, Some((77, 3850)), Some(true), Some(-72));
        state.lock().unwrap().record_version(10, "0.1.0+deadbeef".to_string());
        state.lock().unwrap().push_log("RX 10 -80 HB 77 3850".to_string());

        let radio_ready = Arc::new(AtomicBool::new(true));
        let (cmd_tx, cmd_rx) = mpsc::channel::<String>();
        let listen = free_listen_addr();

        spawn_server(listen.clone(), test_ctx(Arc::clone(&state), radio_ready, cmd_tx));

        let deadline = std::time::Instant::now() + Duration::from_secs(2);
        let json = loop {
            match ureq::get(&format!("http://{listen}/status.json")).call() {
                Ok(resp) => break resp.into_string().unwrap(),
                Err(_) if std::time::Instant::now() < deadline => std::thread::sleep(Duration::from_millis(20)),
                Err(e) => panic!("web dashboard never came up: {e}"),
            }
        };
        assert!(json.contains("\"addr\": 10"), "status.json was: {json}");
        assert!(json.contains("\"battery_pct\": 77"), "status.json was: {json}");
        assert!(json.contains("\"si_present\": true"), "status.json was: {json}");
        assert!(json.contains("\"radio_ready\": true"), "status.json was: {json}");
        assert!(json.contains("\"last_rssi\": -72"), "status.json was: {json}");
        assert!(json.contains("\"last_heard_secs_ago\": 0"), "status.json was: {json}");
        assert!(json.contains("\"heartbeat_interval_secs\": 60"), "status.json was: {json}");
        assert!(json.contains("\"config\": null"), "status.json was: {json}");
        assert!(json.contains("\"pings\": []"), "status.json was: {json}");
        assert!(json.contains("\"reboot\": null"), "status.json was: {json}");
        assert!(
            json.contains(&format!("\"version\": \"{}\"", crate::version::VERSION)),
            "status.json was: {json}"
        );
        assert!(json.contains("\"version\": \"0.1.0+deadbeef\""), "status.json was: {json}");

        let html = ureq::get(&format!("http://{listen}/")).call().unwrap().into_string().unwrap();
        // The page is static and renders node data from /status.json
        // (asserted above), so here it just has to be the page.
        assert_eq!(html, PAGE_HTML);
        assert!(json.contains("RX 10 -80 HB 77 3850"), "status.json was: {json}");

        ureq::post(&format!("http://{listen}/testpunch"))
            .send_string("card_id=555&station=9&time_s=1234")
            .unwrap();
        let cmd = cmd_rx.recv_timeout(Duration::from_secs(2)).expect("testpunch never reached the command channel");
        assert_eq!(cmd, "TESTPUNCH 555 9 1234");
    }

    /// The three endpoints lora-tui's HttpRadio relies on for everything
    /// besides status polling and test punches: confirms each forwards the
    /// exact command-channel line run_daemon_loop's cmd_rx match (backend.rs)
    /// already parses, and that log entries carry a seq number a polling
    /// client can diff against.
    #[test]
    fn test_send_setdest_cmd_endpoints_drive_command_channel() {
        let state = crate::daemon_state::new_shared();
        state.lock().unwrap().push_log("first".to_string());
        state.lock().unwrap().push_log("second".to_string());

        let radio_ready = Arc::new(AtomicBool::new(true));
        let (cmd_tx, cmd_rx) = mpsc::channel::<String>();
        let listen = free_listen_addr();
        spawn_server(listen.clone(), test_ctx(Arc::clone(&state), radio_ready, cmd_tx));

        let deadline = std::time::Instant::now() + Duration::from_secs(2);
        let json = loop {
            match ureq::get(&format!("http://{listen}/status.json")).call() {
                Ok(resp) => break resp.into_string().unwrap(),
                Err(_) if std::time::Instant::now() < deadline => std::thread::sleep(Duration::from_millis(20)),
                Err(e) => panic!("web dashboard never came up: {e}"),
            }
        };
        assert!(json.contains("\"seq\": 1") && json.contains("\"seq\": 2"), "status.json was: {json}");

        ureq::post(&format!("http://{listen}/send")).send_string("PUNCH 5 123456 31:100").unwrap();
        assert_eq!(cmd_rx.recv_timeout(Duration::from_secs(2)).unwrap(), "SEND PUNCH 5 123456 31:100");

        ureq::post(&format!("http://{listen}/setdest")).send_string("dest=7").unwrap();
        assert_eq!(cmd_rx.recv_timeout(Duration::from_secs(2)).unwrap(), "SET_DEST 7");

        ureq::post(&format!("http://{listen}/cmd")).send_string("target=5&heartbeat_interval_secs=60").unwrap();
        assert_eq!(cmd_rx.recv_timeout(Duration::from_secs(2)).unwrap(), "CMD 5 60");

        ureq::post(&format!("http://{listen}/queryversion")).send_string("target=10").unwrap();
        assert_eq!(cmd_rx.recv_timeout(Duration::from_secs(2)).unwrap(), "QUERYVERSION 10");
    }

    /// /setcfg is the generic counterpart to /cmd for any Setting (see
    /// protocol.rs) — a valid target+setting reaches the command channel
    /// exactly as SETCFG's own parser expects, and an unrecognized setting
    /// key 400s immediately rather than silently vanishing.
    #[test]
    fn test_setcfg_endpoint_drives_command_channel_and_rejects_bad_setting() {
        let state = crate::daemon_state::new_shared();
        let radio_ready = Arc::new(AtomicBool::new(true));
        let (cmd_tx, cmd_rx) = mpsc::channel::<String>();
        let listen = free_listen_addr();
        spawn_server(listen.clone(), test_ctx(state, radio_ready, cmd_tx));
        wait_up(&listen);

        ureq::post(&format!("http://{listen}/setcfg")).send_string("target=10&setting=sf=11").unwrap();
        assert_eq!(cmd_rx.recv_timeout(Duration::from_secs(2)).unwrap(), "SETCFG 10 sf=11");

        let bad = ureq::post(&format!("http://{listen}/setcfg")).send_string("target=10&setting=nonsense=1");
        assert_eq!(bad.unwrap_err().into_response().unwrap().status(), 400);
        assert!(cmd_rx.recv_timeout(Duration::from_millis(200)).is_err(), "an unrecognized setting must not reach the command channel");
    }

    /// /sendbin is the byte-safe counterpart to /send (see HttpRadio::send
    /// in backend.rs) — a hex body round-trips into a `SENDBIN <hex>`
    /// command line unchanged, and a malformed body is rejected with 400
    /// before it ever reaches the command channel.
    #[test]
    fn test_sendbin_endpoint_drives_command_channel_and_rejects_bad_hex() {
        let state = crate::daemon_state::new_shared();
        let radio_ready = Arc::new(AtomicBool::new(true));
        let (cmd_tx, cmd_rx) = mpsc::channel::<String>();
        let listen = free_listen_addr();
        spawn_server(listen.clone(), test_ctx(state, radio_ready, cmd_tx));
        wait_up(&listen);

        let resp = ureq::post(&format!("http://{listen}/sendbin")).send_string("0102ff").unwrap();
        assert_eq!(resp.status(), 200);
        assert_eq!(cmd_rx.recv_timeout(Duration::from_secs(2)).unwrap(), "SENDBIN 0102ff");

        let bad = ureq::post(&format!("http://{listen}/sendbin")).send_string("not hex");
        assert_eq!(bad.unwrap_err().into_response().unwrap().status(), 400);
        assert!(cmd_rx.recv_timeout(Duration::from_millis(200)).is_err(), "invalid hex must not reach the command channel");
    }

    /// /setcompetitionid writes straight to the shared value (not via
    /// cmd_tx like the endpoints above) — confirms a real POST actually
    /// changes what /status.json reports immediately after, and that an
    /// empty value is rejected rather than silently accepted (an empty
    /// competition_id could never match anything roc-server checks against,
    /// so accepting it would just mean every future push/poll starts
    /// failing until someone notices).
    #[test]
    fn test_setcompetitionid_endpoint_changes_live_value() {
        let state = crate::daemon_state::new_shared();
        let radio_ready = Arc::new(AtomicBool::new(true));
        let (cmd_tx, _cmd_rx) = mpsc::channel::<String>();
        let listen = free_listen_addr();
        let competition_id = Arc::new(std::sync::Mutex::new("evt-1".to_string()));
        let mut ctx = test_ctx(state, radio_ready, cmd_tx);
        ctx.competition_id = Arc::clone(&competition_id);
        spawn_server(listen.clone(), ctx);
        let base_url = format!("http://{listen}");

        let deadline = std::time::Instant::now() + Duration::from_secs(2);
        loop {
            match ureq::get(&format!("{base_url}/status.json")).call() {
                Ok(resp) => {
                    assert!(resp.into_string().unwrap().contains("\"competition_id\": \"evt-1\""));
                    break;
                }
                Err(_) if std::time::Instant::now() < deadline => std::thread::sleep(Duration::from_millis(20)),
                Err(e) => panic!("web dashboard never came up: {e}"),
            }
        }

        let resp = ureq::post(&format!("{base_url}/setcompetitionid")).send_string("competition_id=evt-2").unwrap();
        assert_eq!(resp.status(), 200);
        assert_eq!(*competition_id.lock().unwrap(), "evt-2");
        let json = ureq::get(&format!("{base_url}/status.json")).call().unwrap().into_string().unwrap();
        assert!(json.contains("\"competition_id\": \"evt-2\""), "status.json was: {json}");

        let empty = ureq::post(&format!("{base_url}/setcompetitionid")).send_string("competition_id=");
        assert_eq!(empty.unwrap_err().into_response().unwrap().status(), 400);
        assert_eq!(*competition_id.lock().unwrap(), "evt-2", "empty value should not have overwritten the real one");
    }


    /// If the daemon loop's receiver is gone (it panicked or exited), a
    /// command send truly failed — every command endpoint must report that
    /// as a 503, not silently answer "ok" as if the command had gone
    /// through (see command_channel_down's doc comment).
    #[test]
    fn test_command_endpoints_503_when_command_channel_receiver_is_gone() {
        let state = crate::daemon_state::new_shared();
        let radio_ready = Arc::new(AtomicBool::new(true));
        let (cmd_tx, cmd_rx) = mpsc::channel::<String>();
        drop(cmd_rx); // simulates the daemon loop having died
        let listen = free_listen_addr();
        spawn_server(listen.clone(), test_ctx(state, radio_ready, cmd_tx));

        let deadline = std::time::Instant::now() + Duration::from_secs(2);
        loop {
            match ureq::get(&format!("http://{listen}/status.json")).call() {
                Ok(_) => break,
                Err(_) if std::time::Instant::now() < deadline => std::thread::sleep(Duration::from_millis(20)),
                Err(e) => panic!("web dashboard never came up: {e}"),
            }
        }

        for (path, body) in [
            ("/send", "PUNCH 5 123456 31:100".to_string()),
            ("/setdest", "dest=7".to_string()),
            ("/cmd", "target=5&heartbeat_interval_secs=60".to_string()),
            ("/testpunch", "card_id=1&station=2&time_s=3".to_string()),
        ] {
            match ureq::post(&format!("http://{listen}{path}")).send_string(&body) {
                Err(ureq::Error::Status(503, _)) => {}
                other => panic!("{path} did not 503 with a dead command channel: {other:?}"),
            }
        }
    }
}
