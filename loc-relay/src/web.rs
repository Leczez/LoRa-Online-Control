//! The relay's HTTP interface. `handle` is pure (tested); `serve` wraps it in
//! tiny_http, one thread per request.
//!
//! Routes (a key = the competition ID, in `X-Gateway-Key`):
//! `GET /health`, `POST /gateway/sync`, `POST /relay/pull`, `GET /clear`
//! (the page), `GET /clear/status`, `POST /clear`. Nothing lists IDs.

use std::io::Read;
use std::sync::Arc;

use loc_gateway_core::relay::PullRequest;
use loc_gateway_core::sync::SyncRequest;
use tiny_http::{Header, Method, Response, Server};

use crate::relay::{Relay, RelayError};

/// Request bodies larger than this are refused.
pub const MAX_BODY: usize = 256 * 1024;

const CLEAR_PAGE: &str = include_str!("clear.html");

pub struct Reply {
    pub status: u16,
    pub content_type: String,
    pub body: Vec<u8>,
}

fn json<T: serde::Serialize>(value: &T) -> Reply {
    Reply { status: 200, content_type: "application/json".into(), body: serde_json::to_vec(value).unwrap_or_default() }
}

fn text(status: u16, msg: &str) -> Reply {
    Reply { status, content_type: "text/plain; charset=utf-8".into(), body: msg.as_bytes().to_vec() }
}

fn relay_error(e: RelayError) -> Reply {
    match e {
        // A bad ID and an ID beyond the relay's limit look the same to the caller.
        RelayError::BadKey | RelayError::TooManyCompetitions => text(401, "wrong competition ID"),
        RelayError::BadRequest(why) => text(400, &why),
    }
}

/// One request. `key` is the `X-Gateway-Key` header (the competition ID).
pub fn handle(relay: &Relay, method: &str, path: &str, key: Option<&str>, body: &[u8], now_ms: i64) -> Reply {
    match (method, path) {
        ("GET", "/health") => text(200, "ok"),
        ("GET", "/clear") => Reply { status: 200, content_type: "text/html; charset=utf-8".into(), body: CLEAR_PAGE.as_bytes().to_vec() },
        ("POST", "/gateway/sync" | "/relay/pull" | "/clear") | ("GET", "/clear/status") => {
            let Some(key) = key.filter(|k| !k.is_empty()) else { return text(401, "missing competition ID") };
            // The ID arrives percent-encoded (a header is ASCII): å ä ö are fine, spaces aren't.
            let Some(decoded) = loc_gateway_core::relay::decode_key(key) else { return relay_error(RelayError::BadKey) };
            let key = decoded.as_str();
            if body.len() > MAX_BODY {
                return text(413, "request too large");
            }
            match (method, path) {
                (_, "/gateway/sync") => match serde_json::from_slice::<SyncRequest>(body) {
                    Ok(req) => relay.sync(key, req, now_ms).map_or_else(relay_error, |r| json(&r)),
                    Err(e) if crate::store::valid_competition(key) => text(400, &format!("bad sync: {e}")),
                    Err(_) => relay_error(RelayError::BadKey),
                },
                (_, "/relay/pull") => match serde_json::from_slice::<PullRequest>(body) {
                    Ok(req) => relay.pull(key, req, now_ms).map_or_else(relay_error, |r| json(&r)),
                    Err(e) if crate::store::valid_competition(key) => text(400, &format!("bad pull: {e}")),
                    Err(_) => relay_error(RelayError::BadKey),
                },
                ("POST", "/clear") => relay.clear(key).map_or_else(relay_error, |r| json(&r)),
                _ => relay.clear_status(key, now_ms).map_or_else(relay_error, |r| json(&r)),
            }
        }
        _ => text(404, "not found"),
    }
}

fn now_ms() -> i64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_millis() as i64)
}

fn answer(relay: &Relay, mut request: tiny_http::Request) {
    let method = match request.method() {
        Method::Get => "GET",
        Method::Post => "POST",
        _ => "OTHER",
    };
    let path = request.url().split('?').next().unwrap_or("").to_string();
    let key = request.headers().iter().find(|h| h.field.equiv("X-Gateway-Key")).map(|h| h.value.as_str().to_string());
    // Read one byte past the limit so an oversize body is noticed.
    let mut body = Vec::new();
    let _ = request.as_reader().take(MAX_BODY as u64 + 1).read_to_end(&mut body);
    let reply = handle(relay, method, &path, key.as_deref(), &body, now_ms());
    let mut response = Response::from_data(reply.body).with_status_code(reply.status);
    if let Ok(h) = Header::from_bytes("Content-Type", reply.content_type.as_bytes()) {
        response = response.with_header(h);
    }
    let _ = request.respond(response);
}

/// Serves until the server stops; one thread per request.
pub fn serve_on(server: Server, relay: Arc<Relay>) {
    for request in server.incoming_requests() {
        let relay = Arc::clone(&relay);
        std::thread::spawn(move || answer(&relay, request));
    }
}

pub fn serve(relay: Arc<Relay>, listen: &str) -> anyhow::Result<()> {
    let server = Server::http(listen).map_err(|e| anyhow::anyhow!("can't listen on {listen}: {e}"))?;
    log::info!("loc-relay listening on {listen}");
    serve_on(server, relay);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use loc_gateway_core::relay::{ClearStatus, Cleared, PullReply, PullRequest};
    use loc_gateway_core::sync::{SyncReply, SyncRequest};

    const NOW: i64 = 1_765_219_445_000;

    fn call(relay: &Relay, method: &str, path: &str, key: Option<&str>, body: &str) -> Reply {
        handle(relay, method, path, key, body.as_bytes(), NOW)
    }

    fn sync_body(gateway: u16, seq: u64, hex: &str) -> String {
        serde_json::to_string(&SyncRequest {
            gateway,
            version: "0.6.0".into(),
            battery_pct: None,
            punches: vec![loc_gateway_core::sync::QueuedPunch { seq, src: 10, rssi: None, age_ms: 0, hex: hex.into() }],
            frames: vec![],
            last_command: 0,
            epoch: None,
        })
        .unwrap()
    }

    #[test]
    fn sync_requires_a_valid_key() {
        let r = Relay::open_memory();
        let body = sync_body(1, 1, "01");
        assert_eq!(call(&r, "POST", "/gateway/sync", None, &body).status, 401);
        assert_eq!(call(&r, "POST", "/gateway/sync", Some(""), &body).status, 401);
        assert_eq!(call(&r, "POST", "/gateway/sync", Some("a b"), &body).status, 401);
        let ok = call(&r, "POST", "/gateway/sync", Some("spring-cup"), &body);
        assert_eq!(ok.status, 200);
        let reply: SyncReply = serde_json::from_slice(&ok.body).unwrap();
        assert_eq!(reply.stored, vec![1]);
    }

    #[test]
    fn an_id_with_aao_travels_percent_encoded_and_is_one_id() {
        let r = Relay::open_memory();
        let ok = call(&r, "POST", "/gateway/sync", Some("V%C3%A5rcupen"), &sync_body(1, 1, "01"));
        assert_eq!(ok.status, 200);
        let status: ClearStatus = serde_json::from_slice(&call(&r, "GET", "/clear/status", Some("V%C3%A5rcupen"), "").body).unwrap();
        assert_eq!(status.punches, 1, "stored under the decoded ID");
        let other: ClearStatus = serde_json::from_slice(&call(&r, "GET", "/clear/status", Some("Varcupen"), "").body).unwrap();
        assert_eq!(other.punches, 0, "å is not a");
        let cleared: Cleared = serde_json::from_slice(&call(&r, "POST", "/clear", Some("V%C3%A5rcupen"), "").body).unwrap();
        assert_eq!(cleared.punches, 1);
        // Spaces and broken encodings are still refused.
        for bad in ["spring%20cup", "%zz", "V%C3", "Vårcupen"] {
            assert_eq!(call(&r, "POST", "/gateway/sync", Some(bad), &sync_body(1, 2, "01")).status, 401, "{bad}");
        }
    }

    #[test]
    fn pull_roundtrip_over_http() {
        let r = Relay::open_memory();
        call(&r, "POST", "/gateway/sync", Some("c"), &sync_body(1, 7, "0a"));
        let pull = call(&r, "POST", "/relay/pull", Some("c"), "{}");
        assert_eq!(pull.status, 200);
        let reply: PullReply = serde_json::from_slice(&pull.body).unwrap();
        assert_eq!(reply.gateways[0].punches[0].seq, 7);
        let item = reply.gateways[0].punches[0].item;
        let confirm = serde_json::to_string(&PullRequest { confirm_punches: vec![item], ..Default::default() }).unwrap();
        let after: PullReply = serde_json::from_slice(&call(&r, "POST", "/relay/pull", Some("c"), &confirm).body).unwrap();
        assert!(after.gateways.iter().all(|g| g.punches.is_empty()));
        assert_eq!(call(&r, "POST", "/relay/pull", None, "{}").status, 401);
    }

    #[test]
    fn bad_json_is_400() {
        let r = Relay::open_memory();
        assert_eq!(call(&r, "POST", "/gateway/sync", Some("c"), "{").status, 400);
        assert_eq!(call(&r, "POST", "/relay/pull", Some("c"), "[1]").status, 400);
        assert_eq!(call(&r, "POST", "/gateway/sync", None, "{").status, 401, "the key is checked first");
    }

    #[test]
    fn oversize_body_is_413() {
        let r = Relay::open_memory();
        let big = "x".repeat(MAX_BODY + 1);
        assert_eq!(call(&r, "POST", "/gateway/sync", Some("c"), &big).status, 413);
        assert_eq!(call(&r, "POST", "/relay/pull", Some("c"), &big).status, 413);
    }

    #[test]
    fn clear_page_and_status() {
        let r = Relay::open_memory();
        let page = call(&r, "GET", "/clear", None, "");
        assert_eq!((page.status, page.content_type.as_str()), (200, "text/html; charset=utf-8"));
        assert!(String::from_utf8_lossy(&page.body).contains("Clear"));
        call(&r, "POST", "/gateway/sync", Some("c"), &sync_body(1, 1, "01"));
        assert_eq!(call(&r, "GET", "/clear/status", None, "").status, 401);
        let status: ClearStatus = serde_json::from_slice(&call(&r, "GET", "/clear/status", Some("c"), "").body).unwrap();
        assert_eq!((status.punches, status.unfetched, status.gateways.len()), (1, 1, 1));
        let cleared: Cleared = serde_json::from_slice(&call(&r, "POST", "/clear", Some("c"), "").body).unwrap();
        assert_eq!(cleared.punches, 1);
        assert_eq!(call(&r, "POST", "/clear", None, "").status, 401);
        assert_eq!(call(&r, "POST", "/clear", Some("a b"), "").status, 401);
    }

    #[test]
    fn no_route_lists_competitions() {
        let r = Relay::open_memory();
        call(&r, "POST", "/gateway/sync", Some("secret-event"), &sync_body(1, 1, "01"));
        for path in ["/competitions", "/admin", "/clear/list", "/competitions.json", "/clear/all"] {
            for method in ["GET", "POST"] {
                let reply = call(&r, method, path, Some("other"), "");
                assert_eq!(reply.status, 404, "{method} {path}");
            }
        }
        for (method, path) in [("GET", "/clear/status"), ("POST", "/relay/pull"), ("POST", "/clear")] {
            let reply = call(&r, method, path, Some("other"), "{}");
            assert!(!String::from_utf8_lossy(&reply.body).contains("secret-event"), "{method} {path}");
        }
    }

    #[test]
    fn unknown_routes_and_methods() {
        let r = Relay::open_memory();
        assert_eq!(call(&r, "GET", "/health", None, "").status, 200);
        assert_eq!(call(&r, "GET", "/nope", None, "").status, 404);
        assert_eq!(call(&r, "GET", "/gateway/sync", Some("c"), "").status, 404);
    }

    #[test]
    fn serves_over_a_real_socket() {
        let relay = std::sync::Arc::new(Relay::open_memory());
        let server = tiny_http::Server::http("127.0.0.1:0").unwrap();
        let addr = server.server_addr().to_ip().unwrap();
        let r2 = std::sync::Arc::clone(&relay);
        std::thread::spawn(move || serve_on(server, r2));
        let url = format!("http://{addr}");
        let reply = ureq::post(&format!("{url}/gateway/sync")).set("X-Gateway-Key", "spring-cup").send_string(&sync_body(1, 1, "01")).unwrap();
        assert_eq!(reply.status(), 200);
        let missing = ureq::post(&format!("{url}/gateway/sync")).send_string(&sync_body(1, 1, "01"));
        assert!(matches!(missing, Err(ureq::Error::Status(401, _))));
        assert_eq!(ureq::get(&format!("{url}/health")).call().unwrap().into_string().unwrap(), "ok");
    }
}
