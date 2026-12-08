// dashboard: one competition-monitoring page over lora-server and roc-server.
//
// Fetches both services' /status.json server-side (so the phone only needs
// to reach this one address, and no CORS is involved), works out the
// problem list (rules.rs), and serves a static page that polls /api/status.
// The only action it takes is forwarding a node test punch to lora-server.

mod version;

use monitor_rules::{rules, status};

use anyhow::Result;
use clap::Parser;
use serde::Serialize;
use std::time::{Duration, SystemTime};
use tiny_http::{Header, Method, Response, Server};

const INDEX_HTML: &str = include_str!("../assets/index.html");
/// Longer than lora-server's own 2 s live check of roc-server inside its
/// /status.json, so an unreachable roc-server can't make lora-server look
/// down too.
const UPSTREAM_TIMEOUT: Duration = Duration::from_secs(5);

#[derive(Parser, Debug)]
#[command(name = "dashboard", about = "Competition monitoring dashboard for lora-server and roc-server")]
struct Args {
    #[arg(long, env = "DASHBOARD_LISTEN", default_value = "0.0.0.0:8090")]
    listen: String,
    /// lora-server's web address, e.g. http://127.0.0.1:8082
    #[arg(long, env = "DASHBOARD_LORA_URL")]
    lora_url: String,
    /// roc-server's address, e.g. http://127.0.0.1:8080
    #[arg(long, env = "DASHBOARD_ROC_URL")]
    roc_url: String,
    #[arg(long, env = "DASHBOARD_NODE_WARN_SECS", default_value_t = 150)]
    node_warn_secs: u64,
    #[arg(long, env = "DASHBOARD_NODE_ALARM_SECS", default_value_t = 300)]
    node_alarm_secs: u64,
    #[arg(long, env = "DASHBOARD_NEVER_HEARD_GRACE_SECS", default_value_t = 300)]
    never_heard_grace_secs: u64,
    #[arg(long, env = "DASHBOARD_PUSH_WARN_SECS", default_value_t = 15)]
    push_warn_secs: u64,
    #[arg(long, env = "DASHBOARD_PUSH_ALARM_SECS", default_value_t = 60)]
    push_alarm_secs: u64,
    #[arg(long, env = "DASHBOARD_MEOS_POLL_WARN_SECS", default_value_t = 45)]
    meos_poll_warn_secs: u64,
    #[arg(long, env = "DASHBOARD_MEOS_POLL_ALARM_SECS", default_value_t = 120)]
    meos_poll_alarm_secs: u64,
    #[arg(long, env = "DASHBOARD_REJECT_WINDOW_SECS", default_value_t = 120)]
    reject_window_secs: u64,
    #[arg(long, env = "DASHBOARD_UNFETCHED_WARN_SECS", default_value_t = 30)]
    unfetched_warn_secs: u64,
    #[arg(long, env = "DASHBOARD_UNFETCHED_ALARM_SECS", default_value_t = 90)]
    unfetched_alarm_secs: u64,
    #[arg(long, env = "DASHBOARD_BASE_TEMP_WARN_C", default_value_t = 75.0)]
    base_temp_warn_c: f64,
    #[arg(long, env = "DASHBOARD_BASE_TEMP_ALARM_C", default_value_t = 82.0)]
    base_temp_alarm_c: f64,
    #[arg(long, env = "DASHBOARD_CHIP_TEMP_WARN_C", default_value_t = 70)]
    chip_temp_warn_c: i64,
    #[arg(long, env = "DASHBOARD_CHIP_TEMP_ALARM_C", default_value_t = 80)]
    chip_temp_alarm_c: i64,
    #[arg(long, env = "DASHBOARD_BATTERY_TEMP_WARN_C", default_value_t = 45)]
    battery_temp_warn_c: i64,
    #[arg(long, env = "DASHBOARD_BATTERY_TEMP_ALARM_C", default_value_t = 55)]
    battery_temp_alarm_c: i64,
}

struct Config {
    lora_url: String,
    roc_url: String,
    thresholds: rules::Thresholds,
}

fn main() -> Result<()> {
    env_logger::Builder::from_env(env_logger::Env::default().default_filter_or("info")).init();
    let a = Args::parse();
    log::info!("dashboard {} (lora-server {}, roc-server {})", version::VERSION, a.lora_url, a.roc_url);
    let thresholds = rules::Thresholds {
        node_warn: a.node_warn_secs,
        node_alarm: a.node_alarm_secs,
        never_heard_grace: a.never_heard_grace_secs,
        push_warn: a.push_warn_secs,
        push_alarm: a.push_alarm_secs,
        meos_poll_warn: a.meos_poll_warn_secs,
        meos_poll_alarm: a.meos_poll_alarm_secs,
        reject_window: a.reject_window_secs,
        unfetched_warn: a.unfetched_warn_secs,
        unfetched_alarm: a.unfetched_alarm_secs,
        base_temp_warn: a.base_temp_warn_c,
        base_temp_alarm: a.base_temp_alarm_c,
        chip_temp_warn: a.chip_temp_warn_c,
        chip_temp_alarm: a.chip_temp_alarm_c,
        battery_temp_warn: a.battery_temp_warn_c,
        battery_temp_alarm: a.battery_temp_alarm_c,
        ..Default::default()
    };
    run_server(&a.listen, Config { lora_url: trim_slash(a.lora_url), roc_url: trim_slash(a.roc_url), thresholds })
}

fn trim_slash(mut url: String) -> String {
    while url.ends_with('/') {
        url.pop();
    }
    url
}

#[derive(Serialize)]
struct ApiStatus {
    version: &'static str,
    lora: Option<serde_json::Value>,
    lora_error: Option<String>,
    roc: Option<serde_json::Value>,
    roc_error: Option<String>,
    problems: Vec<rules::Problem>,
    /// Unix seconds when this was fetched.
    fetched_at: u64,
    lora_url: String,
    roc_url: String,
}

fn fetch_json(url: &str) -> Result<serde_json::Value, String> {
    let resp = ureq::get(url).timeout(UPSTREAM_TIMEOUT).call().map_err(|e| e.to_string())?;
    let text = resp.into_string().map_err(|e| e.to_string())?;
    serde_json::from_str(&text).map_err(|e| format!("bad JSON: {e}"))
}

fn api_status(cfg: &Config) -> ApiStatus {
    // Both fetched in parallel so a dead service costs one timeout, not two.
    let lora_url = format!("{}/status.json", cfg.lora_url);
    let roc_url = format!("{}/status.json", cfg.roc_url);
    let lora_thread = std::thread::spawn(move || fetch_json(&lora_url));
    let roc = fetch_json(&roc_url);
    let lora = lora_thread.join().unwrap_or_else(|_| Err("fetch thread panicked".into()));

    let lora_parsed = lora.as_ref().map_err(|e| e.clone()).and_then(|v| {
        serde_json::from_value::<status::LoraStatus>(v.clone()).map_err(|e| format!("unexpected status: {e}"))
    });
    let roc_parsed = roc.as_ref().map_err(|e| e.clone()).and_then(|v| {
        serde_json::from_value::<status::RocStatus>(v.clone()).map_err(|e| format!("unexpected status: {e}"))
    });
    let problems = rules::problems(
        lora_parsed.as_ref().map_err(|e| e.as_str()),
        Some(roc_parsed.as_ref().map_err(|e| e.as_str())),
        &cfg.thresholds,
    );
    ApiStatus {
        version: version::VERSION,
        lora_error: lora.as_ref().err().cloned(),
        lora: lora.ok(),
        roc_error: roc.as_ref().err().cloned(),
        roc: roc.ok(),
        problems,
        fetched_at: SystemTime::now().duration_since(SystemTime::UNIX_EPOCH).unwrap_or_default().as_secs(),
        lora_url: cfg.lora_url.clone(),
        roc_url: cfg.roc_url.clone(),
    }
}

/// POST /api/nodes/<addr>/testpunch, optional form field `station` →
/// lora-server's POST /nodetestpunch; its status and body come back as-is.
fn forward_test_punch(cfg: &Config, addr: &str, body: &str) -> Response<std::io::Cursor<Vec<u8>>> {
    let Ok(addr) = addr.parse::<u16>() else {
        return Response::from_string("invalid node address").with_status_code(400);
    };
    let station = body
        .split('&')
        .filter_map(|kv| kv.split_once('='))
        .find(|(k, _)| *k == "station")
        .map(|(_, v)| v.trim())
        .filter(|v| !v.is_empty());
    let form = match station {
        Some(s) if s.parse::<u8>().is_ok() => format!("addr={addr}&station={s}"),
        Some(s) => return Response::from_string(format!("station must be 0-255: {s}")).with_status_code(400),
        None => format!("addr={addr}"),
    };
    let result = ureq::post(&format!("{}/nodetestpunch", cfg.lora_url))
        .timeout(UPSTREAM_TIMEOUT)
        .set("Content-Type", "application/x-www-form-urlencoded")
        .send_string(&form);
    match result {
        Ok(r) => {
            let status = r.status();
            Response::from_string(r.into_string().unwrap_or_default()).with_status_code(status)
        }
        Err(ureq::Error::Status(code, r)) => Response::from_string(r.into_string().unwrap_or_default()).with_status_code(code),
        Err(e) => Response::from_string(format!("lora-server not answering: {e}")).with_status_code(502),
    }
}

#[derive(Serialize)]
struct CompetitionResult {
    /// null = saved on that service, else what went wrong.
    lora: Option<String>,
    roc: Option<String>,
}

/// POST /api/settime (form `addr` = node or `all`) → lora-server's POST
/// /settime: the node sets its SI master's clock; status and body as-is.
fn forward_settime(cfg: &Config, body: &str) -> Response<std::io::Cursor<Vec<u8>>> {
    let result = ureq::post(&format!("{}/settime", cfg.lora_url))
        .timeout(UPSTREAM_TIMEOUT)
        .set("Content-Type", "application/x-www-form-urlencoded")
        .send_string(body);
    match result {
        Ok(r) => {
            let status = r.status();
            Response::from_string(r.into_string().unwrap_or_default()).with_status_code(status)
        }
        Err(ureq::Error::Status(code, r)) => Response::from_string(r.into_string().unwrap_or_default()).with_status_code(code),
        Err(e) => Response::from_string(format!("lora-server not answering: {e}")).with_status_code(502),
    }
}

/// POST /api/competitions/clear (form `competition_id`, `confirm`) →
/// roc-server's POST /clearcompetition, form forwarded unchanged; its status
/// and body (`{"deleted": n}` or the reason it refused) come back as-is.
fn forward_clear_competition(cfg: &Config, body: &str) -> Response<std::io::Cursor<Vec<u8>>> {
    let result = ureq::post(&format!("{}/clearcompetition", cfg.roc_url))
        .timeout(UPSTREAM_TIMEOUT)
        .set("Content-Type", "application/x-www-form-urlencoded")
        .send_string(body);
    match result {
        Ok(r) => {
            let status = r.status();
            Response::from_string(r.into_string().unwrap_or_default()).with_status_code(status)
        }
        Err(ureq::Error::Status(code, r)) => Response::from_string(r.into_string().unwrap_or_default()).with_status_code(code),
        Err(e) => Response::from_string(format!("roc-server not answering: {e}")).with_status_code(502),
    }
}

/// POST one form value to a service; Ok for any 2xx/3xx (both answer 303).
fn post_form(url: &str, key: &str, value: &str) -> Result<(), String> {
    let agent = ureq::AgentBuilder::new().redirects(0).timeout(UPSTREAM_TIMEOUT).build();
    match agent.post(url).send_form(&[(key, value)]) {
        Ok(_) => Ok(()),
        Err(ureq::Error::Status(code, r)) if (300..400).contains(&code) => {
            drop(r);
            Ok(())
        }
        Err(ureq::Error::Status(code, r)) => Err(format!("{code}: {}", r.into_string().unwrap_or_default())),
        Err(e) => Err(format!("not answering: {e}")),
    }
}

/// POST /api/competition (form `competition_id`): sets the ID on both
/// services, each saving it. 200 when both took it, else 502 saying which
/// didn't — the page shows it, and the mismatch warning stays up.
fn set_competition(cfg: &Config, body: &str) -> Response<std::io::Cursor<Vec<u8>>> {
    let value = body
        .split('&')
        .filter_map(|kv| kv.split_once('='))
        .find(|(k, _)| *k == "competition_id")
        .map(|(_, v)| url_decode(v).trim().to_string())
        .unwrap_or_default();
    if value.is_empty() {
        return Response::from_string("missing/empty competition_id").with_status_code(400);
    }
    let result = CompetitionResult {
        lora: post_form(&format!("{}/setcompetitionid", cfg.lora_url), "competition_id", &value).err(),
        roc: post_form(&format!("{}/setcompetitionid", cfg.roc_url), "competition_id", &value).err(),
    };
    let status = if result.lora.is_none() && result.roc.is_none() { 200 } else { 502 };
    log::info!("competition id set to {value:?}: lora {:?}, roc {:?}", result.lora, result.roc);
    Response::from_string(serde_json::to_string(&result).unwrap_or_default())
        .with_status_code(status)
        .with_header(Header::from_bytes(&b"Content-Type"[..], &b"application/json"[..]).unwrap())
}

/// Decodes one URL-encoded form value ('+' = space, %XX = byte).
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

fn run_server(listen: &str, cfg: Config) -> Result<()> {
    let server = Server::http(listen).map_err(|e| anyhow::anyhow!("{e}"))?;
    log::info!("dashboard listening on {listen}");
    for mut request in server.incoming_requests() {
        let method = request.method().clone();
        let url = request.url().to_string();
        let path = url.split('?').next().unwrap_or("").to_string();
        let segments: Vec<&str> = path.trim_matches('/').split('/').collect();

        let response = match (&method, segments.as_slice()) {
            (Method::Get, [""]) => Response::from_string(INDEX_HTML)
                .with_header(Header::from_bytes(&b"Content-Type"[..], &b"text/html; charset=utf-8"[..]).unwrap()),
            (Method::Get, ["api", "status"]) => {
                let body = serde_json::to_string(&api_status(&cfg)).unwrap_or_else(|_| "{}".into());
                Response::from_string(body)
                    .with_header(Header::from_bytes(&b"Content-Type"[..], &b"application/json"[..]).unwrap())
                    .with_header(Header::from_bytes(&b"Cache-Control"[..], &b"no-store"[..]).unwrap())
            }
            (Method::Post, ["api", "competition"]) => {
                let mut body = String::new();
                let _ = request.as_reader().read_to_string(&mut body);
                set_competition(&cfg, &body)
            }
            (Method::Post, ["api", "settime"]) => {
                let mut body = String::new();
                let _ = request.as_reader().read_to_string(&mut body);
                forward_settime(&cfg, &body)
            }
            (Method::Post, ["api", "competitions", "clear"]) => {
                let mut body = String::new();
                let _ = request.as_reader().read_to_string(&mut body);
                forward_clear_competition(&cfg, &body)
            }
            (Method::Post, ["api", "nodes", addr, "testpunch"]) => {
                let mut body = String::new();
                let _ = request.as_reader().read_to_string(&mut body);
                forward_test_punch(&cfg, addr, &body)
            }
            _ => Response::from_string("not found").with_status_code(404),
        };
        if let Err(e) = request.respond(response) {
            log::warn!("failed to send response: {e}");
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::{Arc, Mutex};
    use std::time::Duration;

    fn free_listen_addr() -> String {
        let port = std::net::TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap().port();
        format!("127.0.0.1:{port}")
    }

    /// A stand-in upstream: answers GET /status.json with `status_json` and
    /// records every POST body it gets.
    fn fake_upstream(status_json: &'static str) -> (String, Arc<Mutex<Vec<(String, String)>>>) {
        fake_upstream_with_delay(status_json, Duration::ZERO)
    }

    fn fake_upstream_with_delay(status_json: &'static str, delay: Duration) -> (String, Arc<Mutex<Vec<(String, String)>>>) {
        let listen = free_listen_addr();
        let posts = Arc::new(Mutex::new(Vec::new()));
        let server = tiny_http::Server::http(&listen).unwrap();
        let posts_for_thread = Arc::clone(&posts);
        std::thread::spawn(move || {
            for mut req in server.incoming_requests() {
                let url = req.url().to_string();
                if *req.method() == tiny_http::Method::Post {
                    let mut body = String::new();
                    let _ = req.as_reader().read_to_string(&mut body);
                    let resp = if url == "/nodetestpunch" {
                        tiny_http::Response::from_string("set a test card number first").with_status_code(400)
                    } else if url == "/settime" {
                        tiny_http::Response::from_string("ok")
                    } else if url == "/clearcompetition" {
                        tiny_http::Response::from_string("{\"deleted\": 3}")
                    } else {
                        tiny_http::Response::from_string("")
                            .with_status_code(303)
                            .with_header(tiny_http::Header::from_bytes(&b"Location"[..], &b"/"[..]).unwrap())
                    };
                    posts_for_thread.lock().unwrap().push((url, body));
                    let _ = req.respond(resp);
                } else {
                    std::thread::sleep(delay);
                    let _ = req.respond(tiny_http::Response::from_string(status_json));
                }
            }
        });
        (format!("http://{listen}"), posts)
    }

    fn start(lora_url: String, roc_url: String) -> String {
        let listen = free_listen_addr();
        let l = listen.clone();
        std::thread::spawn(move || {
            let _ = run_server(&l, Config { lora_url, roc_url, thresholds: rules::Thresholds::default() });
        });
        let base = format!("http://{listen}");
        let deadline = std::time::Instant::now() + Duration::from_secs(2);
        while ureq::get(&format!("{base}/")).call().is_err() {
            assert!(std::time::Instant::now() < deadline, "dashboard never came up");
            std::thread::sleep(Duration::from_millis(20));
        }
        base
    }

    const LORA: &str = r#"{"radio_ready": true, "roc_reachable": true, "started_secs_ago": 1000,
        "nodes": [{"addr": 10, "last_heard_secs_ago": 400}], "expected_nodes": [], "push": {"unsent": 0}}"#;
    const ROC: &str = r#"{"competition_id": "evt", "meos": {"last_poll_secs_ago": 3}, "store": {"unfetched": 0}}"#;

    #[test]
    fn api_status_combines_both_services_and_problems() {
        let (lora_url, _) = fake_upstream(LORA);
        let (roc_url, _) = fake_upstream(ROC);
        let base = start(lora_url.clone(), roc_url);
        let v: serde_json::Value =
            serde_json::from_str(&ureq::get(&format!("{base}/api/status")).call().unwrap().into_string().unwrap()).unwrap();
        assert_eq!(v["lora"]["nodes"][0]["addr"], 10);
        assert_eq!(v["roc"]["competition_id"], "evt");
        assert!(v["lora_error"].is_null() && v["roc_error"].is_null());
        assert_eq!(v["problems"][0]["key"], "node:10");
        assert_eq!(v["problems"][0]["level"], "alarm");
        assert_eq!(v["lora_url"], lora_url);
    }

    #[test]
    fn api_status_reports_a_dead_service_as_an_error() {
        let (roc_url, _) = fake_upstream(ROC);
        let dead = format!("http://{}", free_listen_addr());
        let base = start(dead, roc_url);
        let v: serde_json::Value =
            serde_json::from_str(&ureq::get(&format!("{base}/api/status")).call().unwrap().into_string().unwrap()).unwrap();
        assert!(v["lora"].is_null());
        assert!(v["lora_error"].is_string());
        assert_eq!(v["problems"][0]["key"], "lora");
    }

    /// lora-server's /status.json checks roc-server live with a 2 s timeout,
    /// so when a remote roc-server is unreachable it answers slowly. The
    /// dashboard must still wait for it — otherwise a roc-server outage
    /// shows up as "lora-server not answering" and every node goes unknown.
    #[test]
    fn slow_lora_server_answer_is_still_used() {
        let (lora_url, _) = fake_upstream_with_delay(LORA, Duration::from_millis(2500));
        let (roc_url, _) = fake_upstream(ROC);
        let base = start(lora_url, roc_url);
        let v: serde_json::Value =
            serde_json::from_str(&ureq::get(&format!("{base}/api/status")).call().unwrap().into_string().unwrap()).unwrap();
        assert!(v["lora_error"].is_null(), "lora_error: {}", v["lora_error"]);
        assert_eq!(v["lora"]["nodes"][0]["addr"], 10);
    }

    #[test]
    fn testpunch_is_forwarded_with_upstream_status_and_body() {
        let (lora_url, posts) = fake_upstream(LORA);
        let (roc_url, _) = fake_upstream(ROC);
        let base = start(lora_url, roc_url);
        let resp = ureq::post(&format!("{base}/api/nodes/10/testpunch")).send_form(&[("station", "31")]);
        match resp {
            Err(ureq::Error::Status(400, r)) => assert_eq!(r.into_string().unwrap(), "set a test card number first"),
            other => panic!("expected the upstream 400, got {other:?}"),
        }
        let posts = posts.lock().unwrap();
        assert_eq!(posts.len(), 1);
        assert_eq!(posts[0].0, "/nodetestpunch");
        assert_eq!(posts[0].1, "addr=10&station=31");
    }

    #[test]
    fn competition_id_is_set_on_both_services() {
        let (lora_url, lora_posts) = fake_upstream(LORA);
        let (roc_url, roc_posts) = fake_upstream(ROC);
        let base = start(lora_url, roc_url);
        let resp = ureq::post(&format!("{base}/api/competition")).send_form(&[("competition_id", "spring cup")]).unwrap();
        let v: serde_json::Value = serde_json::from_str(&resp.into_string().unwrap()).unwrap();
        assert!(v["lora"].is_null() && v["roc"].is_null(), "both succeeded: {v}");
        assert_eq!(lora_posts.lock().unwrap()[0], ("/setcompetitionid".to_string(), "competition_id=spring+cup".to_string()));
        assert_eq!(roc_posts.lock().unwrap()[0], ("/setcompetitionid".to_string(), "competition_id=spring+cup".to_string()));
    }

    #[test]
    fn competition_id_reports_which_service_failed() {
        let (roc_url, _) = fake_upstream(ROC);
        let dead = format!("http://{}", free_listen_addr());
        let base = start(dead, roc_url);
        match ureq::post(&format!("{base}/api/competition")).send_form(&[("competition_id", "10")]) {
            Err(ureq::Error::Status(502, r)) => {
                let v: serde_json::Value = serde_json::from_str(&r.into_string().unwrap()).unwrap();
                assert!(v["lora"].is_string() && v["roc"].is_null(), "{v}");
            }
            other => panic!("expected 502, got {other:?}"),
        }
        assert!(matches!(
            ureq::post(&format!("{base}/api/competition")).send_form(&[("competition_id", "  ")]),
            Err(ureq::Error::Status(400, _))
        ));
    }

    #[test]
    fn settime_is_forwarded() {
        let (lora_url, posts) = fake_upstream(LORA);
        let (roc_url, _) = fake_upstream(ROC);
        let base = start(lora_url, roc_url);
        let resp = ureq::post(&format!("{base}/api/settime")).send_string("addr=all").unwrap();
        assert_eq!(resp.into_string().unwrap(), "ok");
        assert_eq!(posts.lock().unwrap().as_slice(), [("/settime".to_string(), "addr=all".to_string())]);
    }

    #[test]
    fn clear_competition_is_forwarded() {
        let (lora_url, _) = fake_upstream(LORA);
        let (roc_url, posts) = fake_upstream(ROC);
        let base = start(lora_url, roc_url);
        let resp = ureq::post(&format!("{base}/api/competitions/clear")).send_string("competition_id=a+b&confirm=a+b").unwrap();
        assert_eq!(resp.into_string().unwrap(), "{\"deleted\": 3}");
        let posts = posts.lock().unwrap();
        assert_eq!(posts.as_slice(), [("/clearcompetition".to_string(), "competition_id=a+b&confirm=a+b".to_string())]);
    }

    #[test]
    fn testpunch_rejects_a_bad_address() {
        let (lora_url, posts) = fake_upstream(LORA);
        let (roc_url, _) = fake_upstream(ROC);
        let base = start(lora_url, roc_url);
        assert!(matches!(ureq::post(&format!("{base}/api/nodes/abc/testpunch")).call(), Err(ureq::Error::Status(400, _))));
        assert!(posts.lock().unwrap().is_empty());
    }
}
