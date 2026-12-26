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

//! Sync token auth (`MCP_SYNC_TOKEN_AUTH_ENABLED`) against a real Gramps Web:
//! the Bearer token sent to `/mcp` is a user's own sync token, and decides
//! which Gramps identity the request runs as. The middleware's own corner
//! cases (caching, refusals, Gramps Web being down) are unit tested next to
//! it in `src/sync_auth.rs`; here the whole app is built with `build_app`
//! and driven over HTTP the way an MCP client would.

#[path = "support/helpers.rs"]
mod common;

use gramps_web_mcp_rs::{
    app::build_app,
    config::{Config, TransportMode},
    models::person::CreatePersonRequest,
    tools::create,
};

fn config_for(base_url: &str) -> Config {
    Config {
        gramps_api_url: base_url.parse().expect("test URL should be valid"),
        gramps_username: None,
        gramps_password: None,
        gramps_sync_token: None,
        gramps_readonly: false,
        mcp_transport: TransportMode::Http,
        mcp_http_host: "127.0.0.1".to_string(),
        mcp_http_port: 0,
        mcp_auth_token: None,
        mcp_allowed_hosts: None,
        mcp_allowed_origins: None,
        mcp_keep_alive: 300,
        mcp_max_media_bytes: 50 * 1024 * 1024,
        mcp_oauth_enabled: false,
        mcp_oauth_storage_path: "/tmp/unused-sync-token-auth-tests.json".to_string(),
        mcp_oauth_storage_key: None,
        mcp_oauth_public_url: None,
        mcp_sync_token_auth_enabled: true,
    }
}

async fn start_app(base_url: &str) -> String {
    let app = build_app(config_for(base_url))
        .await
        .expect("sync token auth config should build a valid app");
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
    format!("http://{addr}/mcp")
}

/// A bare-bones MCP client over Streamable HTTP: just enough JSON-RPC to
/// open a session and call a tool, with the Bearer token of our choosing on
/// every request.
struct McpSession {
    http: reqwest::Client,
    url: String,
    session_id: String,
}

impl McpSession {
    async fn open(url: &str, bearer: &str) -> Self {
        let http = reqwest::Client::new();
        let resp = post(
            &http,
            url,
            bearer,
            None,
            serde_json::json!({
                "jsonrpc": "2.0",
                "id": 0,
                "method": "initialize",
                "params": {
                    "protocolVersion": "2025-06-18",
                    "capabilities": {},
                    "clientInfo": { "name": "sync-token-auth-tests", "version": "0" },
                },
            }),
        )
        .await;
        assert!(
            resp.status().is_success(),
            "initialize failed: {}",
            resp.status()
        );
        let session_id = resp
            .headers()
            .get("mcp-session-id")
            .expect("initialize should answer with a session id")
            .to_str()
            .expect("session id should be a plain header value")
            .to_string();

        let resp = post(
            &http,
            url,
            bearer,
            Some(&session_id),
            serde_json::json!({ "jsonrpc": "2.0", "method": "notifications/initialized" }),
        )
        .await;
        assert!(
            resp.status().is_success(),
            "initialized notification failed: {}",
            resp.status()
        );

        Self {
            http,
            url: url.to_string(),
            session_id,
        }
    }

    /// Calls `get_tree_info` with this session's id but the given Bearer
    /// token, and returns how many people the answering tree holds.
    async fn people_count(&self, bearer: &str) -> u64 {
        let resp = post(
            &self.http,
            &self.url,
            bearer,
            Some(&self.session_id),
            serde_json::json!({
                "jsonrpc": "2.0",
                "id": 1,
                "method": "tools/call",
                "params": { "name": "get_tree_info", "arguments": {} },
            }),
        )
        .await;
        assert!(
            resp.status().is_success(),
            "tools/call failed: {}",
            resp.status()
        );
        let raw = resp.text().await.expect("tools/call should answer");
        // The answer comes as a server-sent event stream: the JSON-RPC
        // response is the one `data:` line that carries an object.
        let body: serde_json::Value = raw
            .lines()
            .filter_map(|line| line.strip_prefix("data: "))
            .find_map(|data| serde_json::from_str(data).ok())
            .unwrap_or_else(|| panic!("expected a JSON-RPC response, got: {raw}"));
        let text = body["result"]["content"][0]["text"]
            .as_str()
            .unwrap_or_else(|| panic!("expected a text result, got: {body}"));
        let info: serde_json::Value =
            serde_json::from_str(text).expect("get_tree_info should return JSON");
        info["object_counts"]["people"]
            .as_u64()
            .unwrap_or_else(|| panic!("expected object_counts.people, got: {info}"))
    }
}

async fn post(
    http: &reqwest::Client,
    url: &str,
    bearer: &str,
    session_id: Option<&str>,
    body: serde_json::Value,
) -> reqwest::Response {
    let mut req = http
        .post(url)
        .header("Accept", "application/json, text/event-stream")
        .bearer_auth(bearer)
        .json(&body);
    if let Some(session_id) = session_id {
        req = req.header("Mcp-Session-Id", session_id);
    }
    req.send().await.expect("POST /mcp should get an answer")
}

async fn add_person(fixture: &common::TestFixture) {
    create::create_person(&fixture.client, CreatePersonRequest::default())
        .await
        .expect("creating a person in the fixture's tree should succeed");
}

#[tokio::test]
async fn each_sync_token_reaches_its_own_tree() {
    // Two users, each alone in a tree of their own: one person in the
    // first tree, two in the second.
    let alice = common::TestFixture::new().await;
    let bob = common::TestFixture::new().await;
    add_person(&alice).await;
    add_person(&bob).await;
    add_person(&bob).await;
    let alice_token = alice.create_sync_token().await;
    let bob_token = bob.create_sync_token().await;

    let url = start_app(&alice.base_url).await;

    let alice_session = McpSession::open(&url, &alice_token).await;
    let bob_session = McpSession::open(&url, &bob_token).await;
    assert_eq!(alice_session.people_count(&alice_token).await, 1);
    assert_eq!(bob_session.people_count(&bob_token).await, 2);

    // The identity comes from the token of each request, not from whoever
    // opened the session: a session id alone gives no access to its opener's
    // tree.
    assert_eq!(alice_session.people_count(&bob_token).await, 2);
}

#[tokio::test]
async fn unknown_or_missing_sync_token_is_unauthorized() {
    let fixture = common::TestFixture::new().await;
    let url = start_app(&fixture.base_url).await;
    let http = reqwest::Client::new();
    let initialize = serde_json::json!({
        "jsonrpc": "2.0",
        "id": 0,
        "method": "initialize",
        "params": {
            "protocolVersion": "2025-06-18",
            "capabilities": {},
            "clientInfo": { "name": "sync-token-auth-tests", "version": "0" },
        },
    });

    let resp = post(&http, &url, "not-a-sync-token", None, initialize.clone()).await;
    assert_eq!(resp.status(), reqwest::StatusCode::UNAUTHORIZED);
    assert_eq!(resp.headers()["www-authenticate"], "Bearer");

    let resp = http
        .post(&url)
        .header("Accept", "application/json, text/event-stream")
        .json(&initialize)
        .send()
        .await
        .expect("POST /mcp should get an answer");
    assert_eq!(resp.status(), reqwest::StatusCode::UNAUTHORIZED);

    // A JWT is not a sync token: what a user's browser session holds doesn't
    // open the door either.
    let jwt = fixture_jwt(&fixture).await;
    let resp = post(&http, &url, &jwt, None, initialize).await;
    assert_eq!(resp.status(), reqwest::StatusCode::UNAUTHORIZED);
}

async fn fixture_jwt(fixture: &common::TestFixture) -> String {
    let body: serde_json::Value = reqwest::Client::new()
        .post(format!("{}/api/token/", fixture.base_url))
        .json(&serde_json::json!({
            "username": fixture.username,
            "password": common::TEST_PASS,
        }))
        .send()
        .await
        .expect("tree user login should get an answer")
        .json()
        .await
        .expect("tree user login should answer JSON");
    body["access_token"]
        .as_str()
        .expect("no access_token in tree user login response")
        .to_string()
}

#[tokio::test]
async fn revoked_sync_token_is_refused_once_its_jwt_is_gone() {
    let fixture = common::TestFixture::new().await;
    let token = fixture.create_sync_token().await;
    let jwt = fixture_jwt(&fixture).await;
    let http = reqwest::Client::new();

    // Revoke the token before this server ever saw it: there is no cached
    // JWT to keep it alive, so the very first exchange is refused.
    let tokens: serde_json::Value = http
        .get(format!(
            "{}/api/users/-/access-tokens/sync/tokens/",
            fixture.base_url
        ))
        .bearer_auth(&jwt)
        .send()
        .await
        .expect("listing sync tokens should get an answer")
        .json()
        .await
        .expect("listing sync tokens should answer JSON");
    let token_id = &tokens[0]["id"];
    let resp = http
        .delete(format!(
            "{}/api/users/-/access-tokens/sync/tokens/{}/",
            fixture.base_url,
            token_id
                .as_u64()
                .map(|id| id.to_string())
                .unwrap_or_else(|| {
                    token_id
                        .as_str()
                        .unwrap_or_else(|| panic!("expected a token id, got: {tokens}"))
                        .to_string()
                })
        ))
        .bearer_auth(&jwt)
        .send()
        .await
        .expect("revoking a sync token should get an answer");
    assert!(
        resp.status().is_success(),
        "sync token revocation failed: {}",
        resp.status()
    );

    let url = start_app(&fixture.base_url).await;
    let resp = post(
        &http,
        &url,
        &token,
        None,
        serde_json::json!({
            "jsonrpc": "2.0",
            "id": 0,
            "method": "initialize",
            "params": {
                "protocolVersion": "2025-06-18",
                "capabilities": {},
                "clientInfo": { "name": "sync-token-auth-tests", "version": "0" },
            },
        }),
    )
    .await;
    assert_eq!(resp.status(), reqwest::StatusCode::UNAUTHORIZED);
}
