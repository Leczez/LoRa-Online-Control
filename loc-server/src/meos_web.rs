//! The MeOS side of the web server: the `/roc` and `/mip` routes MeOS polls,
//! clearing a stored competition, and the MeOS status shown on the MeOS and
//! Monitor pages. Moved from roc-server (main.rs) when the services merged.

use serde::Serialize;
use tiny_http::{Header, Response};

use crate::meos::activity::{self, SharedActivity};
use crate::meos::store::{CompetitionSummary, Store};
use crate::meos::{mip, roc};

type Resp = Response<std::io::Cursor<Vec<u8>>>;

fn text_response(status: u16, body: &str) -> Resp {
    Response::from_string(body).with_status_code(status)
}

fn xml_response(body: String) -> Resp {
    Response::from_string(body)
        .with_header(Header::from_bytes(&b"Content-Type"[..], &b"application/xml; charset=utf-8"[..]).unwrap())
}

/// Decodes one URL-encoded value ('+' = space, %XX = byte).
pub fn url_decode(s: &str) -> String {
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

fn query_param(url: &str, key: &str) -> Option<String> {
    let (_, query) = url.split_once('?')?;
    query.split('&').filter_map(|p| p.split_once('=')).find(|(k, _)| *k == key).map(|(_, v)| url_decode(v))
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

/// MeOS sends the competition as a `competition` header on every /mip
/// request (OnlineInput::process, onlineinput.cpp).
fn competition_id_from_mip_request(request: &tiny_http::Request) -> Option<String> {
    request
        .headers()
        .iter()
        .find(|h| h.field.as_str().as_str().eq_ignore_ascii_case("competition"))
        .map(|h| h.value.as_str().to_string())
}

/// MeOS sends it as `unitId` on every /roc request (same source).
fn competition_id_from_roc_request(url: &str) -> Option<String> {
    query_param(url, "unitId")
}

/// Exact match, no "unconfigured, accept anything" bypass.
fn competition_id_ok(expected: &str, actual: Option<&str>) -> bool {
    actual == Some(expected)
}

fn reject(activity: &SharedActivity, what: &str, actual: Option<String>) -> Resp {
    log::warn!("/{} request rejected: competition id {:?} doesn't match", what.to_lowercase(), actual);
    let mut a = activity.lock().unwrap();
    a.push_log(format!("{what} poll rejected: competition id {actual:?}"));
    a.record_rejected(actual.unwrap_or_default());
    text_response(403, "wrong competition id")
}

pub fn handle_mip(request: &tiny_http::Request, url: &str, store: &Store, activity: &SharedActivity, expected: &str) -> Resp {
    let actual = competition_id_from_mip_request(request);
    if !competition_id_ok(expected, actual.as_deref()) {
        return reject(activity, "MIP", actual);
    }
    let last_id = last_id_from_request(request, url);
    activity.lock().unwrap().record_poll("mip", last_id);
    match store.since(last_id, expected) {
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

pub fn handle_roc(url: &str, store: &Store, activity: &SharedActivity, expected: &str) -> Resp {
    let actual = competition_id_from_roc_request(url);
    if !competition_id_ok(expected, actual.as_deref()) {
        return reject(activity, "ROC", actual);
    }
    let last_id: i64 = query_param(url, "lastId").and_then(|v| v.parse().ok()).unwrap_or(0);
    activity.lock().unwrap().record_poll("roc", last_id);
    let result = store.since(last_id, expected).and_then(|p| store.today().map(|d| (p, d)));
    match result {
        Ok((punches, date)) => {
            activity.lock().unwrap().push_log(format!("ROC poll lastId={last_id} -> {} punch(es)", punches.len()));
            text_response(200, &roc::render_roc_text(&punches, &date))
        }
        Err(e) => {
            log::error!("failed to query store for /roc: {e}");
            text_response(500, "internal error")
        }
    }
}

/// POST /clearcompetition (form `competition_id`, `confirm`): deletes that
/// competition's punches when `confirm` repeats the ID exactly. 200
/// `{"deleted": n}`, 400 otherwise.
pub fn handle_clear_competition(body: &str, store: &Store, activity: &SharedActivity) -> Resp {
    let field = |name: &str| {
        body.split('&').filter_map(|kv| kv.split_once('=')).find(|(k, _)| *k == name).map(|(_, v)| url_decode(v).trim().to_string())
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

/// Where punches came from: a node address, "local" or "test".
#[derive(Serialize)]
pub struct SourceView {
    pub source: String,
    pub last_seen_secs_ago: Option<u64>,
    pub punch_count: u64,
}

/// The MeOS status: `meos` in /status.json, `roc` in /api/status.
#[derive(Serialize)]
pub struct MeosStatusView {
    version: &'static str,
    sources: Vec<SourceView>,
    log: Vec<String>,
    competition_id: String,
    meos: MeosView,
    store: StoreView,
    /// The newest punches of this competition, newest first.
    recent_punches: Vec<RecentPunchView>,
    /// Every competition ID with stored punches, newest activity first.
    competitions: Vec<CompetitionSummary>,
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
    /// the start (see activity::unfetched_summary).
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

pub fn build_meos_status(activity: &SharedActivity, store: &Store, competition_id: &str, sources: Vec<SourceView>) -> MeosStatusView {
    let guard = activity.lock().unwrap();
    let meos_state = guard.meos.clone();
    let log: Vec<String> = guard.log.iter().rev().map(|e| format!("[-{}s] {}", secs_ago(e.at), e.line)).collect();
    drop(guard);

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

    MeosStatusView {
        version: crate::version::VERSION,
        sources,
        log,
        competition_id: competition_id.to_string(),
        meos,
        store: store_view,
        recent_punches,
        competitions: store.competitions().unwrap_or_else(|e| {
            log::error!("listing competitions failed: {e}");
            Vec::new()
        }),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn competition_id_ok_requires_exact_match() {
        assert!(competition_id_ok("evt-42", Some("evt-42")));
        assert!(!competition_id_ok("evt-42", Some("evt-43")));
        assert!(!competition_id_ok("evt-42", None));
    }

    #[test]
    fn competition_id_from_roc_request_reads_unit_id() {
        assert_eq!(competition_id_from_roc_request("/roc?unitId=evt-42&lastId=0"), Some("evt-42".to_string()));
        assert_eq!(competition_id_from_roc_request("/roc?lastId=0"), None);
    }
}
