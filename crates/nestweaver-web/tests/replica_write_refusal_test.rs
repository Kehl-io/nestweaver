//! nw-888: a read-only snapshot replica must refuse every UI write at one
//! choke point, and a newly added mutating route must be refused by default.

use axum::body::Body;
use axum::http::{Method, Request, StatusCode};
use nestweaver_store::GraphStore;
use nestweaver_web::create_router;
use nestweaver_web::state::{AppState, VaultDerivationHttp};
use serde_json::{Value, json};
use tower::ServiceExt;

fn app(read_only: bool) -> (axum::Router, tempfile::TempDir, std::path::PathBuf) {
    let dir = tempfile::tempdir().unwrap();
    let db_path = dir.path().join("replica.lbug");
    let store = GraphStore::open_or_create(&db_path).unwrap();
    let state = AppState::new(store, None, db_path.clone());
    let _ = state.vault_derivation.set(VaultDerivationHttp {
        data_instance_id: "test-instance".to_string(),
        read_only,
        max_note_bytes: 1 << 20,
        snapshot_derivation: None,
    });
    (create_router(state), dir, db_path)
}

async fn send(
    app: &axum::Router,
    method: Method,
    uri: &str,
    body: Option<Value>,
) -> (StatusCode, Value) {
    let mut builder = Request::builder().method(method).uri(uri);
    let body = match body {
        Some(value) => {
            builder = builder.header("content-type", "application/json");
            Body::from(value.to_string())
        }
        None => Body::empty(),
    };
    let response = app
        .clone()
        .oneshot(builder.body(body).unwrap())
        .await
        .unwrap();
    let status = response.status();
    let bytes = axum::body::to_bytes(response.into_body(), 1 << 20)
        .await
        .unwrap();
    (
        status,
        serde_json::from_slice(&bytes).unwrap_or(Value::Null),
    )
}

fn files_in(dir: &std::path::Path) -> Vec<String> {
    let mut names: Vec<String> = std::fs::read_dir(dir)
        .unwrap()
        .filter_map(|entry| entry.ok())
        .map(|entry| entry.file_name().to_string_lossy().into_owned())
        .filter(|name| {
            ["perspectives", "canvases", "presentations"]
                .iter()
                .any(|k| name.contains(k))
        })
        .collect();
    names.sort();
    names
}

/// Every non-GET route declared in the UI router, read from its source so a
/// route added later is enumerated without anyone remembering to list it.
fn declared_write_routes() -> Vec<(String, Vec<&'static str>)> {
    let source = include_str!("../src/lib.rs");
    let router = source
        .split("pub fn create_router")
        .nth(1)
        .and_then(|rest| rest.split("pub fn create_admin_router").next())
        .expect("create_router source");
    let mut routes = Vec::new();
    for chunk in router.split(".route(").skip(1) {
        let Some(start) = chunk.find('"') else {
            continue;
        };
        let Some(len) = chunk[start + 1..].find('"') else {
            continue;
        };
        let path = chunk[start + 1..start + 1 + len].to_string();
        // Splitting on `.route(` already ends each chunk at the next route.
        let handlers = &chunk[start + 1 + len..];
        let methods: Vec<&'static str> = [
            ("post(", "POST"),
            ("put(", "PUT"),
            ("patch(", "PATCH"),
            ("delete(", "DELETE"),
        ]
        .iter()
        .filter(|(needle, _)| handlers.contains(needle))
        .map(|(_, method)| *method)
        .collect();
        if !methods.is_empty() && path.starts_with("/api/") {
            routes.push((path, methods));
        }
    }
    routes
}

fn concrete(path: &str) -> String {
    let mut out = String::new();
    let mut in_param = false;
    for ch in path.chars() {
        match ch {
            '{' => {
                in_param = true;
                out.push_str("x1");
            }
            '}' => in_param = false,
            _ if !in_param => out.push(ch),
            _ => {}
        }
    }
    out
}

#[tokio::test]
async fn replica_refuses_every_declared_write_route_unless_it_is_a_listed_read() {
    let routes = declared_write_routes();
    assert!(
        routes.len() >= 8,
        "route scan found too few write routes: {routes:?}"
    );
    let (replica, _dir, _db) = app(true);
    for (path, methods) in routes {
        let uri = concrete(&path);
        let is_listed_read = nestweaver_web::replica_post_is_read(&uri);
        for method in methods {
            let body =
                Some(json!({"name": "x", "config": {}, "slides": [], "nodes": [], "edges": []}));
            let (status, json) = send(&replica, method.parse().unwrap(), &uri, body).await;
            if is_listed_read && method == "POST" {
                assert_ne!(
                    status,
                    StatusCode::FORBIDDEN,
                    "{method} {uri} is a listed read and must stay available"
                );
            } else {
                assert_eq!(status, StatusCode::FORBIDDEN, "{method} {uri}");
                assert_eq!(json["error"], "read_only_replica", "{method} {uri}");
            }
        }
    }
}

/// The read-only POST allowlist is pinned exactly: adding an entry means a
/// route that must be proven to write nothing, so it has to change this list
/// on purpose and come with its own no-write test.
#[test]
fn replica_read_only_post_allowlist_is_pinned_exactly() {
    assert_eq!(
        nestweaver_web::REPLICA_READ_ONLY_POST_PATHS,
        &[
            "/api/v1/context",
            "/api/v1/brain/context",
            "/api/v1/brain/wikilink",
            "/api/v1/llm/query",
            "/api/v1/export/svg",
            "/api/v1/export/png",
            "/api/v1/export/html",
            "/api/v1/presentations/{id}/export",
        ]
    );
}

/// Default deny: every write method sent to a path no route declares is still
/// refused with the coded 403 on a replica, so a route added later cannot
/// slip through without the allowlist being edited.
#[tokio::test]
async fn replica_refuses_every_write_method_on_an_unknown_path() {
    let (replica, _dir, _db) = app(true);
    for uri in ["/api/v1/zz-new", "/api/v1/zz-new/x1", "/zz-new"] {
        for method in ["POST", "PUT", "PATCH", "DELETE", "PROPFIND"] {
            let (status, json) = send(
                &replica,
                method.parse().unwrap(),
                uri,
                Some(json!({"name": "x"})),
            )
            .await;
            assert_eq!(status, StatusCode::FORBIDDEN, "{method} {uri}");
            assert_eq!(json["error"], "read_only_replica", "{method} {uri}");
        }
    }
}

#[tokio::test]
async fn replica_ui_sidecar_writes_are_refused_with_a_coded_403_and_create_no_file() {
    let (replica, dir, _db) = app(true);
    let before = files_in(dir.path());
    let cases: [(Method, &str, Option<Value>, &str); 9] = [
        (
            Method::POST,
            "/api/v1/perspectives",
            Some(json!({"name": "p", "config": {}})),
            "perspective",
        ),
        (
            Method::PUT,
            "/api/v1/perspectives/p1",
            Some(json!({"name": "p", "config": {}})),
            "perspective",
        ),
        (
            Method::DELETE,
            "/api/v1/perspectives/p1",
            None,
            "perspective",
        ),
        (
            Method::POST,
            "/api/v1/canvases",
            Some(json!({"name": "c"})),
            "canvas",
        ),
        (
            Method::PUT,
            "/api/v1/canvases/c1",
            Some(json!({"name": "c"})),
            "canvas",
        ),
        (Method::DELETE, "/api/v1/canvases/c1", None, "canvas"),
        (
            Method::POST,
            "/api/v1/presentations",
            Some(json!({"name": "s", "slides": []})),
            "presentation",
        ),
        (
            Method::PUT,
            "/api/v1/presentations/s1",
            Some(json!({"name": "s", "slides": []})),
            "presentation",
        ),
        (
            Method::DELETE,
            "/api/v1/presentations/s1",
            None,
            "presentation",
        ),
    ];
    for (method, uri, body, noun) in cases {
        let (status, json) = send(&replica, method.clone(), uri, body).await;
        assert_eq!(status, StatusCode::FORBIDDEN, "{method} {uri}");
        assert_eq!(json["error"], "read_only_replica", "{method} {uri}");
        assert_eq!(
            json["message"],
            format!(
                "this daemon serves a read-only snapshot replica; {noun} writes are not available"
            ),
            "{method} {uri}"
        );
    }
    assert_eq!(
        files_in(dir.path()),
        before,
        "a refused write created a file"
    );

    for uri in [
        "/api/v1/perspectives",
        "/api/v1/canvases",
        "/api/v1/presentations",
    ] {
        let (status, _) = send(&replica, Method::GET, uri, None).await;
        assert_eq!(status, StatusCode::OK, "GET {uri} must stay readable");
    }
}

#[tokio::test]
async fn non_replica_ui_sidecar_writes_still_succeed() {
    let (writable, dir, _db) = app(false);
    let (status, _) = send(
        &writable,
        Method::POST,
        "/api/v1/canvases",
        Some(json!({"name": "c"})),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert!(
        files_in(dir.path())
            .iter()
            .any(|name| name.contains("canvases")),
        "control: the writable daemon must create the sidecar"
    );
}
