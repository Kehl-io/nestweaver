use std::io;
use std::path::Path;
use std::time::UNIX_EPOCH;

use axum::Json;
use axum::http::{HeaderMap, HeaderValue};
use axum::response::{IntoResponse, Response};
use serde::{Serialize, de::DeserializeOwned};

use crate::error::ApiError;

fn file_name(path: &Path) -> String {
    path.file_name()
        .unwrap_or(path.as_os_str())
        .to_string_lossy()
        .into_owned()
}

pub(super) fn read<T: DeserializeOwned>(path: &Path) -> Result<Option<T>, ApiError> {
    let bytes = match std::fs::read(path) {
        Ok(bytes) => bytes,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(error) => {
            return Err(ApiError::internal(format!(
                "failed to read {}: {error}",
                file_name(path)
            )));
        }
    };
    serde_json::from_slice(&bytes).map(Some).map_err(|error| {
        ApiError::internal(format!(
            "invalid stored JSON in {} at line {}, column {}",
            file_name(path),
            error.line(),
            error.column(),
        ))
    })
}

pub(super) fn write<T: Serialize + ?Sized>(path: &Path, value: &T) -> Result<(), ApiError> {
    nestweaver_store::durable_sidecar::atomic_replace_file(path, |file| {
        serde_json::to_writer_pretty(file, value).map_err(io::Error::other)
    })
    .map_err(|error| ApiError::internal(format!("failed to publish {}: {error}", file_name(path))))
}

/// Keep the list compatible for existing consumers. A bounded sample of
/// skipped, URL-encoded basenames is available as repeated response headers;
/// daemon diagnostics retain the full list.
pub(super) fn list<T: DeserializeOwned, R: Serialize>(
    dir: &Path,
    summarize: impl Fn(T, u64) -> R,
) -> Result<Response, ApiError> {
    const SKIPPED_FILE_HEADER: &str = "x-nestweaver-skipped-sidecar";
    const MAX_SKIPPED_FILE_HEADERS: usize = 8;

    let mut items = Vec::new();
    let mut headers = HeaderMap::new();
    let entries = match std::fs::read_dir(dir) {
        Ok(entries) => entries,
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            return Ok(Json(items).into_response());
        }
        Err(error) => {
            return Err(ApiError::internal(format!(
                "failed to list {}: {error}",
                file_name(dir)
            )));
        }
    };
    for entry in entries {
        let entry = entry.map_err(|error| {
            ApiError::internal(format!("failed to read directory entry: {error}"))
        })?;
        let path = entry.path();
        if path.extension().is_none_or(|ext| ext != "json") {
            continue;
        }
        let item = match read(&path) {
            Ok(Some(item)) => item,
            Ok(None) => continue,
            Err(error) => {
                let name = file_name(&path);
                tracing::warn!(file = %name, error = %error.message, "skipping unreadable saved view");
                if headers.len() < MAX_SKIPPED_FILE_HEADERS {
                    let encoded: String =
                        url::form_urlencoded::byte_serialize(name.as_bytes()).collect();
                    if let Ok(value) = HeaderValue::from_str(&encoded) {
                        headers.append(SKIPPED_FILE_HEADER, value);
                    }
                }
                continue;
            }
        };
        let modified_at = entry
            .metadata()
            .and_then(|metadata| metadata.modified())
            .ok()
            .and_then(|modified| modified.duration_since(UNIX_EPOCH).ok())
            .map_or(0, |elapsed| elapsed.as_secs());
        items.push(summarize(item, modified_at));
    }
    Ok((headers, Json(items)).into_response())
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::Router;
    use axum::body::{Body, to_bytes};
    use axum::http::{Request, StatusCode};
    use axum::routing::post;
    use serde_json::{Value, json};
    use tower::ServiceExt;

    #[tokio::test]
    async fn saved_view_routes_disclose_corrupt_files_without_hiding_valid_rows() {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("views.lbug");
        let store = nestweaver_store::GraphStore::open_or_create(&db).unwrap();
        let state = crate::state::AppState::new(store, None, db.clone());
        let app = crate::create_router(state.clone());
        for (route, extension) in [
            ("canvases", ".canvases"),
            ("presentations", ".presentations"),
        ] {
            let folder = nestweaver_engine::sidecar_path(&db, extension);
            std::fs::create_dir_all(&folder).unwrap();
            let valid = json!({
                "id": "ok", "name": "Good", "elements": [], "connections": [], "sections": [], "slides": []
            });
            write(&folder.join("ok.json"), &valid)
                .unwrap_or_else(|error| panic!("seed saved view: {}", error.message));
            std::fs::write(folder.join("broken.json"), b"{").unwrap();
            let response = app
                .clone()
                .oneshot(
                    Request::builder()
                        .uri(format!("/api/v1/{route}"))
                        .body(Body::empty())
                        .unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(response.status(), StatusCode::OK);
            assert_eq!(
                response.headers()["x-nestweaver-skipped-sidecar"],
                "broken.json"
            );
            let body: Vec<Value> =
                serde_json::from_slice(&to_bytes(response.into_body(), 4096).await.unwrap())
                    .unwrap();
            assert_eq!(body.len(), 1);
            assert_eq!(body[0]["id"], "ok");

            let response = app
                .clone()
                .oneshot(
                    Request::builder()
                        .uri(format!("/api/v1/{route}/broken"))
                        .body(Body::empty())
                        .unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(response.status(), StatusCode::INTERNAL_SERVER_ERROR);
            let body: Value =
                serde_json::from_slice(&to_bytes(response.into_body(), 4096).await.unwrap())
                    .unwrap();
            assert!(body["error"].as_str().unwrap().contains("broken.json"));
            assert_eq!(std::fs::read(folder.join("broken.json")).unwrap(), b"{");
        }

        let path = nestweaver_engine::sidecar_path(&db, ".perspectives.json");
        std::fs::write(&path, b"{").unwrap();
        let response = app
            .oneshot(
                Request::builder()
                    .uri("/api/v1/perspectives")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::INTERNAL_SERVER_ERROR);
        let body: Value =
            serde_json::from_slice(&to_bytes(response.into_body(), 4096).await.unwrap()).unwrap();
        assert!(
            body["error"]
                .as_str()
                .unwrap()
                .contains(path.file_name().unwrap().to_str().unwrap())
        );

        // Use the real handlers without the UI router's origin gate to pin
        // malformed request JSON independently of the corrupted stored data.
        let writes = Router::new()
            .route("/canvases", post(crate::routes::canvases::create))
            .route("/presentations", post(crate::routes::presentations::create))
            .route("/perspectives", post(crate::routes::perspectives::create))
            .with_state(state);
        for route in ["/canvases", "/presentations", "/perspectives"] {
            let response = writes
                .clone()
                .oneshot(
                    Request::builder()
                        .method("POST")
                        .uri(route)
                        .header("content-type", "application/json")
                        .body(Body::from("{"))
                        .unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(response.status(), StatusCode::BAD_REQUEST);
        }
    }

    #[test]
    fn failed_saved_view_serialization_preserves_previous_bytes() {
        struct IncompleteWrite;
        impl Serialize for IncompleteWrite {
            fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
                use serde::ser::{Error, SerializeSeq};
                let mut values = serializer.serialize_seq(None)?;
                values.serialize_element("written only to the temporary file")?;
                Err(S::Error::custom("interrupted before publishing"))
            }
        }
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("view.json");
        std::fs::write(&path, br#"{"name":"previous"}"#).unwrap();
        assert!(write(&path, &IncompleteWrite).is_err());
        assert_eq!(std::fs::read(path).unwrap(), br#"{"name":"previous"}"#);
        assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 1);
    }
}
