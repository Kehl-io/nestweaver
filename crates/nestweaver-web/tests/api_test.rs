use axum::body::Body;
use axum::http::{Method, Request, StatusCode};
use nestweaver_schema::{
    EdgeType, Note, NoteKind, Repo, ResolvedEdge, Section, Service, Symbol, SymbolKind, Vault,
    Visibility,
};
use nestweaver_store::{GraphScope, GraphStore};
use nestweaver_web::create_router;
use nestweaver_web::state::AppState;
use serde_json::{Value, json};
use tower::ServiceExt;

async fn get_json(app: &axum::Router, uri: &str) -> (StatusCode, Value) {
    let app = app.clone();
    let response = app
        .oneshot(Request::builder().uri(uri).body(Body::empty()).unwrap())
        .await
        .unwrap();
    let status = response.status();
    let body = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .unwrap();
    let json: Value = serde_json::from_slice(&body).unwrap_or(Value::Null);
    (status, json)
}

async fn post_json(app: &axum::Router, uri: &str, body: Value) -> (StatusCode, Value) {
    let app = app.clone();
    let response = app
        .oneshot(
            Request::builder()
                .method(Method::POST)
                .uri(uri)
                .header("content-type", "application/json")
                .body(Body::from(serde_json::to_string(&body).unwrap()))
                .unwrap(),
        )
        .await
        .unwrap();
    let status = response.status();
    let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .unwrap();
    let json: Value = serde_json::from_slice(&bytes).unwrap_or(Value::Null);
    (status, json)
}

#[allow(dead_code)]
async fn put_json(app: &axum::Router, uri: &str, body: Value) -> (StatusCode, Value) {
    let app = app.clone();
    let response = app
        .oneshot(
            Request::builder()
                .method(Method::PUT)
                .uri(uri)
                .header("content-type", "application/json")
                .body(Body::from(serde_json::to_string(&body).unwrap()))
                .unwrap(),
        )
        .await
        .unwrap();
    let status = response.status();
    let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .unwrap();
    let json: Value = serde_json::from_slice(&bytes).unwrap_or(Value::Null);
    (status, json)
}

#[allow(dead_code)]
async fn delete_request(app: &axum::Router, uri: &str) -> StatusCode {
    let app = app.clone();
    let response = app
        .oneshot(
            Request::builder()
                .method(Method::DELETE)
                .uri(uri)
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    response.status()
}

fn setup_test_store() -> GraphStore {
    let store = GraphStore::in_memory().unwrap();

    let repo = Repo {
        uid: "repo:test".to_string(),
        url: "https://example.com/test.git".to_string(),
        indexed_sha: "abc123".to_string(),
        staleness_commits_behind: 0,
        instance_id: String::new(),
        name: None,
        root_path: None,
    };
    store.insert_repo(&repo).unwrap();

    let symbol = Symbol {
        uid: "sym:test:greet".to_string(),
        name: "greet".to_string(),
        kind: SymbolKind::Function,
        repo_uid: "repo:test".to_string(),
        file_path: "src/main.js".to_string(),
        start_line: 1,
        end_line: 1,
        signature: "function greet(name)".to_string(),
        summary: None,
        content_hash: "hash123".to_string(),
        embedding: None,
        pagerank_score: Some(0.85),
        is_entry_point: false,
        entry_point_kind: None,
        visibility: Visibility::Inferred,
        type_info: None,
        framework_hint: None,
        canonical_id: None,
    };
    store.insert_symbol(&symbol).unwrap();

    store
        .compute_pagerank(0.85, 20, &GraphScope::code_only())
        .unwrap();

    store
}

fn make_app() -> axum::Router {
    let store = setup_test_store();
    let state = AppState::new(store, None, std::path::PathBuf::from("/tmp/test.lbug"));
    create_router(state)
}

#[tokio::test]
async fn health_check_returns_ok() {
    let app = make_app();
    let (status, _) = get_json(&app, "/api/v1/health").await;
    assert_eq!(status, StatusCode::OK);
}

#[tokio::test]
async fn health_alias_and_version_disclose_product_version() {
    let app = make_app();
    for uri in ["/api/v1/health", "/health", "/api/v1/version"] {
        let (status, content_type, body) = get_raw(&app, uri).await;
        assert_eq!(status, StatusCode::OK, "{uri}: {body}");
        assert!(content_type.starts_with("application/json"), "{uri}");
        let value: Value = serde_json::from_str(&body).unwrap();
        assert_eq!(value["product_version"], env!("CARGO_PKG_VERSION"));
        if uri.ends_with("version") {
            assert!(value["graph_generation"].is_number());
            assert!(value["pagerank_generation"].is_number());
        } else {
            assert_eq!(value["status"], "ok");
        }
    }
    for uri in ["/", "/ordinary-frontend-route"] {
        let (_, content_type, _) = get_raw(&app, uri).await;
        assert!(!content_type.starts_with("application/json"), "{uri}");
    }
}

#[tokio::test]
async fn search_returns_matching_symbols() {
    let app = make_app();
    let (status, json) = get_json(&app, "/api/v1/search?q=greet").await;
    assert_eq!(status, StatusCode::OK);
    let arr = json.as_array().expect("response should be an array");
    assert!(!arr.is_empty(), "should find at least one result");
    assert_eq!(arr[0]["name"], "greet");
}

#[tokio::test]
async fn search_empty_query_returns_400() {
    let app = make_app();
    let (status, _) = get_json(&app, "/api/v1/search?q=").await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
}

#[tokio::test]
async fn symbol_lookup_not_found_returns_404() {
    let app = make_app();
    let (status, _) = get_json(&app, "/api/v1/symbol/nonexistent").await;
    assert_eq!(status, StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn symbol_lookup_by_ambiguous_name_is_not_bare_300() {
    let store = GraphStore::in_memory().unwrap();
    store
        .insert_repo(&Repo {
            uid: "repo:js-ping".to_string(),
            url: "https://example.com/js-ping.git".to_string(),
            indexed_sha: "js".to_string(),
            staleness_commits_behind: 0,
            instance_id: String::new(),
            name: Some("js-ping".to_string()),
            root_path: None,
        })
        .unwrap();
    store
        .insert_repo(&Repo {
            uid: "repo:py-ping".to_string(),
            url: "https://example.com/py-ping.git".to_string(),
            indexed_sha: "py".to_string(),
            staleness_commits_behind: 0,
            instance_id: String::new(),
            name: Some("py-ping".to_string()),
            root_path: None,
        })
        .unwrap();
    for (uid, repo_uid, path) in [
        ("sym:js-ping:ping", "repo:js-ping", "src/lib.js"),
        ("sym:py-ping:ping", "repo:py-ping", "src/lib.py"),
    ] {
        store
            .insert_symbol(&Symbol {
                uid: uid.to_string(),
                name: "ping".to_string(),
                kind: SymbolKind::Function,
                repo_uid: repo_uid.to_string(),
                file_path: path.to_string(),
                start_line: 1,
                end_line: 2,
                signature: "function ping()".to_string(),
                summary: None,
                content_hash: format!("hash-{uid}"),
                embedding: None,
                pagerank_score: None,
                is_entry_point: false,
                entry_point_kind: None,
                visibility: Visibility::Inferred,
                type_info: None,
                framework_hint: None,
                canonical_id: None,
            })
            .unwrap();
    }

    let state = AppState::new(store, None, std::path::PathBuf::from("/tmp/ping.lbug"));
    let app = create_router(state);
    let response = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/api/v1/symbol/ping")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    let status = response.status();
    let location = response
        .headers()
        .get(axum::http::header::LOCATION)
        .cloned();
    let body = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .unwrap();
    let json: Value = serde_json::from_slice(&body).unwrap_or(Value::Null);

    assert_eq!(
        status,
        StatusCode::CONFLICT,
        "GET /api/v1/symbol/ping must be HTTP 409 with JSON candidates (fetch() treats bare 300 as failure); \
         location={location:?} body={json}"
    );
    let listed = json
        .get("candidate_uids")
        .or_else(|| json.get("candidates"))
        .cloned()
        .unwrap_or(json.clone());
    let count = listed.as_array().map(Vec::len).unwrap_or(0);
    assert!(
        count >= 2,
        "ambiguous symbol lookup must list candidates: {json}"
    );
}

fn error_message(json: &Value) -> &str {
    json.get("error").and_then(Value::as_str).unwrap_or("")
}

#[tokio::test]
async fn symbol_lookup_note_uid_is_not_missing_symbol() {
    let store = setup_test_store();
    store
        .insert_vault(&Vault {
            uid: "vault:test".to_string(),
            name: "test-vault".to_string(),
            root_path: "/tmp/test-vault".to_string(),
            instance_id: String::new(),
        })
        .unwrap();
    store
        .insert_note(&Note {
            uid: "note:test:alpha".to_string(),
            vault_uid: "vault:test".to_string(),
            file_path: "Alpha.md".to_string(),
            title: "Alpha".to_string(),
            note_kind: NoteKind::General,
            word_count: 12,
            content_hash: "note-hash".to_string(),
            frontmatter: None,
            frontmatter_raw: None,
            created_at: None,
            modified_at: None,
            pagerank_score: Some(0.4),
            embedding: None,
        })
        .unwrap();
    let state = AppState::new(
        store,
        None,
        std::path::PathBuf::from("/tmp/note-symbol.lbug"),
    );
    let app = create_router(state);

    let (missing_status, missing_json) = get_json(&app, "/api/v1/symbol/note:does-not-exist").await;
    let missing_error = error_message(&missing_json);
    assert!(
        !missing_error.contains("symbol 'note:"),
        "note: UIDs must not 404 as missing code symbols: status={missing_status} body={missing_json}"
    );
    assert_eq!(missing_status, StatusCode::NOT_FOUND);
    assert!(
        missing_error.contains("note 'note:does-not-exist' not found"),
        "missing note: UID should 404 from the note handler: {missing_json}"
    );

    let (status, json) = get_json(&app, "/api/v1/symbol/note:test:alpha").await;
    let err = error_message(&json);
    assert!(
        !err.contains("symbol 'note:"),
        "selecting a vault note must not hit symbol-by-uid 404: status={status} body={json}"
    );
    assert_eq!(status, StatusCode::OK);
    assert_eq!(json["note"]["uid"], "note:test:alpha");
    assert_eq!(json["note"]["title"], "Alpha");
}

#[tokio::test]
async fn symbol_lookup_file_path_with_kind_file_is_not_missing_symbol() {
    let app = make_app();
    let (status, json) = get_json(&app, "/api/v1/symbol/src%2Fmain.js?kind=file").await;
    let err = error_message(&json);
    assert!(
        !err.contains("symbol 'src/main.js' not found"),
        "kind=file must not 404 as a missing symbol when the file exists: status={status} body={json}"
    );
    assert_eq!(status, StatusCode::OK);
    let listed = json
        .as_array()
        .cloned()
        .or_else(|| json.get("symbols").and_then(Value::as_array).cloned())
        .expect("file lookup should return symbols for the path");
    assert!(
        listed.iter().any(|item| item["file_path"] == "src/main.js"),
        "file selection should surface symbols from the indexed path: {json}"
    );
}

#[tokio::test]
async fn context_returns_seeds_and_connected() {
    let app = make_app();
    let (status, json) = post_json(&app, "/api/v1/context", json!({ "seeds": ["greet"] })).await;
    assert_eq!(status, StatusCode::OK);
    assert!(json.get("seeds").is_some(), "response should have 'seeds'");
    assert!(
        json.get("connected").is_some(),
        "response should have 'connected'"
    );
}

#[tokio::test]
async fn context_empty_seeds_returns_400() {
    let app = make_app();
    let (status, _) = post_json(&app, "/api/v1/context", json!({ "seeds": [] })).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
}

fn assert_context_seed_is_client_error(status: StatusCode, json: &Value, raw_seed: &str) {
    assert_ne!(
        status,
        StatusCode::INTERNAL_SERVER_ERROR,
        "unresolved context seeds must not 500: {json}"
    );
    assert!(
        status.is_client_error(),
        "unresolved context seeds must be 4xx, got {status}: {json}"
    );
    let body = json.to_string();
    assert!(
        !body.contains(raw_seed),
        "error body must not echo the raw attacker seed: {json}"
    );
}

#[tokio::test]
async fn context_unresolved_xss_seed_is_4xx_without_echo() {
    let app = make_app();
    let seed = "<script>alert(1)</script>";
    for uri in ["/api/v1/context", "/api/v1/brain/context"] {
        let (status, json) = post_json(&app, uri, json!({ "seeds": [seed] })).await;
        assert_context_seed_is_client_error(status, &json, seed);
    }
}

#[tokio::test]
async fn context_unresolved_path_seed_is_4xx_without_echo() {
    let app = make_app();
    let seed = "../etc/passwd";
    for uri in ["/api/v1/context", "/api/v1/brain/context"] {
        let (status, json) = post_json(&app, uri, json!({ "seeds": [seed] })).await;
        assert_context_seed_is_client_error(status, &json, seed);
    }
}

#[tokio::test]
async fn context_ghost_note_uid_is_4xx_without_echo() {
    let app = make_app();
    let seed = "note:vlt:ghost:deadbeef";
    for uri in ["/api/v1/context", "/api/v1/brain/context"] {
        let (status, json) = post_json(&app, uri, json!({ "seeds": [seed] })).await;
        assert_context_seed_is_client_error(status, &json, seed);
    }
}

#[tokio::test]
async fn brain_context_valid_seed_still_200() {
    let app = make_app();
    let (status, json) =
        post_json(&app, "/api/v1/brain/context", json!({ "seeds": ["greet"] })).await;
    assert_eq!(status, StatusCode::OK, "{json}");
    assert!(json.get("seeds").is_some(), "response should have 'seeds'");
    assert!(
        json.get("publication_in_progress").is_none(),
        "an in-memory store must not inherit a leftover on-disk marker: {json}"
    );
}

fn populate_on_disk_store(store: &GraphStore) {
    store
        .insert_repo(&Repo {
            uid: "repo:test".to_string(),
            url: "https://example.com/test.git".to_string(),
            indexed_sha: "abc123".to_string(),
            staleness_commits_behind: 0,
            instance_id: String::new(),
            name: None,
            root_path: None,
        })
        .unwrap();
    store
        .insert_symbol(&Symbol {
            uid: "sym:test:greet".to_string(),
            name: "greet".to_string(),
            kind: SymbolKind::Function,
            repo_uid: "repo:test".to_string(),
            file_path: "src/main.js".to_string(),
            start_line: 1,
            end_line: 1,
            signature: "function greet(name)".to_string(),
            summary: None,
            content_hash: "hash123".to_string(),
            embedding: None,
            pagerank_score: Some(0.85),
            is_entry_point: false,
            entry_point_kind: None,
            visibility: Visibility::Inferred,
            type_info: None,
            framework_hint: None,
            canonical_id: None,
        })
        .unwrap();
    store
        .compute_pagerank(0.85, 20, &GraphScope::code_only())
        .unwrap();
}

fn write_publication_marker(
    db_path: &std::path::Path,
    reason: Option<&str>,
    note_paths: &[String],
) {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    std::fs::write(
        nestweaver_store::index_publication::marker_path(db_path),
        nestweaver_store::index_publication::format_marker_payload_with_note_paths(
            std::process::id(),
            nanos,
            reason,
            note_paths,
        ),
    )
    .unwrap();
}

#[tokio::test]
async fn brain_context_during_watcher_batch_is_200_with_disclosure() {
    let dir = tempfile::tempdir().unwrap();
    let db_path = dir.path().join("test.lbug");
    let store = GraphStore::open_or_create(&db_path).unwrap();
    populate_on_disk_store(&store);
    let _authority = nestweaver_store::acquire_db_write_lease(&db_path).unwrap();
    let note_paths = vec!["Workspaces/Alpha.md".to_string()];
    write_publication_marker(
        &db_path,
        Some(nestweaver_store::index_publication::MARKER_REASON_WATCHER_BATCH),
        &note_paths,
    );
    let app = create_router(AppState::new(store, None, db_path));
    let (status, json) =
        post_json(&app, "/api/v1/brain/context", json!({ "seeds": ["greet"] })).await;
    assert_eq!(status, StatusCode::OK, "{json}");
    assert!(json.get("seeds").is_some(), "{json}");
    assert!(
        json.get("edges").is_some(),
        "HTTP context must keep edges: {json}"
    );
    assert_eq!(json["publication_in_progress"], json!(true));
    assert!(json["marker_age_s"].is_number(), "{json}");
    assert_eq!(json["in_flight_note_paths"], json!(note_paths));
    assert_eq!(json["in_flight_note_paths_truncated"], json!(false));
}

#[tokio::test]
async fn brain_context_during_index_publication_is_still_503() {
    let dir = tempfile::tempdir().unwrap();
    let db_path = dir.path().join("test.lbug");
    let store = GraphStore::open_or_create(&db_path).unwrap();
    populate_on_disk_store(&store);
    let _authority = nestweaver_store::acquire_db_write_lease(&db_path).unwrap();
    write_publication_marker(&db_path, None, &[]);
    let app = create_router(AppState::new(store, None, db_path));
    let (status, json) =
        post_json(&app, "/api/v1/brain/context", json!({ "seeds": ["greet"] })).await;
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE, "{json}");
    assert!(
        json["error"]
            .as_str()
            .is_some_and(|message| message.contains("index publication")),
        "{json}"
    );
}

fn make_app_with_ellipsis_and_angle_seeds() -> axum::Router {
    let store = setup_test_store();
    store
        .insert_symbol(&Symbol {
            uid: "sym:test:wait-ellipsis".to_string(),
            name: "Wait...".to_string(),
            kind: SymbolKind::Function,
            repo_uid: "repo:test".to_string(),
            file_path: "src/wait.js".to_string(),
            start_line: 1,
            end_line: 1,
            signature: "function Wait...()".to_string(),
            summary: None,
            content_hash: "hash-wait".to_string(),
            embedding: None,
            pagerank_score: Some(0.5),
            is_entry_point: false,
            entry_point_kind: None,
            visibility: Visibility::Inferred,
            type_info: None,
            framework_hint: None,
            canonical_id: None,
        })
        .unwrap();
    store
        .insert_symbol(&Symbol {
            uid: "sym:test:vector-t".to_string(),
            name: "vector<T>".to_string(),
            kind: SymbolKind::Class,
            repo_uid: "repo:test".to_string(),
            file_path: "src/vector.h".to_string(),
            start_line: 1,
            end_line: 1,
            signature: "template <typename T> class vector".to_string(),
            summary: None,
            content_hash: "hash-vector".to_string(),
            embedding: None,
            pagerank_score: Some(0.4),
            is_entry_point: false,
            entry_point_kind: None,
            visibility: Visibility::Inferred,
            type_info: None,
            framework_hint: None,
            canonical_id: None,
        })
        .unwrap();
    store
        .insert_vault(&Vault {
            uid: "vault:ellipsis".to_string(),
            name: "ellipsis-vault".to_string(),
            root_path: "/tmp/ellipsis-vault".to_string(),
            instance_id: String::new(),
        })
        .unwrap();
    store
        .insert_note(&Note {
            uid: "note:ellipsis:wait".to_string(),
            vault_uid: "vault:ellipsis".to_string(),
            file_path: "Wait.md".to_string(),
            title: "Wait...".to_string(),
            note_kind: NoteKind::General,
            word_count: 8,
            content_hash: "note-wait".to_string(),
            frontmatter: None,
            frontmatter_raw: None,
            created_at: None,
            modified_at: None,
            pagerank_score: Some(0.3),
            embedding: None,
        })
        .unwrap();
    let state = AppState::new(
        store,
        None,
        std::path::PathBuf::from("/tmp/ellipsis-context.lbug"),
    );
    create_router(state)
}

#[tokio::test]
async fn context_resolvable_seed_with_ellipsis_or_angles_is_200() {
    let app = make_app_with_ellipsis_and_angle_seeds();
    for (uri, seed) in [
        ("/api/v1/context", "Wait..."),
        ("/api/v1/context", "vector<T>"),
        ("/api/v1/brain/context", "Wait..."),
        ("/api/v1/brain/context", "vector<T>"),
    ] {
        let (status, json) = post_json(&app, uri, json!({ "seeds": [seed] })).await;
        assert_eq!(
            status,
            StatusCode::OK,
            "{uri} seed {seed:?} must not be rejected for containing '..' or '<'/'>': {json}"
        );
        assert!(
            json.get("seeds").is_some(),
            "{uri} seed {seed:?} should have 'seeds': {json}"
        );
    }
}

#[tokio::test]
async fn impact_not_found_returns_404() {
    let app = make_app();
    let (status, _) = get_json(&app, "/api/v1/impact/nonexistent").await;
    assert_eq!(status, StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn repos_returns_list() {
    let app = make_app();
    let (status, json) = get_json(&app, "/api/v1/repos").await;
    assert_eq!(status, StatusCode::OK);
    let arr = json.as_array().expect("response should be an array");
    assert_eq!(arr.len(), 1, "should have exactly one repo");
}

#[tokio::test]
async fn services_returns_empty() {
    let app = make_app();
    let (status, json) = get_json(&app, "/api/v1/services").await;
    assert_eq!(status, StatusCode::OK);
    let arr = json.as_array().expect("response should be an array");
    assert!(arr.is_empty(), "should have no services");
}

#[tokio::test]
async fn overview_returns_ranked_landmarks() {
    let app = make_app();
    let (status, json) = get_json(&app, "/api/v1/overview?limit=10").await;
    assert_eq!(status, StatusCode::OK);

    assert!(json.get("counts").is_some(), "should include counts");
    assert_eq!(json["counts"]["repo_count"], 1);
    assert_eq!(json["counts"]["symbol_count"], 1);

    let landmarks = json["landmarks"]
        .as_array()
        .expect("landmarks should be an array");
    assert!(
        landmarks.iter().any(|item| item["uid"] == "sym:test:greet"),
        "overview should include top symbol"
    );
    assert!(
        landmarks
            .iter()
            .any(|item| item["uid"] == "repo:test" && item["label"] == "test.git"),
        "overview should preserve literal repo URL segment"
    );

    let start_here = json["start_here"]
        .as_array()
        .expect("start_here should be an array");
    assert!(
        start_here.iter().any(|item| item["kind"] == "symbol"),
        "start_here should include symbol guidance"
    );
}

#[tokio::test]
async fn overview_keeps_symbol_when_repos_exceed_limit() {
    let store = setup_test_store();
    for index in 0..8 {
        let repo = Repo {
            uid: format!("repo:extra:{index}"),
            url: format!("https://example.com/extra-{index}.git"),
            indexed_sha: format!("extra-{index}"),
            staleness_commits_behind: 0,
            instance_id: String::new(),
            name: None,
            root_path: None,
        };
        store.insert_repo(&repo).unwrap();
    }

    let state = AppState::new(store, None, std::path::PathBuf::from("/tmp/test.lbug"));
    let app = create_router(state);
    let (status, json) = get_json(&app, "/api/v1/overview?limit=6").await;
    assert_eq!(status, StatusCode::OK);

    let landmarks = json["landmarks"]
        .as_array()
        .expect("landmarks should be an array");
    assert_eq!(landmarks.len(), 6);
    assert!(
        landmarks.iter().any(|item| item["uid"] == "sym:test:greet"),
        "overview should retain a representative symbol when repos exceed limit"
    );
}

#[tokio::test]
async fn overview_kind_filters_before_the_per_kind_cap() {
    // nw-595 review: `?kind=note` must show the notes, not the first 12 of a
    // mixed list that a client-side filter would see.
    let store = setup_test_store();
    store
        .insert_vault(&Vault {
            uid: "vault:test".to_string(),
            name: "test-vault".to_string(),
            root_path: "/tmp/test-vault".to_string(),
            instance_id: String::new(),
        })
        .unwrap();
    for index in 0..20 {
        store
            .insert_note(&Note {
                uid: format!("note:test:n{index:02}"),
                vault_uid: "vault:test".to_string(),
                file_path: format!("N{index:02}.md"),
                title: format!("Note {index:02}"),
                note_kind: NoteKind::General,
                word_count: 12,
                content_hash: format!("hash-{index}"),
                frontmatter: None,
                frontmatter_raw: None,
                created_at: None,
                modified_at: None,
                pagerank_score: Some(0.01 * f64::from(index)),
                embedding: None,
            })
            .unwrap();
    }
    let state = AppState::new(
        store,
        None,
        std::path::PathBuf::from("/tmp/overview-kind.lbug"),
    );
    let app = create_router(state);

    let (status, mixed) = get_json(&app, "/api/v1/overview?limit=40").await;
    assert_eq!(status, StatusCode::OK);
    let mixed_notes = mixed["landmarks"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|item| item["kind"] == "note")
        .count();
    assert_eq!(mixed_notes, 12, "the mixed overview keeps its note cap");

    let (status, notes) = get_json(&app, "/api/v1/overview?limit=40&kind=note").await;
    assert_eq!(status, StatusCode::OK);
    let landmarks = notes["landmarks"].as_array().unwrap();
    assert_eq!(
        landmarks.len(),
        20,
        "kind=note returns every note up to the limit"
    );
    assert!(landmarks.iter().all(|item| item["kind"] == "note"));
    assert_eq!(
        notes["_meta"]["truncation"]["truncated"], false,
        "a complete note-only scene is not reported as truncated: {}",
        notes["_meta"]
    );
    assert!(
        notes["_meta"]["truncation"]["omitted_count"].is_null(),
        "nothing is omitted from a complete scene"
    );

    let (status, capped) = get_json(&app, "/api/v1/overview?limit=6&kind=note").await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(capped["landmarks"].as_array().unwrap().len(), 6);
    assert_eq!(capped["_meta"]["truncation"]["truncated"], true);
    assert_eq!(
        capped["_meta"]["truncation"]["omitted_count"], 14,
        "omitted counts only notes: {}",
        capped["_meta"]
    );

    let (status, repos) = get_json(&app, "/api/v1/overview?kind=repo").await;
    assert_eq!(status, StatusCode::OK);
    let repo_landmarks = repos["landmarks"].as_array().unwrap();
    assert!(!repo_landmarks.is_empty());
    assert!(repo_landmarks.iter().all(|item| item["kind"] == "repo"));
    assert_eq!(repos["_meta"]["truncation"]["truncated"], false);

    let (status, body) = get_json(&app, "/api/v1/overview?kind=Function").await;
    assert_eq!(
        status,
        StatusCode::BAD_REQUEST,
        "unknown kind is rejected: {body}"
    );
}

#[tokio::test]
async fn brain_status_returns_counts() {
    let app = make_app();
    let (status, json) = get_json(&app, "/api/v1/brain/status").await;
    assert_eq!(status, StatusCode::OK);
    assert!(json.get("vault_count").is_some(), "should have vault_count");
    assert!(json.get("note_count").is_some(), "should have note_count");
    assert!(
        json.get("heading_count").is_some(),
        "should have heading_count"
    );
    assert!(
        json.get("section_count").is_some(),
        "should have section_count"
    );
    assert!(json.get("tag_count").is_some(), "should have tag_count");
    assert!(
        json.get("wikilink_count").is_some(),
        "should have wikilink_count"
    );
    assert!(
        json.get("cross_domain_count").is_some(),
        "should have cross_domain_count"
    );
}

#[tokio::test]
async fn brain_vaults_returns_list() {
    let app = make_app();
    let (status, json) = get_json(&app, "/api/v1/brain/vaults").await;
    assert_eq!(status, StatusCode::OK);
    assert!(json.as_array().is_some(), "response should be an array");
}

fn insert_vault_notes(store: &GraphStore, count: usize) {
    store
        .insert_vault(&Vault {
            uid: "vlt:notes".to_string(),
            name: "Notes".to_string(),
            root_path: "/tmp/notes".to_string(),
            instance_id: "local".to_string(),
        })
        .unwrap();
    for i in 0..count {
        store
            .insert_note(&Note {
                uid: format!("note:notes:{i:03}"),
                vault_uid: "vlt:notes".to_string(),
                file_path: format!("n{i:03}.md"),
                title: format!("Note {i:03}"),
                note_kind: NoteKind::General,
                word_count: 10,
                content_hash: format!("h{i:03}"),
                frontmatter: None,
                frontmatter_raw: None,
                created_at: None,
                modified_at: None,
                pagerank_score: None,
                embedding: None,
            })
            .unwrap();
    }
}

fn notes_list_app(note_count: usize) -> axum::Router {
    let store = setup_test_store();
    insert_vault_notes(&store, note_count);
    let state = AppState::new(store, None, std::path::PathBuf::from("/tmp/test.lbug"));
    create_router(state)
}

fn backlinks_app(source_count: usize) -> axum::Router {
    let store = setup_test_store();
    store
        .insert_vault(&Vault {
            uid: "vlt:notes".to_string(),
            name: "Notes".to_string(),
            root_path: "/tmp/notes".to_string(),
            instance_id: "local".to_string(),
        })
        .unwrap();
    store
        .insert_note(&Note {
            uid: "note:notes:target".to_string(),
            vault_uid: "vlt:notes".to_string(),
            file_path: "Target.md".to_string(),
            title: "Target".to_string(),
            note_kind: NoteKind::General,
            word_count: 1,
            content_hash: "ht".to_string(),
            frontmatter: None,
            frontmatter_raw: None,
            created_at: None,
            modified_at: None,
            pagerank_score: None,
            embedding: None,
        })
        .unwrap();
    let mut note_secs: Vec<(String, String)> = Vec::new();
    for i in 0..source_count {
        let note_uid = format!("note:notes:src{i:03}");
        let sec_uid = format!("sec:notes:src{i:03}");
        store
            .insert_note(&Note {
                uid: note_uid.clone(),
                vault_uid: "vlt:notes".to_string(),
                file_path: format!("src{i:03}.md"),
                title: format!("Src {i:03}"),
                note_kind: NoteKind::General,
                word_count: 1,
                content_hash: format!("hs{i:03}"),
                frontmatter: None,
                frontmatter_raw: None,
                created_at: None,
                modified_at: None,
                pagerank_score: None,
                embedding: None,
            })
            .unwrap();
        store
            .insert_section(&Section {
                uid: sec_uid.clone(),
                note_uid: note_uid.clone(),
                heading_uid: None,
                start_line: 1,
                end_line: 2,
                text_hash: format!("th{i:03}"),
                text_content: "[[Target]]".to_string(),
                word_count: 1,
                pagerank_score: None,
            })
            .unwrap();
        note_secs.push((note_uid, sec_uid));
    }
    let section_edges: Vec<(&str, &str)> = note_secs
        .iter()
        .map(|(n, s)| (n.as_str(), s.as_str()))
        .collect();
    store
        .batch_insert_note_section_edges(&section_edges)
        .unwrap();
    let wiki: Vec<(&str, &str, f32, &str, &str)> = note_secs
        .iter()
        .map(|(_, s)| (s.as_str(), "note:notes:target", 1.0, "Target", "Target"))
        .collect();
    store.batch_insert_wikilink_to_note_edges(&wiki).unwrap();
    let state = AppState::new(store, None, std::path::PathBuf::from("/tmp/test.lbug"));
    create_router(state)
}

#[tokio::test]
async fn brain_notes_limit_1_returns_one_row() {
    let app = notes_list_app(5);
    let (status, json) = get_json(&app, "/api/v1/brain/notes?limit=1").await;
    assert_eq!(status, StatusCode::OK);
    let arr = json
        .as_array()
        .expect("sibling brain list routes return a raw array");
    assert_eq!(arr.len(), 1, "?limit=1 must return exactly one note");
}

#[tokio::test]
async fn brain_notes_omitted_limit_does_not_dump_unbounded_corpus() {
    // Documented default matches `/symbols/top`: 20, hard cap 1000.
    const CORPUS: usize = 25;
    let app = notes_list_app(CORPUS);
    let (status, json) = get_json(&app, "/api/v1/brain/notes").await;
    assert_eq!(status, StatusCode::OK);
    let arr = json
        .as_array()
        .expect("sibling brain list routes return a raw array");
    assert_eq!(
        arr.len(),
        nestweaver_web::routes::brain::LIST_NOTES_DEFAULT_LIMIT,
        "omitted limit must use the documented default cap, not the whole vault"
    );
    assert!(
        arr.len() < CORPUS,
        "omitted limit must not dump the unbounded corpus"
    );
}

#[tokio::test]
async fn brain_notes_limit_0_returns_empty() {
    let app = notes_list_app(5);
    let (status, json) = get_json(&app, "/api/v1/brain/notes?limit=0").await;
    assert_eq!(status, StatusCode::OK);
    let arr = json
        .as_array()
        .expect("sibling brain list routes return a raw array");
    assert!(
        arr.is_empty(),
        "?limit=0 must match /symbols/top and return an empty array, not clamp to 1"
    );
}

#[tokio::test]
async fn brain_notes_limit_2000_is_capped_at_1000() {
    let cap = nestweaver_web::routes::brain::LIST_NOTES_LIMIT_MAX;
    let app = notes_list_app(cap + 1);
    let (status, json) = get_json(&app, "/api/v1/brain/notes?limit=2000").await;
    assert_eq!(status, StatusCode::OK);
    let arr = json
        .as_array()
        .expect("sibling brain list routes return a raw array");
    assert_eq!(
        arr.len(),
        cap,
        "?limit=2000 must be capped at LIST_NOTES_LIMIT_MAX"
    );
}

#[tokio::test]
async fn brain_notes_offset_pages_past_the_first_row() {
    let app = notes_list_app(3);
    let (status, first) = get_json(&app, "/api/v1/brain/notes?limit=1").await;
    assert_eq!(status, StatusCode::OK);
    let (status, second) = get_json(&app, "/api/v1/brain/notes?limit=1&offset=1").await;
    assert_eq!(status, StatusCode::OK);
    let a = first.as_array().unwrap();
    let b = second.as_array().unwrap();
    assert_eq!(a.len(), 1);
    assert_eq!(b.len(), 1);
    assert_ne!(a[0]["uid"], b[0]["uid"], "offset must skip the first row");
}

#[tokio::test]
async fn brain_notes_huge_offset_is_capped() {
    let app = notes_list_app(5);
    let (status, json) = get_json(&app, "/api/v1/brain/notes?limit=1&offset=999999999").await;
    assert_eq!(status, StatusCode::OK);
    let arr = json
        .as_array()
        .expect("sibling brain list routes return a raw array");
    assert!(
        arr.is_empty(),
        "offset must be capped so a huge skip cannot scan the vault"
    );
}

/// GET returning status, JSON body and the `X-Total-Count` header.
async fn get_json_with_total(app: &axum::Router, uri: &str) -> (StatusCode, Value, Option<usize>) {
    let response = app
        .clone()
        .oneshot(Request::builder().uri(uri).body(Body::empty()).unwrap())
        .await
        .unwrap();
    let status = response.status();
    let total = response
        .headers()
        .get("x-total-count")
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.parse().ok());
    let body = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .unwrap();
    (
        status,
        serde_json::from_slice(&body).unwrap_or(Value::Null),
        total,
    )
}

fn insert_named_vault_notes(store: &GraphStore, vault_uid: &str, name: &str, count: usize) {
    store
        .insert_vault(&Vault {
            uid: vault_uid.to_string(),
            name: name.to_string(),
            root_path: format!("/tmp/{name}"),
            instance_id: "local".to_string(),
        })
        .unwrap();
    for i in 0..count {
        store
            .insert_note(&Note {
                uid: format!("note:{vault_uid}:{i:04}"),
                vault_uid: vault_uid.to_string(),
                file_path: format!("n{i:04}.md"),
                title: format!("{name} {i:04}"),
                note_kind: NoteKind::General,
                word_count: 10,
                content_hash: format!("h{name}{i:04}"),
                frontmatter: None,
                frontmatter_raw: None,
                created_at: None,
                modified_at: None,
                pagerank_score: None,
                embedding: None,
            })
            .unwrap();
    }
}

/// nw-648: the live brain had 2 vaults / ~1918 notes, but the explorer showed
/// only `BRAIN 991` — one unfiltered 1000-row page, all from the first vault —
/// and `?vault=` was ignored. The first vault here is larger than one page.
fn two_vault_app() -> axum::Router {
    let store = setup_test_store();
    let cap = nestweaver_web::routes::brain::LIST_NOTES_LIMIT_MAX;
    insert_named_vault_notes(&store, "vlt:brain", "brain", cap + 3);
    insert_named_vault_notes(&store, "vlt:docs", "kehl-craft-docs", 4);
    let state = AppState::new(store, None, std::path::PathBuf::from("/tmp/test.lbug"));
    create_router(state)
}

#[tokio::test]
async fn brain_notes_vault_filter_selects_that_vault_and_discloses_its_total() {
    let app = two_vault_app();
    let cap = nestweaver_web::routes::brain::LIST_NOTES_LIMIT_MAX;
    for param in ["vault", "vault_uid"] {
        let (status, json, total) = get_json_with_total(
            &app,
            &format!("/api/v1/brain/notes?{param}=vlt:docs&limit=1000"),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{param}");
        let rows = json.as_array().expect("still a raw array");
        assert_eq!(rows.len(), 4, "?{param}= must select only that vault");
        assert!(rows.iter().all(|row| row["vault_uid"] == "vlt:docs"));
        assert_eq!(total, Some(4), "?{param}= must disclose the vault's total");
    }

    // The larger vault pages to completion with no duplicates.
    let (_, first, total) =
        get_json_with_total(&app, "/api/v1/brain/notes?vault=vlt:brain&limit=1000").await;
    let (_, rest, _) = get_json_with_total(
        &app,
        "/api/v1/brain/notes?vault=vlt:brain&limit=1000&offset=1000",
    )
    .await;
    assert_eq!(total, Some(cap + 3));
    let uids: std::collections::HashSet<_> = first
        .as_array()
        .unwrap()
        .iter()
        .chain(rest.as_array().unwrap())
        .map(|row| row["uid"].as_str().unwrap().to_string())
        .collect();
    assert_eq!(
        uids.len(),
        cap + 3,
        "two pages must cover the vault exactly"
    );

    // Past the offset cap is an empty page, never a clamped repeat of rows
    // 1000.. that a pager would append as duplicates.
    let (status, beyond, total) = get_json_with_total(
        &app,
        &format!(
            "/api/v1/brain/notes?vault=vlt:brain&limit=1000&offset={}",
            cap + 1
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(beyond.as_array().map(Vec::len), Some(0));
    assert_eq!(total, Some(cap + 3));

    // An unknown vault is an error, not a silently empty (or unfiltered) page.
    let (status, _, _) = get_json_with_total(&app, "/api/v1/brain/notes?vault=vlt:missing").await;
    assert_eq!(status, StatusCode::NOT_FOUND);
}

/// nw-648 review: the offset ceiling (offset <= 1000, page <= 1000) left
/// notes past the 2000th unreachable, and the live main vault is ~1960 notes.
/// A vault-filtered listing pages by uid cursor (`?after=`), so a vault of any
/// size is covered exactly: no overlap, no skip.
#[tokio::test]
async fn brain_notes_cursor_pages_a_vault_past_the_offset_ceiling() {
    const BIG: usize = 2005;
    let store = setup_test_store();
    insert_named_vault_notes(&store, "vlt:big", "big", BIG);
    insert_named_vault_notes(&store, "vlt:docs", "kehl-craft-docs", 4);
    let app = create_router(AppState::new(
        store,
        None,
        std::path::PathBuf::from("/tmp/test.lbug"),
    ));

    let mut seen: Vec<String> = Vec::new();
    let mut after: Option<String> = None;
    for _ in 0..10 {
        let uri = match &after {
            Some(uid) => format!("/api/v1/brain/notes?vault=vlt:big&limit=1000&after={uid}"),
            None => "/api/v1/brain/notes?vault=vlt:big&limit=1000".to_string(),
        };
        let (status, json, total) = get_json_with_total(&app, &uri).await;
        assert_eq!(status, StatusCode::OK, "{uri}");
        assert_eq!(total, Some(BIG));
        let rows = json.as_array().expect("still a raw array");
        assert!(rows.iter().all(|row| row["vault_uid"] == "vlt:big"));
        if rows.is_empty() {
            break;
        }
        seen.extend(
            rows.iter()
                .map(|row| row["uid"].as_str().unwrap().to_string()),
        );
        after = seen.last().cloned();
        if rows.len() < 1000 {
            break;
        }
    }
    assert_eq!(seen.len(), BIG, "the cursor must reach every note");
    let mut sorted = seen.clone();
    sorted.sort();
    sorted.dedup();
    assert_eq!(sorted, seen, "pages are uid-ordered with no overlap");

    // A cursor and an offset together are contradictory.
    let (status, _, _) = get_json_with_total(
        &app,
        "/api/v1/brain/notes?vault=vlt:big&after=note:vlt:big:0001&offset=5",
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
}

/// nw-988: `GET /api/v1/brain/notes?tag=<uid>` lists the notes carrying a tag
/// (directly or through a section), once each, with the tag's true total and
/// the same cursor paging as the vault listing. An unknown tag is a 404.
#[tokio::test]
async fn brain_notes_by_tag_lists_every_carrier_once_with_the_true_total() {
    const TOTAL: usize = 1300;
    const TAGGED: usize = 1200;
    let store = GraphStore::in_memory().unwrap();
    insert_named_vault_notes(&store, "vlt:tagged", "tagged", TOTAL);
    let tag_uid = "tag:vlt:tagged:alpha";
    store
        .insert_tag(&nestweaver_schema::Tag {
            uid: tag_uid.to_string(),
            vault_uid: "vlt:tagged".to_string(),
            name: "alpha".to_string(),
        })
        .unwrap();
    let uids: Vec<String> = (0..TOTAL)
        .map(|i| format!("note:vlt:tagged:{i:04}"))
        .collect();
    // Notes 0..700 are tagged directly; 500..1200 only through a section, so
    // 500..700 carry the tag both ways and must appear once.
    let direct: Vec<(&str, &str)> = uids[..700].iter().map(|n| (n.as_str(), tag_uid)).collect();
    store.batch_insert_note_tag_edges(&direct).unwrap();
    let sections: Vec<Section> = (500..TAGGED)
        .map(|i| Section {
            uid: format!("sec:vlt:tagged:{i:04}"),
            note_uid: uids[i].clone(),
            heading_uid: None,
            start_line: 1,
            end_line: 2,
            text_hash: format!("t{i}"),
            text_content: "body #alpha".to_string(),
            word_count: 2,
            pagerank_score: None,
        })
        .collect();
    store.batch_insert_sections(&sections).unwrap();
    let note_sections: Vec<(&str, &str)> = sections
        .iter()
        .map(|s| (s.note_uid.as_str(), s.uid.as_str()))
        .collect();
    store
        .batch_insert_note_section_edges(&note_sections)
        .unwrap();
    let section_tags: Vec<(&str, &str)> =
        sections.iter().map(|s| (s.uid.as_str(), tag_uid)).collect();
    store.batch_insert_section_tag_edges(&section_tags).unwrap();
    let app = create_router(AppState::new(
        store,
        None,
        std::path::PathBuf::from("/tmp/test.lbug"),
    ));

    let mut seen: Vec<String> = Vec::new();
    let mut cursor: Option<String> = None;
    let mut first_page_next = None;
    for page in 0..10 {
        let mut uri = format!("/api/v1/brain/notes?tag={tag_uid}&limit=500");
        if let Some(after) = &cursor {
            uri.push_str(&format!("&after={after}"));
        }
        let response = app
            .clone()
            .oneshot(Request::builder().uri(&uri).body(Body::empty()).unwrap())
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK, "{uri}");
        let total = response
            .headers()
            .get("x-total-count")
            .and_then(|v| v.to_str().ok())
            .and_then(|v| v.parse::<usize>().ok());
        if cursor.is_none() {
            assert_eq!(total, Some(TAGGED), "the first page carries the true total");
        } else {
            // nw-1139: a cursor page skips the count and sends no header.
            assert_eq!(total, None, "a cursor page carries no X-Total-Count");
        }
        let next = response
            .headers()
            .get(nestweaver_web::routes::brain::LIST_NOTES_NEXT_AFTER_HEADER)
            .and_then(|v| v.to_str().ok())
            .map(|v| {
                url::form_urlencoded::parse(format!("a={v}").as_bytes())
                    .map(|(_, decoded)| decoded.into_owned())
                    .collect::<String>()
            });
        let body = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        let rows: Value = serde_json::from_slice(&body).unwrap();
        seen.extend(
            rows.as_array()
                .unwrap()
                .iter()
                .map(|row| row["uid"].as_str().unwrap().to_string()),
        );
        if page == 0 {
            first_page_next = next.clone();
        }
        cursor = next;
        if cursor.is_none() {
            break;
        }
    }
    assert!(
        first_page_next.is_some(),
        "a full first page sends a cursor"
    );
    assert_eq!(
        seen,
        uids[..TAGGED].to_vec(),
        "every carrier once, in uid order"
    );

    // The cursor and an offset are contradictory, as for the vault listing.
    let (status, _, _) = get_json_with_total(
        &app,
        &format!("/api/v1/brain/notes?tag={tag_uid}&after=note:vlt:tagged:0001&offset=5"),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    // A tag listing pages by cursor only.
    let (status, _, _) =
        get_json_with_total(&app, &format!("/api/v1/brain/notes?tag={tag_uid}&offset=5")).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    // An unknown tag is a 404, not an empty page that reads as "no notes".
    let (status, json, _) =
        get_json_with_total(&app, "/api/v1/brain/notes?tag=tag:vlt:tagged:nope").await;
    assert_eq!(status, StatusCode::NOT_FOUND, "{json}");
}

/// nw-1139: `X-Total-Count` on a tag listing is first-page-only. The first page
/// carries the tag's true count; a cursor page (`after` set) skips the count and
/// sends no such header, while still returning its notes.
#[tokio::test]
async fn brain_notes_by_tag_sends_the_total_on_the_first_page_only() {
    let store = GraphStore::in_memory().unwrap();
    insert_named_vault_notes(&store, "vlt:tagged", "tagged", 5);
    let tag_uid = "tag:vlt:tagged:alpha";
    store
        .insert_tag(&nestweaver_schema::Tag {
            uid: tag_uid.to_string(),
            vault_uid: "vlt:tagged".to_string(),
            name: "alpha".to_string(),
        })
        .unwrap();
    let uids: Vec<String> = (0..5).map(|i| format!("note:vlt:tagged:{i:04}")).collect();
    let direct: Vec<(&str, &str)> = uids.iter().map(|n| (n.as_str(), tag_uid)).collect();
    store.batch_insert_note_tag_edges(&direct).unwrap();
    let app = create_router(AppState::new(
        store,
        None,
        std::path::PathBuf::from("/tmp/test.lbug"),
    ));

    let (status, json, total) =
        get_json_with_total(&app, &format!("/api/v1/brain/notes?tag={tag_uid}&limit=2")).await;
    assert_eq!(status, StatusCode::OK, "{json}");
    assert_eq!(
        total,
        Some(5),
        "the first page carries the tag's true count"
    );

    let (status, json, total) = get_json_with_total(
        &app,
        &format!(
            "/api/v1/brain/notes?tag={tag_uid}&limit=2&after={}",
            uids[1]
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{json}");
    assert_eq!(json.as_array().map(Vec::len), Some(2), "{json}");
    assert_eq!(total, None, "a cursor page carries no X-Total-Count");
}

/// nw-988: the `vault` filter combined with `tag`, the page-size clamp, and an
/// empty `tag=` (treated as absent, like an empty `vault=`).
#[tokio::test]
async fn brain_notes_by_tag_honours_vault_the_limit_clamp_and_an_empty_tag() {
    let cap = nestweaver_web::routes::brain::LIST_NOTES_LIMIT_MAX;
    let carriers = cap + 50;
    let store = GraphStore::in_memory().unwrap();
    insert_named_vault_notes(&store, "vlt:tagged", "tagged", carriers);
    insert_named_vault_notes(&store, "vlt:other", "other", 3);
    let tag_uid = "tag:vlt:tagged:alpha";
    store
        .insert_tag(&nestweaver_schema::Tag {
            uid: tag_uid.to_string(),
            vault_uid: "vlt:tagged".to_string(),
            name: "alpha".to_string(),
        })
        .unwrap();
    let uids: Vec<String> = (0..carriers)
        .map(|i| format!("note:vlt:tagged:{i:04}"))
        .collect();
    let direct: Vec<(&str, &str)> = uids.iter().map(|n| (n.as_str(), tag_uid)).collect();
    store.batch_insert_note_tag_edges(&direct).unwrap();
    let app = create_router(AppState::new(
        store,
        None,
        std::path::PathBuf::from("/tmp/test.lbug"),
    ));

    // The tag's own vault is accepted (`vault` and its alias).
    for param in ["vault", "vault_uid"] {
        let (status, json, total) = get_json_with_total(
            &app,
            &format!("/api/v1/brain/notes?tag={tag_uid}&{param}=vlt:tagged&limit=10"),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{param}");
        assert_eq!(json.as_array().map(Vec::len), Some(10), "{param}");
        assert_eq!(total, Some(carriers), "{param}");
    }

    // Another vault, existing or not, is a 404 rather than an empty page.
    for other in ["vlt:other", "vlt:missing"] {
        let (status, json, _) = get_json_with_total(
            &app,
            &format!("/api/v1/brain/notes?tag={tag_uid}&vault={other}"),
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{other}: {json}");
    }

    // A page larger than the cap is clamped to it; the total stays the tag's.
    let (status, json, total) = get_json_with_total(
        &app,
        &format!("/api/v1/brain/notes?tag={tag_uid}&limit=5000"),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(json.as_array().map(Vec::len), Some(cap));
    assert_eq!(total, Some(carriers));

    // An empty `tag=` is absent: the whole listing (every vault), not a 400
    // or a 404, and the total is every note.
    let (status, json, total) =
        get_json_with_total(&app, "/api/v1/brain/notes?tag=&limit=1000").await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(total, Some(carriers + 3));
    let rows = json.as_array().expect("still a raw array");
    assert!(rows.iter().any(|row| row["vault_uid"] == "vlt:other"));
    // ... and with `vault=` it is that vault's plain listing.
    let (status, json, total) =
        get_json_with_total(&app, "/api/v1/brain/notes?tag=&vault=vlt:other").await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(json.as_array().map(Vec::len), Some(3));
    assert_eq!(total, Some(3));
}

/// GET returning status, JSON body and the decoded `X-Next-After` cursor.
async fn get_json_with_next(app: &axum::Router, uri: &str) -> (StatusCode, Value, Option<String>) {
    let response = app
        .clone()
        .oneshot(Request::builder().uri(uri).body(Body::empty()).unwrap())
        .await
        .unwrap();
    let status = response.status();
    let next = response
        .headers()
        .get(nestweaver_web::routes::brain::LIST_NOTES_NEXT_AFTER_HEADER)
        .and_then(|value| value.to_str().ok())
        // The cursor is form-urlencoded so any uid fits a header.
        .map(|value| {
            url::form_urlencoded::parse(format!("a={value}").as_bytes())
                .map(|(_, decoded)| decoded.into_owned())
                .collect::<String>()
        });
    let body = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .unwrap();
    (
        status,
        serde_json::from_slice(&body).unwrap_or(Value::Null),
        next,
    )
}

/// nw-648 review (M2): `list_notes_after` drops a corrupt row, so a FULL page
/// came back one short and the explorer — reading "short page" as "end of
/// vault" — stopped, leaving every later note unreachable. The server now
/// hands out the next cursor computed from the rows it SCANNED, before any
/// were dropped, and omits it only when the scan itself ran out.
#[tokio::test]
async fn brain_notes_next_cursor_survives_a_dropped_corrupt_row() {
    let store = setup_test_store();
    insert_named_vault_notes(&store, "vlt:big", "big", 6);
    // uid sorts between note:vlt:big:0001 and ...:0002; NUL title = corrupt.
    store
        .insert_note(&Note {
            uid: "note:vlt:big:0001x".to_string(),
            vault_uid: "vlt:big".to_string(),
            file_path: "corrupt.md".to_string(),
            title: "Cor\u{0}rupt".to_string(),
            note_kind: NoteKind::General,
            word_count: 1,
            content_hash: "hc".to_string(),
            frontmatter: None,
            frontmatter_raw: None,
            created_at: None,
            modified_at: None,
            pagerank_score: None,
            embedding: None,
        })
        .unwrap();
    let app = create_router(AppState::new(
        store,
        None,
        std::path::PathBuf::from("/tmp/test.lbug"),
    ));

    // Page 1 scans 0000, 0001, 0001x(corrupt) — 2 rows survive, but the scan
    // was full, so a cursor is owed and it points past the dropped row.
    let (status, first, next) =
        get_json_with_next(&app, "/api/v1/brain/notes?vault=vlt:big&limit=3").await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(first.as_array().map(Vec::len), Some(2));
    assert_eq!(next.as_deref(), Some("note:vlt:big:0001x"));

    let mut seen: Vec<String> = first
        .as_array()
        .unwrap()
        .iter()
        .map(|row| row["uid"].as_str().unwrap().to_string())
        .collect();
    let mut cursor = next;
    let mut last_next = None;
    for _ in 0..10 {
        let Some(after) = cursor.take() else { break };
        let (status, json, next) = get_json_with_next(
            &app,
            &format!("/api/v1/brain/notes?vault=vlt:big&limit=3&after={after}"),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        seen.extend(
            json.as_array()
                .unwrap()
                .iter()
                .map(|row| row["uid"].as_str().unwrap().to_string()),
        );
        last_next = next.clone();
        cursor = next;
    }
    assert_eq!(seen.len(), 6, "every clean note is reachable: {seen:?}");
    assert_eq!(last_next, None, "the end of the vault sends no cursor");
}

/// A malformed `after` used to restart silently at page 1 (a uid sorting
/// before every note) or return an empty "end" page (one sorting after), so a
/// pager looped or stopped early without an error. It must be a note uid of
/// the listed vault: anything else is 400.
#[tokio::test]
async fn brain_notes_rejects_a_cursor_that_is_not_a_note_uid_of_the_vault() {
    let store = setup_test_store();
    insert_named_vault_notes(&store, "vlt:big", "big", 6);
    insert_named_vault_notes(&store, "vlt:other", "other", 2);
    let app = create_router(AppState::new(
        store,
        None,
        std::path::PathBuf::from("/tmp/test.lbug"),
    ));
    for bad in [
        "garbage",
        "",
        // Double-encoded: the server receives the literal `note%3Avlt...`.
        "note%253Avlt%253Abig%253A0001",
        "note:vlt:other:0000",
        "note:vlt:big:",
        "note:vlt:big:0001:extra",
    ] {
        let uri = format!("/api/v1/brain/notes?vault=vlt:big&limit=2&after={bad}");
        let (status, json) = get_json(&app, &uri).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{bad}: {json}");
        assert!(json["error"].as_str().unwrap().contains("after"), "{json}");
    }
    // Without a vault filter the cursor must still be a note uid.
    let (status, _) = get_json(&app, "/api/v1/brain/notes?after=vlt:big").await;
    assert_eq!(status, StatusCode::BAD_REQUEST);

    // Counterweight: a real cursor pages on, with and without the filter.
    let (status, json) = get_json(
        &app,
        "/api/v1/brain/notes?vault=vlt:big&limit=2&after=note:vlt:big:0001",
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{json}");
    assert_eq!(json[0]["uid"], "note:vlt:big:0002");
    let (status, _) = get_json(&app, "/api/v1/brain/notes?after=note:vlt:big:0001").await;
    assert_eq!(status, StatusCode::OK);
}

/// Counterweight: a vault that fits in one page sends no cursor, so a caller
/// does not issue a pointless extra request.
#[tokio::test]
async fn brain_notes_short_clean_page_sends_no_next_cursor() {
    let store = setup_test_store();
    insert_named_vault_notes(&store, "vlt:small", "small", 4);
    let app = create_router(AppState::new(
        store,
        None,
        std::path::PathBuf::from("/tmp/test.lbug"),
    ));
    let (status, json, next) =
        get_json_with_next(&app, "/api/v1/brain/notes?vault=vlt:small&limit=1000").await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(json.as_array().map(Vec::len), Some(4));
    assert_eq!(next, None);
}

/// nw-648 review (M3): `after` + `offset` is a malformed request, and says so
/// whatever the vault — it is not a 404 because the vault also happens to be
/// unknown, and it costs no vault lookup or count.
#[tokio::test]
async fn brain_notes_after_with_offset_is_rejected_before_the_vault_lookup() {
    let app = notes_list_app(3);
    let (status, _) = get_json(
        &app,
        "/api/v1/brain/notes?vault=vlt:missing&after=note:x&offset=5",
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
}

#[tokio::test]
async fn brain_vaults_report_each_vaults_true_note_count() {
    let app = two_vault_app();
    let cap = nestweaver_web::routes::brain::LIST_NOTES_LIMIT_MAX;
    let (status, json) = get_json(&app, "/api/v1/brain/vaults").await;
    assert_eq!(status, StatusCode::OK);
    let counts: std::collections::HashMap<_, _> = json
        .as_array()
        .expect("still a raw array")
        .iter()
        .map(|vault| {
            (
                vault["uid"].as_str().unwrap().to_string(),
                vault["note_count"].clone(),
            )
        })
        .collect();
    assert_eq!(counts["vlt:brain"], json!(cap + 3));
    assert_eq!(counts["vlt:docs"], json!(4));
}

/// Counterweight: an unfiltered request on a single small vault returns the
/// same rows as before, now with the total beside them.
#[tokio::test]
async fn brain_notes_unfiltered_small_vault_is_unchanged_and_totalled() {
    let app = notes_list_app(5);
    let (status, json, total) = get_json_with_total(&app, "/api/v1/brain/notes?limit=1000").await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(json.as_array().unwrap().len(), 5);
    assert_eq!(total, Some(5));
}

#[tokio::test]
async fn brain_backlinks_omitted_limit_uses_notes_list_default() {
    const CORPUS: usize = 25;
    let app = backlinks_app(CORPUS);
    let (status, json) = get_json(&app, "/api/v1/brain/backlinks/note:notes:target").await;
    assert_eq!(status, StatusCode::OK, "{json}");
    let rows = json["backlinks"]
        .as_array()
        .expect("backlinks envelope must carry an array");
    assert_eq!(
        rows.len(),
        nestweaver_web::routes::brain::LIST_NOTES_DEFAULT_LIMIT,
        "omitted limit must default to 20: {json}"
    );
    assert_eq!(json["total"], CORPUS);
    assert_eq!(json["truncated"], true);
    assert_eq!(
        json["limit"],
        nestweaver_web::routes::brain::LIST_NOTES_DEFAULT_LIMIT
    );
    assert_eq!(json["count"], rows.len());
}

#[tokio::test]
async fn brain_backlinks_limit_1_returns_one_row() {
    let app = backlinks_app(5);
    let (status, json) = get_json(&app, "/api/v1/brain/backlinks/note:notes:target?limit=1").await;
    assert_eq!(status, StatusCode::OK, "{json}");
    assert_eq!(json["backlinks"].as_array().map(Vec::len), Some(1));
    assert_eq!(json["count"], 1);
    assert_eq!(json["total"], 5);
    assert_eq!(json["truncated"], true);
}

#[tokio::test]
async fn brain_backlinks_limit_2000_is_capped_at_1000() {
    let cap = nestweaver_web::routes::brain::LIST_NOTES_LIMIT_MAX;
    let app = backlinks_app(cap + 1);
    let (status, json) =
        get_json(&app, "/api/v1/brain/backlinks/note:notes:target?limit=2000").await;
    assert_eq!(status, StatusCode::OK, "{json}");
    assert_eq!(json["backlinks"].as_array().map(Vec::len), Some(cap));
    assert_eq!(json["limit"], cap);
    assert_eq!(json["truncated"], true);
    assert_eq!(json["total"], cap + 1);
}

#[tokio::test]
async fn brain_note_not_found_returns_404() {
    let app = make_app();
    let (status, _) = get_json(&app, "/api/v1/brain/note/nonexistent").await;
    assert_eq!(status, StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn source_missing_file_returns_400() {
    let app = make_app();
    let (status, _) = get_json(&app, "/api/v1/source").await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
}

#[tokio::test]
async fn paths_between_nonexistent_returns_empty() {
    let app = make_app();
    let (status, json) = get_json(&app, "/api/v1/paths/a/b").await;
    assert_eq!(status, StatusCode::OK);
    let arr = json.as_array().expect("response should be an array");
    assert!(arr.is_empty(), "should return empty paths array");
}

#[tokio::test]
async fn flow_nonexistent_returns_404() {
    let app = make_app();
    let (status, _) = get_json(&app, "/api/v1/flow/nonexistent").await;
    assert_eq!(status, StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn gaps_returns_report_structure() {
    let app = make_app();
    let (status, json) = get_json(&app, "/api/v1/gaps").await;
    assert_eq!(status, StatusCode::OK);
    assert!(
        json.get("undocumented").is_some(),
        "should have undocumented"
    );
    assert!(json.get("untested").is_some(), "should have untested");
    assert!(
        json.get("disconnected_pairs").is_some(),
        "should have disconnected_pairs"
    );
}

#[tokio::test]
async fn gaps_second_call_returns_cached_result() {
    let app = make_app();

    // First call: cold
    let (status1, json1) = get_json(&app, "/api/v1/gaps").await;
    assert_eq!(status1, StatusCode::OK);

    // Second call: should return identical result (cached)
    let (status2, json2) = get_json(&app, "/api/v1/gaps").await;
    assert_eq!(status2, StatusCode::OK);
    assert_eq!(json1, json2, "cached response should be identical");
}

#[test]
fn tested_service_uids_returns_only_tested() {
    let store = GraphStore::in_memory().unwrap();

    // Insert a repo
    let repo = Repo {
        uid: "repo:test".to_string(),
        url: "https://example.com/test.git".to_string(),
        indexed_sha: "abc123".to_string(),
        staleness_commits_behind: 0,
        instance_id: String::new(),
        name: None,
        root_path: None,
    };
    store.insert_repo(&repo).unwrap();

    // Two services
    let svc_tested = Service {
        uid: "svc:tested".to_string(),
        name: "TestedService".to_string(),
        repo_uid: "repo:test".to_string(),
        summary: None,
        summary_hash: None,
        embedding: None,
    };
    let svc_untested = Service {
        uid: "svc:untested".to_string(),
        name: "UntestedService".to_string(),
        repo_uid: "repo:test".to_string(),
        summary: None,
        summary_hash: None,
        embedding: None,
    };
    store.insert_service(&svc_tested).unwrap();
    store.insert_service(&svc_untested).unwrap();

    // Symbols belonging to each service
    let sym_a = Symbol {
        uid: "sym:a".to_string(),
        name: "handleRequest".to_string(),
        kind: SymbolKind::Function,
        repo_uid: "repo:test".to_string(),
        file_path: "src/service_a.ts".to_string(),
        start_line: 1,
        end_line: 10,
        signature: "fn handleRequest()".to_string(),
        summary: None,
        content_hash: "h1".to_string(),
        embedding: None,
        pagerank_score: None,
        is_entry_point: false,
        entry_point_kind: None,
        visibility: Visibility::Inferred,
        type_info: None,
        framework_hint: None,
        canonical_id: None,
    };
    let sym_b = Symbol {
        uid: "sym:b".to_string(),
        name: "processData".to_string(),
        kind: SymbolKind::Function,
        repo_uid: "repo:test".to_string(),
        file_path: "src/service_b.ts".to_string(),
        start_line: 1,
        end_line: 10,
        signature: "fn processData()".to_string(),
        summary: None,
        content_hash: "h2".to_string(),
        embedding: None,
        pagerank_score: None,
        is_entry_point: false,
        entry_point_kind: None,
        visibility: Visibility::Inferred,
        type_info: None,
        framework_hint: None,
        canonical_id: None,
    };
    store.insert_symbol(&sym_a).unwrap();
    store.insert_symbol(&sym_b).unwrap();
    store
        .insert_service_symbol_edge("svc:tested", "sym:a")
        .unwrap();
    store
        .insert_service_symbol_edge("svc:untested", "sym:b")
        .unwrap();

    // A test-file symbol that calls sym_a (making svc:tested "tested")
    let test_caller = Symbol {
        uid: "sym:test_caller".to_string(),
        name: "testHandleRequest".to_string(),
        kind: SymbolKind::Function,
        repo_uid: "repo:test".to_string(),
        file_path: "src/__tests__/service_a.test.ts".to_string(),
        start_line: 1,
        end_line: 5,
        signature: "fn testHandleRequest()".to_string(),
        summary: None,
        content_hash: "h3".to_string(),
        embedding: None,
        pagerank_score: None,
        is_entry_point: false,
        entry_point_kind: None,
        visibility: Visibility::Inferred,
        type_info: None,
        framework_hint: None,
        canonical_id: None,
    };
    store.insert_symbol(&test_caller).unwrap();
    store
        .insert_edge(&ResolvedEdge {
            source_uid: "sym:test_caller".to_string(),
            target_uid: "sym:a".to_string(),
            edge_type: EdgeType::Calls,
            confidence: 1.0,
            link_type: None,
            evidence: vec![],
        })
        .unwrap();

    let tested = store.tested_service_uids().unwrap();
    assert!(
        tested.contains("svc:tested"),
        "svc:tested should be in the tested set"
    );
    assert!(
        !tested.contains("svc:untested"),
        "svc:untested should NOT be in the tested set"
    );
    assert_eq!(tested.len(), 1);
}

fn make_app_with_tempdir() -> (axum::Router, tempfile::TempDir) {
    let dir = tempfile::tempdir().unwrap();
    let db_path = dir.path().join("test.lbug");
    let store = setup_test_store();
    let state = AppState::new(store, None, db_path);
    (create_router(state), dir)
}

#[tokio::test]
async fn perspectives_list_empty() {
    let (app, _dir) = make_app_with_tempdir();
    let (status, json) = get_json(&app, "/api/v1/perspectives").await;
    assert_eq!(status, StatusCode::OK);
    let arr = json.as_array().expect("response should be an array");
    assert!(arr.is_empty(), "should return empty array");
}

#[tokio::test]
async fn perspectives_create_and_list() {
    let (app, _dir) = make_app_with_tempdir();
    let (status, created) = post_json(
        &app,
        "/api/v1/perspectives",
        json!({ "name": "Arch View", "config": { "layout": "force" } }),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(created["name"], "Arch View");
    assert!(created.get("id").is_some(), "should have an id");

    let (status, json) = get_json(&app, "/api/v1/perspectives").await;
    assert_eq!(status, StatusCode::OK);
    let arr = json.as_array().expect("response should be an array");
    assert_eq!(arr.len(), 1);
    assert_eq!(arr[0]["name"], "Arch View");
}

#[tokio::test]
async fn canvases_list_empty() {
    let (app, _dir) = make_app_with_tempdir();
    let (status, json) = get_json(&app, "/api/v1/canvases").await;
    assert_eq!(status, StatusCode::OK);
    let arr = json.as_array().expect("response should be an array");
    assert!(arr.is_empty(), "should return empty array");
}

#[tokio::test]
async fn canvases_create_and_get() {
    let (app, _dir) = make_app_with_tempdir();
    let (status, created) =
        post_json(&app, "/api/v1/canvases", json!({ "name": "My Canvas" })).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(created["name"], "My Canvas");
    let id = created["id"].as_str().expect("should have string id");

    let (status, fetched) = get_json(&app, &format!("/api/v1/canvases/{id}")).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(fetched["name"], "My Canvas");
    assert_eq!(fetched["id"], id);
}

#[tokio::test]
async fn canvases_put_rejects_mismatched_body_id() {
    let (app, _dir) = make_app_with_tempdir();
    let (status, created) =
        post_json(&app, "/api/v1/canvases", json!({ "name": "Original" })).await;
    assert_eq!(status, StatusCode::OK);
    let id = created["id"].as_str().expect("should have string id");

    let (status, error) = put_json(
        &app,
        &format!("/api/v1/canvases/{id}"),
        json!({ "id": "other", "name": "X", "elements": [], "connections": [], "sections": [] }),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{error}");
    assert!(
        error.get("error").is_some() || error.get("message").is_some(),
        "{error}"
    );

    let (status, fetched) = get_json(&app, &format!("/api/v1/canvases/{id}")).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(fetched["id"], id);
    assert_eq!(fetched["name"], "Original");
    let (_, list) = get_json(&app, "/api/v1/canvases").await;
    let ids: Vec<&str> = list
        .as_array()
        .expect("list is an array")
        .iter()
        .filter_map(|item| item["id"].as_str())
        .collect();
    assert!(ids.contains(&id), "{ids:?}");
    assert!(!ids.contains(&"other"), "{ids:?}");
}

#[tokio::test]
async fn canvases_put_with_matching_id_updates() {
    let (app, _dir) = make_app_with_tempdir();
    let (_, created) = post_json(&app, "/api/v1/canvases", json!({ "name": "Original" })).await;
    let id = created["id"].as_str().expect("should have string id");

    let (status, updated) = put_json(
        &app,
        &format!("/api/v1/canvases/{id}"),
        json!({ "id": id, "name": "Renamed", "elements": [], "connections": [], "sections": [] }),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{updated}");
    let (status, fetched) = get_json(&app, &format!("/api/v1/canvases/{id}")).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(fetched["name"], "Renamed");
    assert_eq!(fetched["id"], id);
}

#[tokio::test]
async fn presentations_list_empty() {
    let (app, _dir) = make_app_with_tempdir();
    let (status, json) = get_json(&app, "/api/v1/presentations").await;
    assert_eq!(status, StatusCode::OK);
    let arr = json.as_array().expect("response should be an array");
    assert!(arr.is_empty(), "should return empty array");
}

#[tokio::test]
async fn presentations_put_rejects_mismatched_body_id() {
    let (app, _dir) = make_app_with_tempdir();
    let (status, created) =
        post_json(&app, "/api/v1/presentations", json!({ "name": "Original" })).await;
    assert_eq!(status, StatusCode::OK);
    let id = created["id"].as_str().expect("should have string id");

    let (status, error) = put_json(
        &app,
        &format!("/api/v1/presentations/{id}"),
        json!({ "id": "other", "name": "X", "slides": [] }),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{error}");
    assert!(
        error.get("error").is_some() || error.get("message").is_some(),
        "{error}"
    );

    let (status, fetched) = get_json(&app, &format!("/api/v1/presentations/{id}")).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(fetched["id"], id);
    assert_eq!(fetched["name"], "Original");
    let (_, list) = get_json(&app, "/api/v1/presentations").await;
    let ids: Vec<&str> = list
        .as_array()
        .expect("list is an array")
        .iter()
        .filter_map(|item| item["id"].as_str())
        .collect();
    assert!(ids.contains(&id), "{ids:?}");
    assert!(!ids.contains(&"other"), "{ids:?}");
}

#[tokio::test]
async fn presentations_put_with_matching_id_updates() {
    let (app, _dir) = make_app_with_tempdir();
    let (_, created) =
        post_json(&app, "/api/v1/presentations", json!({ "name": "Original" })).await;
    let id = created["id"].as_str().expect("should have string id");

    let (status, updated) = put_json(
        &app,
        &format!("/api/v1/presentations/{id}"),
        json!({ "id": id, "name": "Renamed", "slides": [] }),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{updated}");
    let (status, fetched) = get_json(&app, &format!("/api/v1/presentations/{id}")).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(fetched["name"], "Renamed");
    assert_eq!(fetched["id"], id);
}

#[tokio::test]
async fn events_returns_sse_content_type() {
    let (app, _dir) = make_app_with_tempdir();
    let app = app.clone();
    let response = app
        .oneshot(
            Request::builder()
                .uri("/api/v1/events")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let content_type = response
        .headers()
        .get("content-type")
        .expect("should have content-type header")
        .to_str()
        .unwrap();
    assert!(
        content_type.contains("text/event-stream"),
        "content-type should contain text/event-stream, got: {content_type}"
    );
}

async fn post_raw(app: &axum::Router, uri: &str, body: Value) -> (StatusCode, String, String) {
    let app = app.clone();
    let response = app
        .oneshot(
            Request::builder()
                .method(Method::POST)
                .uri(uri)
                .header("content-type", "application/json")
                .body(Body::from(serde_json::to_string(&body).unwrap()))
                .unwrap(),
        )
        .await
        .unwrap();
    let status = response.status();
    let content_type = response
        .headers()
        .get("content-type")
        .map(|v| v.to_str().unwrap_or("").to_string())
        .unwrap_or_default();
    let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .unwrap();
    let text = String::from_utf8_lossy(&bytes).to_string();
    (status, content_type, text)
}

#[tokio::test]
async fn llm_query_extracts_keywords() {
    let app = make_app();
    let (status, json) = post_json(
        &app,
        "/api/v1/llm/query",
        json!({ "query": "authentication service handler", "token_budget": 4000 }),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert!(json.get("seeds").is_some(), "should have seeds");
    assert!(json.get("explanation").is_some(), "should have explanation");
    assert!(json.get("context").is_some(), "should have context");
    let seeds = json["seeds"].as_array().expect("seeds should be an array");
    assert!(!seeds.is_empty(), "should have extracted seeds");
}

#[tokio::test]
async fn llm_query_strips_punctuation_from_seeds() {
    // Regression: "what is main?" used to seed "main?" — which never resolves
    // — because trailing punctuation was kept. Seeds must be punctuation-free.
    let app = make_app();
    let (status, json) = post_json(
        &app,
        "/api/v1/llm/query",
        json!({ "query": "what is authentication?" }),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let seeds: Vec<&str> = json["seeds"]
        .as_array()
        .expect("seeds should be an array")
        .iter()
        .map(|s| s.as_str().unwrap())
        .collect();
    assert!(
        seeds.contains(&"authentication"),
        "trailing '?' must be stripped from the seed, got: {seeds:?}"
    );
    assert!(
        seeds.iter().all(|s| !s.ends_with('?')),
        "no seed may keep trailing punctuation, got: {seeds:?}"
    );
}

#[tokio::test]
async fn llm_query_short_words_returns_400() {
    let app = make_app();
    let (status, _) = post_json(&app, "/api/v1/llm/query", json!({ "query": "a b c" })).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
}

#[tokio::test]
async fn timeline_returns_empty_array() {
    let app = make_app();
    let (status, json) = get_json(&app, "/api/v1/timeline/any").await;
    assert_eq!(status, StatusCode::OK);
    let arr = json.as_array().expect("response should be an array");
    assert!(arr.is_empty(), "should return empty array");
}

fn snapshot_body() -> Value {
    json!({
        "nodes": [{"uid": "a", "x": 0, "y": 0, "size": 10, "color": "#333", "label": "test"}],
        "edges": [],
        "width": 800,
        "height": 600,
        "background": "#fff",
        "legend": false
    })
}

#[tokio::test]
async fn export_svg_returns_svg() {
    let app = make_app();
    let (status, content_type, body) = post_raw(&app, "/api/v1/export/svg", snapshot_body()).await;
    assert_eq!(status, StatusCode::OK);
    assert!(
        content_type.contains("svg"),
        "content-type should contain svg, got: {content_type}"
    );
    assert!(body.contains("<svg"), "body should contain SVG markup");
}

#[tokio::test]
async fn export_html_returns_html() {
    let app = make_app();
    let (status, content_type, body) = post_raw(&app, "/api/v1/export/html", snapshot_body()).await;
    assert_eq!(status, StatusCode::OK);
    assert!(
        content_type.contains("html"),
        "content-type should contain html, got: {content_type}"
    );
    assert!(
        body.contains("<!DOCTYPE html>"),
        "body should contain HTML doctype"
    );
}

async fn get_with_headers(app: &axum::Router, uri: &str, headers: &[(&str, &str)]) -> StatusCode {
    get_with_headers_full(app, uri, headers).await.status()
}

async fn get_with_headers_full(
    app: &axum::Router,
    uri: &str,
    headers: &[(&str, &str)],
) -> axum::response::Response {
    let mut req = Request::builder().uri(uri);
    for (k, v) in headers {
        req = req.header(*k, *v);
    }
    app.clone()
        .oneshot(req.body(Body::empty()).unwrap())
        .await
        .unwrap()
}

#[tokio::test]
async fn hardened_router_refuses_non_loopback_host() {
    let app = nestweaver_web::hardening::harden(make_app());
    for host in [
        "evil.example",
        "evil.example:9377",
        "127.0.0.1.nip.io:9377",
        "192.168.1.5:9377",
    ] {
        assert_eq!(
            get_with_headers(&app, "/api/v1/version", &[("host", host)]).await,
            StatusCode::FORBIDDEN,
            "Host {host} must be refused (DNS rebinding)"
        );
    }
}

#[tokio::test]
async fn hardened_router_admits_loopback_hosts_and_absent_host() {
    let app = nestweaver_web::hardening::harden(make_app());
    for host in [
        "127.0.0.1:9377",
        "localhost:9377",
        "localhost",
        "[::1]:9377",
        "127.0.0.1",
    ] {
        assert_eq!(
            get_with_headers(&app, "/api/v1/version", &[("host", host)]).await,
            StatusCode::OK,
            "loopback Host {host} must be served"
        );
    }
    // Non-browser clients (and axum oneshot tests) may omit Host; a browser never does.
    assert_eq!(
        get_with_headers(&app, "/api/v1/version", &[]).await,
        StatusCode::OK
    );
}

#[tokio::test]
async fn hardened_router_refuses_cross_site_origin_even_with_loopback_host() {
    let app = nestweaver_web::hardening::harden(make_app());
    for origin in [
        "https://evil.example",
        "null",
        "http://127.0.0.1.evil.example",
    ] {
        assert_eq!(
            get_with_headers(
                &app,
                "/api/v1/version",
                &[("host", "127.0.0.1:9377"), ("origin", origin)]
            )
            .await,
            StatusCode::FORBIDDEN,
            "Origin {origin} must be refused (CSRF / text/plain POST)"
        );
    }
    assert_eq!(
        get_with_headers(
            &app,
            "/api/v1/version",
            &[
                ("host", "127.0.0.1:9377"),
                ("origin", "http://127.0.0.1:9377")
            ]
        )
        .await,
        StatusCode::OK
    );
}

#[tokio::test]
async fn hardened_router_requires_origin_and_host_authority_to_match_exactly() {
    let app = nestweaver_web::hardening::harden(make_app());
    // Host and Origin both loopback, but different ports: a rebound page
    // listening on :3000 must not pass just because both are "loopback".
    assert_eq!(
        get_with_headers(
            &app,
            "/api/v1/version",
            &[
                ("host", "127.0.0.1:9377"),
                ("origin", "http://127.0.0.1:3000")
            ]
        )
        .await,
        StatusCode::FORBIDDEN
    );
    assert_eq!(
        get_with_headers(
            &app,
            "/api/v1/version",
            &[
                ("host", "127.0.0.1:9377"),
                ("origin", "http://127.0.0.1:9377")
            ]
        )
        .await,
        StatusCode::OK
    );
    // Origin present, Host absent: falls back to the loopback allowlist.
    assert_eq!(
        get_with_headers(
            &app,
            "/api/v1/version",
            &[("origin", "http://localhost:9377")]
        )
        .await,
        StatusCode::OK
    );
    assert_eq!(
        get_with_headers(
            &app,
            "/api/v1/version",
            &[("origin", "https://evil.example")]
        )
        .await,
        StatusCode::FORBIDDEN
    );
}

#[tokio::test]
async fn hardened_router_refuses_absolute_form_uri_with_bad_authority_and_no_host() {
    let app = nestweaver_web::hardening::harden(make_app());
    let req = Request::builder()
        .uri("http://evil.example:9377/api/v1/version")
        .body(Body::empty())
        .unwrap();
    let status = app.clone().oneshot(req).await.unwrap().status();
    assert_eq!(status, StatusCode::FORBIDDEN);
}

#[tokio::test]
async fn harden_with_allowed_hosts_admits_normalized_extra_hostnames() {
    let app = nestweaver_web::hardening::harden_with_allowed_hosts(
        make_app(),
        vec!["proxy.local:8080".to_string()],
    );
    assert_eq!(
        get_with_headers(&app, "/api/v1/version", &[("host", "proxy.local:8080")]).await,
        StatusCode::OK,
        "extra host should be normalized (port stripped) and admitted"
    );
    assert_eq!(
        get_with_headers(&app, "/api/v1/version", &[("host", "other.example")]).await,
        StatusCode::FORBIDDEN
    );
}

#[tokio::test]
async fn hardened_router_refuses_cross_site_origin_on_post_routes() {
    let app = nestweaver_web::hardening::harden(make_app());
    let req = Request::builder()
        .method(Method::POST)
        .uri("/api/v1/context")
        .header("host", "127.0.0.1:9377")
        .header("origin", "https://evil.example")
        .header("content-type", "application/json")
        .body(Body::from("{}"))
        .unwrap();
    let status = app.clone().oneshot(req).await.unwrap().status();
    assert_eq!(status, StatusCode::FORBIDDEN);
}

#[tokio::test]
async fn hardened_router_refuses_bad_host_on_spa_fallback_path() {
    let app = nestweaver_web::hardening::harden(make_app());
    assert_eq!(
        get_with_headers(&app, "/some/route", &[("host", "evil.example")]).await,
        StatusCode::FORBIDDEN
    );
}

#[tokio::test]
async fn hardened_router_host_case_and_trailing_dot_edge_cases() {
    let app = nestweaver_web::hardening::harden(make_app());
    assert_eq!(
        get_with_headers(&app, "/api/v1/version", &[("host", "LOCALHOST:9377")]).await,
        StatusCode::OK,
        "Host matching must be case-insensitive"
    );
    assert_eq!(
        get_with_headers(&app, "/api/v1/version", &[("host", "0.0.0.0:9377")]).await,
        StatusCode::FORBIDDEN
    );
    assert_eq!(
        get_with_headers(&app, "/api/v1/version", &[("host", "localhost.:9377")]).await,
        StatusCode::FORBIDDEN,
        "trailing-dot DNS canonicalization must not bypass the allowlist"
    );
}

#[tokio::test]
async fn harden_with_allowed_hosts_drops_malformed_entries_and_still_refuses_malformed_hosts() {
    // A malformed allowlist entry ("[bad", unclosed bracket) must not
    // silently become an equivalence class that admits other malformed
    // Host values -- it must be dropped, not normalized to a shared
    // placeholder that then matches anything else equally malformed.
    let app =
        nestweaver_web::hardening::harden_with_allowed_hosts(make_app(), vec!["[bad".to_string()]);
    assert_eq!(
        get_with_headers(&app, "/api/v1/version", &[("host", "[evil")]).await,
        StatusCode::FORBIDDEN
    );
    assert_eq!(
        get_with_headers(&app, "/api/v1/version", &[("host", "[::1]evil")]).await,
        StatusCode::FORBIDDEN
    );
}

#[tokio::test]
async fn hardened_router_refuses_when_uri_authority_disagrees_with_host_header() {
    let app = nestweaver_web::hardening::harden(make_app());
    let req = Request::builder()
        .uri("http://evil.example/api/v1/version")
        .header("host", "localhost:9377")
        .body(Body::empty())
        .unwrap();
    let status = app.clone().oneshot(req).await.unwrap().status();
    assert_eq!(status, StatusCode::FORBIDDEN);
}

#[tokio::test]
async fn hardened_router_admits_uri_authority_only_with_matching_origin() {
    let app = nestweaver_web::hardening::harden(make_app());
    let req = Request::builder()
        .uri("http://127.0.0.1:9377/api/v1/version")
        .header("origin", "http://127.0.0.1:9377")
        .body(Body::empty())
        .unwrap();
    let status = app.clone().oneshot(req).await.unwrap().status();
    assert_eq!(status, StatusCode::OK);
}

#[tokio::test]
async fn hardened_router_refuses_uri_authority_only_with_mismatched_origin() {
    // Negative half of the test above: no Host header, a loopback URI
    // authority, and an Origin naming a different loopback port.
    let app = nestweaver_web::hardening::harden(make_app());
    for origin in ["http://127.0.0.1:1234", "https://evil.example"] {
        let req = Request::builder()
            .uri("http://127.0.0.1:9377/api/v1/version")
            .header("origin", origin)
            .body(Body::empty())
            .unwrap();
        let status = app.clone().oneshot(req).await.unwrap().status();
        assert_eq!(status, StatusCode::FORBIDDEN, "Origin {origin}");
    }
}

#[tokio::test]
async fn hardened_router_sets_security_headers_on_spa_and_api() {
    let app = nestweaver_web::hardening::harden(make_app());
    // `/fonts/inter-500.ttf` is an embedded static asset (the rust_embed
    // branch, not the index.html shell), so the headers must cover it too.
    for uri in ["/", "/api/v1/version", "/fonts/inter-500.ttf"] {
        let resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri(uri)
                    .header("host", "127.0.0.1:9377")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK, "{uri}");
        let h = resp.headers();
        if uri.ends_with(".ttf") {
            assert_ne!(
                h.get("content-type").and_then(|v| v.to_str().ok()),
                Some("text/html; charset=utf-8"),
                "{uri} must be the embedded asset, not the SPA shell"
            );
        }
        let csp = h
            .get("content-security-policy")
            .and_then(|v| v.to_str().ok())
            .unwrap_or("");
        assert!(
            csp.contains("default-src 'self'"),
            "{uri}: CSP missing: {csp:?}"
        );
        assert!(csp.contains("frame-ancestors 'none'"), "{uri}: {csp:?}");
        assert!(
            csp.contains("'wasm-unsafe-eval'"),
            "{uri}: ?engine=wasm must keep working: {csp:?}"
        );
        assert_eq!(h.get("x-content-type-options").unwrap(), "nosniff", "{uri}");
        assert_eq!(h.get("x-frame-options").unwrap(), "DENY", "{uri}");
        assert_eq!(h.get("referrer-policy").unwrap(), "no-referrer", "{uri}");
    }
}

#[tokio::test]
async fn hardened_router_sets_security_headers_on_forbidden_responses_too() {
    // security_headers is the outer layer (nw-682 layer-order fix), so a
    // 403 from the Host/Origin guard must carry the same security headers
    // as every other response -- an attacker's rebound page is exactly the
    // audience that needs CSP/X-Frame-Options on the page it *did* get.
    let app = nestweaver_web::hardening::harden(make_app());
    let resp = get_with_headers_full(&app, "/api/v1/version", &[("host", "evil.example")]).await;
    assert_eq!(resp.status(), StatusCode::FORBIDDEN);
    let h = resp.headers();
    assert!(
        h.get("content-security-policy")
            .and_then(|v| v.to_str().ok())
            .unwrap_or("")
            .contains("default-src 'self'"),
        "403 response missing CSP: {:?}",
        h.get("content-security-policy")
    );
    assert_eq!(h.get("x-content-type-options").unwrap(), "nosniff");
    assert_eq!(h.get("x-frame-options").unwrap(), "DENY");
}

// ── /api/v1/source: repo-addressed and graph-gated (nw-682, nw-683) ─────────

/// Two repos with on-disk roots, both indexing `src/App.tsx`, plus an
/// unindexed `.env` secret in each working tree.
fn two_repo_source_app() -> (tempfile::TempDir, axum::Router) {
    let dir = tempfile::tempdir().unwrap();
    let store = GraphStore::in_memory().unwrap();
    for (name, body) in [
        ("a", "export const A = 1;\nexport function a() {}\n"),
        ("b", "B\nB\nB\n"),
    ] {
        let root = dir.path().join(name);
        std::fs::create_dir_all(root.join("src")).unwrap();
        std::fs::create_dir_all(root.join(".git")).unwrap();
        std::fs::write(root.join("src/App.tsx"), body).unwrap();
        std::fs::write(root.join(".env"), "SECRET=hunter2\n").unwrap();
        std::fs::write(root.join(".git/config"), "SECRET=hunter2\n").unwrap();
        store
            .insert_repo(&Repo {
                uid: format!("repo:{name}"),
                url: format!("file://{}", root.display()),
                indexed_sha: "x".into(),
                staleness_commits_behind: 0,
                instance_id: String::new(),
                name: Some(name.into()),
                root_path: Some(root.display().to_string()),
            })
            .unwrap();
        store
            .insert_file(&nestweaver_schema::File {
                uid: format!("file:{name}"),
                path: "src/App.tsx".into(),
                repo_uid: format!("repo:{name}"),
                content_hash: "h".into(),
            })
            .unwrap();
    }
    let db_path = dir.path().join("t.lbug");
    (dir, create_router(AppState::new(store, None, db_path)))
}

#[tokio::test]
async fn source_serves_only_the_named_repo() {
    let (_d, app) = two_repo_source_app();
    for (repo, first) in [("repo:b", "B"), ("repo:a", "export const A = 1;")] {
        let uri = format!("/api/v1/source?file=src/App.tsx&repo={repo}&line=1&context=0");
        let (s, j) = get_json(&app, &uri).await;
        assert_eq!(s, StatusCode::OK, "{uri}");
        assert_eq!(j["lines"][0], first, "{uri}");
        assert_eq!(j["repo"], repo, "{uri}");
    }
}

#[tokio::test]
async fn source_without_repo_is_409_when_path_is_ambiguous() {
    let (_d, app) = two_repo_source_app();
    let (s, j) = get_json(&app, "/api/v1/source?file=src/App.tsx&line=1").await;
    assert_eq!(s, StatusCode::CONFLICT);
    assert_eq!(j["error"], "ambiguous_file");
    assert_eq!(j["candidates"], json!(["repo:a", "repo:b"]));
    assert!(j.get("repo").is_none(), "ambiguity must not claim an owner");
}

#[tokio::test]
async fn source_refuses_files_the_graph_never_indexed() {
    let (_d, app) = two_repo_source_app();
    for uri in [
        "/api/v1/source?file=.env&repo=repo:a",
        "/api/v1/source?file=.env",
        "/api/v1/source?file=.git/config&repo=repo:a",
    ] {
        let (s, j) = get_json(&app, uri).await;
        assert_eq!(s, StatusCode::NOT_FOUND, "{uri}");
        assert_eq!(j["error"], "source_not_indexed", "{uri}");
        assert_ne!(
            j["lines"],
            json!(["SECRET=hunter2"]),
            "{uri} leaked an unindexed file"
        );
    }
}

#[tokio::test]
async fn source_rejects_nul_and_clamps_past_eof() {
    let (_d, app) = two_repo_source_app();
    let (s, _) = get_json(&app, "/api/v1/source?file=src/App.tsx%00&repo=repo:a").await;
    assert_eq!(s, StatusCode::BAD_REQUEST);
    let (s, j) = get_json(
        &app,
        "/api/v1/source?file=src/App.tsx&repo=repo:a&line=999&context=2",
    )
    .await;
    assert_eq!(s, StatusCode::OK);
    assert!(
        j["start_line"].as_u64().unwrap() <= j["end_line"].as_u64().unwrap(),
        "{j}"
    );
    assert_eq!(j["end_line"], 2);
}

#[tokio::test]
async fn source_unknown_repo_is_404() {
    let (_d, app) = two_repo_source_app();
    let (s, j) = get_json(&app, "/api/v1/source?file=src/App.tsx&repo=repo:nope").await;
    assert_eq!(s, StatusCode::NOT_FOUND);
    assert_eq!(j["error"], "repo_not_found");
}

/// One repo (`repo:solo`) rooted at `<tmp>/solo` with an unindexed `.env`
/// secret at its root and `<tmp>/outside.txt` holding a secret outside it.
/// `setup` lays out files under the root; `indexed` are the File nodes.
fn solo_source_app(
    setup: impl FnOnce(&std::path::Path),
    indexed: &[&str],
) -> (tempfile::TempDir, axum::Router) {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("solo");
    std::fs::create_dir_all(root.join("src")).unwrap();
    std::fs::write(root.join(".env"), "SECRET=hunter2\n").unwrap();
    std::fs::write(dir.path().join("outside.txt"), "SECRET=hunter2\n").unwrap();
    setup(&root);
    let store = GraphStore::in_memory().unwrap();
    store
        .insert_repo(&Repo {
            uid: "repo:solo".into(),
            url: format!("file://{}", root.display()),
            indexed_sha: "x".into(),
            staleness_commits_behind: 0,
            instance_id: String::new(),
            name: Some("solo".into()),
            root_path: Some(root.display().to_string()),
        })
        .unwrap();
    for path in indexed {
        store
            .insert_file(&nestweaver_schema::File {
                uid: format!("file:solo:{path}"),
                path: (*path).into(),
                repo_uid: "repo:solo".into(),
                content_hash: "h".into(),
            })
            .unwrap();
    }
    let db_path = dir.path().join("t.lbug");
    (dir, create_router(AppState::new(store, None, db_path)))
}

#[tokio::test]
async fn source_empty_file_returns_an_empty_zero_window() {
    let (_d, app) = solo_source_app(
        |root| std::fs::write(root.join("src/empty.ts"), "").unwrap(),
        &["src/empty.ts"],
    );
    for uri in [
        "/api/v1/source?file=src/empty.ts&repo=repo:solo",
        "/api/v1/source?file=src/empty.ts&repo=repo:solo&line=50&context=3",
    ] {
        let (s, j) = get_json(&app, uri).await;
        assert_eq!(s, StatusCode::OK, "{uri}");
        assert_eq!(j["start_line"], 0, "{uri}: {j}");
        assert_eq!(j["end_line"], 0, "{uri}: {j}");
        assert_eq!(j["lines"], json!([]), "{uri}");
        assert_eq!(j["total_lines"], 0, "{uri}");
    }
}

#[tokio::test]
async fn source_refuses_files_over_the_size_cap() {
    let (_d, app) = solo_source_app(
        |root| {
            // Sparse: set_len allocates no blocks, so this costs no disk.
            let f = std::fs::File::create(root.join("src/big.ts")).unwrap();
            f.set_len(8 * 1024 * 1024 + 1).unwrap();
        },
        &["src/big.ts"],
    );
    let (s, j) = get_json(&app, "/api/v1/source?file=src/big.ts&repo=repo:solo").await;
    assert_eq!(s, StatusCode::NOT_FOUND, "{j}");
    assert_eq!(j["error"], "source_too_large");
    assert_eq!(j["repo"], "repo:solo");
    assert_eq!(j["file"], "src/big.ts");
    assert!(j["message"].is_string(), "{j}");
}

#[tokio::test]
async fn source_missing_indexed_body_preserves_unique_qualified_owner() {
    let (_d, app) = solo_source_app(|_| {}, &["src/missing.ts"]);
    for uri in [
        "/api/v1/source?file=src/missing.ts",
        "/api/v1/source?file=src/missing.ts&repo=repo:solo",
    ] {
        let (status, body) = get_json(&app, uri).await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
        assert_eq!(body["error"], "source_not_available");
        assert_eq!(body["repo"], "repo:solo");
        assert_eq!(body["file"], "src/missing.ts");
        assert!(body.get("lines").is_none());
    }
}

#[tokio::test]
async fn source_unavailable_remote_owners_are_qualified_before_body_failure() {
    let dir = tempfile::tempdir().unwrap();
    let store = GraphStore::in_memory().unwrap();
    // File ownership, including zero-symbol peers, is independent of symbol rows
    // and of whether a local source tree is available.
    for name in ["remote-a", "remote-b"] {
        let repo_uid = format!("repo:{name}");
        store
            .insert_repo(&Repo {
                uid: repo_uid.clone(),
                url: format!("https://example.invalid/{name}"),
                indexed_sha: "x".into(),
                staleness_commits_behind: 0,
                instance_id: String::new(),
                name: Some(name.into()),
                root_path: None,
            })
            .unwrap();
        store
            .insert_file(&nestweaver_schema::File {
                uid: format!("file:{name}"),
                path: "src/remote.ts".into(),
                repo_uid,
                content_hash: "h".into(),
            })
            .unwrap();
    }
    let app = create_router(AppState::new(store, None, dir.path().join("t.lbug")));
    let (status, body) = get_json(&app, "/api/v1/source?file=src/remote.ts").await;
    assert_eq!(status, StatusCode::CONFLICT);
    assert_eq!(body["error"], "ambiguous_file");
    assert_eq!(
        body["candidates"],
        json!(["repo:remote-a", "repo:remote-b"])
    );
    assert!(body.get("repo").is_none());
    for name in ["remote-a", "remote-b"] {
        let repo = format!("repo:{name}");
        let (status, body) = get_json(
            &app,
            &format!("/api/v1/source?file=src/remote.ts&repo={repo}"),
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND);
        assert_eq!(body["error"], "source_not_available");
        assert_eq!(body["repo"], repo);
        assert_eq!(body["file"], "src/remote.ts");
    }
    let (status, body) = get_json(
        &app,
        "/api/v1/source?file=src/unindexed.ts&repo=repo:remote-a",
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    assert_eq!(body["error"], "source_not_indexed");
    assert!(
        body.get("repo").is_none(),
        "unindexed paths have no owner proof"
    );
}

/// nw-682: an oversized file of multi-byte UTF-8 whose cap (plus the one
/// overflow byte) cuts mid-character is still "too large", not "not
/// available". The size check must come before UTF-8 validation.
#[tokio::test]
async fn source_oversized_file_cut_mid_character_is_too_large() {
    use std::io::Write as _;
    let (_d, app) = solo_source_app(
        |root| {
            // 64 KiB of `é` (2 bytes each) x 128 = exactly 8 MiB, plus one
            // more `é`: 8 MiB + 2 bytes. The bounded read takes 8 MiB + 1
            // bytes, which ends on the first byte of the last `é`. The
            // tempdir (and this ~8 MiB file) is removed when `_d` drops.
            let chunk = "é".repeat(32 * 1024);
            let mut f = std::io::BufWriter::new(
                std::fs::File::create(root.join("src/accents.txt")).unwrap(),
            );
            for _ in 0..128 {
                f.write_all(chunk.as_bytes()).unwrap();
            }
            f.write_all("é".as_bytes()).unwrap();
            f.flush().unwrap();
        },
        &["src/accents.txt"],
    );
    let (s, j) = get_json(&app, "/api/v1/source?file=src/accents.txt&repo=repo:solo").await;
    assert_eq!(s, StatusCode::NOT_FOUND, "{j}");
    assert_eq!(j["error"], "source_too_large", "{j}");
}

/// Counterweight: a file under the cap that is not UTF-8 is still "not
/// available", not served lossily and not "too large".
#[tokio::test]
async fn source_small_non_utf8_file_is_not_available() {
    let (_d, app) = solo_source_app(
        |root| {
            std::fs::write(root.join("src/latin1.txt"), [b'c', b'a', b'f', 0xE9, b'\n']).unwrap()
        },
        &["src/latin1.txt"],
    );
    let (s, j) = get_json(&app, "/api/v1/source?file=src/latin1.txt&repo=repo:solo").await;
    assert_eq!(s, StatusCode::NOT_FOUND, "{j}");
    assert_eq!(j["error"], "source_not_available", "{j}");
}

#[cfg(unix)]
#[tokio::test]
async fn source_refuses_an_indexed_symlink_that_redirects_inside_the_repo() {
    let (_d, app) = solo_source_app(
        |root| std::os::unix::fs::symlink("../.env", root.join("src/config.ts")).unwrap(),
        &["src/config.ts"],
    );
    let resp = get_with_headers_full(
        &app,
        "/api/v1/source?file=src/config.ts&repo=repo:solo",
        &[],
    )
    .await;
    assert_eq!(resp.status(), StatusCode::NOT_FOUND);
    let body = axum::body::to_bytes(resp.into_body(), usize::MAX)
        .await
        .unwrap();
    let text = String::from_utf8_lossy(&body);
    assert!(!text.contains("hunter2"), "symlink leaked .env: {text}");
    let j: Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(j["error"], "source_not_indexed");
}

#[cfg(unix)]
#[tokio::test]
async fn source_refuses_an_indexed_symlink_escaping_the_repo_root() {
    let (_d, app) = solo_source_app(
        |root| std::os::unix::fs::symlink("../../outside.txt", root.join("src/escape.ts")).unwrap(),
        &["src/escape.ts"],
    );
    let resp = get_with_headers_full(
        &app,
        "/api/v1/source?file=src/escape.ts&repo=repo:solo",
        &[],
    )
    .await;
    assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
    let body = axum::body::to_bytes(resp.into_body(), usize::MAX)
        .await
        .unwrap();
    assert!(!String::from_utf8_lossy(&body).contains("hunter2"));
}

#[tokio::test]
async fn source_parent_dir_check_is_per_component_not_substring() {
    let (_d, app) = solo_source_app(
        |root| std::fs::write(root.join("src/foo..bar.ts"), "ok\n").unwrap(),
        &["src/foo..bar.ts"],
    );
    let (s, j) = get_json(&app, "/api/v1/source?file=src/foo..bar.ts&repo=repo:solo").await;
    assert_eq!(s, StatusCode::OK, "{j}");
    assert_eq!(j["lines"], json!(["ok"]));
    let (s, j) = get_json(&app, "/api/v1/source?file=src/../x&repo=repo:solo").await;
    assert_eq!(s, StatusCode::BAD_REQUEST, "{j}");
}

#[tokio::test]
async fn source_without_repo_serves_the_single_indexing_repo() {
    let (_d, app) = solo_source_app(
        |root| std::fs::write(root.join("src/one.ts"), "one\n").unwrap(),
        &["src/one.ts"],
    );
    let (s, j) = get_json(&app, "/api/v1/source?file=src/one.ts").await;
    assert_eq!(s, StatusCode::OK, "{j}");
    assert_eq!(j["repo"], "repo:solo");
    assert_eq!(j["lines"], json!(["one"]));
}

#[tokio::test]
async fn source_case_variant_path_is_not_indexed() {
    let (_d, app) = two_repo_source_app();
    let (s, j) = get_json(&app, "/api/v1/source?file=SRC/App.tsx&repo=repo:a").await;
    assert_eq!(s, StatusCode::NOT_FOUND);
    assert_eq!(j["error"], "source_not_indexed");
}

#[tokio::test]
async fn source_error_bodies_carry_code_and_message() {
    let (_d, app) = two_repo_source_app();
    for (uri, status, code) in [
        ("/api/v1/source", StatusCode::BAD_REQUEST, "file_required"),
        (
            "/api/v1/source?file=src/../x",
            StatusCode::BAD_REQUEST,
            "invalid_file_path",
        ),
        (
            "/api/v1/source?file=src/App.tsx%00",
            StatusCode::BAD_REQUEST,
            "invalid_file_path",
        ),
        (
            "/api/v1/source?file=src/App.tsx&repo=repo:nope",
            StatusCode::NOT_FOUND,
            "repo_not_found",
        ),
        (
            "/api/v1/source?file=.env",
            StatusCode::NOT_FOUND,
            "source_not_indexed",
        ),
        (
            "/api/v1/source?file=src/App.tsx",
            StatusCode::CONFLICT,
            "ambiguous_file",
        ),
    ] {
        let (s, j) = get_json(&app, uri).await;
        assert_eq!(s, status, "{uri}: {j}");
        assert_eq!(j["error"], code, "{uri}: {j}");
        assert!(
            j.get("repo").is_none(),
            "{uri}: ownership refusal must not claim an owner"
        );
        assert!(
            j["message"].as_str().is_some_and(|m| !m.is_empty()),
            "{uri}: missing message: {j}"
        );
    }
}

/// nw-682: a repo registered through a symlinked root (e.g. `~/dev` linking
/// to another volume) still serves its indexed files. Both the root and the
/// file are canonicalized before the containment check, so the link must not
/// make every file look like it escapes the root.
#[cfg(unix)]
#[tokio::test]
async fn source_serves_indexed_files_under_a_symlinked_repo_root() {
    let dir = tempfile::tempdir().unwrap();
    let real = dir.path().join("real");
    std::fs::create_dir_all(real.join("src")).unwrap();
    std::fs::write(real.join("src/main.ts"), "hello\n").unwrap();
    let link = dir.path().join("link");
    std::os::unix::fs::symlink(&real, &link).unwrap();
    let store = GraphStore::in_memory().unwrap();
    store
        .insert_repo(&Repo {
            uid: "repo:linked".into(),
            url: format!("file://{}", link.display()),
            indexed_sha: "x".into(),
            staleness_commits_behind: 0,
            instance_id: String::new(),
            name: Some("linked".into()),
            root_path: Some(link.display().to_string()),
        })
        .unwrap();
    store
        .insert_file(&nestweaver_schema::File {
            uid: "file:linked:src/main.ts".into(),
            path: "src/main.ts".into(),
            repo_uid: "repo:linked".into(),
            content_hash: "h".into(),
        })
        .unwrap();
    let app = create_router(AppState::new(store, None, dir.path().join("t.lbug")));
    let (s, j) = get_json(&app, "/api/v1/source?file=src/main.ts&repo=repo:linked").await;
    assert_eq!(s, StatusCode::OK, "{j}");
    assert_eq!(j["lines"], json!(["hello"]));
}

/// A seed naming a vault with no notes is a valid request the graph cannot
/// answer yet: 409, not the 404 a bogus uid gets.
#[tokio::test]
async fn brain_context_on_an_empty_vault_is_409_not_404() {
    let store = GraphStore::in_memory().unwrap();
    store
        .insert_vault(&Vault {
            uid: "vlt:empty".into(),
            name: "empty".into(),
            root_path: "/v".into(),
            instance_id: "default".into(),
        })
        .unwrap();
    let app = create_router(AppState::new(
        store,
        None,
        std::path::PathBuf::from("/tmp/empty-vault.lbug"),
    ));
    let (status, json) = post_json(
        &app,
        "/api/v1/brain/context",
        json!({ "seeds": ["vlt:empty"] }),
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT, "{json}");
    // The CLI's `--json` shape: a stable code plus a status.
    assert_eq!(json["error"], "seed container is empty", "{json}");
    assert_eq!(json["status"], "empty", "{json}");
    assert!(
        json["message"].as_str().unwrap().contains("add notes"),
        "{json}"
    );
    let (status, json) = post_json(
        &app,
        "/api/v1/brain/context",
        json!({ "seeds": ["vlt:bogus"] }),
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND, "{json}");
}

/// `seeds: [""]` answered 200 with arbitrary results on the code route (the
/// engine skips a blank seed and then ranked everything). A blank seed is a
/// malformed request on both context routes, as it is for the CLI and MCP,
/// and so is a seed list or body past the routes' limits.
#[tokio::test]
async fn context_routes_reject_blank_seeds_and_oversized_requests() {
    let app = make_app();
    for uri in ["/api/v1/context", "/api/v1/brain/context"] {
        for seeds in [json!([""]), json!(["   "]), json!(["greet", ""])] {
            let (status, json) = post_json(&app, uri, json!({ "seeds": seeds })).await;
            assert_eq!(status, StatusCode::BAD_REQUEST, "{uri} {seeds}: {json}");
            assert!(json["error"].as_str().unwrap().contains("blank"), "{json}");
        }
        let many: Vec<String> = (0..101).map(|i| format!("s{i}")).collect();
        let (status, json) = post_json(&app, uri, json!({ "seeds": many })).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{uri}: {json}");

        let huge = "x".repeat(nestweaver_web::routes::context::CONTEXT_BODY_LIMIT_BYTES + 1);
        let (status, _) = post_json(&app, uri, json!({ "seeds": [huge] })).await;
        assert_eq!(status, StatusCode::PAYLOAD_TOO_LARGE, "{uri}");
    }
    // Counterweight: a real seed still answers.
    let (status, json) = post_json(&app, "/api/v1/context", json!({ "seeds": ["greet"] })).await;
    assert_eq!(status, StatusCode::OK, "{json}");
}

/// nw-39mx: the llm route is bounded like the context routes: a body past
/// the limit is 413, a long query keeps 100 seeds, and an ordinary query is
/// unchanged.
#[tokio::test]
async fn llm_query_is_bounded_like_the_context_routes() {
    let app = make_app();
    let huge = "x ".repeat(nestweaver_web::routes::context::CONTEXT_BODY_LIMIT_BYTES);
    let (status, _) = post_json(&app, "/api/v1/llm/query", json!({ "query": huge })).await;
    assert_eq!(status, StatusCode::PAYLOAD_TOO_LARGE);

    let many: Vec<String> = (0..101).map(|i| format!("tok{i}")).collect();
    let (status, json) = post_json(
        &app,
        "/api/v1/llm/query",
        json!({ "query": many.join(" ") }),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{json}");
    assert_eq!(json["seeds"].as_array().unwrap().len(), 100, "{json}");
    assert_eq!(json["dropped_tokens"][0]["reason"], "over_seed_limit");

    let (status, json) = post_json(&app, "/api/v1/llm/query", json!({ "query": "greet" })).await;
    assert_eq!(status, StatusCode::OK, "{json}");
}

/// GET returning status, content type and raw body.
async fn get_raw(app: &axum::Router, uri: &str) -> (StatusCode, String, String) {
    let response = app
        .clone()
        .oneshot(Request::builder().uri(uri).body(Body::empty()).unwrap())
        .await
        .unwrap();
    let status = response.status();
    let content_type = response
        .headers()
        .get("content-type")
        .and_then(|v| v.to_str().ok())
        .unwrap_or_default()
        .to_string();
    let body = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .unwrap();
    (
        status,
        content_type,
        String::from_utf8_lossy(&body).into_owned(),
    )
}

/// axum's own extractor rejections (a query parameter that does not parse,
/// a body that is not JSON) answered `text/plain`, unlike every other API
/// error. They are JSON `{"error": ...}` now, with the same status, and an
/// unknown API path is a JSON 404 rather than an empty body.
#[tokio::test]
async fn api_errors_are_json_including_extractor_rejections() {
    let app = make_app();
    let (status, content_type, body) = get_raw(&app, "/api/v1/brain/notes?limit=abc").await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
    assert!(
        content_type.starts_with("application/json"),
        "{content_type}: {body}"
    );
    let json: Value = serde_json::from_str(&body).unwrap();
    assert!(
        json["error"].as_str().unwrap().contains("invalid digit"),
        "{json}"
    );

    let response = app
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::POST)
                .uri("/api/v1/context")
                .header("content-type", "application/json")
                .body(Body::from("{not json"))
                .unwrap(),
        )
        .await
        .unwrap();
    assert!(response.status().is_client_error(), "{}", response.status());
    assert!(
        response
            .headers()
            .get("content-type")
            .and_then(|v| v.to_str().ok())
            .is_some_and(|v| v.starts_with("application/json")),
        "{:?}",
        response.headers()
    );
    let body = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .unwrap();
    let json: Value = serde_json::from_slice(&body).unwrap();
    assert!(json["error"].is_string(), "{json}");

    let (status, content_type, body) = get_raw(&app, "/api/v1/does-not-exist").await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    assert!(
        content_type.starts_with("application/json"),
        "{content_type}"
    );
    assert!(serde_json::from_str::<Value>(&body).unwrap()["error"].is_string());

    // Counterweight: a successful response is untouched.
    let (status, content_type, _) = get_raw(&app, "/api/v1/health").await;
    assert_eq!(status, StatusCode::OK);
    assert!(content_type.starts_with("application/json"));
}

/// Outside server mode there is no admin API; `/admin/api/*` served the
/// SPA's HTML with 200. It is a JSON 404 now.
#[tokio::test]
async fn admin_api_outside_server_mode_is_a_json_404() {
    let app = make_app();
    for uri in ["/admin/api/status", "/admin/api", "/admin/api/repos/x"] {
        let (status, content_type, body) = get_raw(&app, uri).await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{uri}: {body}");
        assert!(
            content_type.starts_with("application/json"),
            "{uri}: {content_type}"
        );
        let json: Value = serde_json::from_str(&body).unwrap();
        assert!(
            json["error"].as_str().unwrap().contains("server mode"),
            "{json}"
        );
    }
}

/// Re-encoding an error as JSON keeps the response's other headers, all of
/// their values: a 405 still says which methods the route allows.
#[tokio::test]
async fn a_json_405_keeps_its_allow_header() {
    let app = make_app();
    let response = app
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::GET)
                .uri("/api/v1/context")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::METHOD_NOT_ALLOWED);
    let allow: Vec<String> = response
        .headers()
        .get_all("allow")
        .iter()
        .map(|v| v.to_str().unwrap().to_string())
        .collect();
    assert!(allow.iter().any(|v| v.contains("POST")), "{allow:?}");
    assert!(
        response
            .headers()
            .get("content-type")
            .is_some_and(|v| v.to_str().unwrap().starts_with("application/json"))
    );
}

/// An empty repo seed gets the same coded 409, with the index remedy.
#[tokio::test]
async fn brain_context_on_an_empty_repo_is_409_with_the_index_remedy() {
    let store = GraphStore::in_memory().unwrap();
    store
        .insert_repo(&Repo {
            uid: "repo:bare".into(),
            url: "file:///x/bare".into(),
            indexed_sha: "sha".into(),
            staleness_commits_behind: 0,
            instance_id: "default".into(),
            name: None,
            root_path: Some("/x/bare".into()),
        })
        .unwrap();
    let app = create_router(AppState::new(
        store,
        None,
        std::path::PathBuf::from("/tmp/empty-repo.lbug"),
    ));
    let (status, json) = post_json(
        &app,
        "/api/v1/brain/context",
        json!({ "seeds": ["repo:bare"] }),
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT, "{json}");
    assert_eq!(json["status"], "empty", "{json}");
    let message = json["message"].as_str().unwrap();
    assert!(message.contains("index"), "{json}");
    assert!(!message.contains("add notes"), "{json}");
}

#[tokio::test(flavor = "current_thread")]
async fn context_reads_leave_the_async_executor_deadline_scope() {
    // An expired thread-local store deadline witnesses any synchronous read
    // left on this executor. Blocking workers have their own read scope.
    for uri in ["/api/v1/context", "/api/v1/brain/context"] {
        let store = std::sync::Arc::new(setup_test_store());
        let state = AppState::new_with_store(store.clone(), None, "/tmp/test.lbug".into());
        let app = create_router(state);
        let response = store.with_read_deadline(std::time::Instant::now(), || {
            app.oneshot(
                Request::builder()
                    .method(Method::POST)
                    .uri(uri)
                    .header("content-type", "application/json")
                    .body(Body::from(r#"{"seeds":["greet"]}"#))
                    .unwrap(),
            )
        });
        // The deadline must encompass polling, not merely future creation.
        let response = store
            .with_read_deadline(std::time::Instant::now(), || {
                futures::executor::block_on(response)
            })
            .unwrap();
        assert_eq!(
            response.status(),
            StatusCode::OK,
            "{uri} performed reads on its async caller"
        );
    }
}

#[tokio::test]
async fn brain_context_web_discloses_route_capability_without_blame_on_model() {
    let app = make_app();
    let (status, payload) =
        post_json(&app, "/api/v1/brain/context", json!({"seeds": ["greet"]})).await;
    assert_eq!(status, StatusCode::OK, "{payload}");
    assert_eq!(payload["semantic_applied"], false);
    assert_eq!(
        payload["semantic_unavailable"]["reason"],
        "web_surface_unsupported"
    );
    assert_eq!(payload["semantic_unavailable"]["stage"], "route_capability");
    let remedy = payload["semantic_unavailable"]["remediation"]
        .as_str()
        .unwrap();
    assert!(
        remedy.contains("CLI") && remedy.contains("MCP"),
        "{payload}"
    );
    assert!(
        !remedy.contains("rebuild") && !remedy.contains("verify"),
        "{payload}"
    );
    assert!(
        payload["degraded_components"]
            .as_array()
            .unwrap()
            .contains(&json!("semantic"))
    );
}

// nw-751: navigation resolves metadata in the originating vault through the
// indexing resolver; raw titles are never treated as canonical note UIDs.
fn wikilink_navigation_app() -> axum::Router {
    let store = setup_test_store();
    for uid in ["vlt:links", "vlt:other"] {
        store
            .insert_vault(&Vault {
                uid: uid.into(),
                name: uid.into(),
                root_path: "/tmp/wikilink-fixture".into(),
                instance_id: "fixture".into(),
            })
            .unwrap();
    }
    for (uid, vault, path, title, aliases) in [
        (
            "note:links:source",
            "vlt:links",
            "team/Source.md",
            "Source",
            vec![],
        ),
        (
            "note:links:target",
            "vlt:links",
            "team/Target.md",
            "Target",
            vec!["Alias", "Shared alias"],
        ),
        (
            "note:links:remote",
            "vlt:links",
            "elsewhere/Target.md",
            "Target",
            vec!["Shared alias"],
        ),
        (
            "note:other:target",
            "vlt:other",
            "team/Target.md",
            "Target",
            vec!["Alias"],
        ),
        (
            "note:links:punct",
            "vlt:links",
            "team/A & B %20.md",
            "A & B %20",
            vec![],
        ),
    ] {
        store
            .insert_note(&Note {
                uid: uid.into(),
                vault_uid: vault.into(),
                file_path: path.into(),
                title: title.into(),
                note_kind: NoteKind::General,
                word_count: 1,
                content_hash: uid.into(),
                frontmatter: Some(json!({ "aliases": aliases }).to_string()),
                frontmatter_raw: None,
                created_at: None,
                modified_at: None,
                pagerank_score: None,
                embedding: None,
            })
            .unwrap();
    }
    store
        .insert_heading(&nestweaver_schema::Heading {
            uid: "head:links:target:usage".into(),
            note_uid: "note:links:target".into(),
            level: 2,
            text: "Usage & examples".into(),
            slug: "usage-examples".into(),
            start_line: 3,
            end_line: 3,
            content_hash: "usage".into(),
            embedding: None,
        })
        .unwrap();
    store
        .batch_insert_note_heading_edges(&[("note:links:target", "head:links:target:usage")])
        .unwrap();
    create_router(AppState::new(
        store,
        None,
        std::path::PathBuf::from("/tmp/wikilink-fixture.lbug"),
    ))
}

#[tokio::test]
async fn wikilink_navigation_resolves_origin_alias_path_heading_and_literal_percent() {
    let app = wikilink_navigation_app();
    let (status, source) = get_json(&app, "/api/v1/brain/note/note:links:source").await;
    assert_eq!(
        status,
        StatusCode::OK,
        "source fixture must exist before resolution"
    );
    assert_eq!(source["note"]["vault_uid"], "vlt:links");
    let (status, target) = get_json(&app, "/api/v1/brain/note/note:links:target").await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(target["headings"][0]["uid"], "head:links:target:usage");
    for (raw, uid, heading) in [
        ("Target", "note:links:target", None),
        ("Alias", "note:links:target", None),
        ("elsewhere/Target", "note:links:remote", None),
        (
            "Target#Usage & examples",
            "note:links:target",
            Some("head:links:target:usage"),
        ),
        ("A & B %20", "note:links:punct", None),
    ] {
        let (status, resolved) = post_json(
            &app,
            "/api/v1/brain/wikilink",
            json!({
                "source_uid": "note:links:source", "target": raw,
            }),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{raw}: {resolved}");
        assert_eq!(
            resolved["note_uid"], uid,
            "{raw} must resolve in source vault"
        );
        assert_eq!(
            resolved["heading_uid"],
            json!(heading),
            "heading identity must survive navigation"
        );
    }
}

#[tokio::test]
async fn wikilink_navigation_declines_missing_ambiguous_and_missing_heading() {
    let app = wikilink_navigation_app();
    let (status, _) = get_json(&app, "/api/v1/brain/note/note:links:source").await;
    assert_eq!(
        status,
        StatusCode::OK,
        "valid source is a refusal precondition"
    );
    for (raw, code) in [
        ("Missing", "wikilink_unresolved"),
        ("Shared alias", "wikilink_ambiguous"),
        ("Target#Missing heading", "wikilink_heading_missing"),
    ] {
        let (status, refusal) = post_json(
            &app,
            "/api/v1/brain/wikilink",
            json!({
                "source_uid": "note:links:source", "target": raw,
            }),
        )
        .await;
        assert!(!status.is_success(), "{raw} must decline: {refusal}");
        assert_eq!(
            refusal["error"], code,
            "{raw} must explain refusal, not guess"
        );
        assert!(
            refusal.get("note_uid").is_none(),
            "refusal must not navigate"
        );
    }
}

fn repos_workspace_fixture() -> (tempfile::TempDir, axum::Router) {
    let dir = tempfile::tempdir().unwrap();
    let store = setup_test_store();
    for uid in ["repo:member", "repo:empty", "repo:legacy"] {
        store
            .insert_repo(&Repo {
                uid: uid.into(),
                url: format!("https://example.test/{uid}.git"),
                indexed_sha: "fixture".into(),
                staleness_commits_behind: 0,
                instance_id: "fixture".into(),
                name: None,
                root_path: None,
            })
            .unwrap();
    }
    store
        .insert_symbol(&Symbol {
            uid: "sym:legacy:only".into(),
            name: "legacyOnly".into(),
            kind: SymbolKind::Function,
            repo_uid: "repo:legacy".into(),
            file_path: "legacy.ts".into(),
            start_line: 1,
            end_line: 2,
            signature: "function legacyOnly()".into(),
            summary: None,
            content_hash: "legacy".into(),
            embedding: None,
            pagerank_score: None,
            is_entry_point: false,
            entry_point_kind: None,
            visibility: Visibility::Inferred,
            type_info: None,
            framework_hint: None,
            canonical_id: None,
        })
        .unwrap();
    store
        .insert_project(&nestweaver_schema::Project {
            uid: "proj:files".into(),
            name: "Files project".into(),
            summary: None,
            instance_id: "fixture".into(),
        })
        .unwrap();
    store
        .replace_project_repo_edges(
            &["proj:files".into()],
            &[
                ("proj:files".into(), "repo:member".into()),
                ("proj:files".into(), "repo:empty".into()),
            ],
        )
        .unwrap();
    store
        .batch_insert_project_symbol_edges("proj:files", &["sym:legacy:only".into()], 1.0)
        .unwrap();
    store
        .insert_vault(&Vault {
            uid: "vlt:files".into(),
            name: "Files notes".into(),
            root_path: dir.path().display().to_string(),
            instance_id: "fixture".into(),
        })
        .unwrap();
    // Membership preconditions use the real persisted relations, independently of the route.
    assert_eq!(
        store.project_member_repo_uids("proj:files").unwrap().len(),
        2
    );
    assert_eq!(
        store.project_legacy_symbol_repos("proj:files").unwrap(),
        vec![("sym:legacy:only".into(), "repo:legacy".into())]
    );
    assert_eq!(store.list_repos(None).unwrap().len(), 4);
    let app = create_router(AppState::new(store, None, dir.path().join("repos.lbug")));
    (dir, app)
}

fn repos_workspace_uids(body: &Value) -> Vec<String> {
    let mut uids = body
        .as_array()
        .expect("repository route returns an array")
        .iter()
        .map(|row| row["uid"].as_str().unwrap().to_string())
        .collect::<Vec<_>>();
    uids.sort();
    uids
}

#[tokio::test]
async fn repos_workspace_all_and_exact_repo_use_real_router_scope() {
    let (_dir, app) = repos_workspace_fixture();
    for uri in ["/api/v1/repos", "/api/v1/repos?workspace=all"] {
        let (status, body) = get_json(&app, uri).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(
            repos_workspace_uids(&body),
            ["repo:empty", "repo:legacy", "repo:member", "repo:test"]
        );
    }
    let (status, body) = get_json(&app, "/api/v1/repos?workspace=repo:repo:member").await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(repos_workspace_uids(&body), ["repo:member"]);
}

#[tokio::test]
async fn repos_workspace_project_includes_empty_and_legacy_member_without_control() {
    let (_dir, app) = repos_workspace_fixture();
    let (status, catalog) = get_json(&app, "/api/v1/workspaces").await;
    assert_eq!(status, StatusCode::OK, "{catalog}");
    let project = catalog["workspaces"]
        .as_array()
        .unwrap()
        .iter()
        .find(|entry| entry["id"] == "project:proj:files")
        .expect("real project is in workspace catalog");
    assert_eq!(project["counts"]["repo_count"], 3, "{project}");
    let (status, body) = get_json(&app, "/api/v1/repos?workspace=project:proj:files").await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(
        repos_workspace_uids(&body),
        ["repo:empty", "repo:legacy", "repo:member"]
    );
}

#[tokio::test]
async fn repos_workspace_vault_declares_no_code_repositories() {
    let (_dir, app) = repos_workspace_fixture();
    let (status, body) = get_json(&app, "/api/v1/repos?workspace=vault:vlt:files").await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert!(repos_workspace_uids(&body).is_empty(), "{body}");
}

#[tokio::test]
async fn repos_workspace_unknown_is_refused_without_global_fallback() {
    let (_dir, app) = repos_workspace_fixture();
    let (status, body) = get_json(&app, "/api/v1/repos?workspace=repo:unknown").await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
    assert!(error_message(&body).contains("not found"), "{body}");
}
