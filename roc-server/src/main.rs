mod activity;
mod mip;
mod roc;
mod store;
mod version;

use anyhow::Result;
use clap::Parser;
use serde::{Deserialize, Serialize};
use std::sync::{Arc, Mutex};
use tiny_http::{Header, Method, Response, Server};

use activity::SharedActivity;
use store::Store;

#[derive(Parser, Debug)]
#[command(name = "roc-server", about = "MIP/ROC output server for buffered LoRa punches")]
struct Args {
    /// Address:port to listen on.
    #[arg(long, env = "ROC_SERVER_LISTEN", default_value = "0.0.0.0:8080")]
    listen: String,

    /// Path to this server's own SQLite punch log.
    #[arg(long, env = "ROC_SERVER_DB", default_value = "/var/lib/roc-server/punches.db")]
    db: String,

    /// lora-server's health-check URL (e.g. http://100.x.y.z:8081/health).
    /// If unset, this server doesn't check lora-server's reachability at all
    /// (it still serves its own /health regardless).
    #[arg(long, env = "ROC_SERVER_LORA_HEALTH_URL")]
    lora_health_url: Option<String>,

    /// The competition monitor's address, linked from the status page.
    #[arg(long, env = "ROC_SERVER_DASHBOARD_URL")]
    dashboard_url: Option<String>,

    /// How often to check lora-server's health endpoint, in seconds.
    #[arg(long, env = "ROC_SERVER_HEALTH_CHECK_INTERVAL_SECS", default_value_t = 30)]
    health_check_interval_secs: u64,

    /// The current competition's ID. Mandatory — every /mip request (a
    /// "competition" header), /roc request (a "unitId" query param), and
    /// /punches push from lora-server (a body field) must name exactly this
    /// value or gets rejected (403). Verified against the real MEOS source
    /// (onlineinput.cpp's OnlineInput::process): MEOS always sends one on
    /// both protocols, this server just didn't check it until now.
    ///
    /// This is what actually stops punches from a *previous* competition
    /// (still sitting in this server's SQLite store — the data volume
    /// persists across redeploys/restarts by design) from being served to a
    /// *new* one reusing the same server: every stored punch is tagged with
    /// whichever competition_id was configured when it was pushed, and
    /// `/mip`/`/roc` only ever return punches matching the currently
    /// configured value — a plain `lastId`/cursor check alone can't do this,
    /// since a fresh MEOS Online Input setup naturally starts from
    /// `lastId=0` and would otherwise happily receive every punch this
    /// server has ever stored, from any event. An old deployment's punches
    /// (recorded before this column existed) get backfilled to an empty
    /// string on migration — see store.rs — which can never match a real,
    /// non-empty competition_id, so they're naturally excluded going
    /// forward without needing to manually wipe anything.
    ///
    /// Deliberately mandatory, not optional: an operator forgetting to set
    /// this for a new event is exactly the failure mode this exists to
    /// prevent, so there's no "unconfigured = accept anything" fallback to
    /// silently reintroduce it.
    #[arg(long, env = "ROC_SERVER_COMPETITION_ID")]
    competition_id: String,
}

/// Mirrors lora-server's own health-check thread (lora-server/src/
/// health.rs) — see docs/protocols/lora_online_control_protocol.md,
/// "Network Identification" for the sibling design note on why this stays
/// a plain reachability check, not anything more elaborate. Logs only on
/// state changes so a healthy link doesn't spam the log every interval.
fn spawn_health_checker(lora_health_url: String, interval: std::time::Duration) {
    std::thread::Builder::new()
        .name("lora-health-check".into())
        .spawn(move || {
            let mut last_reachable: Option<bool> = None;
            loop {
                let reachable = ureq::get(&lora_health_url)
                    .timeout(std::time::Duration::from_secs(5))
                    .call()
                    .is_ok();

                if last_reachable != Some(reachable) {
                    if reachable {
                        log::info!("lora-server reachable at {}", lora_health_url);
                    } else {
                        log::warn!("lora-server unreachable at {}", lora_health_url);
                    }
                    last_reachable = Some(reachable);
                }

                std::thread::sleep(interval);
            }
        })
        .expect("failed to spawn lora-server health-check thread");
}

#[derive(Deserialize)]
struct PunchPush {
    card_id: u32,
    station: u8,
    time_s: u32,
    #[allow(dead_code)]
    source: String,
    /// lora-server's own currently-configured competition ID (see its
    /// --competition-id) — checked against this server's own configured
    /// value in handle_punches, so a mismatch between the two servers'
    /// configuration is a loud rejection, not silently-stored wrong data.
    competition_id: String,
}

fn main() -> Result<()> {
    env_logger::Builder::from_env(env_logger::Env::default().default_filter_or("info"))
        .target(env_logger::Target::Stderr)
        .format_timestamp(None)
        .init();

    let args = Args::parse();
    log::info!("roc-server {} starting", version::VERSION);

    if let Some(parent) = std::path::Path::new(&args.db).parent() {
        std::fs::create_dir_all(parent).ok();
    }
    let store = Arc::new(Store::open(&args.db)?);
    let activity = activity::new_shared();

    if let Some(lora_health_url) = args.lora_health_url.clone() {
        spawn_health_checker(lora_health_url, std::time::Duration::from_secs(args.health_check_interval_secs));
    }

    let competition_id = initial_competition_id(&store, &args.competition_id);
    log::info!("competition id {competition_id:?}");
    run_server(&args.listen, store, activity, args.lora_health_url, competition_id, args.dashboard_url)
}

/// The actual request-serving loop, pulled out of main() so real end-to-end
/// tests can spawn it on a background thread and make genuine HTTP requests
/// against it — same pattern as lora-server/src/web.rs::spawn_server, which
/// this project leans on throughout rather than testing handlers against
/// hand-built request/response values.
fn run_server(
    listen: &str, store: Arc<Store>, activity: SharedActivity,
    lora_health_url: Option<String>, competition_id: String, dashboard_url: Option<String>,
) -> Result<()> {
    log::info!("roc-server listening on {}", listen);
    let competition_id = Mutex::new(competition_id);
    let server = Server::http(listen).map_err(|e| anyhow::anyhow!("{e}"))?;

    for mut request in server.incoming_requests() {
        let method = request.method().clone();
        let url = request.url().to_string();
        let path = url.split('?').next().unwrap_or("").to_string();

        // Changeable at runtime (POST /setcompetitionid), so read per request.
        let current_id = competition_id.lock().unwrap().clone();
        let competition_id_now = &current_id;
        let response = match (&method, path.as_str()) {
            (Method::Post, "/setcompetitionid") => handle_set_competition_id(&mut request, &store, &activity, &competition_id),
            (Method::Post, "/punches") => handle_punches(&mut request, &store, &activity, competition_id_now),
            (Method::Post, "/clearcompetition") => handle_clear_competition(&mut request, &store, &activity),
            (Method::Get, "/mip") => handle_mip(&request, &url, &store, &activity, competition_id_now),
            (Method::Get, "/roc") => handle_roc(&url, &store, &activity, competition_id_now),
            (Method::Get, "/health") => text_response(200, "ok"),
            (Method::Get, "/") => Response::from_string(PAGE_HTML)
                .with_header(Header::from_bytes(&b"Content-Type"[..], &b"text/html; charset=utf-8"[..]).unwrap()),
            (Method::Get, "/status.json") => {
                handle_status_json(&activity, &lora_health_url, &store, competition_id_now, &dashboard_url)
            }
            _ => text_response(404, "not found"),
        };

        if let Err(e) = request.respond(response) {
            log::warn!("failed to send response: {e}");
        }
    }

    Ok(())
}

fn text_response(status: u16, body: &str) -> Response<std::io::Cursor<Vec<u8>>> {
    Response::from_string(body).with_status_code(status)
}

fn xml_response(body: String) -> Response<std::io::Cursor<Vec<u8>>> {
    let header = Header::from_bytes(&b"Content-Type"[..], &b"application/xml; charset=utf-8"[..]).unwrap();
    Response::from_string(body).with_header(header)
}

fn handle_punches(
    request: &mut tiny_http::Request, store: &Store, activity: &SharedActivity, expected_competition_id: &str,
) -> Response<std::io::Cursor<Vec<u8>>> {
    let mut body = String::new();
    if let Err(e) = request.as_reader().read_to_string(&mut body) {
        log::warn!("failed to read /punches body: {e}");
        return text_response(400, "bad request");
    }

    let punch: PunchPush = match serde_json::from_str(&body) {
        Ok(p) => p,
        Err(e) => {
            log::warn!("invalid /punches payload: {e}");
            return text_response(400, "invalid json");
        }
    };

    // Catches lora-server and roc-server being configured with two
    // different competition IDs — a real misconfiguration this rejects
    // loudly (and visibly, via the activity log) rather than silently
    // storing punches tagged with the wrong ID.
    if punch.competition_id != expected_competition_id {
        log::warn!(
            "/punches push rejected: competition id {:?} doesn't match {:?}",
            punch.competition_id, expected_competition_id
        );
        activity.lock().unwrap().push_log(format!(
            "PUNCH rejected: competition id {:?} doesn't match this server's {:?}",
            punch.competition_id, expected_competition_id
        ));
        return text_response(403, "wrong competition id");
    }

    match store.record(punch.card_id, punch.station, punch.time_s, &punch.source, &punch.competition_id) {
        Ok(id) => {
            log::info!("recorded punch id={id} card={} station={}", punch.card_id, punch.station);
            let mut a = activity.lock().unwrap();
            a.record_source(&punch.source);
            a.push_log(format!(
                "PUNCH id={id} card={} station={} source={}", punch.card_id, punch.station, punch.source
            ));
            text_response(200, "ok")
        }
        Err(e) => {
            log::error!("failed to record punch: {e}");
            text_response(500, "internal error")
        }
    }
}

/// Decodes one URL-encoded value ('+' = space, %XX = byte).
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

/// Settings-table key for the competition ID saved from the page.
const KEY_COMPETITION_ID: &str = "competition_id";

/// The saved competition ID if one was ever set from the page, else the
/// env/CLI value — so a change made on the page survives a restart.
fn initial_competition_id(store: &Store, from_args: &str) -> String {
    match store.get_setting(KEY_COMPETITION_ID) {
        Ok(Some(saved)) if !saved.trim().is_empty() => saved,
        Ok(_) => from_args.to_string(),
        Err(e) => {
            log::error!("failed to read the saved competition ID, using ROC_SERVER_COMPETITION_ID: {e}");
            from_args.to_string()
        }
    }
}

/// POST /setcompetitionid (form `competition_id`): saves, then applies.
/// POST /clearcompetition (form `competition_id`, `confirm`): deletes that
/// competition's stored punches when `confirm` repeats the ID exactly (the
/// pages ask the operator to type it). 200 `{"deleted": n}`, 400 otherwise.
fn handle_clear_competition(
    request: &mut tiny_http::Request, store: &Store, activity: &SharedActivity,
) -> Response<std::io::Cursor<Vec<u8>>> {
    let mut body = String::new();
    let _ = request.as_reader().read_to_string(&mut body);
    let field = |name: &str| {
        body.split('&')
            .filter_map(|kv| kv.split_once('='))
            .find(|(k, _)| *k == name)
            .map(|(_, v)| url_decode(v).trim().to_string())
    };
    let (id, confirm) = (field("competition_id").unwrap_or_default(), field("confirm"));
    if id.is_empty() {
        return text_response(400, "missing/empty competition_id");
    }
    if confirm.as_deref() != Some(id.as_str()) {
        return text_response(400, "type the competition ID to confirm");
    }
    match store.clear_competition(&id) {
        Ok(n) => {
            log::warn!("cleared {n} punch(es) of competition {id:?}");
            activity.lock().unwrap().push_log(format!("cleared {n} punch(es) of competition {id:?}"));
            Response::from_string(format!("{{\"deleted\": {n}}}"))
                .with_header(Header::from_bytes(&b"Content-Type"[..], &b"application/json"[..]).unwrap())
        }
        Err(e) => {
            log::error!("clearing competition {id:?} failed: {e}");
            text_response(500, &format!("failed to clear: {e}"))
        }
    }
}

fn handle_set_competition_id(
    request: &mut tiny_http::Request, store: &Store, activity: &SharedActivity, competition_id: &Mutex<String>,
) -> Response<std::io::Cursor<Vec<u8>>> {
    let mut body = String::new();
    let _ = request.as_reader().read_to_string(&mut body);
    let value = body
        .split('&')
        .filter_map(|kv| kv.split_once('='))
        .find(|(k, _)| *k == "competition_id")
        .map(|(_, v)| url_decode(v).trim().to_string())
        .unwrap_or_default();
    if value.is_empty() {
        return text_response(400, "missing/empty competition_id");
    }
    if let Err(e) = store.set_setting(KEY_COMPETITION_ID, &value) {
        log::error!("failed to save competition ID: {e}");
        return text_response(500, &format!("failed to save: {e}"));
    }
    let old = std::mem::replace(&mut *competition_id.lock().unwrap(), value.clone());
    log::info!("competition id changed from {old:?} to {value:?}");
    activity.lock().unwrap().push_log(format!("competition ID changed to {value:?}"));
    Response::from_string("")
        .with_status_code(303)
        .with_header(Header::from_bytes(&b"Location"[..], &b"/"[..]).unwrap())
}

fn query_param(url: &str, key: &str) -> Option<String> {
    let (_, query) = url.split_once('?')?;
    for pair in query.split('&') {
        if let Some((k, v)) = pair.split_once('=') {
            if k == key {
                return Some(url_decode(v));
            }
        }
    }
    None
}

fn last_id_from_request(request: &tiny_http::Request, url: &str) -> i64 {
    request
        .headers()
        .iter()
        .find(|h| h.field.as_str().as_str().eq_ignore_ascii_case("LastId"))
        .and_then(|h| h.value.as_str().parse().ok())
        .or_else(|| query_param(url, "lastid").and_then(|v| v.parse().ok()))
        .unwrap_or(0)
}

/// MEOS sends this as a `competition` header on every /mip request
/// (`key.emplace_back(L"competition", sanitizeId(cmpId));` in
/// OnlineInput::process, onlineinput.cpp) — confirmed against the real
/// source, not assumed.
fn competition_id_from_mip_request(request: &tiny_http::Request) -> Option<String> {
    request
        .headers()
        .iter()
        .find(|h| h.field.as_str().as_str().eq_ignore_ascii_case("competition"))
        .map(|h| h.value.as_str().to_string())
}

/// MEOS sends this as a `unitId` query param on every /roc request
/// (`q = L"?unitId=" + ... ` in the same function) — same source, same
/// verification.
fn competition_id_from_roc_request(url: &str) -> Option<String> {
    query_param(url, "unitId")
}

/// Mandatory exact match — no "unconfigured, accept anything" bypass, since
/// an operator forgetting to set this is exactly the failure mode it exists
/// to prevent (see Args::competition_id's doc comment).
fn competition_id_ok(expected: &str, actual: Option<&str>) -> bool {
    actual == Some(expected)
}

fn handle_mip(
    request: &tiny_http::Request, url: &str, store: &Store, activity: &SharedActivity,
    expected_competition_id: &str,
) -> Response<std::io::Cursor<Vec<u8>>> {
    let actual_competition_id = competition_id_from_mip_request(request);
    if !competition_id_ok(expected_competition_id, actual_competition_id.as_deref()) {
        log::warn!("/mip request rejected: competition id {:?} doesn't match", actual_competition_id);
        let mut a = activity.lock().unwrap();
        a.push_log(format!("MIP poll rejected: competition id {:?}", actual_competition_id));
        a.record_rejected(actual_competition_id.unwrap_or_default());
        drop(a);
        return text_response(403, "wrong competition id");
    }
    let last_id = last_id_from_request(request, url);
    activity.lock().unwrap().record_poll("mip", last_id);
    match store.since(last_id, expected_competition_id) {
        Ok(punches) => {
            let new_last_id = punches.last().map(|p| p.id).unwrap_or(last_id);
            activity.lock().unwrap().push_log(format!("MIP poll lastid={last_id} -> {} punch(es)", punches.len()));
            xml_response(mip::render_mip_xml(new_last_id, &punches))
        }
        Err(e) => {
            log::error!("failed to query store for /mip: {e}");
            text_response(500, "internal error")
        }
    }
}

fn handle_roc(
    url: &str, store: &Store, activity: &SharedActivity, expected_competition_id: &str,
) -> Response<std::io::Cursor<Vec<u8>>> {
    let actual_competition_id = competition_id_from_roc_request(url);
    if !competition_id_ok(expected_competition_id, actual_competition_id.as_deref()) {
        log::warn!("/roc request rejected: competition id {:?} doesn't match", actual_competition_id);
        let mut a = activity.lock().unwrap();
        a.push_log(format!("ROC poll rejected: competition id {:?}", actual_competition_id));
        a.record_rejected(actual_competition_id.unwrap_or_default());
        drop(a);
        return text_response(403, "wrong competition id");
    }
    let last_id: i64 = query_param(url, "lastId").and_then(|v| v.parse().ok()).unwrap_or(0);
    activity.lock().unwrap().record_poll("roc", last_id);
    match store.since(last_id, expected_competition_id) {
        Ok(punches) => {
            let date = match store.today() {
                Ok(d) => d,
                Err(e) => {
                    log::error!("failed to get today's date for /roc: {e}");
                    return text_response(500, "internal error");
                }
            };
            activity.lock().unwrap().push_log(format!("ROC poll lastId={last_id} -> {} punch(es)", punches.len()));
            text_response(200, &roc::render_roc_text(&punches, &date))
        }
        Err(e) => {
            log::error!("failed to query store for /roc: {e}");
            text_response(500, "internal error")
        }
    }
}

#[derive(Serialize)]
struct SourceView {
    source: String,
    last_seen_secs_ago: Option<u64>,
    punch_count: u64,
}

#[derive(Serialize)]
struct DashboardView {
    /// `<semver>+<git-sha>[.dirty]` — see version.rs. Lets an operator (or a
    /// deploy script) confirm a redeploy actually took by comparing this
    /// against the commit they just pushed, without SSHing in.
    version: &'static str,
    lora_reachable: Option<bool>,
    sources: Vec<SourceView>,
    log: Vec<String>,
    /// The competition ID this server serves.
    competition_id: String,
    meos: MeosView,
    store: StoreView,
    /// The newest punches of this competition, newest first.
    recent_punches: Vec<RecentPunchView>,
    /// The competition monitor's address, if configured.
    dashboard_url: Option<String>,
    /// Every competition ID with stored punches, newest activity first.
    competitions: Vec<store::CompetitionSummary>,
}

#[derive(Serialize, Default)]
struct MeosView {
    last_poll_secs_ago: Option<u64>,
    /// "roc" | "mip"
    protocol: Option<&'static str>,
    last_poll_last_id: Option<i64>,
    last_rejected_secs_ago: Option<u64>,
    last_rejected_competition_id: Option<String>,
}

#[derive(Serialize, Default)]
struct StoreView {
    latest_id: Option<i64>,
    /// Punches MeOS hasn't fetched yet; null until MeOS has polled since
    /// this server started (see activity::unfetched_summary).
    unfetched: Option<usize>,
    oldest_unfetched_secs_ago: Option<u64>,
}

#[derive(Serialize)]
struct RecentPunchView {
    id: i64,
    card: u32,
    station: u8,
    time_s: u32,
    source: String,
    received_secs_ago: u64,
    /// MeOS has polled past this punch's id.
    fetched: bool,
}

const RECENT_PUNCHES: usize = 30;

fn unix_secs_ago(unix: i64) -> u64 {
    let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap_or_default().as_secs() as i64;
    (now - unix).max(0) as u64
}

fn secs_ago(t: std::time::SystemTime) -> u64 {
    std::time::SystemTime::now().duration_since(t).unwrap_or_default().as_secs()
}

fn build_dashboard(
    activity: &SharedActivity, lora_health_url: &Option<String>, store: &Store, competition_id: &str,
) -> DashboardView {
    let guard = activity.lock().unwrap();
    let meos_state = guard.meos.clone();
    let mut sources: Vec<SourceView> = guard
        .sources
        .iter()
        .map(|(source, s)| SourceView {
            source: source.clone(),
            last_seen_secs_ago: s.last_seen.map(secs_ago),
            punch_count: s.punch_count,
        })
        .collect();
    sources.sort_by(|a, b| a.source.cmp(&b.source));

    let log: Vec<String> = guard.log.iter().rev().map(|e| format!("[-{}s] {}", secs_ago(e.at), e.line)).collect();
    drop(guard);

    let lora_reachable = lora_health_url
        .as_ref()
        .map(|url| ureq::get(url).timeout(std::time::Duration::from_secs(2)).call().is_ok());

    let meos = MeosView {
        last_poll_secs_ago: meos_state.last_poll.map(secs_ago),
        protocol: meos_state.protocol,
        last_poll_last_id: meos_state.last_poll_last_id,
        last_rejected_secs_ago: meos_state.last_rejected.as_ref().map(|(at, _)| secs_ago(*at)),
        last_rejected_competition_id: meos_state.last_rejected.map(|(_, id)| id),
    };
    let unfetched_raw = meos_state
        .max_last_id
        .and_then(|after| store.unfetched(competition_id, after).inspect_err(|e| log::error!("unfetched query failed: {e}")).ok());
    let unfetched = activity::unfetched_summary(meos_state.max_last_id, unfetched_raw);
    let store_view = StoreView {
        latest_id: store.latest_id(competition_id).inspect_err(|e| log::error!("latest_id query failed: {e}")).ok().flatten(),
        unfetched: unfetched.map(|(n, _)| n),
        oldest_unfetched_secs_ago: unfetched.and_then(|(_, oldest)| oldest).map(unix_secs_ago),
    };
    let recent_punches = store
        .recent(competition_id, RECENT_PUNCHES)
        .inspect_err(|e| log::error!("recent punches query failed: {e}"))
        .unwrap_or_default()
        .into_iter()
        .map(|p| RecentPunchView {
            fetched: meos_state.max_last_id.is_some_and(|m| p.id <= m),
            id: p.id,
            card: p.card_id,
            station: p.station,
            time_s: p.time_s,
            received_secs_ago: unix_secs_ago(p.received_at_unix),
            source: p.source,
        })
        .collect();

    DashboardView {
        version: version::VERSION,
        lora_reachable,
        sources,
        log,
        competition_id: competition_id.to_string(),
        meos,
        store: store_view,
        recent_punches,
        dashboard_url: None,
        competitions: store.competitions().unwrap_or_else(|e| {
            log::error!("listing competitions failed: {e}");
            Vec::new()
        }),
    }
}

/// The status page: static, renders itself from /status.json.
const PAGE_HTML: &str = include_str!("page.html");

fn handle_status_json(
    activity: &SharedActivity, lora_health_url: &Option<String>, store: &Store, competition_id: &str,
    dashboard_url: &Option<String>,
) -> Response<std::io::Cursor<Vec<u8>>> {
    let mut v = build_dashboard(activity, lora_health_url, store, competition_id);
    v.dashboard_url = dashboard_url.clone();
    let body = serde_json::to_string_pretty(&v).unwrap_or_else(|_| "{}".to_string());
    let header = Header::from_bytes(&b"Content-Type"[..], &b"application/json"[..]).unwrap();
    Response::from_string(body).with_header(header)
}


#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_competition_id_ok_requires_exact_match() {
        assert!(competition_id_ok("evt-42", Some("evt-42")));
        assert!(!competition_id_ok("evt-42", Some("evt-43")));
        assert!(!competition_id_ok("evt-42", None));
    }

    #[test]
    fn test_competition_id_from_roc_request_reads_unit_id_query_param() {
        assert_eq!(competition_id_from_roc_request("/roc?unitId=evt-42&lastId=0"), Some("evt-42".to_string()));
        assert_eq!(competition_id_from_roc_request("/roc?lastId=0"), None);
    }

    fn free_listen_addr() -> String {
        let port = std::net::TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap().port();
        format!("127.0.0.1:{port}")
    }

    fn wait_for_server(base_url: &str) {
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
        loop {
            if ureq::get(&format!("{base_url}/health")).call().is_ok() {
                return;
            }
            if std::time::Instant::now() >= deadline {
                panic!("server at {base_url} never came up");
            }
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
    }

    #[test]
    fn saved_competition_id_wins_over_the_env_value() {
        let store = Store::open(":memory:").unwrap();
        assert_eq!(initial_competition_id(&store, "evt-42"), "evt-42");
        store.set_setting(KEY_COMPETITION_ID, "10").unwrap();
        assert_eq!(initial_competition_id(&store, "evt-42"), "10");
    }

    /// POST /setcompetitionid saves the new ID, applies it at once (polls
    /// with the old ID are now rejected), and refuses an empty one.
    #[test]
    fn competition_id_can_be_changed_live_and_is_saved() {
        let store = Arc::new(Store::open(":memory:").unwrap());
        store.record(1, 31, 100, "10", "evt-42").unwrap();
        let activity = activity::new_shared();
        let listen = free_listen_addr();
        let (l, st, ac) = (listen.clone(), Arc::clone(&store), Arc::clone(&activity));
        std::thread::spawn(move || {
            let _ = run_server(&l, st, ac, None, "evt-42".to_string(), None);
        });
        let base_url = format!("http://{listen}");
        wait_for_server(&base_url);

        let agent = ureq::AgentBuilder::new().redirects(0).build();
        let ok = agent.post(&format!("{base_url}/setcompetitionid")).send_form(&[("competition_id", "spring cup")]).unwrap();
        assert_eq!(ok.status(), 303);
        assert_eq!(store.get_setting(KEY_COMPETITION_ID).unwrap().as_deref(), Some("spring cup"));
        assert!(matches!(ureq::get(&format!("{base_url}/roc?unitId=evt-42&lastId=0")).call(), Err(ureq::Error::Status(403, _))));
        assert!(ureq::get(&format!("{base_url}/roc?unitId=spring%20cup&lastId=0")).call().is_ok());
        let v: serde_json::Value =
            serde_json::from_str(&ureq::get(&format!("{base_url}/status.json")).call().unwrap().into_string().unwrap()).unwrap();
        assert_eq!(v["competition_id"], "spring cup");
        assert!(matches!(
            agent.post(&format!("{base_url}/setcompetitionid")).send_form(&[("competition_id", " ")]),
            Err(ureq::Error::Status(400, _))
        ));
    }

    fn serve_with(store: Arc<Store>) -> String {
        let activity = activity::new_shared();
        let listen = free_listen_addr();
        let l = listen.clone();
        std::thread::spawn(move || {
            let _ = run_server(&l, store, activity, None, "a b".to_string(), None);
        });
        let base_url = format!("http://{listen}");
        wait_for_server(&base_url);
        base_url
    }

    #[test]
    fn clearcompetition_requires_typed_confirmation() {
        let store = Arc::new(Store::open(":memory:").unwrap());
        store.record(1, 31, 100, "lora", "evt").unwrap();
        let base = serve_with(Arc::clone(&store));
        for body in ["competition_id=evt&confirm=ev", "competition_id=evt", "competition_id=&confirm="] {
            match ureq::post(&format!("{base}/clearcompetition")).send_string(body) {
                Err(ureq::Error::Status(400, _)) => {}
                other => panic!("{body}: expected 400, got {other:?}"),
            }
        }
        assert_eq!(store.since(0, "evt").unwrap().len(), 1, "nothing deleted");
    }

    #[test]
    fn clearcompetition_deletes_and_status_lists() {
        let store = Arc::new(Store::open(":memory:").unwrap());
        store.record(1, 31, 100, "lora", "a b").unwrap();
        store.record(2, 31, 101, "lora", "a b").unwrap();
        store.record(3, 31, 102, "lora", "other").unwrap();
        let base = serve_with(Arc::clone(&store));
        let status = || -> serde_json::Value {
            serde_json::from_str(&ureq::get(&format!("{base}/status.json")).call().unwrap().into_string().unwrap()).unwrap()
        };
        let ids = |v: &serde_json::Value| -> Vec<String> {
            v["competitions"].as_array().unwrap().iter().map(|c| c["competition_id"].as_str().unwrap().to_string()).collect()
        };
        assert_eq!(ids(&status()), ["other", "a b"]);
        assert_eq!(status()["competitions"][1]["punches"], 2);
        let resp = ureq::post(&format!("{base}/clearcompetition")).send_string("competition_id=a+b&confirm=a%20b").unwrap();
        let body: serde_json::Value = serde_json::from_str(&resp.into_string().unwrap()).unwrap();
        assert_eq!(body["deleted"], 2);
        assert_eq!(ids(&status()), ["other"]);
    }

    #[test]
    fn page_is_static_and_does_not_meta_refresh() {
        assert!(PAGE_HTML.contains("<title>roc-server</title>"));
        assert!(!PAGE_HTML.contains("http-equiv=\"refresh\""));
        assert!(PAGE_HTML.contains("/status.json"));
    }

    #[test]
    fn root_serves_the_page_and_status_has_dashboard_url() {
        let store = Arc::new(Store::open(":memory:").unwrap());
        let activity = activity::new_shared();
        let listen = free_listen_addr();
        let (l, st, ac) = (listen.clone(), Arc::clone(&store), Arc::clone(&activity));
        std::thread::spawn(move || {
            let _ = run_server(&l, st, ac, None, "evt-42".to_string(), Some("http://dash:8090".to_string()));
        });
        let base_url = format!("http://{listen}");
        wait_for_server(&base_url);
        assert_eq!(ureq::get(&format!("{base_url}/")).call().unwrap().into_string().unwrap(), PAGE_HTML);
        let v: serde_json::Value =
            serde_json::from_str(&ureq::get(&format!("{base_url}/status.json")).call().unwrap().into_string().unwrap()).unwrap();
        assert_eq!(v["dashboard_url"], "http://dash:8090");
    }

    /// MeOS polls show up in /status.json: last poll, protocol, the
    /// rejected competition ID, and which recent punches are fetched.
    #[test]
    fn test_status_json_reports_meos_polls_and_recent_punches() {
        let store = Arc::new(Store::open(":memory:").unwrap());
        let first = store.record(111, 31, 100, "10", "evt-42").unwrap();
        store.record(222, 32, 200, "10", "evt-42").unwrap();
        let activity = activity::new_shared();
        let listen = free_listen_addr();
        let (l, st, ac) = (listen.clone(), Arc::clone(&store), Arc::clone(&activity));
        std::thread::spawn(move || {
            let _ = run_server(&l, st, ac, None, "evt-42".to_string(), None);
        });
        let base_url = format!("http://{listen}");
        wait_for_server(&base_url);

        let status = || -> serde_json::Value {
            serde_json::from_str(&ureq::get(&format!("{base_url}/status.json")).call().unwrap().into_string().unwrap()).unwrap()
        };
        let before = status();
        assert_eq!(before["competition_id"], "evt-42");
        assert!(before["meos"]["last_poll_secs_ago"].is_null());
        assert!(before["store"]["unfetched"].is_null(), "unknown before MeOS polls: {before}");

        ureq::get(&format!("{base_url}/roc?unitId=evt-42&lastId={first}")).call().unwrap();
        let _ = ureq::get(&format!("{base_url}/roc?unitId=wrong&lastId=0")).call();
        let after = status();
        assert_eq!(after["meos"]["protocol"], "roc");
        assert_eq!(after["meos"]["last_poll_last_id"], first);
        assert_eq!(after["meos"]["last_rejected_competition_id"], "wrong");
        assert_eq!(after["store"]["unfetched"], 1);
        assert_eq!(after["store"]["latest_id"], first + 1);
        let recent = after["recent_punches"].as_array().unwrap();
        assert_eq!(recent.len(), 2);
        assert_eq!(recent[0]["card"], 222);
        assert_eq!(recent[0]["fetched"], false);
        assert_eq!(recent[1]["fetched"], true);
        assert_eq!(recent[1]["source"], "10");
    }

    /// Real run_server, real HTTP requests — not just competition_id_ok in
    /// isolation. Confirms a mismatched competition id gets 403'd on both
    /// /mip (header-based) and /roc (query-param-based), and that the exact
    /// same requests succeed once the right one is sent.
    #[test]
    fn test_endpoints_reject_wrong_competition_id() {
        let store = Arc::new(Store::open(":memory:").unwrap());
        store.record(123456, 31, 100, "local", "evt-42").unwrap();
        let activity = activity::new_shared();
        let listen = free_listen_addr();
        let listen_for_thread = listen.clone();
        let store_for_thread = Arc::clone(&store);
        let activity_for_thread = Arc::clone(&activity);

        std::thread::spawn(move || {
            let _ = run_server(
                &listen_for_thread, store_for_thread, activity_for_thread, None, "evt-42".to_string(), None,
            );
        });
        let base_url = format!("http://{listen}");
        wait_for_server(&base_url);

        let mip_wrong = ureq::get(&format!("{base_url}/mip"))
            .set("competition", "evt-99")
            .call();
        assert_eq!(mip_wrong.unwrap_err().into_response().unwrap().status(), 403);

        let mip_right = ureq::get(&format!("{base_url}/mip"))
            .set("competition", "evt-42")
            .call();
        assert_eq!(mip_right.unwrap().status(), 200);

        let roc_wrong = ureq::get(&format!("{base_url}/roc?unitId=evt-99&lastId=0")).call();
        assert_eq!(roc_wrong.unwrap_err().into_response().unwrap().status(), 403);

        let roc_right = ureq::get(&format!("{base_url}/roc?unitId=evt-42&lastId=0")).call();
        assert_eq!(roc_right.unwrap().status(), 200);
    }

    /// Same check, for /punches (lora-server's push endpoint) — a body
    /// whose competition_id doesn't match this server's configured value
    /// must be rejected, not silently stored under the wrong id.
    #[test]
    fn test_punches_endpoint_rejects_wrong_competition_id() {
        let store = Arc::new(Store::open(":memory:").unwrap());
        let activity = activity::new_shared();
        let listen = free_listen_addr();
        let listen_for_thread = listen.clone();
        let store_for_thread = Arc::clone(&store);
        let activity_for_thread = Arc::clone(&activity);

        std::thread::spawn(move || {
            let _ = run_server(
                &listen_for_thread, store_for_thread, activity_for_thread, None, "evt-42".to_string(), None,
            );
        });
        let base_url = format!("http://{listen}");
        wait_for_server(&base_url);

        let wrong = ureq::post(&format!("{base_url}/punches"))
            .send_string(r#"{"card_id":1,"station":1,"time_s":100,"source":"local","competition_id":"evt-99"}"#);
        assert_eq!(wrong.unwrap_err().into_response().unwrap().status(), 403);
        assert!(store.since(0, "evt-42").unwrap().is_empty(), "wrong-competition punch was stored anyway");

        let right = ureq::post(&format!("{base_url}/punches"))
            .send_string(r#"{"card_id":1,"station":1,"time_s":100,"source":"local","competition_id":"evt-42"}"#);
        assert_eq!(right.unwrap().status(), 200);
        assert_eq!(store.since(0, "evt-42").unwrap().len(), 1);
    }

    /// Real handle_roc against a real store: confirms /roc's timestamp
    /// column reflects the punch's own time_s (10h01m10s for 36070s), not
    /// whatever wall-clock time the row happened to be inserted at — the
    /// actual bug this fix addresses, reported live as MIP and ROC
    /// disagreeing on a punch's time in MEOS.
    #[test]
    fn test_roc_endpoint_reports_time_of_day_from_punch_time_s_not_receipt_time() {
        let store = Arc::new(Store::open(":memory:").unwrap());
        store.record(123456, 31, 36070, "local", "evt-42").unwrap();
        let activity = activity::new_shared();
        let listen = free_listen_addr();
        let listen_for_thread = listen.clone();
        let store_for_thread = Arc::clone(&store);
        let activity_for_thread = Arc::clone(&activity);

        std::thread::spawn(move || {
            let _ = run_server(&listen_for_thread, store_for_thread, activity_for_thread, None, "evt-42".to_string(), None);
        });
        let base_url = format!("http://{listen}");
        wait_for_server(&base_url);

        let body = ureq::get(&format!("{base_url}/roc?unitId=evt-42&lastId=0")).call().unwrap().into_string().unwrap();
        assert!(body.ends_with("10:01:10"), "expected time-of-day derived from time_s=36070, got: {body}");
    }

    /// Real handle_status_json against a real spawned server: confirms the
    /// running binary's build version is actually discoverable over HTTP,
    /// not just present as a Rust constant — this is what an operator (or
    /// deploy script) checks to confirm a redeploy took.
    #[test]
    fn test_status_json_reports_own_version() {
        let store = Arc::new(Store::open(":memory:").unwrap());
        let activity = activity::new_shared();
        let listen = free_listen_addr();
        let listen_for_thread = listen.clone();
        let store_for_thread = Arc::clone(&store);
        let activity_for_thread = Arc::clone(&activity);

        std::thread::spawn(move || {
            let _ = run_server(&listen_for_thread, store_for_thread, activity_for_thread, None, "evt-42".to_string(), None);
        });
        let base_url = format!("http://{listen}");
        wait_for_server(&base_url);

        let body = ureq::get(&format!("{base_url}/status.json")).call().unwrap().into_string().unwrap();
        assert!(
            body.contains(&format!("\"version\": \"{}\"", version::VERSION)),
            "status.json was: {body}"
        );
    }
}
