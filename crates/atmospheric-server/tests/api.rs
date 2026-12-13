//! End-to-end HTTP tests against the real router, without opening a TCP port.

use atmospheric_server::{ServerConfig, app, labeler::Labeler, store::LinkStore};
use axum::{
    Router,
    body::Body,
    http::{Method, Request, StatusCode, header},
};
use http_body_util::BodyExt;
use serde_json::{Value, json};
use std::{
    path::PathBuf,
    sync::atomic::{AtomicU64, Ordering},
};
use tower::ServiceExt;

const UUID_1: &str = "00000000-0000-4000-8000-000000000001";
const UUID_2: &str = "00000000-0000-4000-8000-000000000002";
const UUID_3: &str = "00000000-0000-4000-8000-000000000003";
const TOKEN: &str = "test-admin-token";
const LINK_TOKEN: &str = "test-link-token";

fn config() -> ServerConfig {
    ServerConfig {
        admin_token: Some(TOKEN.into()),
        link_token: Some(LINK_TOKEN.into()),
        public_url: Some("https://links.example".into()),
        oauth_resolver: None,
        labeler: None,
        skin_signer: None,
        operator: None,
        continuity: None,
        ledger: None,
    }
}

fn temp_path(tag: &str) -> PathBuf {
    static NEXT: AtomicU64 = AtomicU64::new(0);
    std::env::temp_dir()
        .join(format!(
            "atmospheric-server-api-{tag}-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ))
        .join("links.json")
}

async fn request(
    router: &Router,
    method: &str,
    path: &str,
    token: Option<&str>,
    body: Option<Value>,
) -> (StatusCode, Value) {
    let mut builder = Request::builder()
        .method(Method::from_bytes(method.as_bytes()).unwrap())
        .uri(path);
    if let Some(token) = token {
        builder = builder.header(header::AUTHORIZATION, format!("Bearer {token}"));
    }
    let body = if let Some(body) = body {
        builder = builder.header(header::CONTENT_TYPE, "application/json");
        Body::from(serde_json::to_vec(&body).unwrap())
    } else {
        Body::empty()
    };
    let response = router
        .clone()
        .oneshot(builder.body(body).unwrap())
        .await
        .unwrap();
    let status = response.status();
    let bytes = response.into_body().collect().await.unwrap().to_bytes();
    let value = if bytes.is_empty() {
        Value::Null
    } else {
        serde_json::from_slice(&bytes).unwrap()
    };
    (status, value)
}

#[tokio::test]
async fn links_are_public_but_writes_need_the_admin_token() {
    let path = temp_path("auth");
    let store = LinkStore::open(&path).unwrap();
    let router = app(store, config());

    let (status, body) = request(&router, "GET", "/healthz", None, None).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["status"], "ok");
    assert_eq!(body["links"], 0);

    let (status, _) = request(&router, "GET", "/missing", None, None).await;
    assert_eq!(status, StatusCode::NOT_FOUND);

    let link = json!({
        "player_name": "Alex",
        "did": "did:plc:alice",
        "handle": "alice.test"
    });
    let (status, _) = request(
        &router,
        "PUT",
        &format!("/v1/links/{UUID_1}"),
        None,
        Some(link.clone()),
    )
    .await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
    let (status, _) = request(
        &router,
        "PUT",
        &format!("/v1/links/{UUID_1}"),
        Some("wrong"),
        Some(link.clone()),
    )
    .await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);

    let (status, body) = request(
        &router,
        "PUT",
        &format!("/v1/links/{UUID_1}"),
        Some(TOKEN),
        Some(link),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED);
    assert_eq!(body["did"], "did:plc:alice");

    let (status, body) = request(&router, "GET", &format!("/v1/links/{UUID_1}"), None, None).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["player_uuid"], UUID_1);
    assert_eq!(body["handle"], "alice.test");

    let (status, _) = request(&router, "GET", "/v1/links", None, None).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
    let (status, body) = request(&router, "GET", "/v1/links", Some(TOKEN), None).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["total"], 1);

    let (status, _) = request(
        &router,
        "PUT",
        &format!("/v1/links/{UUID_1}"),
        Some(TOKEN),
        Some(json!({
            "player_name": "Alex",
            "did": "did:plc:alice2",
            "handle": null
        })),
    )
    .await;
    assert_eq!(status, StatusCode::OK);

    let (status, _) = request(&router, "GET", "/v1/links/not-a-uuid", None, None).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);

    let (status, _) = request(
        &router,
        "DELETE",
        &format!("/v1/links/{UUID_1}"),
        Some(TOKEN),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::NO_CONTENT);
    let (status, _) = request(&router, "GET", &format!("/v1/links/{UUID_1}"), None, None).await;
    assert_eq!(status, StatusCode::NOT_FOUND);

    let _ = std::fs::remove_dir_all(path.parent().unwrap());
}

async fn raw_request(
    router: &Router,
    method: &str,
    path: &str,
    content_type: Option<&str>,
    body: &str,
) -> (StatusCode, String) {
    let mut builder = Request::builder()
        .method(Method::from_bytes(method.as_bytes()).unwrap())
        .uri(path);
    if let Some(content_type) = content_type {
        builder = builder.header(header::CONTENT_TYPE, content_type);
    }
    let response = router
        .clone()
        .oneshot(builder.body(Body::from(body.to_owned())).unwrap())
        .await
        .unwrap();
    let status = response.status();
    let bytes = response.into_body().collect().await.unwrap().to_bytes();
    (status, String::from_utf8_lossy(&bytes).into_owned())
}

#[tokio::test]
async fn browser_link_lifetime_is_bounded_and_applied() {
    let path = temp_path("browser-ttl");
    let store = LinkStore::open(&path).unwrap();
    let router = app(store, config());
    let clock = || {
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_secs()
    };

    let before = clock();
    let (status, body) = request(
        &router,
        "POST",
        "/v1/browser/pairings",
        Some(LINK_TOKEN),
        Some(json!({ "player_uuid": UUID_2, "player_name": "Bob", "ttl_seconds": 120 })),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED);
    let after = clock();
    let expires_at = body["expires_at"].as_u64().unwrap();
    assert!(expires_at >= before + 120);
    assert!(expires_at <= after + 120);

    let (status, body) = request(
        &router,
        "POST",
        "/v1/browser/pairings",
        Some(LINK_TOKEN),
        Some(json!({ "player_uuid": UUID_2, "player_name": "Bob", "ttl_seconds": 59 })),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert!(body["error"].as_str().unwrap().contains("ttl_seconds"));

    let (status, _) = request(
        &router,
        "POST",
        "/v1/browser/pairings",
        Some(LINK_TOKEN),
        Some(json!({ "player_uuid": UUID_2, "player_name": "Bob", "ttl_seconds": 3_601 })),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    let _ = std::fs::remove_dir_all(path.parent().unwrap());
}

#[tokio::test]
async fn browser_links_need_the_shared_game_server_token() {
    let path = temp_path("browser");
    let store = LinkStore::open(&path).unwrap();
    let router = app(store, config());

    let (status, _) = request(
        &router,
        "POST",
        "/v1/browser/pairings",
        None,
        Some(json!({ "player_uuid": UUID_1, "player_name": "Alex" })),
    )
    .await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);

    let (status, _) = request(
        &router,
        "POST",
        "/v1/browser/pairings",
        Some(TOKEN),
        Some(json!({ "player_uuid": UUID_1, "player_name": "Alex" })),
    )
    .await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);

    let (status, body) = request(
        &router,
        "POST",
        "/v1/browser/pairings",
        Some(LINK_TOKEN),
        Some(json!({ "player_uuid": UUID_1, "player_name": "Alex" })),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED);
    let url = body["url"].as_str().unwrap().to_owned();
    assert!(url.starts_with("https://links.example/link/"));
    assert!(body["expires_at"].as_u64().unwrap() > 0);

    let link_path = url.trim_start_matches("https://links.example");
    let (status, page) = raw_request(&router, "GET", link_path, None, "").await;
    assert_eq!(status, StatusCode::OK);
    assert!(page.contains("Alex"));
    assert!(page.contains("name=\"handle\""));

    let (status, metadata) =
        request(&router, "GET", "/oauth-client-metadata.json", None, None).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        metadata["client_id"],
        "https://links.example/oauth-client-metadata.json"
    );
    assert_eq!(
        metadata["redirect_uris"][0],
        "https://links.example/link/callback"
    );

    let (status, _) = raw_request(
        &router,
        "GET",
        "/link/callback?state=unknown&code=code",
        None,
        "",
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);

    let (status, _) = raw_request(&router, "GET", "/link/not-a-token", None, "").await;
    assert_eq!(status, StatusCode::NOT_FOUND);

    let _ = std::fs::remove_dir_all(path.parent().unwrap());
}

fn required_fields(document: &Value, expected: &[&str]) {
    let required = document["required"].as_array().unwrap();
    for field in expected {
        assert!(
            required.iter().any(|value| value.as_str() == Some(field)),
            "missing required field {field}"
        );
    }
}

#[tokio::test]
async fn lexicons_are_public_and_unknown_documents_are_not_found() {
    let path = temp_path("lexicons");
    let store = LinkStore::open(&path).unwrap();
    let router = app(store, config());
    let nsids = [
        "club.atmospheric.mod.decision",
        "at.atpcraft.player.chat",
        "at.atpcraft.player.defs",
        "at.atpcraft.player.skin",
        "at.atpcraft.player.snapshot",
        "at.atpcraft.server.profile",
    ];

    let response = router
        .clone()
        .oneshot(
            Request::builder()
                .uri("/lexicons")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(
        response.headers()[header::CONTENT_TYPE].to_str().unwrap(),
        "text/html; charset=utf-8"
    );
    assert_eq!(
        response.headers()[header::ACCESS_CONTROL_ALLOW_ORIGIN]
            .to_str()
            .unwrap(),
        "*"
    );
    let bytes = response.into_body().collect().await.unwrap().to_bytes();
    let page = String::from_utf8(bytes.to_vec()).unwrap();
    for nsid in nsids {
        assert!(page.contains(&format!("/lexicons/{nsid}.json")), "{nsid}");
    }

    for nsid in nsids {
        let response = router
            .clone()
            .oneshot(
                Request::builder()
                    .uri(format!("/lexicons/{nsid}.json"))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(
            response.headers()[header::CONTENT_TYPE].to_str().unwrap(),
            "application/json"
        );
        assert_eq!(
            response.headers()[header::ACCESS_CONTROL_ALLOW_ORIGIN]
                .to_str()
                .unwrap(),
            "*"
        );
        let bytes = response.into_body().collect().await.unwrap().to_bytes();
        let document: Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(document["lexicon"], 1);
        assert_eq!(document["id"], nsid);
        match nsid {
            "club.atmospheric.mod.decision" => {
                required_fields(
                    &document["defs"]["main"]["record"],
                    &[
                        "collection",
                        "kind",
                        "subject",
                        "category",
                        "scope",
                        "issuer",
                        "createdAt",
                        "signingKey",
                        "signature",
                    ],
                );
            }
            "at.atpcraft.player.chat" => {
                required_fields(
                    &document["defs"]["main"]["record"],
                    &["sentAt", "message", "server"],
                );
            }
            "at.atpcraft.player.defs" => {
                for name in [
                    "summary",
                    "position",
                    "score",
                    "teamSummary",
                    "aspect",
                    "endorsement",
                ] {
                    assert!(document["defs"].get(name).is_some(), "{name}");
                }
            }
            "at.atpcraft.player.skin" => {
                required_fields(
                    &document["defs"]["main"]["record"],
                    &["timestamp", "endorsements"],
                );
            }
            "at.atpcraft.player.snapshot" => {
                required_fields(
                    &document["defs"]["main"]["record"],
                    &["version", "issuedAt", "summary", "aspects", "endorsements"],
                );
            }
            "at.atpcraft.server.profile" => {
                required_fields(
                    &document["defs"]["main"]["record"],
                    &[
                        "name",
                        "minecraftVersion",
                        "atpcraftVersion",
                        "signingKey",
                        "updatedAt",
                    ],
                );
            }
            other => panic!("unexpected lexicon {other}"),
        }
    }

    for path in [
        "/lexicons/com.example.unknown.json",
        "/lexicons/at.atpcraft.player.chat",
        "/lexicons/..%2Fsecrets.json",
    ] {
        let response = router
            .clone()
            .oneshot(Request::builder().uri(path).body(Body::empty()).unwrap())
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::NOT_FOUND, "{path}");
    }

    let _ = std::fs::remove_dir_all(path.parent().unwrap());
}

#[tokio::test]
async fn labeler_identity_reports_the_signing_key_and_public_endpoint() {
    let path = temp_path("labeler-identity-off");
    let store = LinkStore::open(&path).unwrap();
    let (status, body) = request(
        &app(store, config()),
        "GET",
        "/v1/labeler/identity",
        None,
        None,
    )
    .await;
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(body["error"], "NotEnabled");

    let path = temp_path("labeler-identity");
    let store = LinkStore::open(&path).unwrap();
    let labeler = Labeler::open(path.parent().unwrap().join("labeler"), "did:plc:labeler").unwrap();
    let signing_key = labeler.did_key();
    let mut enabled = config();
    enabled.public_url = Some("https://labels.example".into());
    enabled.labeler = Some(labeler);
    let (status, body) = request(
        &app(store, enabled),
        "GET",
        "/v1/labeler/identity",
        None,
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["did"], "did:plc:labeler");
    assert_eq!(body["signingKey"], signing_key);
    assert!(
        body["signingKey"]
            .as_str()
            .unwrap()
            .starts_with("did:key:zQ3sh")
    );
    assert_eq!(body["endpoint"], "https://labels.example");

    // Without a public URL the identity still reports the key; the caller
    // explains that ATMOSPHERIC_SERVER_PUBLIC_URL must be set.
    let path = temp_path("labeler-identity-no-url");
    let store = LinkStore::open(&path).unwrap();
    let labeler = Labeler::open(path.parent().unwrap().join("labeler"), "did:plc:labeler").unwrap();
    let mut no_url = config();
    no_url.public_url = None;
    no_url.labeler = Some(labeler);
    let (status, body) = request(
        &app(store, no_url),
        "GET",
        "/v1/labeler/identity",
        None,
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["endpoint"], Value::Null);
    let _ = std::fs::remove_dir_all(path.parent().unwrap());
}

#[tokio::test]
async fn labeler_status_reports_counts_to_the_admin_token_only() {
    let path = temp_path("labeler-status");
    let store = LinkStore::open(&path).unwrap();
    let labeler = Labeler::open(path.parent().unwrap().join("labeler"), "did:plc:labeler").unwrap();
    let mut config = config();
    config.labeler = Some(labeler);
    let router = app(store, config);

    let (status, _) = request(&router, "GET", "/v1/labeler/status", None, None).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);

    let (status, body) = request(&router, "GET", "/v1/labeler/status", Some(TOKEN), None).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["did"], "did:plc:labeler");
    assert_eq!(body["labels_emitted"], 0);
    assert_eq!(body["active_labels"], 0);

    let (status, _) = request(
        &router,
        "POST",
        "/v1/labeler/labels",
        Some(TOKEN),
        Some(json!({ "uri": "did:plc:alice", "val": "online" })),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED);

    let (status, body) = request(&router, "GET", "/v1/labeler/status", Some(TOKEN), None).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["labels_emitted"], 1);
    assert_eq!(body["active_labels"], 1);
}

#[tokio::test]
async fn labeler_emits_and_serves_query_labels() {
    let path = temp_path("labeler");
    let store = LinkStore::open(&path).unwrap();
    let labeler = Labeler::open(path.parent().unwrap().join("labeler"), "did:plc:labeler").unwrap();
    let mut config = config();
    config.labeler = Some(labeler);
    let router = app(store, config);

    let (status, _) = request(
        &router,
        "POST",
        "/v1/labeler/labels",
        None,
        Some(json!({ "uri": "did:plc:alice", "val": "online" })),
    )
    .await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);

    let (status, body) = request(
        &router,
        "POST",
        "/v1/labeler/labels",
        Some(TOKEN),
        Some(json!({ "uri": "did:plc:alice", "val": "online" })),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED);
    assert_eq!(body["seq"], 1);
    assert_eq!(body["label"]["src"], "did:plc:labeler");
    assert_eq!(body["label"]["uri"], "did:plc:alice");
    assert_eq!(body["label"]["val"], "online");
    assert!(body["label"].get("neg").is_none());
    assert!(body["label"]["sig"]["$bytes"].as_str().unwrap().len() > 80);

    let (status, body) = request(
        &router,
        "GET",
        "/xrpc/com.atproto.label.queryLabels",
        None,
        None,
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(body["error"], "InvalidRequest");
    assert!(body["message"].as_str().unwrap().contains("uriPatterns"));

    let (status, body) = request(
        &router,
        "GET",
        "/xrpc/com.atproto.label.queryLabels?uriPatterns=did%3Aplc%3Aalice",
        None,
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["labels"].as_array().unwrap().len(), 1);
    assert!(body.get("cursor").is_none());

    let (status, body) = request(
        &router,
        "GET",
        "/xrpc/com.atproto.label.queryLabels?uriPatterns=did%3Aplc%3A%2A&sources=did%3Aplc%3Alabeler",
        None,
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["labels"].as_array().unwrap().len(), 1);

    let (status, body) = request(
        &router,
        "GET",
        "/xrpc/com.atproto.label.queryLabels?uriPatterns=%2A&sources=did%3Aplc%3Aother",
        None,
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["labels"].as_array().unwrap().len(), 0);

    for (uri, val) in [("did:plc:bob", "player"), ("did:plc:carol", "admin")] {
        let (status, _) = request(
            &router,
            "POST",
            "/v1/labeler/labels",
            Some(TOKEN),
            Some(json!({ "uri": uri, "val": val })),
        )
        .await;
        assert_eq!(status, StatusCode::CREATED);
    }
    let (status, body) = request(
        &router,
        "GET",
        "/xrpc/com.atproto.label.queryLabels?uriPatterns=%2A&limit=2",
        None,
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["labels"].as_array().unwrap().len(), 2);
    assert_eq!(body["cursor"], "2");
    let (status, body) = request(
        &router,
        "GET",
        "/xrpc/com.atproto.label.queryLabels?uriPatterns=%2A&limit=2&cursor=2",
        None,
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["labels"].as_array().unwrap().len(), 1);

    let (status, _) = request(
        &router,
        "POST",
        "/v1/labeler/labels",
        Some(TOKEN),
        Some(json!({
            "uri": "did:plc:dave",
            "val": "online",
            "exp": "1970-01-01T00:00:01Z"
        })),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED);
    let (status, body) = request(
        &router,
        "GET",
        "/xrpc/com.atproto.label.queryLabels?uriPatterns=did%3Aplc%3Adave",
        None,
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["labels"].as_array().unwrap().len(), 0);

    let _ = std::fs::remove_dir_all(path.parent().unwrap());
}

#[tokio::test]
async fn public_xrpc_reads_allow_cross_origin_browsers() {
    let path = temp_path("cors");
    let store = LinkStore::open(&path).unwrap();
    let labeler = Labeler::open(path.parent().unwrap().join("labeler"), "did:plc:labeler").unwrap();
    let mut config = config();
    config.labeler = Some(labeler);
    let router = app(store, config);

    let response = router
        .clone()
        .oneshot(
            Request::builder()
                .uri("/xrpc/com.atproto.label.queryLabels?uriPatterns=%2A")
                .header(header::ORIGIN, "https://bsky.app")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(response.headers()[header::ACCESS_CONTROL_ALLOW_ORIGIN], "*");

    let preflight = router
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::OPTIONS)
                .uri("/xrpc/com.atproto.label.queryLabels")
                .header(header::ORIGIN, "https://bsky.app")
                .header(header::ACCESS_CONTROL_REQUEST_METHOD, "GET")
                .header(
                    header::ACCESS_CONTROL_REQUEST_HEADERS,
                    "atproto-accept-labelers, atproto-proxy",
                )
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(preflight.status(), StatusCode::OK);
    assert_eq!(
        preflight.headers()[header::ACCESS_CONTROL_ALLOW_ORIGIN],
        "*"
    );
    let allowed = preflight.headers()[header::ACCESS_CONTROL_ALLOW_HEADERS]
        .to_str()
        .unwrap()
        .to_ascii_lowercase();
    assert!(allowed.contains("atproto-accept-labelers"), "{allowed}");
    assert!(allowed.contains("atproto-proxy"), "{allowed}");

    let _ = std::fs::remove_dir_all(path.parent().unwrap());
}

#[tokio::test]
async fn pairing_claims_once_and_survives_a_restart() {
    let path = temp_path("pairing");
    let store = LinkStore::open(&path).unwrap();
    let router = app(store.clone(), config());

    let (status, body) = request(
        &router,
        "POST",
        "/v1/pairings",
        Some(TOKEN),
        Some(json!({
            "player_uuid": UUID_2,
            "player_name": "Steve",
            "ttl_seconds": 120
        })),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED);
    let code = body["code"].as_str().unwrap().to_owned();

    let (status, body) = request(
        &router,
        "POST",
        "/v1/pairings/claim",
        None,
        Some(json!({
            "code": code.to_lowercase(),
            "did": "did:plc:bob",
            "handle": "Bob.Test"
        })),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["player_name"], "Steve");
    assert_eq!(body["handle"], "bob.test");

    let (status, _) = request(
        &router,
        "POST",
        "/v1/pairings/claim",
        None,
        Some(json!({
            "code": code,
            "did": "did:plc:other",
            "handle": null
        })),
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);

    let (status, _) = request(
        &router,
        "POST",
        "/v1/pairings",
        Some(TOKEN),
        Some(json!({
            "player_uuid": UUID_3,
            "player_name": "Herobrine"
        })),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED);
    let (status, body) = request(
        &router,
        "POST",
        "/v1/pairings",
        Some(TOKEN),
        Some(json!({
            "player_uuid": UUID_3,
            "player_name": "Herobrine"
        })),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED);
    let code = body["code"].as_str().unwrap().to_owned();
    let (status, _) = request(
        &router,
        "POST",
        "/v1/pairings/claim",
        None,
        Some(json!({
            "code": code,
            "did": "not-a-did",
            "handle": null
        })),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    let (status, _) = request(
        &router,
        "POST",
        "/v1/pairings/claim",
        None,
        Some(json!({
            "code": code,
            "did": "did:plc:herobrine",
            "handle": null
        })),
    )
    .await;
    assert_eq!(status, StatusCode::OK);

    drop(router);
    drop(store);
    let reopened = LinkStore::open(&path).unwrap();
    let link = reopened.link(UUID_2).await.unwrap().unwrap();
    assert_eq!(link.did, "did:plc:bob");
    assert!(reopened.link(UUID_3).await.unwrap().is_some());

    let _ = std::fs::remove_dir_all(path.parent().unwrap());
}
