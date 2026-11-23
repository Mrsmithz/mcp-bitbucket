use axum::{
    Json, Router,
    body::{Body, Bytes},
    extract::State,
    http::{HeaderMap, Method, StatusCode, Uri, header},
    response::{IntoResponse, Response},
    routing::any,
};
use mcp_bitbucket::{
    bitbucket::{Bitbucket, Config, TlsVerification},
    domain::*,
};
use serde_json::{Value, json};
use std::sync::{Arc, Mutex};
use tokio::net::TcpListener;

const ROOT: &str = "/proxy/2.0/snippets/acme";
const ID: &str = "opaque-id";
const SHA: &str = "0123456789012345678901234567890123456789";
const OTHER_SHA: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
const PATH: &str = "docs/café notes.txt";
const ENCODED_PATH: &str = "docs/caf%C3%A9%20notes.txt";

type RequestRecord = (Method, Uri, String, Bytes);
type Seen = Arc<Mutex<Vec<RequestRecord>>>;
type Reply = Arc<dyn Fn(&Method, &Uri, &str) -> Option<Response> + Send + Sync>;

#[derive(Clone)]
struct Fixture {
    seen: Seen,
    reply: Reply,
}

async fn handle(
    State(fixture): State<Fixture>,
    uri: Uri,
    method: Method,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    assert!(
        headers[header::AUTHORIZATION]
            .to_str()
            .unwrap()
            .starts_with("Basic ")
    );
    let content_type = headers
        .get(header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .unwrap_or_default();
    fixture
        .seen
        .lock()
        .unwrap()
        .push((method.clone(), uri.clone(), content_type.into(), body));
    let host = headers[header::HOST].to_str().unwrap();
    let origin = format!("http://{host}");
    if let Some(response) = (fixture.reply)(&method, &uri, &origin) {
        return response;
    }
    let path = uri.path();
    let address = format!("{origin}{ROOT}/{ID}");
    match (method, path) {
        (Method::GET, ROOT) => {
            if uri.query().is_some_and(|query| query.contains("after=")) {
                Json(json!({"values": []})).into_response()
            } else {
                Json(
                    json!({"values": [], "next": format!("{origin}{ROOT}?after=upstream%2Bstate")}),
                )
                .into_response()
            }
        }
        (Method::POST, ROOT) => (
            StatusCode::CREATED,
            [(header::LOCATION, format!("{ROOT}/{ID}"))],
        )
            .into_response(),
        (Method::GET, path) if path == format!("{ROOT}/{ID}") => {
            Json(metadata(&address, SHA)).into_response()
        }
        (Method::PUT, path) if path == format!("{ROOT}/{ID}/{SHA}") => {
            Json(metadata(&address, OTHER_SHA)).into_response()
        }
        (Method::GET, path) if path == format!("{ROOT}/{ID}/{SHA}/files/{ENCODED_PATH}") => {
            "hello world".into_response()
        }
        _ => StatusCode::NOT_FOUND.into_response(),
    }
}

fn metadata(address: &str, sha: &str) -> Value {
    json!({
        "title":"sample", "is_private":true, "links":{"self":{"href": address}},
        "files":{(PATH): file_link(&format!("{address}/{sha}/files/{ENCODED_PATH}"))}
    })
}

fn file_link(href: &str) -> Value {
    json!({"links":{"self":{"href":href}}})
}

async fn start(
    reply: impl Fn(&Method, &Uri, &str) -> Option<Response> + Send + Sync + 'static,
) -> (
    Bitbucket,
    Seen,
    tokio::task::JoinHandle<()>,
    (Config, String),
) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let seen = Seen::default();
    let app = Router::new().fallback(any(handle)).with_state(Fixture {
        seen: seen.clone(),
        reply: Arc::new(reply),
    });
    let task = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let config = Config::new(
        "test@example.invalid",
        "fake-token",
        "acme",
        &format!("http://{address}/proxy/2.0"),
        TlsVerification::Verify,
    )
    .unwrap();
    (
        Bitbucket::new(config.clone()).unwrap(),
        seen,
        task,
        (config, format!("http://{address}")),
    )
}

fn list(page: Option<String>, role: Option<SnippetRole>) -> ListSnippetsInput {
    ListSnippetsInput { page, role }
}

fn upload(name: &str) -> SnippetFileInput {
    SnippetFileInput {
        name: name.into(),
        content: format!("contents of {name}"),
    }
}

fn create() -> CreateSnippetInput {
    CreateSnippetInput {
        title: "created".into(),
        files: vec![upload("one.txt"), upload("café notes.txt")],
    }
}

fn get(id: &str) -> GetSnippetInput {
    GetSnippetInput {
        snippet_id: id.into(),
    }
}

fn file(id: &str, path: &str, revision: Option<&str>) -> GetSnippetFileInput {
    GetSnippetFileInput {
        snippet_id: id.into(),
        path: path.into(),
        revision: revision.map(str::to_owned),
    }
}

fn update(id: &str, revision: Option<&str>, files: bool) -> UpdateSnippetInput {
    UpdateSnippetInput {
        snippet_id: id.into(),
        revision: revision.map(str::to_owned),
        title: Some("updated".into()),
        files: files.then(|| vec![upload("new.txt")]),
    }
}

#[tokio::test]
async fn session_cursor_retains_role_and_rejects_forgery_and_filter_changes() {
    use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
    let (api, seen, task, (config, origin)) = start(|_, _, _| None).await;
    let page = api
        .list_snippets(list(None, Some(SnippetRole::Owner)))
        .await
        .unwrap();
    let cursor = page.next_page.unwrap();
    assert_ne!(cursor, format!("{origin}{ROOT}?after=upstream%2Bstate"));
    let decoded_url = URL_SAFE_NO_PAD
        .decode(&cursor)
        .ok()
        .and_then(|bytes| String::from_utf8(bytes).ok())
        .and_then(|text| url::Url::parse(&text).ok());
    assert!(decoded_url.is_none(), "cursor revealed a URL");
    for (token, role) in [
        (cursor.clone(), Some(SnippetRole::Member)),
        (format!("{cursor}A"), None),
        (
            URL_SAFE_NO_PAD.encode(format!("{origin}{ROOT}?after=upstream%2Bstate")),
            None,
        ),
    ] {
        assert!(matches!(
            api.list_snippets(list(Some(token), role)).await,
            Err(ToolError::Invalid(_))
        ));
    }
    let new_session = Bitbucket::new(config).unwrap();
    assert!(matches!(
        new_session
            .list_snippets(list(Some(cursor.clone()), None))
            .await,
        Err(ToolError::Invalid(_))
    ));
    for role in [None, Some(SnippetRole::Owner)] {
        assert!(
            api.list_snippets(list(Some(cursor.clone()), role))
                .await
                .unwrap()
                .next_page
                .is_none()
        );
    }
    let all = api
        .list_snippets(list(None, None))
        .await
        .unwrap()
        .next_page
        .unwrap();
    assert!(matches!(
        api.list_snippets(list(Some(all), Some(SnippetRole::Owner)))
            .await,
        Err(ToolError::Invalid(_))
    ));
    {
        let records = seen.lock().unwrap();
        assert_eq!(
            records
                .iter()
                .map(|record| record.1.query())
                .collect::<Vec<_>>(),
            [
                Some("role=owner"),
                Some("after=upstream%2Bstate&role=owner"),
                Some("after=upstream%2Bstate&role=owner"),
                None,
            ]
        );
    }
    task.abort();
}

#[tokio::test]
async fn upstream_next_cannot_change_address_role_or_replay_same_page() {
    let (api, seen, task, _) = start(|_, uri, origin| {
        let query = uri.query().unwrap_or_default();
        let next = match query {
            "" => format!("{origin}{ROOT}?after=1&role=owner"),
            "role=owner" => format!("{origin}{ROOT}/item?after=1&role=owner"),
            "role=member" => format!("{origin}{ROOT}?after=1&role=contributor"),
            "role=contributor" => format!("{origin}{ROOT}?after=1"),
            _ => format!("{origin}{ROOT}?pagelen=10&role=contributor&after=1"),
        };
        Some(Json(json!({"values":[],"next":next})).into_response())
    })
    .await;
    for role in [None, Some(SnippetRole::Owner), Some(SnippetRole::Member)] {
        assert!(matches!(
            api.list_snippets(list(None, role)).await,
            Err(ToolError::Malformed)
        ));
    }
    let token = api
        .list_snippets(list(None, Some(SnippetRole::Contributor)))
        .await
        .unwrap()
        .next_page;
    assert!(matches!(
        api.list_snippets(list(token, None)).await,
        Err(ToolError::Malformed)
    ));
    assert_eq!(seen.lock().unwrap().len(), 5);
    task.abort();
}

#[tokio::test]
async fn create_sends_private_multipart_and_returns_only_id_from_empty_201() {
    let (api, seen, task, _) = start(|_, _, _| None).await;
    let result = api.create_snippet(create()).await.unwrap();
    assert_eq!(serde_json::to_value(result).unwrap(), json!({"id": ID}));
    let records = seen.lock().unwrap();
    let [(method, uri, content_type, body)] = records.as_slice() else {
        panic!("expected one request")
    };
    assert_eq!(method, Method::POST);
    assert_eq!(uri.path(), ROOT);
    let boundary = content_type
        .strip_prefix("multipart/form-data; boundary=")
        .unwrap();
    assert!(boundary.len() <= 70);
    let body = std::str::from_utf8(body).unwrap();
    assert!(body.starts_with(&format!("--{boundary}\r\n")));
    assert!(body.ends_with(&format!("--{boundary}--\r\n")));
    assert!(body.contains("name=\"is_private\"\r\n\r\ntrue"));
    assert_eq!(body.matches("name=\"file\";").count(), 2);
    assert!(body.contains("filename=\"one.txt\""));
    assert!(body.contains("filename=\"café notes.txt\""));
    assert!(body.contains("contents of café notes.txt"));
    task.abort();
}

#[tokio::test]
async fn create_checks_status_and_consistent_same_workspace_identity_without_retry() {
    for (status, location, body, result) in [
        (StatusCode::CREATED, None, Some(ID), Ok(ID)),
        (
            StatusCode::CREATED,
            Some("conflicting"),
            Some(ID),
            Err(ToolError::OutcomeUnknown),
        ),
        (
            StatusCode::CREATED,
            Some("/proxy/2.0/snippets/other/new-id"),
            None,
            Err(ToolError::OutcomeUnknown),
        ),
        (
            StatusCode::OK,
            Some(ID),
            Some(ID),
            Err(ToolError::OutcomeUnknown),
        ),
        (
            StatusCode::TEMPORARY_REDIRECT,
            Some(ID),
            None,
            Err(ToolError::OutcomeUnknown),
        ),
        (
            StatusCode::BAD_REQUEST,
            None,
            None,
            Err(ToolError::Rejected(400)),
        ),
        (
            StatusCode::SERVICE_UNAVAILABLE,
            None,
            None,
            Err(ToolError::OutcomeUnknown),
        ),
    ] {
        let (api, seen, task, _) = start(move |_, _, origin| {
            let mut response = if let Some(id) = body {
                (
                    status,
                    Json(
                        json!({"id": 42, "links":{"self":{"href":format!("{origin}{ROOT}/{id}")}}}),
                    ),
                )
                    .into_response()
            } else {
                status.into_response()
            };
            if let Some(location) = location {
                let location = if location.starts_with('/') {
                    location.to_owned()
                } else {
                    format!("{origin}{ROOT}/{location}")
                };
                response
                    .headers_mut()
                    .insert(header::LOCATION, location.parse().unwrap());
            }
            Some(response)
        })
        .await;
        match result {
            Ok(id) => assert_eq!(api.create_snippet(create()).await.unwrap().id, id),
            Err(error) => assert_eq!(
                api.create_snippet(create()).await.unwrap_err().to_string(),
                error.to_string()
            ),
        }
        assert_eq!(seen.lock().unwrap().len(), 1);
        task.abort();
    }
}

#[tokio::test]
async fn latest_and_explicit_file_reads_use_the_exact_nested_path() {
    let (api, seen, task, _) = start(|_, _, _| None).await;
    for revision in [None, Some(SHA)] {
        let result = api
            .get_snippet_file(file(ID, PATH, revision))
            .await
            .unwrap();
        assert_eq!(result.revision, SHA);
        assert_eq!(result.path, PATH);
        assert_eq!(result.content, "hello world");
    }
    assert!(matches!(
        api.get_snippet_file(file(ID, "missing.txt", None)).await,
        Err(ToolError::Invalid(_))
    ));
    let records = seen.lock().unwrap();
    let raw = format!("{ROOT}/{ID}/{SHA}/files/{ENCODED_PATH}");
    let metadata = format!("{ROOT}/{ID}");
    assert_eq!(
        records
            .iter()
            .map(|record| record.1.path())
            .collect::<Vec<_>>(),
        [metadata.as_str(), &raw, &raw, &metadata]
    );
    task.abort();
}

#[tokio::test]
async fn get_does_not_follow_list_metadata_or_raw_redirects() {
    let (api, seen, task, _) = start(|_, _, origin| {
        Some(
            (
                StatusCode::FOUND,
                [(
                    header::LOCATION,
                    format!("{origin}/proxy/2.0/snippets/other/target"),
                )],
            )
                .into_response(),
        )
    })
    .await;
    assert!(matches!(
        api.list_snippets(list(None, None)).await,
        Err(ToolError::UnsafeNavigation)
    ));
    assert!(matches!(
        api.get_snippet(get(ID)).await,
        Err(ToolError::UnsafeNavigation)
    ));
    assert!(matches!(
        api.get_snippet_file(file(ID, PATH, Some(SHA))).await,
        Err(ToolError::UnsafeNavigation)
    ));
    let records = seen.lock().unwrap();
    assert_eq!(records.len(), 3);
    assert!(
        records
            .iter()
            .all(|record| !record.1.path().contains("other"))
    );
    task.abort();
}

#[tokio::test]
async fn raw_file_rejects_binary_partial_and_oversized_responses() {
    let (api, seen, task, _) = start(|_, uri, _| {
        let response = match uri.path().rsplit('/').next().unwrap() {
            "utf8" => Body::from(vec![0xff]).into_response(),
            "control" => Body::from("a\u{1}b").into_response(),
            "binary" => ([(header::CONTENT_TYPE, "application/pdf")], "%PDF").into_response(),
            "partial" => (StatusCode::PARTIAL_CONTENT, "part").into_response(),
            "range" => ([(header::CONTENT_RANGE, "bytes 0-3/10")], "part").into_response(),
            "over" => Body::from_stream(futures_util::stream::iter([
                Ok::<_, std::io::Error>(vec![b'a'; 600_000]),
                Ok(vec![b'a'; 400_001]),
            ]))
            .into_response(),
            _ => return None,
        };
        Some(response)
    })
    .await;
    let paths = ["utf8", "control", "binary", "partial", "range", "over"];
    for path in paths {
        assert!(matches!(
            api.get_snippet_file(file(ID, path, Some(SHA))).await,
            Err(ToolError::Malformed)
        ));
    }
    assert_eq!(seen.lock().unwrap().len(), paths.len());
    task.abort();
}

#[tokio::test]
async fn metadata_survives_unusable_file_links_but_latest_file_read_refuses_them() {
    let (api, seen, task, _) = start(|_, uri, origin| {
        let address = format!("{origin}{}", uri.path());
        let mut data = metadata(&address, SHA);
        let href = match uri.path().rsplit('/').next()? {
            "wrong-route" => format!("{address}/{SHA}/not-files/docs/files/notes.txt"),
            "disguised-separator" => format!("{address}/{SHA}/files/docs%2Fcaf%C3%A9%20notes.txt"),
            "traversal" => format!("{address}/{SHA}/files/extra/%2e%2E/{ENCODED_PATH}"),
            "malformed-sha" => format!("{address}/bogus/files/{ENCODED_PATH}"),
            "other-workspace" => {
                format!("{origin}/proxy/2.0/snippets/other/{ID}/{SHA}/files/{ENCODED_PATH}")
            }
            "other-snippet" => format!("{origin}{ROOT}/{ID}/{SHA}/files/{ENCODED_PATH}"),
            "other-file" => format!("{address}/{SHA}/files/another.txt"),
            "conflicting" => {
                data["files"]["other"] = file_link(&format!("{address}/{OTHER_SHA}/files/other"));
                return Some(Json(data).into_response());
            }
            "missing" => {
                data["files"][PATH] = json!({"links":{"self":false}});
                return Some(Json(data).into_response());
            }
            _ => return None,
        };
        data["files"][PATH] = file_link(&href);
        Some(Json(data).into_response())
    })
    .await;
    let ids = [
        "wrong-route",
        "disguised-separator",
        "traversal",
        "malformed-sha",
        "other-workspace",
        "other-snippet",
        "other-file",
        "conflicting",
        "missing",
    ];
    for id in ids {
        let result = api.get_snippet(get(id)).await.unwrap();
        assert_eq!(result.id, id);
        assert!(result.files.iter().any(|file| file.name == PATH));
        assert!(result.revision.is_none());
        assert!(matches!(
            api.get_snippet_file(file(id, PATH, None)).await,
            Err(ToolError::Invalid(_))
        ));
    }
    assert_eq!(
        seen.lock().unwrap().len(),
        2 * ids.len(),
        "only metadata GETs"
    );
    task.abort();
}

#[tokio::test]
async fn file_update_requires_current_sha_and_sends_one_conditional_multipart_put() {
    let (api, seen, task, _) = start(|_, _, _| None).await;
    assert!(matches!(
        api.update_snippet(update(ID, None, true)).await,
        Err(ToolError::Invalid(_))
    ));
    assert!(seen.lock().unwrap().is_empty());
    assert!(matches!(
        api.update_snippet(update(ID, Some(OTHER_SHA), true)).await,
        Err(ToolError::Invalid(_))
    ));
    assert_eq!(seen.lock().unwrap().len(), 1);
    let result = api
        .update_snippet(update(ID, Some(SHA), true))
        .await
        .unwrap();
    assert_eq!(result.revision.as_deref(), Some(OTHER_SHA));
    let records = seen.lock().unwrap();
    assert_eq!(records.len(), 3);
    let (method, uri, content_type, body) = &records[2];
    assert_eq!(method, Method::PUT);
    assert_eq!(uri.path(), format!("{ROOT}/{ID}/{SHA}"));
    assert!(content_type.starts_with("multipart/form-data; boundary="));
    let body = std::str::from_utf8(body).unwrap();
    assert!(body.contains("name=\"title\"\r\n\r\nupdated"));
    assert!(body.contains("name=\"file\"; filename=\"new.txt\""));
    assert!(!body.contains("name=\"is_private\"") && !body.contains("name=\"files\""));
    task.abort();
}

#[tokio::test]
async fn update_fails_closed_on_privacy_unknown_and_title_only_needs_no_sha() {
    let (api, seen, task, _) = start(|method, uri, origin| {
        let address = format!("{origin}{}", uri.path());
        let mut data = metadata(&address, SHA);
        data["files"] = json!({"known.txt": {}});
        match uri.path().rsplit('/').next()? {
            "public" => data["is_private"] = false.into(),
            "unknown" => {
                data.as_object_mut()?.remove("is_private");
            }
            "no-sha" if method == Method::PUT => data["title"] = "updated".into(),
            "no-sha" => (),
            _ => return None,
        }
        Some(Json(data).into_response())
    })
    .await;
    assert!(matches!(
        api.update_snippet(update("public", None, false)).await,
        Err(ToolError::Invalid(_))
    ));
    assert!(matches!(
        api.update_snippet(update("unknown", Some(SHA), true)).await,
        Err(ToolError::Malformed)
    ));
    assert!(matches!(
        api.update_snippet(update("no-sha", Some(SHA), true)).await,
        Err(ToolError::Invalid(_))
    ));
    let result = api
        .update_snippet(update("no-sha", None, false))
        .await
        .unwrap();
    assert_eq!(result.title.as_deref(), Some("updated"));
    assert!(result.revision.is_none());
    let records = seen.lock().unwrap();
    assert_eq!(
        records.iter().map(|record| &record.0).collect::<Vec<_>>(),
        [
            &Method::GET,
            &Method::GET,
            &Method::GET,
            &Method::GET,
            &Method::PUT
        ]
    );
    assert_eq!(records[4].1.path(), format!("{ROOT}/no-sha"));
    assert_eq!(
        serde_json::from_slice::<Value>(&records[4].3).unwrap(),
        json!({"title":"updated"})
    );
    task.abort();
}

#[tokio::test]
async fn only_file_cas_maps_405_to_stale_and_unconfirmed_updates_are_not_retried() {
    for (status, files, returned_id, private, expected) in [
        (StatusCode::METHOD_NOT_ALLOWED, true, ID, true, "stale"),
        (StatusCode::METHOD_NOT_ALLOWED, false, ID, true, "rejected"),
        (StatusCode::CREATED, false, ID, true, "unknown"),
        (StatusCode::OK, false, "wrong-id", true, "unknown"),
        (StatusCode::OK, false, ID, false, "unknown"),
        (StatusCode::TEMPORARY_REDIRECT, false, ID, true, "unknown"),
        (StatusCode::SERVICE_UNAVAILABLE, true, ID, true, "unknown"),
    ] {
        let (api, seen, task, _) = start(move |method, _, origin| {
            if method != Method::PUT {
                return None;
            }
            let address = format!("{origin}{ROOT}/{returned_id}");
            let mut payload = metadata(&address, SHA);
            payload["is_private"] = private.into();
            Some((status, [(header::LOCATION, address)], Json(payload)).into_response())
        })
        .await;
        let error = api
            .update_snippet(update(ID, files.then_some(SHA), files))
            .await
            .unwrap_err();
        match expected {
            "stale" => {
                assert!(matches!(error, ToolError::Invalid(message) if message.contains("changed")))
            }
            "rejected" => assert!(matches!(error, ToolError::Rejected(405))),
            _ => assert!(matches!(error, ToolError::OutcomeUnknown)),
        }
        let records = seen.lock().unwrap();
        assert_eq!(records.len(), 2);
        assert_eq!(records[0].0, Method::GET);
        assert_eq!(records[1].0, Method::PUT);
        task.abort();
    }
}

#[tokio::test]
async fn unsafe_file_paths_and_invalid_uploads_do_not_reach_http() {
    let (api, seen, task, _) = start(|_, _, _| None).await;
    for path in [
        "../secret",
        "foo%2Fbar",
        "docs//notes",
        "foo\\bar",
        "/absolute",
        "x\0y",
    ] {
        assert!(matches!(
            api.get_snippet_file(file(ID, path, Some(SHA))).await,
            Err(ToolError::Invalid(_))
        ));
    }
    for name in ["a/b.txt", "bad\"name.txt", "name\n.txt"] {
        assert!(matches!(
            api.create_snippet(CreateSnippetInput {
                files: vec![upload(name)],
                ..create()
            })
            .await,
            Err(ToolError::Invalid(_))
        ));
    }
    assert!(seen.lock().unwrap().is_empty());
    task.abort();
}
