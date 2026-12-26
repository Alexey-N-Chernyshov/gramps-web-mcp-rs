// Copyright 2026 Alexey Chernyshov
//
// Licensed under the Apache License, Version 2.0 (the "License");
// you may not use this file except in compliance with the License.
// You may obtain a copy of the License at
//
//     http://www.apache.org/licenses/LICENSE-2.0
//
// Unless required by applicable law or agreed to in writing, software
// distributed under the License is distributed on an "AS IS" BASIS,
// WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied.
// See the License for the specific language governing permissions and
// limitations under the License.

//! Server-side-path and URL-download media creation, and the look for an already-stored
//! copy shared by the URL and client-bytes modes. For client-provided bytes, binary
//! readback, and in-place replacement, see `media_binary_tests.rs`.
//!
//! The files to download are served by small mock servers on 127.0.0.1, which `create_media`
//! refuses by default: every test but the ones about that refusal sets
//! `mcp_media_url_allow_private` (see [`connect_allowing_private`]).

#[path = "support/helpers.rs"]
mod common;
#[path = "support/mcp.rs"]
mod mcp;

use std::sync::{
    atomic::{AtomicUsize, Ordering},
    Arc, Mutex,
};

use axum::{
    http::{header, HeaderMap, StatusCode},
    response::Redirect,
    routing::get,
    Router,
};
use common::TestFixture;
use mcp::{
    expect_created_handle, expect_error_text, expect_media_file, expect_ok, expect_success,
    McpHarness,
};
use serde_json::json;

fn fake_jpeg(payload: &[u8]) -> Vec<u8> {
    let mut bytes = vec![0xFFu8, 0xD8, 0xFF, 0xE0];
    bytes.extend_from_slice(payload);
    bytes
}

fn base64_of(bytes: &[u8]) -> String {
    use base64::Engine as _;
    base64::engine::general_purpose::STANDARD.encode(bytes)
}

/// Serves `app` on a loopback port and returns its base URL, written with the IP.
async fn serve(app: Router) -> String {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });
    format!("http://{addr}")
}

async fn connect_allowing_private(fixture: &TestFixture) -> McpHarness {
    McpHarness::connect_with(
        &fixture.base_url,
        &fixture.username,
        common::TEST_PASS,
        |config| config.mcp_media_url_allow_private = true,
    )
    .await
}

/// How many media objects the fixture's tree holds.
async fn media_count(harness: &McpHarness) -> u64 {
    let result = expect_ok(
        harness
            .call(
                "query_object",
                json!({"object_type": "media", "limit": 1, "count": true}),
            )
            .await,
    );
    result["total_count"]
        .as_u64()
        .expect("count=true should report total_count")
}

#[tokio::test]
async fn media_from_path_round_trip() {
    let fixture = TestFixture::new().await;
    let harness =
        McpHarness::connect(&fixture.base_url, &fixture.username, common::TEST_PASS).await;

    let handle = expect_created_handle(
        harness
            .call(
                "create_media",
                json!({
                    "path": "/photos/test.jpg",
                    "description": "Test photo",
                    "mime": "image/jpeg",
                    "is_private": true,
                }),
            )
            .await,
    );

    let media = expect_ok(
        harness
            .call(
                "get_object",
                json!({"object_type": "media", "handle": handle}),
            )
            .await,
    );
    assert_eq!(media["handle"].as_str(), Some(handle.as_str()));
    assert_eq!(media["path"].as_str(), Some("/photos/test.jpg"));
    assert_eq!(media["desc"].as_str(), Some("Test photo"));
    assert_eq!(media["private"].as_bool(), Some(true));

    expect_ok(
        harness
            .call(
                "update_media",
                json!({"handle": handle, "data": {"desc": "Updated photo"}}),
            )
            .await,
    );
    let updated = expect_ok(
        harness
            .call(
                "get_object",
                json!({"object_type": "media", "handle": handle}),
            )
            .await,
    );
    assert_eq!(updated["desc"].as_str(), Some("Updated photo"));

    expect_success(
        harness
            .call(
                "delete_object",
                json!({"object_type": "media", "handle": handle}),
            )
            .await,
    );
    let error = expect_error_text(
        harness
            .call(
                "get_object",
                json!({"object_type": "media", "handle": handle}),
            )
            .await,
    );
    assert!(error.contains("not found"), "got: {error}");
}

#[tokio::test]
async fn media_from_url_round_trip() {
    let fixture = TestFixture::new().await;
    let harness = connect_allowing_private(&fixture).await;

    // The download must look like any anonymous client's: no Gramps credential, ever.
    let seen_authorization = Arc::new(Mutex::new(Vec::<Option<String>>::new()));
    let seen = seen_authorization.clone();
    let bytes = fake_jpeg(b"a photo of the Marchetti-Oduya wedding");
    let served = bytes.clone();
    let file_url = serve(Router::new().route(
        "/photo",
        get(move |headers: HeaderMap| {
            let authorization = headers
                .get(header::AUTHORIZATION)
                .and_then(|v| v.to_str().ok())
                .map(str::to_string);
            seen.lock().unwrap().push(authorization);
            // Mislabelled on purpose: the stored type must come from the content.
            let body = served.clone();
            async move { ([(header::CONTENT_TYPE, "application/octet-stream")], body) }
        }),
    ))
    .await;

    let handle = expect_created_handle(
        harness
            .call(
                "create_media",
                json!({
                    "url": format!("{file_url}/photo"),
                    "description": "Downloaded photo",
                    "is_private": true,
                }),
            )
            .await,
    );
    assert_eq!(*seen_authorization.lock().unwrap(), vec![None]);

    let media = expect_ok(
        harness
            .call(
                "get_object",
                json!({"object_type": "media", "handle": handle}),
            )
            .await,
    );
    assert_eq!(media["handle"].as_str(), Some(handle.as_str()));
    assert_eq!(media["desc"].as_str(), Some("Downloaded photo"));
    assert_eq!(media["mime"].as_str(), Some("image/jpeg"));
    assert_eq!(media["private"].as_bool(), Some(true));

    // The stored file is the downloaded one, byte for byte.
    let (summary, stored) = expect_media_file(
        harness
            .call(
                "get_media_file",
                json!({"handle": handle, "allow_private": true}),
            )
            .await,
    );
    assert_eq!(stored, bytes);
    assert_eq!(summary["md5"].as_str(), media["checksum"].as_str());

    expect_ok(
        harness
            .call(
                "update_media",
                json!({"handle": handle, "data": {"desc": "Updated downloaded photo"}}),
            )
            .await,
    );
    let updated = expect_ok(
        harness
            .call(
                "get_object",
                json!({"object_type": "media", "handle": handle}),
            )
            .await,
    );
    assert_eq!(updated["desc"].as_str(), Some("Updated downloaded photo"));

    expect_success(
        harness
            .call(
                "delete_object",
                json!({"object_type": "media", "handle": handle}),
            )
            .await,
    );
    let error = expect_error_text(
        harness
            .call(
                "get_object",
                json!({"object_type": "media", "handle": handle}),
            )
            .await,
    );
    assert!(error.contains("not found"), "got: {error}");
}

#[tokio::test]
async fn media_from_url_keeps_the_announced_type_of_unrecognizable_content() {
    let fixture = TestFixture::new().await;
    let harness = connect_allowing_private(&fixture).await;

    let file_url = serve(Router::new().route(
        "/tree.ged",
        get(|| async {
            (
                [(header::CONTENT_TYPE, "text/plain; charset=utf-8")],
                "0 HEAD\n1 GEDC\n2 VERS 5.5.1\n0 TRLR\n",
            )
        }),
    ))
    .await;

    let handle = expect_created_handle(
        harness
            .call(
                "create_media",
                json!({"url": format!("{file_url}/tree.ged")}),
            )
            .await,
    );
    let media = expect_ok(
        harness
            .call(
                "get_object",
                json!({"object_type": "media", "handle": handle}),
            )
            .await,
    );
    assert_eq!(media["mime"].as_str(), Some("text/plain"));
    assert_eq!(media["private"].as_bool(), Some(false));
}

#[tokio::test]
async fn media_from_url_refuses_an_error_status() {
    let fixture = TestFixture::new().await;
    let harness = connect_allowing_private(&fixture).await;

    let file_url = serve(
        Router::new()
            .route(
                "/forbidden.jpg",
                get(|| async {
                    (
                        StatusCode::FORBIDDEN,
                        [(header::CONTENT_TYPE, "image/jpeg")],
                        fake_jpeg(b"looks like a photo, sent with a 403"),
                    )
                }),
            )
            .route(
                "/unavailable.jpg",
                get(|| async {
                    (
                        StatusCode::SERVICE_UNAVAILABLE,
                        "<html>Try again later</html>",
                    )
                }),
            ),
    )
    .await;

    for (path, status) in [("forbidden.jpg", "403"), ("unavailable.jpg", "503")] {
        let error = expect_error_text(
            harness
                .call("create_media", json!({"url": format!("{file_url}/{path}")}))
                .await,
        );
        assert!(error.contains(&format!("HTTP {status}")), "got: {error}");
        assert!(
            error.contains("No media object was created"),
            "got: {error}"
        );
    }
    assert_eq!(media_count(&harness).await, 0);
}

#[tokio::test]
async fn media_from_url_refuses_a_web_page() {
    let fixture = TestFixture::new().await;
    let harness = connect_allowing_private(&fixture).await;

    const PAGE: &str = "<!DOCTYPE html><html><body>Checking your browser...</body></html>";
    let file_url = serve(
        Router::new()
            // An anti-robot page answering 200 under the image's own URL and type.
            .route(
                "/photo.jpg",
                get(|| async { ([(header::CONTENT_TYPE, "image/jpeg")], PAGE) }),
            )
            .route(
                "/viewer",
                get(|| async { ([(header::CONTENT_TYPE, "text/html; charset=utf-8")], PAGE) }),
            )
            // Announced as a page, with content no sniffing would call HTML.
            .route(
                "/denied",
                get(|| async { ([(header::CONTENT_TYPE, "text/html")], "Access denied") }),
            ),
    )
    .await;

    for (path, mime) in [
        ("photo.jpg", None),
        ("photo.jpg", Some("image/jpeg")),
        ("viewer", None),
        ("denied", None),
    ] {
        let mut arguments = json!({"url": format!("{file_url}/{path}")});
        if let Some(mime) = mime {
            arguments["mime"] = json!(mime);
        }
        let error = expect_error_text(harness.call("create_media", arguments).await);
        assert!(
            error.contains("returned a web page, not a file"),
            "{path} with mime {mime:?}, got: {error}"
        );
    }
    assert_eq!(media_count(&harness).await, 0);

    // Asking for the page by its type is the way to store one.
    let handle = expect_created_handle(
        harness
            .call(
                "create_media",
                json!({"url": format!("{file_url}/viewer"), "mime": "text/html"}),
            )
            .await,
    );
    let media = expect_ok(
        harness
            .call(
                "get_object",
                json!({"object_type": "media", "handle": handle}),
            )
            .await,
    );
    assert_eq!(media["mime"].as_str(), Some("text/html"));
}

/// A 200 answer under the image's label that is not the image, and that plain sniffing does
/// not see as HTML either: a page behind a byte order mark, a page that starts with a tag
/// sniffing does not know, an API error.
#[tokio::test]
async fn media_from_url_refuses_content_that_is_not_the_labelled_file() {
    let fixture = TestFixture::new().await;
    let harness = connect_allowing_private(&fixture).await;

    const JPEG: [(header::HeaderName, &str); 1] = [(header::CONTENT_TYPE, "image/jpeg")];
    let file_url = serve(
        Router::new()
            .route(
                "/bom.jpg",
                get(|| async {
                    let mut body = vec![0xEFu8, 0xBB, 0xBF];
                    body.extend_from_slice(b"<!DOCTYPE html><html><body>Just a moment...");
                    (JPEG, body)
                }),
            )
            .route(
                "/meta.jpg",
                get(|| async {
                    (
                        JPEG,
                        "<meta charset=\"utf-8\"><title>Just a moment...</title>",
                    )
                }),
            )
            .route(
                "/error.jpg",
                get(|| async { (JPEG, "{\"error\":\"rate limited\"}") }),
            )
            .route(
                "/error.bin",
                get(|| async {
                    (
                        [(header::CONTENT_TYPE, "application/octet-stream")],
                        "{\"error\":\"rate limited\"}",
                    )
                }),
            ),
    )
    .await;

    for (path, mime, expected) in [
        ("bom.jpg", None, "returned a web page, not a file"),
        (
            "bom.jpg",
            Some("image/jpeg"),
            "returned a web page, not a file",
        ),
        ("meta.jpg", None, "has no \"image/jpeg\" signature"),
        (
            "meta.jpg",
            Some("image/jpeg"),
            "has no \"image/jpeg\" signature",
        ),
        ("error.jpg", None, "has no \"image/jpeg\" signature"),
        (
            "error.jpg",
            Some("image/jpeg"),
            "has no \"image/jpeg\" signature",
        ),
        // The caller's label counts as much as the server's.
        (
            "error.bin",
            Some("application/pdf"),
            "has no \"application/pdf\" signature",
        ),
    ] {
        let mut arguments = json!({"url": format!("{file_url}/{path}")});
        if let Some(mime) = mime {
            arguments["mime"] = json!(mime);
        }
        let error = expect_error_text(harness.call("create_media", arguments).await);
        assert!(
            error.contains(expected),
            "{path} with mime {mime:?}, got: {error}"
        );
        assert!(
            error.contains("No media object was created"),
            "got: {error}"
        );
    }
    assert_eq!(media_count(&harness).await, 0);
}

#[tokio::test]
async fn media_from_url_refuses_an_oversized_body() {
    const LIMIT: u64 = 4096;

    let fixture = TestFixture::new().await;
    let harness = McpHarness::connect_with(
        &fixture.base_url,
        &fixture.username,
        common::TEST_PASS,
        |config| {
            config.mcp_media_url_allow_private = true;
            config.mcp_max_media_bytes = LIMIT;
        },
    )
    .await;

    // One body announces its length, the other (chunked, endless) never does: the first
    // is refused on the header, the second only by counting while it streams.
    let endless = {
        use tokio::io::AsyncWriteExt as _;
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            if let Ok((mut sock, _)) = listener.accept().await {
                let _ = sock
                    .write_all(
                        b"HTTP/1.1 200 OK\r\nContent-Type: image/jpeg\r\n\
                          Transfer-Encoding: chunked\r\n\r\n",
                    )
                    .await;
                let mut chunk = b"400\r\n".to_vec();
                chunk.extend_from_slice(&[0xFFu8; 1024]);
                chunk.extend_from_slice(b"\r\n");
                while sock.write_all(&chunk).await.is_ok() {}
            }
        });
        format!("http://{addr}/endless.jpg")
    };
    let sized = serve(Router::new().route(
        "/big.jpg",
        get(|| async {
            (
                [(header::CONTENT_TYPE, "image/jpeg")],
                fake_jpeg(&[0u8; LIMIT as usize]),
            )
        }),
    ))
    .await;

    for url in [format!("{sized}/big.jpg"), endless] {
        let error = expect_error_text(harness.call("create_media", json!({"url": url})).await);
        assert!(
            error.contains("larger than the configured limit of 4096 bytes"),
            "got: {error}"
        );
        assert!(
            error.contains("No media object was created"),
            "got: {error}"
        );
    }
    assert_eq!(media_count(&harness).await, 0);
}

/// The default: a URL on the server's own machine or network is not fetched at all, whether
/// written as an address or as a name that resolves to one. The same refusal on a redirect
/// hop needs a first hop that is allowed, which no local address is with the default
/// setting — see the `redirects` tests in `src/url_fetch.rs`.
#[tokio::test]
async fn media_from_url_refuses_non_public_addresses_by_default() {
    let fixture = TestFixture::new().await;
    let harness =
        McpHarness::connect(&fixture.base_url, &fixture.username, common::TEST_PASS).await;

    let hits = Arc::new(AtomicUsize::new(0));
    let counter = hits.clone();
    let file_url = serve(Router::new().route(
        "/photo.jpg",
        get(move || {
            counter.fetch_add(1, Ordering::SeqCst);
            async {
                (
                    [(header::CONTENT_TYPE, "image/jpeg")],
                    fake_jpeg(b"internal"),
                )
            }
        }),
    ))
    .await;
    let port = file_url.rsplit(':').next().unwrap().to_string();

    for url in [
        format!("{file_url}/photo.jpg"),
        format!("http://localhost:{port}/photo.jpg"),
        format!("http://[::ffff:127.0.0.1]:{port}/photo.jpg"),
        format!("http://2130706433:{port}/photo.jpg"),
        format!("http://0.0.0.0:{port}/photo.jpg"),
        "http://169.254.169.254/latest/meta-data/".to_string(),
        "http://10.0.0.1/photo.jpg".to_string(),
        "http://100.64.0.1/photo.jpg".to_string(),
        "http://[fd00:ec2::254]/photo.jpg".to_string(),
    ] {
        let error = expect_error_text(
            harness
                .call("create_media", json!({"url": url.clone()}))
                .await,
        );
        assert!(
            error.contains("only downloads from public addresses"),
            "{url}, got: {error}"
        );
        assert!(
            error.contains("MCP_MEDIA_URL_ALLOW_PRIVATE"),
            "{url}, got: {error}"
        );
    }
    assert_eq!(hits.load(Ordering::SeqCst), 0, "nothing may be requested");
    assert_eq!(media_count(&harness).await, 0);

    let error = expect_error_text(
        harness
            .call("create_media", json!({"url": "file:///etc/passwd"}))
            .await,
    );
    assert!(error.contains("only http:// and https://"), "got: {error}");
}

#[tokio::test]
async fn media_from_url_follows_a_redirect_when_private_addresses_are_allowed() {
    let fixture = TestFixture::new().await;
    let harness = connect_allowing_private(&fixture).await;

    let bytes = fake_jpeg(b"moved photo");
    let served = bytes.clone();
    let file_url = serve(
        Router::new()
            .route(
                "/old.jpg",
                get(|| async { Redirect::permanent("/new.jpg") }),
            )
            .route(
                "/new.jpg",
                get(move || {
                    let body = served.clone();
                    async move { ([(header::CONTENT_TYPE, "image/jpeg")], body) }
                }),
            ),
    )
    .await;

    let handle = expect_created_handle(
        harness
            .call(
                "create_media",
                json!({"url": format!("{file_url}/old.jpg")}),
            )
            .await,
    );
    let (_summary, stored) = expect_media_file(
        harness
            .call("get_media_file", json!({"handle": handle}))
            .await,
    );
    assert_eq!(stored, bytes);
}

#[tokio::test]
async fn same_file_twice_returns_the_existing_handle() {
    let fixture = TestFixture::new().await;
    let harness = connect_allowing_private(&fixture).await;

    let bytes = fake_jpeg(b"baptism record, page 12");
    let served = bytes.clone();
    let file_url = serve(Router::new().route(
        "/page12.jpg",
        get(move || {
            let body = served.clone();
            async move { ([(header::CONTENT_TYPE, "image/jpeg")], body) }
        }),
    ))
    .await;
    let url = format!("{file_url}/page12.jpg");

    let first = expect_created_handle(
        harness
            .call(
                "create_media",
                json!({"url": url, "description": "First description"}),
            )
            .await,
    );

    // Same bytes again, by URL and then from the client: no second copy either way, and
    // the existing object is not touched.
    let again_by_url = expect_success(
        harness
            .call(
                "create_media",
                json!({"url": url, "description": "Second description", "is_private": true}),
            )
            .await,
    );
    assert!(
        again_by_url.starts_with("already_exists"),
        "got: {again_by_url}"
    );
    assert!(
        again_by_url.ends_with(&format!("handle: {first}")),
        "got: {again_by_url}"
    );

    let again_by_bytes = expect_success(
        harness
            .call("create_media", json!({"data_base64": base64_of(&bytes)}))
            .await,
    );
    assert!(
        again_by_bytes.starts_with("already_exists"),
        "got: {again_by_bytes}"
    );
    assert!(
        again_by_bytes.ends_with(&format!("handle: {first}")),
        "got: {again_by_bytes}"
    );

    assert_eq!(media_count(&harness).await, 1);
    let media = expect_ok(
        harness
            .call(
                "get_object",
                json!({"object_type": "media", "handle": first}),
            )
            .await,
    );
    assert_eq!(media["desc"].as_str(), Some("First description"));
    assert_eq!(media["private"].as_bool(), Some(false));

    // allow_duplicate stores a second copy under a new handle, as before.
    let second = expect_created_handle(
        harness
            .call("create_media", json!({"url": url, "allow_duplicate": true}))
            .await,
    );
    assert_ne!(second, first);
    let third = expect_created_handle(
        harness
            .call(
                "create_media",
                json!({"data_base64": base64_of(&bytes), "allow_duplicate": true}),
            )
            .await,
    );
    assert_ne!(third, first);
    assert_ne!(third, second);
    assert_eq!(media_count(&harness).await, 3);

    // A different file is not a duplicate.
    let other = expect_created_handle(
        harness
            .call(
                "create_media",
                json!({"data_base64": base64_of(&fake_jpeg(b"baptism record, page 13"))}),
            )
            .await,
    );
    assert_ne!(other, first);
    assert_eq!(media_count(&harness).await, 4);
}
