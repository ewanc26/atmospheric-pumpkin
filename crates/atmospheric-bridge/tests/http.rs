//! Router-level tests of the loopback HTTP bridge: a real worker on an empty
//! temp data dir (no network: nothing is configured, so it only emits its
//! startup events), driven through `tower::ServiceExt::oneshot`.

use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use atmospheric::session::SessionState;
use atmospheric::worker::WorkerOptions;
use atmospheric::{Command, Event, PlayerSessionState};
use atmospheric_bridge::{BODY_LIMIT, Bridge, Settings, allowed_hosts, router};
use axum::Router;
use axum::body::Body;
use axum::http::{Request, StatusCode, header};
use http_body_util::BodyExt;
use serde_json::{Value, json};
use tower::ServiceExt;

const HOST: &str = "127.0.0.1:8788";
const TOKEN: &str = "test-token";
const PLAYER_UUID: &str = "00000000-0000-4000-8000-000000000001";

fn temp_dir(tag: &str) -> PathBuf {
    static NEXT: AtomicU64 = AtomicU64::new(0);
    let dir = std::env::temp_dir().join(format!(
        "atmospheric-bridge-{tag}-{}-{}",
        std::process::id(),
        NEXT.fetch_add(1, Ordering::Relaxed)
    ));
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

struct Harness {
    bridge: Arc<Bridge>,
    app: Router,
}

impl Harness {
    fn start(tag: &str) -> Self {
        let options = WorkerOptions::new(temp_dir(tag)).no_browser();
        let bridge = Bridge::start(options, 64).expect("start the bridge");
        let app = router(
            Arc::clone(&bridge),
            Settings {
                token: TOKEN.to_owned(),
                allowed_hosts: allowed_hosts(8788),
            },
        );
        Self { bridge, app }
    }

    async fn send(&self, request: Request<Body>) -> (StatusCode, Value) {
        let response = self.app.clone().oneshot(request).await.unwrap();
        let status = response.status();
        let bytes = response.into_body().collect().await.unwrap().to_bytes();
        let body = if bytes.is_empty() {
            Value::Null
        } else {
            serde_json::from_slice(&bytes).expect("JSON response body")
        };
        (status, body)
    }

    async fn post_command(&self, body: &str) -> (StatusCode, Value) {
        self.send(
            with_token(command_request(), Some(TOKEN))
                .body(Body::from(body.to_owned()))
                .unwrap(),
        )
        .await
    }

    async fn get(&self, uri: &str) -> (StatusCode, Value) {
        self.send(
            with_token(Request::get(uri).header(header::HOST, HOST), Some(TOKEN))
                .body(Body::empty())
                .unwrap(),
        )
        .await
    }

    /// The unparsed `/events` body, so a test can pin serde's exact field
    /// order and external tag, not just the parsed JSON.
    async fn get_raw(&self, uri: &str) -> String {
        let response = self
            .app
            .clone()
            .oneshot(
                with_token(Request::get(uri).header(header::HOST, HOST), Some(TOKEN))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        let bytes = response.into_body().collect().await.unwrap().to_bytes();
        String::from_utf8(bytes.to_vec()).unwrap()
    }

    /// Long-poll `/events` from `after` until an event matches `pred`;
    /// returns that event's JSON and its sequence number.
    async fn wait_event(&self, mut after: u64, pred: impl Fn(&Value) -> bool) -> (Value, u64) {
        let deadline = Instant::now() + Duration::from_secs(20);
        while Instant::now() < deadline {
            let (status, page) = self
                .get(&format!("/events?after={after}&wait_ms=1000"))
                .await;
            assert_eq!(status, StatusCode::OK, "{page}");
            for entry in page["events"].as_array().unwrap() {
                if pred(&entry["event"]) {
                    return (entry["event"].clone(), entry["seq"].as_u64().unwrap());
                }
            }
            after = page["next"].as_u64().unwrap();
        }
        panic!("timed out waiting for a bridge event");
    }

    fn shutdown(&self) {
        self.bridge.shutdown();
        self.bridge.join();
    }
}

fn with_token(
    request: axum::http::request::Builder,
    token: Option<&str>,
) -> axum::http::request::Builder {
    match token {
        Some(token) => request.header(header::AUTHORIZATION, format!("Bearer {token}")),
        None => request,
    }
}

fn command_request() -> axum::http::request::Builder {
    Request::post("/command")
        .header(header::HOST, HOST)
        .header(header::CONTENT_TYPE, "application/json")
}

#[tokio::test]
async fn startup_events_use_the_stdio_wire_format() {
    let harness = Harness::start("startup");
    let (event, seq) = harness.wait_event(0, |e| e.get("Session").is_some()).await;
    assert_eq!(
        event,
        serde_json::to_value(Event::Session(SessionState::LoggedOut)).unwrap()
    );
    assert_eq!(event, json!({ "Session": "LoggedOut" }));
    assert!(seq >= 1);
    let (gate, _) = harness
        .wait_event(0, |e| e.get("JoinGateState").is_some())
        .await;
    assert_eq!(gate["JoinGateState"]["enabled"], json!(false));

    // Reads are non-destructive: the same cursor returns the same events.
    let (_, first) = harness.get("/events?after=0").await;
    let (_, again) = harness.get("/events?after=0").await;
    assert_eq!(first["events"], again["events"]);
    assert_eq!(first["missed"], json!(0));
    assert_eq!(first["reset"], json!(false));
    assert_eq!(first["stopped"], json!(false));
    assert!(first["instance"].as_str().is_some_and(|i| !i.is_empty()));
    harness.shutdown();
}

#[tokio::test]
async fn a_command_is_acknowledged_and_its_event_follows_the_cursor() {
    let harness = Harness::start("status");
    // Let the startup events land first.
    harness
        .wait_event(0, |e| e.get("JoinGateState").is_some())
        .await;

    let body = serde_json::to_string(&Command::ServerAccountStatus).unwrap();
    assert_eq!(body, r#""ServerAccountStatus""#);
    let (status, ack) = harness.post_command(&body).await;
    assert_eq!(status, StatusCode::ACCEPTED, "{ack}");
    assert_eq!(ack["accepted"], json!(true));
    let cursor = ack["cursor"].as_u64().unwrap();
    assert!(cursor >= 2, "startup events precede the cursor: {ack}");
    let request_id = ack["request_id"].as_str().unwrap();
    assert!(!request_id.is_empty());
    assert!(ack.get("client_request_id").is_none());

    let (event, seq) = harness
        .wait_event(cursor, |e| e.get("ServerAccount").is_some())
        .await;
    assert!(seq > cursor);
    let expected = Event::ServerAccount {
        state: SessionState::LoggedOut,
        handle: None,
        did: None,
    };
    assert_eq!(event, serde_json::to_value(&expected).unwrap());
    let (_, page) = harness
        .get(&format!("/events?after={cursor}&limit=100"))
        .await;
    let entry = page["events"]
        .as_array()
        .unwrap()
        .iter()
        .find(|e| e["event"].get("ServerAccount").is_some())
        .unwrap();
    assert_eq!(entry["request_id"], json!(request_id));

    // The raw body carries the stdio line byte-for-byte (serde's field
    // order, not a re-sorted map), so a serde-free parser sees the same text.
    let line = serde_json::to_string(&expected).unwrap();
    assert_eq!(
        line,
        r#"{"ServerAccount":{"state":"LoggedOut","handle":null,"did":null}}"#
    );
    let response = harness
        .app
        .clone()
        .oneshot(
            with_token(
                Request::get(format!("/events?after={cursor}")).header(header::HOST, HOST),
                Some(TOKEN),
            )
            .body(Body::empty())
            .unwrap(),
        )
        .await
        .unwrap();
    let raw = response.into_body().collect().await.unwrap().to_bytes();
    let raw = String::from_utf8(raw.to_vec()).unwrap();
    assert!(raw.contains(&format!(r#""event":{line}"#)), "{raw}");
    harness.shutdown();
}

#[tokio::test]
async fn per_player_commands_and_events_use_the_stdio_wire_shape() {
    let harness = Harness::start("player-session");
    harness
        .wait_event(0, |e| e.get("JoinGateState").is_some())
        .await;
    let cursor = harness.get("/state").await.1["cursor"].as_u64().unwrap();

    // A client companion writes the command line exactly as the stdio worker
    // reads it: externally tagged, with fields in declaration order.
    let command = Command::PlayerSessionStatus {
        request_id: 7,
        player_uuid: PLAYER_UUID.to_owned(),
        player_name: "Alex".to_owned(),
    };
    let body = serde_json::to_string(&command).unwrap();
    assert_eq!(
        body,
        r#"{"PlayerSessionStatus":{"request_id":7,"player_uuid":"00000000-0000-4000-8000-000000000001","player_name":"Alex"}}"#
    );
    let (status, ack) = harness.post_command(&body).await;
    assert_eq!(status, StatusCode::ACCEPTED, "{ack}");
    let ack_cursor = ack["cursor"].as_u64().unwrap();
    assert!(ack_cursor >= cursor);
    let request_id = ack["request_id"].as_str().unwrap();
    assert!(
        request_id.contains(&harness.bridge.instance().replace('-', ""))
            || request_id.contains('-')
    );

    let (event, seq) = harness
        .wait_event(ack_cursor, |e| {
            e.get("PlayerSessionStatus")
                .is_some_and(|body| body["request_id"] == json!(7))
        })
        .await;
    assert!(seq > ack_cursor);
    let reply = &event["PlayerSessionStatus"];
    assert_eq!(reply["request_id"], json!(7));
    let (_, page) = harness
        .get(&format!("/events?after={ack_cursor}&limit=100"))
        .await;
    let entry = page["events"]
        .as_array()
        .unwrap()
        .iter()
        .find(|e| {
            e["event"]
                .get("PlayerSessionStatus")
                .is_some_and(|body| body["request_id"] == json!(7))
        })
        .unwrap();
    assert_eq!(entry["request_id"], json!(request_id));
    assert_eq!(reply["player_uuid"], json!(PLAYER_UUID));
    assert_eq!(reply["player_name"], json!("Alex"));
    let state: PlayerSessionState = serde_json::from_value(reply["state"].clone()).unwrap();
    // No identity service is configured in this harness: the worker answers
    // with a local failure, never a capability URL.
    assert!(
        matches!(state, PlayerSessionState::Failed { .. }),
        "{state:?}"
    );
    let line = serde_json::to_string(&Event::PlayerSessionStatus {
        request_id: 7,
        player_uuid: PLAYER_UUID.to_owned(),
        player_name: "Alex".to_owned(),
        state,
    })
    .unwrap();
    assert!(line.starts_with(r#"{"PlayerSessionStatus":{"#), "{line}");
    let raw = harness
        .get_raw(&format!("/events?after={}&limit=1024", seq - 1))
        .await;
    assert!(raw.contains(&format!(r#""event":{line}"#)), "{raw}");
    harness.shutdown();
}

#[tokio::test]
async fn command_envelope_echoes_client_request_id_and_correlates() {
    let harness = Harness::start("envelope");
    harness
        .wait_event(0, |e| e.get("JoinGateState").is_some())
        .await;
    let body = json!({
        "request_id": "client-42",
        "command": "ServerAccountStatus"
    })
    .to_string();
    let (status, ack) = harness.post_command(&body).await;
    assert_eq!(status, StatusCode::ACCEPTED, "{ack}");
    assert_eq!(ack["client_request_id"], json!("client-42"));
    let request_id = ack["request_id"].as_str().unwrap();
    assert!(request_id.contains("client-42"));
    let cursor = ack["cursor"].as_u64().unwrap();
    let (_event, _seq) = harness
        .wait_event(cursor, |e| e.get("ServerAccount").is_some())
        .await;
    let (_, page) = harness
        .get(&format!("/events?after={cursor}&limit=100"))
        .await;
    let entry = page["events"]
        .as_array()
        .unwrap()
        .iter()
        .find(|e| e["event"].get("ServerAccount").is_some())
        .unwrap();
    assert_eq!(entry["request_id"], json!(request_id));
    harness.shutdown();
}

#[tokio::test]
async fn request_ids_are_unique_per_instance_and_change_on_restart() {
    let dir = temp_dir("restart-ids");
    let router_settings = Settings {
        token: TOKEN.to_owned(),
        allowed_hosts: allowed_hosts(HOST.parse::<std::net::SocketAddr>().unwrap().port()),
    };
    let bridge1 = Bridge::start(WorkerOptions::new(dir.clone()).no_browser(), 64).unwrap();
    let app1 = router(Arc::clone(&bridge1), router_settings.clone());
    let h1 = Harness {
        bridge: bridge1,
        app: app1,
    };
    let (_, a1) = h1.post_command(r#""ServerAccountStatus""#).await;
    let (_, a2) = h1.post_command(r#""ServerAccountStatus""#).await;
    assert_ne!(a1["request_id"], a2["request_id"]);
    assert!(
        a1["request_id"]
            .as_str()
            .unwrap()
            .starts_with(a1["instance"].as_str().unwrap())
    );
    let instance1 = a1["instance"].as_str().unwrap().to_owned();
    h1.shutdown();

    let bridge2 = Bridge::start(WorkerOptions::new(dir.clone()).no_browser(), 64).unwrap();
    let app2 = router(Arc::clone(&bridge2), router_settings);
    let h2 = Harness {
        bridge: bridge2,
        app: app2,
    };
    let (_, b1) = h2.post_command(r#""ServerAccountStatus""#).await;
    assert_ne!(b1["instance"], json!(instance1));
    assert_ne!(b1["request_id"], a1["request_id"]);
    let req2 = b1["request_id"].as_str().unwrap();
    assert!(req2.starts_with(b1["instance"].as_str().unwrap()));
    h2.shutdown();
    std::fs::remove_dir_all(dir).ok();
}

#[tokio::test]
async fn capability_url_is_forwarded_to_events_but_never_replayed_by_state() {
    let harness = Harness::start("capability");
    harness
        .wait_event(0, |e| e.get("JoinGateState").is_some())
        .await;
    let cursor = harness.get("/state").await.1["cursor"].as_u64().unwrap();
    let url = "https://auth.example/authorize?secret=one-time-capability";

    // PlayerSessionAuthorize is the one new event whose payload is a
    // capability URL. The bridge does not log or replay it; it only carries
    // it on the command/event channel for the requesting plugin to target.
    let authorize = Event::PlayerSessionAuthorize {
        request_id: 9,
        player_uuid: PLAYER_UUID.to_owned(),
        handle: "alex.test".to_owned(),
        url: url.to_owned(),
    };
    let wire = serde_json::to_string(&authorize).unwrap();
    assert_eq!(
        wire,
        r#"{"PlayerSessionAuthorize":{"request_id":9,"player_uuid":"00000000-0000-4000-8000-000000000001","handle":"alex.test","url":"https://auth.example/authorize?secret=one-time-capability"}}"#
    );
    let pushed = harness.bridge.journal().push(&authorize);
    assert!(pushed > cursor);

    let (event, seq) = harness
        .wait_event(cursor, |e| e.get("PlayerSessionAuthorize").is_some())
        .await;
    assert!(seq >= pushed);
    assert_eq!(event, serde_json::to_value(&authorize).unwrap());
    let raw = harness
        .get_raw(&format!("/events?after={}&limit=1024", pushed - 1))
        .await;
    assert!(raw.contains(&format!(r#""event":{wire}"#)), "{raw}");
    assert!(raw.contains(url), "{raw}");

    let (status, snapshot) = harness.get("/state").await;
    assert_eq!(status, StatusCode::OK);
    assert!(snapshot["cursor"].as_u64().unwrap() >= pushed);
    assert!(snapshot.get("PlayerSessionAuthorize").is_none());
    let mut keys: Vec<&String> = snapshot.as_object().unwrap().keys().collect();
    keys.sort();
    assert_eq!(keys, ["cursor", "instance", "join_gate", "session"]);
    let snapshot_text = serde_json::to_string(&snapshot).unwrap();
    assert!(!snapshot_text.contains(url), "{snapshot}");
    assert!(!snapshot_text.contains("auth.example"), "{snapshot}");
    harness.shutdown();
}

#[tokio::test]
async fn malformed_commands_are_rejected_without_reaching_the_worker() {
    let harness = Harness::start("framing");
    for body in [
        "",
        "{",
        "\"NoSuchCommand\"",
        "{\"PostText\":{}}",
        "\"Login\"\n\"Login\"",
    ] {
        let (status, reply) = harness.post_command(body).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "body {body:?}: {reply}");
        assert_eq!(reply["error"], json!("bad_command"));
        assert!(reply["message"].as_str().is_some_and(|m| !m.is_empty()));
    }

    // Unlike stdio, a bad command is answered directly, not as an event.
    let (_, page) = harness.get("/events?after=0").await;
    assert!(
        page["events"]
            .as_array()
            .unwrap()
            .iter()
            .all(|entry| entry["event"].get("Failed").is_none()),
        "{page}"
    );

    // The body must be declared JSON.
    for content_type in [
        None,
        Some("text/plain"),
        Some("application/x-www-form-urlencoded"),
    ] {
        let mut request = Request::post("/command").header(header::HOST, HOST);
        if let Some(content_type) = content_type {
            request = request.header(header::CONTENT_TYPE, content_type);
        }
        let (status, reply) = harness
            .send(
                with_token(request, Some(TOKEN))
                    .body(Body::from("\"Login\""))
                    .unwrap(),
            )
            .await;
        assert_eq!(status, StatusCode::UNSUPPORTED_MEDIA_TYPE);
        assert_eq!(reply["error"], json!("unsupported_media_type"));
    }
    let (status, _) = harness
        .send(
            with_token(
                Request::post("/command")
                    .header(header::HOST, HOST)
                    .header(header::CONTENT_TYPE, "application/json; charset=utf-8"),
                Some(TOKEN),
            )
            .body(Body::from("\"ColibriStatus\""))
            .unwrap(),
        )
        .await;
    assert_eq!(status, StatusCode::ACCEPTED);

    // Oversized bodies are refused before parsing.
    let huge = format!(
        "{{\"PostText\":{{\"text\":\"{}\"}}}}",
        "a".repeat(BODY_LIMIT)
    );
    let response = harness
        .app
        .clone()
        .oneshot(
            with_token(command_request(), Some(TOKEN))
                .body(Body::from(huge))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::PAYLOAD_TOO_LARGE);

    // Bad queries, unknown paths and wrong methods.
    let (status, reply) = harness.get("/events?after=minus-one").await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(reply["error"], json!("bad_query"));
    let (status, reply) = harness.get("/nope").await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    assert_eq!(reply["error"], json!("not_found"));
    let (status, _) = harness.get("/command").await;
    assert_eq!(status, StatusCode::METHOD_NOT_ALLOWED);
    harness.shutdown();
}

#[tokio::test]
async fn host_guard_rejects_non_loopback_hosts_on_every_route() {
    let harness = Harness::start("host");
    for host in [
        Some("evil.example"),
        Some("evil.example:8788"),
        Some("127.0.0.1:9999"),
        Some("127.0.0.1"),
        None,
    ] {
        for uri in ["/healthz", "/events", "/state", "/command"] {
            let mut request = if uri == "/command" {
                Request::post(uri).header(header::CONTENT_TYPE, "application/json")
            } else {
                Request::get(uri)
            };
            if let Some(host) = host {
                request = request.header(header::HOST, host);
            }
            let (status, reply) = harness
                .send(
                    with_token(request, Some(TOKEN))
                        .body(Body::from("\"ServerAccountStatus\""))
                        .unwrap(),
                )
                .await;
            assert_eq!(status, StatusCode::FORBIDDEN, "{host:?} {uri}");
            assert_eq!(reply["error"], json!("forbidden_host"));
        }
    }
    assert!(harness.bridge.is_running());
    for host in ["localhost:8788", "LOCALHOST:8788", "[::1]:8788"] {
        let (status, _) = harness
            .send(
                Request::get("/healthz")
                    .header(header::HOST, host)
                    .body(Body::empty())
                    .unwrap(),
            )
            .await;
        assert_eq!(status, StatusCode::OK, "{host}");
    }
    harness.shutdown();
}

#[tokio::test]
async fn origin_headers_are_rejected_on_every_route() {
    let harness = Harness::start("origin");
    for origin in ["http://evil.example", "null"] {
        for uri in ["/healthz", "/events", "/state", "/command"] {
            let mut request = if uri == "/command" {
                command_request()
            } else {
                Request::get(uri).header(header::HOST, HOST)
            };
            request = request.header(header::ORIGIN, origin);
            let (status, reply) = harness
                .send(
                    with_token(request, Some(TOKEN))
                        .body(Body::from("\"ServerAccountStatus\""))
                        .unwrap(),
                )
                .await;
            assert_eq!(status, StatusCode::FORBIDDEN, "{origin} {uri}");
            assert_eq!(reply["error"], json!("forbidden_origin"));
        }
    }
    assert!(harness.bridge.is_running());
    harness.shutdown();
}

#[tokio::test]
async fn bearer_token_gates_commands_events_and_state_but_not_health() {
    let harness = Harness::start("auth");
    for token in [
        None,
        Some("Bearer wrong"),
        Some("Basic test-token"),
        Some("Bearer"),
    ] {
        let (status, reply) = harness
            .send(
                with_token(command_request(), token)
                    .body(Body::from("\"ColibriStatus\""))
                    .unwrap(),
            )
            .await;
        assert_eq!(status, StatusCode::UNAUTHORIZED, "{token:?}");
        assert_eq!(reply["error"], json!("unauthorized"));
        for uri in ["/events", "/state"] {
            let (status, _) = harness
                .send(
                    with_token(Request::get(uri).header(header::HOST, HOST), token)
                        .body(Body::empty())
                        .unwrap(),
                )
                .await;
            assert_eq!(status, StatusCode::UNAUTHORIZED, "{uri} {token:?}");
        }
    }
    let response = harness
        .app
        .clone()
        .oneshot(
            command_request()
                .body(Body::from("\"ColibriStatus\""))
                .unwrap(),
        )
        .await
        .unwrap();
    assert!(
        response
            .headers()
            .get(header::WWW_AUTHENTICATE)
            .is_some_and(|value| value.to_str().unwrap().starts_with("Bearer"))
    );

    let (status, _) = harness.post_command("\"ColibriStatus\"").await;
    assert_eq!(status, StatusCode::ACCEPTED);
    let (status, page) = harness.get("/events?after=0").await;
    assert_eq!(status, StatusCode::OK);
    assert!(page["events"].is_array());
    let (status, snapshot) = harness.get("/state").await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        snapshot["instance"],
        harness.get("/state").await.1["instance"]
    );

    // Health stays public and says nothing about the account.
    let (status, health) = harness
        .send(
            Request::get("/healthz")
                .header(header::HOST, HOST)
                .body(Body::empty())
                .unwrap(),
        )
        .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(health["ok"], json!(true));
    assert_eq!(health["worker"], json!("running"));
    let mut keys: Vec<&String> = health.as_object().unwrap().keys().collect();
    keys.sort();
    assert_eq!(keys, ["ok", "version", "worker"]);
    harness.shutdown();
}

#[tokio::test]
async fn denied_commands_never_reach_the_worker() {
    let harness = Harness::start("deny");
    harness
        .wait_event(0, |e| e.get("JoinGateState").is_some())
        .await;
    let before = harness.get("/state").await.1["cursor"].as_u64().unwrap();
    for body in [
        "\"Shutdown\"",
        r#"{"PostImage":{"path":"/etc/passwd","alt_text":"","text":null,"automatic":false}}"#,
        r#"{"PostSkin":{"skin_path":null,"cape_path":null,"model":"default"}}"#,
        r#"{"SetProfileImage":{"field":"avatar","path":"/etc/passwd"}}"#,
    ] {
        let (status, reply) = harness.post_command(body).await;
        assert_eq!(status, StatusCode::FORBIDDEN, "{body}: {reply}");
        assert_eq!(reply["error"], json!("command_denied"));
    }
    // No denied command emitted an event, and the worker is still running.
    let after = harness.get("/state").await.1["cursor"].as_u64().unwrap();
    assert_eq!(after, before);
    assert!(harness.bridge.is_running());
    harness.shutdown();
}

#[tokio::test]
async fn state_replays_only_the_latest_state_events() {
    let harness = Harness::start("state");
    harness
        .wait_event(0, |e| e.get("JoinGateState").is_some())
        .await;
    let (status, snapshot) = harness.get("/state").await;
    assert_eq!(status, StatusCode::OK);
    assert!(snapshot["instance"].as_str().is_some_and(|i| !i.is_empty()));
    let cursor = snapshot["cursor"].as_u64().unwrap();
    assert!(cursor >= 2);
    assert_eq!(
        snapshot["join_gate"]["JoinGateState"]["enabled"],
        json!(false)
    );
    assert_eq!(snapshot["session"], json!({ "Session": "LoggedOut" }));

    // An ordinary command advances the cursor but does not turn /state into
    // a replay of the whole event history.
    let (status, _) = harness.post_command("\"ServerAccountStatus\"").await;
    assert_eq!(status, StatusCode::ACCEPTED);
    harness
        .wait_event(cursor, |e| e.get("ServerAccount").is_some())
        .await;
    let (_, later) = harness.get("/state").await;
    assert!(later["cursor"].as_u64().unwrap() > cursor);
    assert_eq!(later["join_gate"], snapshot["join_gate"]);
    assert_eq!(later["session"], snapshot["session"]);
    assert_eq!(later["instance"], snapshot["instance"]);
    assert!(later.get("ServerAccount").is_none());
    harness.shutdown();
}

#[tokio::test]
async fn wait_ms_is_capped_at_one_second() {
    let harness = Harness::start("wait");
    harness
        .wait_event(0, |e| e.get("JoinGateState").is_some())
        .await;
    let after = harness.get("/state").await.1["cursor"].as_u64().unwrap();
    let started = Instant::now();
    let (status, page) = harness
        .get(&format!("/events?after={after}&wait_ms=60000"))
        .await;
    assert_eq!(status, StatusCode::OK);
    assert!(started.elapsed() < Duration::from_secs(3), "{page}");
    assert!(page["events"].as_array().unwrap().is_empty());
    harness.shutdown();
}

#[tokio::test]
async fn shutdown_stops_the_worker_and_further_commands() {
    let harness = Harness::start("shutdown");
    let (status, _) = harness.get("/healthz").await;
    assert_eq!(status, StatusCode::OK);

    // Shutdown is deliberately not available over HTTP; the supervisor uses
    // a signal, which is what Bridge::shutdown() models here.
    harness.bridge.shutdown();
    let (status, health) = harness.get("/healthz").await;
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(health["worker"], json!("stopped"));

    let (status, reply) = harness.post_command("\"ColibriStatus\"").await;
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(reply["error"], json!("worker_stopped"));

    // The worker thread ends, the journal stops, and a long poll returns at
    // once with `stopped: true`.
    harness.bridge.join();
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        let (_, page) = harness.get("/events?after=1000000&wait_ms=30000").await;
        if page["stopped"] == json!(true) {
            break;
        }
        assert!(Instant::now() < deadline, "journal never stopped");
    }
    let (_, page) = harness.get("/events?after=0").await;
    let next = page["next"].as_u64().unwrap();
    let started = Instant::now();
    let (_, page) = harness
        .get(&format!("/events?after={next}&wait_ms=30000"))
        .await;
    assert!(started.elapsed() < Duration::from_secs(5));
    assert_eq!(page["stopped"], json!(true));
    assert_eq!(page["events"], json!([]));
}
