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

//! One-time upload links end to end: the real router from `build_app`, an MCP client talking
//! to `/mcp` over HTTP (so the per-request identity of OAuth mode is the real one), plain
//! `PUT`s to the upload route, and a real Gramps Web behind it all. The ticket table's own
//! rules (expiry, limits, retention) are unit-tested in `src/upload.rs`; what is checked here
//! is what a client sees, and what does or doesn't end up in the tree.

#[path = "support/helpers.rs"]
mod common;

use std::{
    io::{Read, Write},
    sync::{
        atomic::{AtomicU64, AtomicUsize, Ordering},
        Arc, Mutex, OnceLock,
    },
    time::Duration,
};

use common::TestFixture;
use gramps_web_mcp_rs::{
    app::build_app,
    auth::{self, TokenSource},
    client::GrampsClient,
    config::{Config, TransportMode},
    upload::{self, RequestGuard, Timeouts, UploadLinks, UploadTarget},
};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};

/// The address the server believes it is published at. Tests reach it on a local port
/// instead, keeping only the path of the links it hands out (see [`local_url`]).
const PUBLIC_URL: &str = "https://mcp.example.com";
const BEARER: &str = "test-bearer-token";
const DEFAULT_LIMIT: u64 = 50 * 1024 * 1024;

fn config_for(api_url: &str, username: &str) -> Config {
    Config {
        gramps_api_url: api_url.parse().expect("api url should be a valid URL"),
        gramps_username: Some(username.to_string()),
        gramps_password: Some(common::TEST_PASS.to_string().into()),
        gramps_sync_token: None,
        gramps_readonly: false,
        mcp_transport: TransportMode::Http,
        mcp_http_host: "127.0.0.1".to_string(),
        mcp_http_port: 0,
        mcp_auth_token: Some(BEARER.to_string().into()),
        mcp_allowed_hosts: None,
        mcp_allowed_origins: None,
        mcp_keep_alive: 300,
        mcp_max_media_bytes: DEFAULT_LIMIT,
        mcp_oauth_enabled: false,
        mcp_oauth_storage_path: "/tmp/unused-upload-link-tests.json".to_string(),
        mcp_oauth_storage_key: None,
        mcp_oauth_public_url: None,
        mcp_public_url: Some(PUBLIC_URL.parse().expect("public url should be valid")),
    }
}

/// Static-token mode against a fixture's own tree and user.
fn static_config(fixture: &TestFixture) -> Config {
    config_for(&fixture.base_url, &fixture.username)
}

/// For tests that never get as far as Gramps Web: nothing listens there.
fn offline_config() -> Config {
    config_for("http://127.0.0.1:9", "svc")
}

async fn spawn(app: axum::Router) -> String {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("binding to an ephemeral local port should succeed");
    let addr = listener
        .local_addr()
        .expect("bound listener should have a local address");
    tokio::spawn(async move {
        axum::serve(listener, app)
            .await
            .expect("test server should serve without error");
    });
    format!("http://{addr}")
}

async fn spawn_app(config: Config) -> String {
    spawn(build_app(config).await.expect("app should build")).await
}

/// A minimal MCP client over Streamable HTTP: `initialize`, then `tools/list` and
/// `tools/call`, each a JSON-RPC POST to `/mcp` answered as JSON or as a one-message SSE body.
struct HttpMcp {
    http: reqwest::Client,
    endpoint: String,
    bearer: String,
    session_id: Option<String>,
    next_id: AtomicU64,
}

impl HttpMcp {
    async fn connect(base_url: &str, bearer: &str) -> Self {
        let mut mcp = Self {
            http: reqwest::Client::new(),
            endpoint: format!("{base_url}/mcp"),
            bearer: bearer.to_string(),
            session_id: None,
            next_id: AtomicU64::new(1),
        };
        let init = mcp
            .post(&json!({
                "jsonrpc": "2.0",
                "id": 0,
                "method": "initialize",
                "params": {
                    "protocolVersion": "2025-06-18",
                    "capabilities": {},
                    "clientInfo": {"name": "upload-link-tests", "version": "0"},
                },
            }))
            .await;
        assert!(
            init.status().is_success(),
            "initialize failed: {}",
            init.status()
        );
        mcp.session_id = init
            .headers()
            .get("mcp-session-id")
            .and_then(|v| v.to_str().ok())
            .map(str::to_string);
        assert!(mcp.session_id.is_some(), "initialize returned no session");
        let _ = init.text().await;

        let initialized = mcp
            .post(&json!({"jsonrpc": "2.0", "method": "notifications/initialized"}))
            .await;
        assert!(initialized.status().is_success());
        mcp
    }

    async fn post(&self, body: &Value) -> reqwest::Response {
        let mut request = self
            .http
            .post(&self.endpoint)
            .bearer_auth(&self.bearer)
            .header("Accept", "application/json, text/event-stream")
            .json(body);
        if let Some(session_id) = &self.session_id {
            request = request
                .header("Mcp-Session-Id", session_id)
                .header("MCP-Protocol-Version", "2025-06-18");
        }
        request.send().await.expect("POST /mcp should be answered")
    }

    async fn request(&self, method: &str, params: Value) -> Value {
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        let response = self
            .post(&json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params}))
            .await;
        assert!(
            response.status().is_success(),
            "{method} failed: {}",
            response.status()
        );
        let is_sse = response
            .headers()
            .get("content-type")
            .and_then(|v| v.to_str().ok())
            .is_some_and(|v| v.starts_with("text/event-stream"));
        let text = response.text().await.expect("response body should arrive");
        let message: Value = if is_sse {
            text.lines()
                .filter_map(|line| line.strip_prefix("data:"))
                .filter_map(|data| serde_json::from_str::<Value>(data.trim()).ok())
                .find(|message| message["id"] == json!(id))
                .unwrap_or_else(|| panic!("no JSON-RPC response to {method} in: {text}"))
        } else {
            serde_json::from_str(&text).expect("response should be JSON")
        };
        assert!(
            message.get("error").is_none(),
            "{method} returned a protocol error: {message}"
        );
        message["result"].clone()
    }

    async fn tool_names(&self) -> Vec<String> {
        let result = self.request("tools/list", json!({})).await;
        result["tools"]
            .as_array()
            .expect("tools/list should return a tools array")
            .iter()
            .filter_map(|tool| tool["name"].as_str().map(str::to_string))
            .collect()
    }

    async fn call(&self, name: &str, arguments: Value) -> Value {
        self.request("tools/call", json!({"name": name, "arguments": arguments}))
            .await
    }

    /// Calls a tool that must succeed, returning its first text block parsed as JSON.
    async fn call_ok(&self, name: &str, arguments: Value) -> Value {
        let result = self.call(name, arguments).await;
        assert_ne!(
            result["isError"],
            json!(true),
            "{name} should succeed, got: {result}"
        );
        let text = result["content"][0]["text"]
            .as_str()
            .expect("tool result should start with a text block");
        serde_json::from_str(text).expect("tool result text should be JSON")
    }

    /// Calls a tool that must report an error, returning the error text.
    async fn call_err(&self, name: &str, arguments: Value) -> String {
        let result = self.call(name, arguments).await;
        assert_eq!(
            result["isError"],
            json!(true),
            "{name} should fail, got: {result}"
        );
        result["content"][0]["text"]
            .as_str()
            .unwrap_or_default()
            .to_string()
    }
}

/// Where to actually send an upload: the path of the link the server handed out, on the
/// local port the test server listens on.
fn local_url(base_url: &str, link: &Value) -> String {
    let url: url::Url = link["url"]
        .as_str()
        .expect("link should carry a url")
        .parse()
        .expect("link url should be a valid URL");
    format!("{base_url}{}", url.path())
}

/// `PUT`s raw bytes with no credentials at all, as curl would.
async fn put(url: &str, bytes: Vec<u8>) -> (reqwest::StatusCode, Value) {
    let response = reqwest::Client::new()
        .put(url)
        .body(bytes)
        .send()
        .await
        .expect("PUT should be answered");
    let status = response.status();
    let body = response.json().await.unwrap_or(Value::Null);
    (status, body)
}

fn sha256_hex(bytes: &[u8]) -> String {
    Sha256::digest(bytes)
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

/// A PDF by its signature, followed by `len` bytes of filler that never repeats in step with
/// a network buffer.
fn fake_pdf(len: usize) -> Vec<u8> {
    let mut bytes = b"%PDF-1.4\n".to_vec();
    let mut state: u32 = 0x2545_F491;
    bytes.extend((0..len).map(|_| {
        state = state.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
        (state >> 24) as u8
    }));
    bytes
}

fn fake_jpeg(payload: &[u8]) -> Vec<u8> {
    let mut bytes = vec![0xFFu8, 0xD8, 0xFF, 0xE0];
    bytes.extend_from_slice(payload);
    bytes
}

async fn media_count(client: &GrampsClient) -> usize {
    let media: Value = client
        .get("/api/media/")
        .await
        .expect("listing media should succeed");
    media.as_array().map_or(0, Vec::len)
}

/// Everything this test binary logs at DEBUG and above, kept in memory. The subscriber is
/// installed once and for the whole process: one scoped to a test's thread races with the
/// other tests on tracing's per-callsite interest cache, and loses lines now and then.
fn captured_logs() -> Arc<Mutex<Vec<u8>>> {
    #[derive(Clone)]
    struct Sink(Arc<Mutex<Vec<u8>>>);
    impl Write for Sink {
        fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
            self.0
                .lock()
                .expect("log sink lock should not be poisoned")
                .extend_from_slice(buf);
            Ok(buf.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    static LOGS: OnceLock<Arc<Mutex<Vec<u8>>>> = OnceLock::new();
    LOGS.get_or_init(|| {
        let captured = Arc::new(Mutex::new(Vec::new()));
        let sink = Sink(captured.clone());
        let subscriber = tracing_subscriber::fmt()
            .with_max_level(tracing::Level::DEBUG)
            .with_ansi(false)
            .with_writer(move || sink.clone())
            .finish();
        tracing::subscriber::set_global_default(subscriber)
            .expect("no other subscriber should be installed in this test binary");
        // Callsites another test reached before this point were cached as "nobody listens".
        tracing::callsite::rebuild_interest_cache();
        captured
    })
    .clone()
}

// ── Acceptance: upload, read back, same SHA-256 ────────────────────────────

#[tokio::test]
async fn pdf_uploaded_through_a_link_reads_back_with_the_same_sha256() {
    let fixture = TestFixture::new().await;
    let logs = captured_logs();
    let base_url = spawn_app(static_config(&fixture)).await;
    let mcp = HttpMcp::connect(&base_url, BEARER).await;

    let link = mcp
        .call_ok(
            "create_upload_link",
            json!({
                "description": "Parish register, page 12",
                "mime": "application/pdf",
                "is_private": true,
            }),
        )
        .await;
    let ticket = link["ticket"].as_str().expect("link should carry a ticket");
    let url = link["url"].as_str().expect("link should carry a url");
    assert_eq!(url, format!("{PUBLIC_URL}/upload/{ticket}"));
    assert_eq!(
        ticket.len(),
        43,
        "32 random bytes, base64url without padding"
    );
    assert_eq!(link["max_bytes"], json!(DEFAULT_LIMIT));
    assert_eq!(link["expires_in_seconds"], json!(600));
    assert!(link["expires_at"]
        .as_str()
        .is_some_and(|t| t.ends_with('Z')));
    assert!(link["curl"].as_str().is_some_and(|c| c.contains(url)));

    let pending = mcp
        .call_ok("get_upload_status", json!({"ticket": ticket}))
        .await;
    assert_eq!(pending["status"], "pending");

    // About 2 MB: the size the request was written for, and enough to arrive in many frames.
    let pdf = fake_pdf(2 * 1024 * 1024);
    let sha256 = sha256_hex(&pdf);
    let (status, uploaded) = put(&local_url(&base_url, &link), pdf.clone()).await;
    assert_eq!(status, reqwest::StatusCode::CREATED, "got: {uploaded}");
    assert_eq!(uploaded["sha256"], json!(sha256));
    assert_eq!(uploaded["size_bytes"], json!(pdf.len()));
    assert_eq!(uploaded["mime"], "application/pdf");
    let handle = uploaded["handle"]
        .as_str()
        .expect("upload should return the new handle");

    // Read back through the MCP tool: same bytes, same SHA-256.
    let readback = mcp
        .call(
            "get_media_file",
            json!({"handle": handle, "allow_private": true}),
        )
        .await;
    let summary: Value = serde_json::from_str(
        readback["content"][0]["text"]
            .as_str()
            .expect("get_media_file should return a summary"),
    )
    .expect("summary should be JSON");
    assert_eq!(summary["sha256"], json!(sha256));
    let blob = {
        use base64::Engine as _;
        base64::engine::general_purpose::STANDARD
            .decode(
                readback["content"][1]["resource"]["blob"]
                    .as_str()
                    .expect("get_media_file should return the file"),
            )
            .expect("blob should be base64")
    };
    assert_eq!(sha256_hex(&blob), sha256);
    assert_eq!(blob, pdf);

    // Description, privacy and MIME were applied, and the Gramps ID in the answer is real.
    let stored = mcp
        .call_ok(
            "get_object",
            json!({"object_type": "media", "handle": handle}),
        )
        .await;
    assert_eq!(stored["desc"], "Parish register, page 12");
    assert_eq!(stored["private"], json!(true));
    assert_eq!(stored["mime"], "application/pdf");
    assert_eq!(stored["checksum"], uploaded["md5"]);
    assert_eq!(stored["gramps_id"], uploaded["gramps_id"]);
    assert!(uploaded["gramps_id"]
        .as_str()
        .is_some_and(|id| !id.is_empty()));

    // The answer can be had again if it was lost; the whole link works as well as the ticket.
    let done = mcp
        .call_ok("get_upload_status", json!({"ticket": url}))
        .await;
    assert_eq!(done["status"], "done");
    assert_eq!(done["handle"], json!(handle));
    assert_eq!(done["sha256"], json!(sha256));

    // Neither the ticket nor the link reached the logs, although the request itself did.
    let logs = String::from_utf8_lossy(&logs.lock().expect("log sink lock")).into_owned();
    assert!(
        logs.contains("/upload/<redacted>"),
        "the upload request should have been traced, got: {logs}"
    );
    assert!(!logs.contains(ticket), "the ticket leaked into the logs");
}

// ── Acceptance: refused, nothing created ───────────────────────────────────

#[tokio::test]
async fn second_use_of_a_link_is_refused_and_creates_nothing() {
    let fixture = TestFixture::new().await;
    let base_url = spawn_app(static_config(&fixture)).await;
    let mcp = HttpMcp::connect(&base_url, BEARER).await;

    let link = mcp.call_ok("create_upload_link", json!({})).await;
    let url = local_url(&base_url, &link);

    let (first, body) = put(&url, fake_pdf(64)).await;
    assert_eq!(first, reqwest::StatusCode::CREATED, "got: {body}");
    let (second, body) = put(&url, fake_pdf(128)).await;
    assert_eq!(second, reqwest::StatusCode::CONFLICT, "got: {body}");
    assert!(body["error"]
        .as_str()
        .is_some_and(|e| e.contains("already used")));

    assert_eq!(media_count(&fixture.client).await, 1);
}

#[tokio::test]
async fn two_uploads_racing_on_one_link_create_one_media() {
    let fixture = TestFixture::new().await;
    let base_url = spawn_app(static_config(&fixture)).await;
    let mcp = HttpMcp::connect(&base_url, BEARER).await;

    let link = mcp.call_ok("create_upload_link", json!({})).await;
    let url = local_url(&base_url, &link);

    let ((a, _), (b, _)) = tokio::join!(put(&url, fake_pdf(4096)), put(&url, fake_pdf(8192)));
    let mut statuses = [a.as_u16(), b.as_u16()];
    statuses.sort_unstable();
    assert_eq!(statuses, [201, 409]);

    assert_eq!(media_count(&fixture.client).await, 1);
}

#[tokio::test]
async fn oversized_upload_is_refused_and_creates_nothing() {
    let fixture = TestFixture::new().await;
    let config = Config {
        mcp_max_media_bytes: 1024,
        ..static_config(&fixture)
    };
    let base_url = spawn_app(config).await;
    let mcp = HttpMcp::connect(&base_url, BEARER).await;

    let link = mcp.call_ok("create_upload_link", json!({})).await;
    assert_eq!(link["max_bytes"], json!(1024));
    let (status, body) = put(&local_url(&base_url, &link), fake_pdf(2048)).await;
    assert_eq!(
        status,
        reqwest::StatusCode::PAYLOAD_TOO_LARGE,
        "got: {body}"
    );
    assert!(body["error"].as_str().is_some_and(|e| e.contains("1024")));

    let failed = mcp
        .call_ok("get_upload_status", json!({"ticket": link["ticket"]}))
        .await;
    assert_eq!(failed["status"], "failed");
    assert!(failed["reason"]
        .as_str()
        .is_some_and(|r| r.contains("Nothing was written")));

    // The refused attempt used the link up all the same.
    let (retry, _) = put(&local_url(&base_url, &link), fake_pdf(16)).await;
    assert_eq!(retry, reqwest::StatusCode::CONFLICT);

    assert_eq!(media_count(&fixture.client).await, 0);
}

/// Sends one HTTP/1.1 request by hand with a chunked body and no `Content-Length`, stopping
/// after `chunk` without ever ending the body, and returns the response's status code. A
/// server that waited for the end of the body before checking its size would never answer.
fn put_one_chunk_and_read_status(base_url: &str, path: &str, chunk: &[u8]) -> u16 {
    let addr = base_url.trim_start_matches("http://");
    let mut stream = std::net::TcpStream::connect(addr).expect("connecting should succeed");
    stream
        .set_read_timeout(Some(Duration::from_secs(20)))
        .expect("setting a read timeout should succeed");
    let head = format!(
        "PUT {path} HTTP/1.1\r\nHost: {addr}\r\nTransfer-Encoding: chunked\r\n\
         Connection: close\r\n\r\n{:x}\r\n",
        chunk.len()
    );
    stream.write_all(head.as_bytes()).expect("writing the head");
    stream.write_all(chunk).expect("writing the chunk");
    stream.write_all(b"\r\n").expect("ending the chunk");
    stream.flush().expect("flushing");
    read_status(&mut stream)
}

/// Reads the status code of the answer to a request whose body never ended.
fn read_status(stream: &mut std::net::TcpStream) -> u16 {
    let mut response = Vec::new();
    let mut buf = [0u8; 1024];
    while !response.windows(4).any(|w| w == b"\r\n\r\n") {
        match stream.read(&mut buf) {
            Ok(0) | Err(_) => break,
            Ok(n) => response.extend_from_slice(&buf[..n]),
        }
    }
    String::from_utf8_lossy(&response)
        .split_whitespace()
        .nth(1)
        .and_then(|code| code.parse().ok())
        .expect("the server should answer with a status line before the body has ended")
}

#[tokio::test]
async fn oversized_chunked_upload_is_cut_off_while_streaming() {
    let fixture = TestFixture::new().await;
    let config = Config {
        mcp_max_media_bytes: 1024,
        ..static_config(&fixture)
    };
    let base_url = spawn_app(config).await;
    let mcp = HttpMcp::connect(&base_url, BEARER).await;

    let link = mcp.call_ok("create_upload_link", json!({})).await;
    let url: url::Url = local_url(&base_url, &link).parse().unwrap();
    let chunk = fake_pdf(1500);
    let status = {
        let base_url = base_url.clone();
        let path = url.path().to_string();
        tokio::task::spawn_blocking(move || put_one_chunk_and_read_status(&base_url, &path, &chunk))
            .await
            .expect("the raw upload should not panic")
    };
    assert_eq!(status, 413);

    let failed = mcp
        .call_ok("get_upload_status", json!({"ticket": link["ticket"]}))
        .await;
    assert_eq!(failed["status"], "failed");
    assert_eq!(media_count(&fixture.client).await, 0);
}

#[tokio::test]
async fn html_labelled_as_pdf_is_refused_and_creates_nothing() {
    let fixture = TestFixture::new().await;
    let base_url = spawn_app(static_config(&fixture)).await;
    let mcp = HttpMcp::connect(&base_url, BEARER).await;

    let link = mcp
        .call_ok("create_upload_link", json!({"mime": "application/pdf"}))
        .await;
    let html = b"<html><body><h1>403 Forbidden</h1></body></html>".to_vec();
    let (status, body) = put(&local_url(&base_url, &link), html).await;
    assert_eq!(
        status,
        reqwest::StatusCode::UNPROCESSABLE_ENTITY,
        "got: {body}"
    );
    let error = body["error"].as_str().unwrap_or_default();
    assert!(
        error.contains("application/pdf") && error.contains("text/html"),
        "got: {error}"
    );

    let failed = mcp
        .call_ok("get_upload_status", json!({"ticket": link["ticket"]}))
        .await;
    assert_eq!(failed["status"], "failed");
    assert!(failed["reason"]
        .as_str()
        .is_some_and(|r| r.contains("text/html")));

    assert_eq!(media_count(&fixture.client).await, 0);
}

#[tokio::test]
async fn text_labelled_as_pdf_is_refused_whatever_it_starts_with() {
    // None of these has a signature that content sniffing knows, so only the rule "a PDF
    // always starts like a PDF" tells them from the file they claim to be.
    let fixture = TestFixture::new().await;
    let base_url = spawn_app(static_config(&fixture)).await;
    let mcp = HttpMcp::connect(&base_url, BEARER).await;

    let not_a_pdf: [(&[u8], &str); 4] = [
        (
            b"\xEF\xBB\xBF<!DOCTYPE html><html><body>Please sign in</body></html>",
            "text/html",
        ),
        (
            b"{\"error\": {\"code\": 404, \"message\": \"not found\"}}",
            "signature",
        ),
        (b"<center><h1>403 Forbidden</h1></center>", "signature"),
        (b"The document you asked for is not available.", "signature"),
    ];
    for (bytes, expected) in not_a_pdf {
        let link = mcp
            .call_ok("create_upload_link", json!({"mime": "application/pdf"}))
            .await;
        let (status, body) = put(&local_url(&base_url, &link), bytes.to_vec()).await;
        assert_eq!(
            status,
            reqwest::StatusCode::UNPROCESSABLE_ENTITY,
            "got: {body}"
        );
        let error = body["error"].as_str().unwrap_or_default();
        assert!(
            error.contains("application/pdf")
                && error.contains(expected)
                && error.contains("Nothing was written"),
            "got: {error}"
        );
        let failed = mcp
            .call_ok("get_upload_status", json!({"ticket": link["ticket"]}))
            .await;
        assert_eq!(failed["status"], "failed");
    }
    assert_eq!(media_count(&fixture.client).await, 0);

    // The same text sent as what it is goes through.
    let link = mcp
        .call_ok("create_upload_link", json!({"mime": "text/plain"}))
        .await;
    let (status, body) = put(&local_url(&base_url, &link), not_a_pdf[3].0.to_vec()).await;
    assert_eq!(status, reqwest::StatusCode::CREATED, "got: {body}");
    assert_eq!(body["mime"], "text/plain");
}

#[tokio::test]
async fn expired_link_is_refused_and_creates_nothing() {
    // `build_app` always uses the 10-minute lifetime, so this one assembles the same two
    // pieces by hand with a lifetime short enough to outwait.
    let fixture = TestFixture::new().await;
    let links = UploadLinks::with_ttl(
        &PUBLIC_URL.parse().unwrap(),
        DEFAULT_LIMIT,
        Duration::from_millis(200),
    );
    let guard = RequestGuard::new(vec!["127.0.0.1".to_string()], Vec::new());
    let base_url = spawn(upload::router(links.clone(), guard)).await;

    let link = upload::create_link(&links, fixture.client.clone(), UploadTarget::default())
        .await
        .expect("creating a link should succeed");
    let ticket = link["ticket"].as_str().unwrap();
    tokio::time::sleep(Duration::from_millis(400)).await;

    let (status, body) = put(&local_url(&base_url, &link), fake_pdf(64)).await;
    assert_eq!(status, reqwest::StatusCode::GONE, "got: {body}");
    assert!(body["error"]
        .as_str()
        .is_some_and(|e| e.contains("expired")));

    let expired = upload::link_status(&links, &fixture.client, ticket)
        .await
        .expect("the expired ticket should still be known");
    assert_eq!(expired["status"], "expired");

    assert_eq!(media_count(&fixture.client).await, 0);
}

#[tokio::test]
async fn empty_upload_is_refused_and_creates_nothing() {
    let fixture = TestFixture::new().await;
    let base_url = spawn_app(static_config(&fixture)).await;
    let mcp = HttpMcp::connect(&base_url, BEARER).await;

    let link = mcp.call_ok("create_upload_link", json!({})).await;
    let (status, body) = put(&local_url(&base_url, &link), Vec::new()).await;
    assert_eq!(status, reqwest::StatusCode::BAD_REQUEST, "got: {body}");
    assert_eq!(media_count(&fixture.client).await, 0);
}

/// Asks for a ticket's status until it is none of `passing`, for 20 seconds at most.
async fn status_after(mcp: &HttpMcp, ticket: &Value, passing: &[&str]) -> Value {
    let mut status = Value::Null;
    for _ in 0..200 {
        status = mcp
            .call_ok("get_upload_status", json!({"ticket": ticket}))
            .await;
        if !passing.contains(&status["status"].as_str().unwrap_or_default()) {
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    status
}

/// Starts an upload by hand: announces `declared` bytes, sends `sent`, and hands back the
/// open connection without reading anything from it.
async fn start_raw_put(
    base_url: &str,
    path: &str,
    declared: usize,
    sent: &[u8],
) -> std::net::TcpStream {
    let (addr, path, sent) = (
        base_url.trim_start_matches("http://").to_string(),
        path.to_string(),
        sent.to_vec(),
    );
    tokio::task::spawn_blocking(move || {
        let mut stream = std::net::TcpStream::connect(&addr).expect("connecting should succeed");
        stream
            .set_read_timeout(Some(Duration::from_secs(30)))
            .expect("setting a read timeout should succeed");
        let head =
            format!("PUT {path} HTTP/1.1\r\nHost: {addr}\r\nContent-Length: {declared}\r\n\r\n");
        stream.write_all(head.as_bytes()).expect("writing the head");
        stream.write_all(&sent).expect("writing the body");
        stream.flush().expect("flushing");
        stream
    })
    .await
    .expect("the raw upload should not panic")
}

#[tokio::test]
async fn outcome_is_recorded_when_the_client_hangs_up_before_the_answer() {
    let fixture = TestFixture::new().await;
    let base_url = spawn_app(static_config(&fixture)).await;
    let mcp = HttpMcp::connect(&base_url, BEARER).await;

    let link = mcp.call_ok("create_upload_link", json!({})).await;
    let url: url::Url = local_url(&base_url, &link).parse().unwrap();
    let pdf = fake_pdf(4096);

    // The whole file goes out; once the server has taken the request, the client leaves
    // without reading the answer.
    let stream = start_raw_put(&base_url, url.path(), pdf.len(), &pdf).await;
    let taken = status_after(&mcp, &link["ticket"], &["pending"]).await;
    assert_ne!(
        taken["status"], "pending",
        "the server never took the request"
    );
    drop(stream);

    // The answer is lost; the ticket must still settle on an outcome, and a true one.
    // Depending on when the server notices the hang-up, the upload either ran to its end
    // (the usual case: the whole body had arrived) or was dropped before any write.
    let status = status_after(&mcp, &link["ticket"], &["uploading"]).await;
    match status["status"].as_str() {
        Some("done") => {
            assert_eq!(status["sha256"], json!(sha256_hex(&pdf)));
            assert_eq!(media_count(&fixture.client).await, 1);
        }
        Some("failed") => {
            assert!(status["reason"]
                .as_str()
                .is_some_and(|r| r.contains("Nothing was written")));
            assert_eq!(media_count(&fixture.client).await, 0);
        }
        other => panic!("the ticket never settled, last status: {other:?}"),
    }
}

#[tokio::test]
async fn upload_cut_off_mid_file_is_recorded_as_failed_and_creates_nothing() {
    let fixture = TestFixture::new().await;
    let base_url = spawn_app(static_config(&fixture)).await;
    let mcp = HttpMcp::connect(&base_url, BEARER).await;

    let link = mcp.call_ok("create_upload_link", json!({})).await;
    let url: url::Url = local_url(&base_url, &link).parse().unwrap();
    let pdf = fake_pdf(4096);

    // Half the file, then the connection goes away.
    let stream = start_raw_put(&base_url, url.path(), pdf.len(), &pdf[..2048]).await;
    let taken = status_after(&mcp, &link["ticket"], &["pending"]).await;
    assert_eq!(taken["status"], "uploading", "got: {taken}");
    drop(stream);

    let failed = status_after(&mcp, &link["ticket"], &["uploading"]).await;
    assert_eq!(failed["status"], "failed", "got: {failed}");
    assert!(
        failed["reason"]
            .as_str()
            .is_some_and(|r| r.contains("cut off") && r.contains("Nothing was written")),
        "got: {failed}"
    );
    assert_eq!(media_count(&fixture.client).await, 0);

    // The link went with the attempt.
    let (retry, _) = put(url.as_str(), pdf).await;
    assert_eq!(retry, reqwest::StatusCode::CONFLICT);
}

#[tokio::test]
async fn stalled_uploads_lose_their_place_and_a_link_that_found_no_room_still_works() {
    // `build_app` waits 30 seconds on a silent connection; this one assembles the same two
    // pieces by hand with a wait short enough to sit through.
    let fixture = TestFixture::new().await;
    let links = UploadLinks::new(&PUBLIC_URL.parse().unwrap(), DEFAULT_LIMIT);
    let guard = RequestGuard::new(vec!["127.0.0.1".to_string()], Vec::new());
    let timeouts = Timeouts {
        idle: Duration::from_secs(3),
        ..Timeouts::default()
    };
    let base_url = spawn(upload::router_with_timeouts(links.clone(), guard, timeouts)).await;

    let mut issued = Vec::new();
    for _ in 0..3 {
        issued.push(
            upload::create_link(&links, fixture.client.clone(), UploadTarget::default())
                .await
                .expect("creating a link should succeed"),
        );
    }
    let status_of = |link: &Value| {
        let ticket = link["ticket"].as_str().unwrap().to_string();
        let (links, client) = (links.clone(), fixture.client.clone());
        async move {
            upload::link_status(&links, &client, &ticket)
                .await
                .expect("the ticket should be known")
        }
    };

    // Two connections promise a file, send its first bytes, and go silent. That is as
    // many uploads as one user may have in flight.
    let mut silent = Vec::new();
    for link in &issued[..2] {
        let url: url::Url = local_url(&base_url, link).parse().unwrap();
        silent.push(start_raw_put(&base_url, url.path(), 1000, b"%PDF").await);
    }
    for link in &issued[..2] {
        for _ in 0..100 {
            if status_of(link).await["status"] == "uploading" {
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }

    // A third upload finds no room. It is told so at once, and its link is not used up.
    let third = local_url(&base_url, &issued[2]);
    let busy = reqwest::Client::new()
        .put(&third)
        .body(fake_pdf(64))
        .send()
        .await
        .expect("PUT should be answered");
    assert_eq!(busy.status(), reqwest::StatusCode::SERVICE_UNAVAILABLE);
    assert!(busy.headers().contains_key("retry-after"));
    let busy: Value = busy.json().await.expect("the refusal should be JSON");
    assert!(busy["error"]
        .as_str()
        .is_some_and(|e| e.contains("still works")));
    assert_eq!(status_of(&issued[2]).await["status"], "pending");

    // The silent ones are dropped after the idle wait, not after the link's ten minutes.
    for (mut stream, link) in silent.into_iter().zip(&issued[..2]) {
        let status = tokio::task::spawn_blocking(move || read_status(&mut stream))
            .await
            .expect("reading the answer should not panic");
        assert_eq!(status, 408);
        let failed = status_of(link).await;
        assert_eq!(failed["status"], "failed");
        assert!(
            failed["reason"]
                .as_str()
                .is_some_and(|r| r.contains("stalled") && r.contains("Nothing was written")),
            "got: {failed}"
        );
    }

    // Their places are free again, and the very same third link goes through.
    let (status, body) = put(&third, fake_pdf(64)).await;
    assert_eq!(status, reqwest::StatusCode::CREATED, "got: {body}");
    assert_eq!(media_count(&fixture.client).await, 1);
}

#[tokio::test]
async fn blank_replace_handle_and_mime_count_as_absent() {
    let fixture = TestFixture::new().await;
    let base_url = spawn_app(static_config(&fixture)).await;
    let mcp = HttpMcp::connect(&base_url, BEARER).await;

    // With a real replace_handle a description is refused; a blank one is no handle.
    let link = mcp
        .call_ok(
            "create_upload_link",
            json!({"replace_handle": "  ", "mime": "", "description": "Blank arguments"}),
        )
        .await;
    let (status, body) = put(&local_url(&base_url, &link), fake_pdf(64)).await;
    assert_eq!(status, reqwest::StatusCode::CREATED, "got: {body}");
    assert_eq!(body["mime"], "application/pdf");
    assert_eq!(media_count(&fixture.client).await, 1);
}

// ── replace_handle ─────────────────────────────────────────────────────────

#[tokio::test]
async fn link_with_replace_handle_replaces_the_file_in_place() {
    let fixture = TestFixture::new().await;
    let base_url = spawn_app(static_config(&fixture)).await;
    let mcp = HttpMcp::connect(&base_url, BEARER).await;

    let first = {
        use base64::Engine as _;
        base64::engine::general_purpose::STANDARD.encode(fake_jpeg(b"first scan"))
    };
    let created = mcp
        .call(
            "create_media",
            json!({"data_base64": first, "description": "Census sheet"}),
        )
        .await;
    let handle = created["content"][0]["text"]
        .as_str()
        .and_then(|text| text.rsplit("handle: ").next())
        .expect("create_media should return a handle")
        .trim()
        .to_string();

    // Asking for what replace cannot do is refused before any link exists.
    let error = mcp
        .call_err(
            "create_upload_link",
            json!({"replace_handle": handle, "description": "New description"}),
        )
        .await;
    assert!(
        error.contains("replace_handle") && error.contains("No upload link was created"),
        "got: {error}"
    );
    let error = mcp
        .call_err(
            "create_upload_link",
            json!({"replace_handle": "no-such-handle"}),
        )
        .await;
    assert!(error.contains("not found"), "got: {error}");

    let link = mcp
        .call_ok("create_upload_link", json!({"replace_handle": handle}))
        .await;
    let second = fake_jpeg(b"second, better scan");
    let (status, replaced) = put(&local_url(&base_url, &link), second.clone()).await;
    assert_eq!(status, reqwest::StatusCode::OK, "got: {replaced}");
    assert_eq!(replaced["handle"], json!(handle));
    assert_eq!(replaced["sha256"], json!(sha256_hex(&second)));

    let stored = mcp
        .call_ok(
            "get_object",
            json!({"object_type": "media", "handle": handle}),
        )
        .await;
    assert_eq!(stored["desc"], "Census sheet");
    assert_eq!(stored["checksum"], replaced["md5"]);
    assert_eq!(stored["gramps_id"], replaced["gramps_id"]);
    assert_eq!(media_count(&fixture.client).await, 1);
}

// ── The route itself ───────────────────────────────────────────────────────

#[tokio::test]
async fn host_and_origin_are_checked_before_the_ticket_is_touched() {
    let fixture = TestFixture::new().await;
    let base_url = spawn_app(static_config(&fixture)).await;
    let mcp = HttpMcp::connect(&base_url, BEARER).await;

    let link = mcp.call_ok("create_upload_link", json!({})).await;
    let url = local_url(&base_url, &link);
    let http = reqwest::Client::new();

    let wrong_host = http
        .put(&url)
        .header("Host", "evil.example")
        .body(fake_pdf(64))
        .send()
        .await
        .unwrap();
    assert_eq!(wrong_host.status(), reqwest::StatusCode::FORBIDDEN);
    let refusal: Value = wrong_host.json().await.expect("the refusal should be JSON");
    assert!(refusal["error"]
        .as_str()
        .is_some_and(|e| e.contains("Host")));

    let with_origin = http
        .put(&url)
        .header("Origin", "https://evil.example")
        .body(fake_pdf(64))
        .send()
        .await
        .unwrap();
    assert_eq!(with_origin.status(), reqwest::StatusCode::FORBIDDEN);
    let refusal: Value = with_origin
        .json()
        .await
        .expect("the refusal should be JSON");
    assert!(refusal["error"]
        .as_str()
        .is_some_and(|e| e.contains("Origin")));

    // Only PUT is routed; anything else leaves the link alone too.
    let get = http.get(&url).send().await.unwrap();
    assert_eq!(get.status(), reqwest::StatusCode::METHOD_NOT_ALLOWED);
    assert_eq!(get.headers()["allow"], "PUT");
    let refusal: Value = get.json().await.expect("the refusal should be JSON");
    assert!(refusal["error"].as_str().is_some_and(|e| e.contains("PUT")));
    let post = http.post(&url).body(fake_pdf(64)).send().await.unwrap();
    assert_eq!(post.status(), reqwest::StatusCode::METHOD_NOT_ALLOWED);

    // None of these consumed the link: it is still pending, and still works.
    let pending = mcp
        .call_ok("get_upload_status", json!({"ticket": link["ticket"]}))
        .await;
    assert_eq!(pending["status"], "pending");
    let (status, body) = put(&url, fake_pdf(64)).await;
    assert_eq!(status, reqwest::StatusCode::CREATED, "got: {body}");
}

#[tokio::test]
async fn unknown_ticket_is_refused() {
    let base_url = spawn_app(offline_config()).await;
    let (status, body) = put(&format!("{base_url}/upload/not-a-ticket"), fake_pdf(64)).await;
    assert_eq!(status, reqwest::StatusCode::NOT_FOUND);
    assert!(body["error"]
        .as_str()
        .is_some_and(|e| e.contains("unknown upload link")));

    // A path segment that is not even text gets the same answer, in the same form.
    let (status, body) = put(&format!("{base_url}/upload/%FF%FE"), fake_pdf(64)).await;
    assert_eq!(status, reqwest::StatusCode::NOT_FOUND);
    assert!(body["error"]
        .as_str()
        .is_some_and(|e| e.contains("unknown upload link")));
}

#[tokio::test]
async fn listed_origin_passes_the_check_but_cors_still_offers_no_put() {
    let config = Config {
        mcp_allowed_origins: Some("https://app.example.com".to_string()),
        ..offline_config()
    };
    let base_url = spawn_app(config).await;
    let http = reqwest::Client::new();

    // Past the Origin check, down to the ticket lookup.
    let listed = http
        .put(format!("{base_url}/upload/not-a-ticket"))
        .header("Origin", "https://app.example.com")
        .body(fake_pdf(64))
        .send()
        .await
        .unwrap();
    assert_eq!(listed.status(), reqwest::StatusCode::NOT_FOUND);

    // A browser would ask first, and is not told PUT is allowed.
    let preflight = http
        .request(
            reqwest::Method::OPTIONS,
            format!("{base_url}/upload/not-a-ticket"),
        )
        .header("Origin", "https://app.example.com")
        .header("Access-Control-Request-Method", "PUT")
        .send()
        .await
        .unwrap();
    let allowed_methods = preflight
        .headers()
        .get("access-control-allow-methods")
        .and_then(|v| v.to_str().ok())
        .unwrap_or_default()
        .to_string();
    assert!(!allowed_methods.contains("PUT"), "got: {allowed_methods}");
}

// ── Where the tools are published ──────────────────────────────────────────

const UPLOAD_TOOLS: [&str; 2] = ["create_upload_link", "get_upload_status"];

#[tokio::test]
async fn http_transport_publishes_the_upload_tools_when_it_knows_its_public_url() {
    let base_url = spawn_app(offline_config()).await;
    let names = HttpMcp::connect(&base_url, BEARER).await.tool_names().await;
    assert_eq!(names.len(), 46, "got: {names:?}");
    for tool in UPLOAD_TOOLS {
        assert!(names.iter().any(|n| n == tool), "missing {tool}: {names:?}");
    }
}

#[tokio::test]
async fn http_transport_hides_the_upload_tools_without_a_public_url() {
    let config = Config {
        mcp_public_url: None,
        ..offline_config()
    };
    let base_url = spawn_app(config).await;
    let mcp = HttpMcp::connect(&base_url, BEARER).await;
    let names = mcp.tool_names().await;
    assert_eq!(names.len(), 44, "got: {names:?}");
    for tool in UPLOAD_TOOLS {
        assert!(!names.iter().any(|n| n == tool), "{tool} should be hidden");
    }
    let error = mcp.call_err("create_upload_link", json!({})).await;
    assert!(error.contains("tool not found"), "got: {error}");

    // And there is no route to upload to.
    let response = reqwest::Client::new()
        .put(format!("{base_url}/upload/not-a-ticket"))
        .body(fake_pdf(64))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), reqwest::StatusCode::NOT_FOUND);
    assert!(response.text().await.unwrap_or_default().is_empty());
}

#[tokio::test]
async fn read_only_mode_hides_the_upload_tools_and_the_route() {
    let config = Config {
        gramps_readonly: true,
        ..offline_config()
    };
    let base_url = spawn_app(config).await;
    let mcp = HttpMcp::connect(&base_url, BEARER).await;
    let names = mcp.tool_names().await;
    for tool in UPLOAD_TOOLS {
        assert!(!names.iter().any(|n| n == tool), "{tool} should be hidden");
    }
    assert!(names.iter().any(|n| n == "get_media_file"));
    let error = mcp
        .call_err("get_upload_status", json!({"ticket": "x"}))
        .await;
    assert!(error.contains("tool not found"), "got: {error}");

    let response = reqwest::Client::new()
        .put(format!("{base_url}/upload/not-a-ticket"))
        .body(fake_pdf(64))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), reqwest::StatusCode::NOT_FOUND);
    assert!(response.text().await.unwrap_or_default().is_empty());
}

// ── The identity behind a link ─────────────────────────────────────────────

fn fake_jwt(sub: &str) -> String {
    use base64::Engine as _;
    let payload = base64::engine::general_purpose::URL_SAFE_NO_PAD
        .encode(json!({"sub": sub, "exp": 9_999_999_999u64}).to_string());
    format!("eyJhbGciOiJIUzI1NiJ9.{payload}.sig")
}

/// Hands out a token `valid_calls` times, then fails the way an expired OAuth session does.
struct ExpiringSession {
    valid_calls: usize,
    calls: AtomicUsize,
}

#[async_trait::async_trait]
impl TokenSource for ExpiringSession {
    async fn get_token(&self) -> auth::Result<String> {
        if self.calls.fetch_add(1, Ordering::SeqCst) < self.valid_calls {
            Ok(fake_jwt("user-guid-1"))
        } else {
            Err(auth::Error::Failed(
                "OAuth session not found or expired".into(),
            ))
        }
    }
}

#[tokio::test]
async fn link_stops_working_when_the_session_that_created_it_is_gone() {
    let links = UploadLinks::new(&PUBLIC_URL.parse().unwrap(), DEFAULT_LIMIT);
    let guard = RequestGuard::new(vec!["127.0.0.1".to_string()], Vec::new());
    let base_url = spawn(upload::router(links.clone(), guard)).await;

    // Valid while the link is created, gone by the time the upload arrives.
    let session = Arc::new(ExpiringSession {
        valid_calls: 1,
        calls: AtomicUsize::new(0),
    });
    let client = GrampsClient::new(
        "http://127.0.0.1:9".parse().unwrap(),
        session,
        DEFAULT_LIMIT,
        reqwest::Client::new(),
    );
    let link = upload::create_link(&links, client, UploadTarget::default())
        .await
        .expect("creating a link should succeed while the session is valid");

    let (status, body) = put(&local_url(&base_url, &link), fake_pdf(64)).await;
    assert_eq!(status, reqwest::StatusCode::UNAUTHORIZED, "got: {body}");
    let error = body["error"].as_str().unwrap_or_default();
    assert!(
        error.contains("can no longer sign in") && error.contains("create_upload_link"),
        "got: {error}"
    );
}

#[tokio::test]
async fn gramps_web_that_never_answers_does_not_hold_the_upload_forever() {
    // A stand-in for Gramps Web that accepts every request and never answers it.
    let silent = axum::Router::new().fallback(std::future::pending::<reqwest::StatusCode>);
    let gramps_url = spawn(silent).await;

    let links = UploadLinks::new(&PUBLIC_URL.parse().unwrap(), DEFAULT_LIMIT);
    let guard = RequestGuard::new(vec!["127.0.0.1".to_string()], Vec::new());
    let timeouts = Timeouts {
        write: Duration::from_millis(500),
        ..Timeouts::default()
    };
    let base_url = spawn(upload::router_with_timeouts(links.clone(), guard, timeouts)).await;

    let session = Arc::new(ExpiringSession {
        valid_calls: usize::MAX,
        calls: AtomicUsize::new(0),
    });
    let client = GrampsClient::new(
        gramps_url.parse().unwrap(),
        session,
        DEFAULT_LIMIT,
        reqwest::Client::new(),
    );
    let link = upload::create_link(&links, client.clone(), UploadTarget::default())
        .await
        .expect("creating a link needs no answer from Gramps Web");

    let (status, body) = put(&local_url(&base_url, &link), fake_pdf(64)).await;
    assert_eq!(status, reqwest::StatusCode::GATEWAY_TIMEOUT, "got: {body}");
    let error = body["error"].as_str().unwrap_or_default();
    assert!(
        error.contains("did not answer") && error.contains("may or may not have been created"),
        "got: {error}"
    );
    let failed = upload::link_status(&links, &client, link["ticket"].as_str().unwrap())
        .await
        .expect("the ticket should be known");
    assert_eq!(failed["status"], "failed");
    assert_eq!(failed["reason"], body["error"]);
}

/// Signs a Gramps Web user in through the server's own OAuth flow (dynamic registration,
/// login form, PKCE code exchange) and returns the MCP access token.
async fn oauth_sign_in(base_url: &str, prefix: &str, username: &str) -> String {
    use base64::Engine as _;
    let http = reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .unwrap();
    let redirect_uri = "http://localhost:9999/callback";
    let register: Value = http
        .post(format!("{base_url}{prefix}/register"))
        .json(&json!({ "redirect_uris": [redirect_uri] }))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let client_id = register["client_id"].as_str().unwrap();

    let verifier = format!("{username}-verifier-that-is-long-enough-for-pkce-0123456789");
    let challenge = base64::engine::general_purpose::URL_SAFE_NO_PAD
        .encode(Sha256::digest(verifier.as_bytes()));

    let response = http
        .post(format!("{base_url}{prefix}/authorize"))
        .form(&[
            ("client_id", client_id),
            ("redirect_uri", redirect_uri),
            ("state", "teststate"),
            ("code_challenge", &challenge),
            ("code_challenge_method", "S256"),
            ("response_type", "code"),
            ("username", username),
            ("password", common::TEST_PASS),
        ])
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), reqwest::StatusCode::SEE_OTHER);
    let location = response.headers()["location"].to_str().unwrap().to_string();
    let code = location
        .split("code=")
        .nth(1)
        .and_then(|rest| rest.split('&').next())
        .expect("the redirect should carry a code");

    let token: Value = http
        .post(format!("{base_url}{prefix}/token"))
        .form(&[
            ("grant_type", "authorization_code"),
            ("code", code),
            ("redirect_uri", redirect_uri),
            ("code_verifier", &verifier),
        ])
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    token["access_token"]
        .as_str()
        .expect("the token endpoint should return an access token")
        .to_string()
}

#[tokio::test]
async fn oauth_mode_upload_belongs_to_the_user_who_asked_for_the_link() {
    // Two Gramps Web users, each alone in their own tree, signed in to one MCP server.
    let asker = TestFixture::new().await;
    let other = TestFixture::new().await;

    let store_path = std::env::temp_dir().join(format!(
        "upload-link-oauth-test-{}-{}.json",
        std::process::id(),
        asker.username
    ));
    let key = {
        use base64::Engine as _;
        base64::engine::general_purpose::STANDARD.encode([9u8; 32])
    };
    // A public URL with a path, as on a host shared with Gramps Web: the route follows it.
    let config = Config {
        gramps_username: None,
        gramps_password: None,
        mcp_auth_token: None,
        mcp_oauth_enabled: true,
        mcp_oauth_storage_path: store_path.to_string_lossy().into_owned(),
        mcp_oauth_storage_key: Some(key.into()),
        mcp_oauth_public_url: Some("https://gramps.example.com/mcp".parse().unwrap()),
        mcp_public_url: None,
        ..static_config(&asker)
    };
    let base_url = spawn_app(config).await;

    let asker_token = oauth_sign_in(&base_url, "/mcp", &asker.username).await;
    let other_token = oauth_sign_in(&base_url, "/mcp", &other.username).await;
    let asker_mcp = HttpMcp::connect(&base_url, &asker_token).await;
    let other_mcp = HttpMcp::connect(&base_url, &other_token).await;

    let link = asker_mcp
        .call_ok("create_upload_link", json!({"description": "Asker's deed"}))
        .await;
    let ticket = link["ticket"].as_str().unwrap();
    assert_eq!(
        link["url"],
        json!(format!("https://gramps.example.com/mcp/upload/{ticket}"))
    );

    // The other user cannot even learn that the ticket exists.
    let error = other_mcp
        .call_err("get_upload_status", json!({"ticket": ticket}))
        .await;
    assert!(error.contains("unknown ticket"), "got: {error}");

    // The upload carries no token at all: the ticket alone says whose it is.
    let pdf = fake_pdf(1024);
    let (status, uploaded) = put(&local_url(&base_url, &link), pdf.clone()).await;
    assert_eq!(status, reqwest::StatusCode::CREATED, "got: {uploaded}");
    let handle = uploaded["handle"].as_str().unwrap();

    // It landed in the asker's tree, under the asker's identity, and nowhere else.
    let stored = asker_mcp
        .call_ok(
            "get_object",
            json!({"object_type": "media", "handle": handle}),
        )
        .await;
    assert_eq!(stored["desc"], "Asker's deed");
    assert_eq!(stored["checksum"], uploaded["md5"]);
    assert_eq!(media_count(&asker.client).await, 1);
    assert_eq!(media_count(&other.client).await, 0);
    let error = other_mcp
        .call_err(
            "get_object",
            json!({"object_type": "media", "handle": handle}),
        )
        .await;
    assert!(error.contains("not found"), "got: {error}");

    let done = asker_mcp
        .call_ok("get_upload_status", json!({"ticket": ticket}))
        .await;
    assert_eq!(done["status"], "done");
    assert_eq!(done["handle"], json!(handle));

    let _ = std::fs::remove_file(&store_path);
}
