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

//! Per-user identity for the HTTP transport without OAuth (opt-in via
//! `MCP_SYNC_TOKEN_AUTH_ENABLED`): the Bearer token a client sends to `/mcp`
//! is that user's own Gramps Web **sync token**. One middleware exchanges it
//! for a short-lived JWT through `auth::SyncTokenSource` (so via
//! `POST /api/token/sync/`, the same exchange `GRAMPS_SYNC_TOKEN` goes
//! through) and attaches a per-request `GrampsClient` to the request's
//! extensions, exactly where `oauth::identity_middleware` puts its own —
//! `GrampsMcpServer::client_for` reads it back the same way.
//!
//! The server keeps no credential and nothing on disk: Gramps Web is the
//! only judge of a token, and revoking it there is enough.

use std::{
    collections::HashMap,
    sync::Arc,
    time::{Duration, Instant},
};

use axum::{
    extract::{Request, State},
    http::{header, StatusCode},
    middleware::Next,
    response::{IntoResponse, Response},
};
use secrecy::SecretString;
use sha2::{Digest, Sha256};
use tokio::sync::Mutex;
use url::Url;

use crate::{
    auth::{self, SyncTokenSource, TokenSource},
    client::GrampsClient,
};

/// How long a token Gramps Web refused is answered `401` without asking
/// again: `/api/token/sync/` is rate limited (1/second by default), and a
/// client retrying a bad token shouldn't eat that budget for everyone else.
const REJECTED_TTL: Duration = Duration::from_secs(60);

/// Upper bound on remembered refusals, so made-up tokens can't grow the map
/// without limit. Past it, a refused token simply isn't remembered.
const MAX_REJECTED: usize = 1024;

/// SHA-256 of a sync token: what the maps below are keyed by, so the tokens
/// themselves are only ever held by their `SyncTokenSource`.
type TokenDigest = [u8; 32];

pub struct SyncAuthState {
    /// The Gramps Web API base URL.
    api_url: Url,
    http: reqwest::Client,
    max_media_bytes: u64,
    tokens: Mutex<Tokens>,
}

#[derive(Default)]
struct Tokens {
    /// One `SyncTokenSource`, and so one cached JWT, per sync token Gramps
    /// Web accepted. An entry is dropped as soon as an exchange fails.
    sources: HashMap<TokenDigest, Arc<SyncTokenSource>>,
    /// Tokens Gramps Web refused, and until when not to ask again.
    rejected: HashMap<TokenDigest, Instant>,
}

impl SyncAuthState {
    pub fn new(api_url: Url, http: reqwest::Client, max_media_bytes: u64) -> Self {
        Self {
            api_url,
            http,
            max_media_bytes,
            tokens: Mutex::default(),
        }
    }

    /// The token source for this sync token, created on first sight, or
    /// `None` if Gramps Web refused the token less than `REJECTED_TTL` ago.
    ///
    /// Registering the source before the exchange (rather than after it
    /// succeeded) makes concurrent first requests with the same token share
    /// one exchange instead of racing each other into the rate limit.
    async fn source_for(&self, digest: TokenDigest, token: &str) -> Option<Arc<SyncTokenSource>> {
        let mut tokens = self.tokens.lock().await;
        if let Some(until) = tokens.rejected.get(&digest) {
            if Instant::now() < *until {
                return None;
            }
            tokens.rejected.remove(&digest);
        }
        let source = tokens.sources.entry(digest).or_insert_with(|| {
            Arc::new(SyncTokenSource::new(
                self.api_url.clone(),
                SecretString::from(token.to_string()),
                self.http.clone(),
            ))
        });
        Some(source.clone())
    }

    /// Drops the source of a token whose exchange just failed, and, when
    /// Gramps Web itself said no, remembers the refusal for `REJECTED_TTL`.
    async fn forget(&self, digest: TokenDigest, refused: bool) {
        let mut tokens = self.tokens.lock().await;
        tokens.sources.remove(&digest);
        if !refused {
            return;
        }
        let now = Instant::now();
        if tokens.rejected.len() >= MAX_REJECTED {
            tokens.rejected.retain(|_, until| now < *until);
        }
        if tokens.rejected.len() < MAX_REJECTED {
            tokens.rejected.insert(digest, now + REJECTED_TTL);
        }
    }
}

/// Resolves the incoming Bearer token, a Gramps Web sync token, to a
/// per-user `GrampsClient` and attaches it to the request's extensions.
/// Apply this (instead of the static-token middleware) to the `/mcp` route
/// when `MCP_SYNC_TOKEN_AUTH_ENABLED` is set.
///
/// The exchange runs here, before the request reaches the MCP service, so
/// that a token Gramps Web doesn't accept is a plain `401` rather than an
/// MCP session whose every tool call fails.
pub async fn identity_middleware(
    State(state): State<Arc<SyncAuthState>>,
    mut req: Request,
    next: Next,
) -> Response {
    let token = req
        .headers()
        .get(header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.strip_prefix("Bearer "))
        .filter(|v| !v.is_empty())
        .map(str::to_string);

    let Some(token) = token else {
        tracing::warn!("/mcp rejected: no Authorization header");
        return unauthorized();
    };
    let digest: TokenDigest = Sha256::digest(token.as_bytes()).into();

    let Some(source) = state.source_for(digest, &token).await else {
        tracing::debug!("/mcp rejected: sync token refused by Gramps Web moments ago");
        return unauthorized();
    };

    if let Err(e) = source.get_token().await {
        let refused = is_refusal(&e);
        state.forget(digest, refused).await;
        return if refused {
            tracing::warn!("/mcp rejected: Gramps Web refused the sync token: {e}");
            unauthorized()
        } else {
            // Gramps Web is unreachable, rate limiting us, or failing: that
            // says nothing about the token, so don't tell the client its
            // credential is bad.
            tracing::error!("/mcp: sync token exchange failed: {e}");
            (StatusCode::BAD_GATEWAY, "Gramps Web is unavailable").into_response()
        };
    }

    let client = GrampsClient::new(
        state.api_url.clone(),
        source,
        state.max_media_bytes,
        state.http.clone(),
    );
    req.extensions_mut().insert(client);
    next.run(req).await
}

/// Whether a failed exchange is Gramps Web turning the token down (any 4xx
/// except a rate limit), as opposed to Gramps Web being unable to answer.
fn is_refusal(error: &auth::Error) -> bool {
    matches!(
        error,
        auth::Error::Status { status, .. }
            if (400..500).contains(status) && *status != StatusCode::TOO_MANY_REQUESTS.as_u16()
    )
}

fn unauthorized() -> Response {
    (
        StatusCode::UNAUTHORIZED,
        [(header::WWW_AUTHENTICATE, "Bearer")],
        "Unauthorized",
    )
        .into_response()
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::{
        extract::State as AxumState,
        routing::{get, post},
        Json, Router,
    };
    use base64::{engine::general_purpose::URL_SAFE_NO_PAD, Engine as _};
    use std::sync::atomic::{AtomicU16, AtomicUsize, Ordering};

    /// A stand-in for Gramps Web: `/api/token/sync/` knows the sync tokens
    /// `alice-sync` and `bob-sync`, and `/api/whoami` (which the real one
    /// doesn't have) answers with the user the presented JWT was issued to.
    #[derive(Default)]
    struct FakeGramps {
        exchanges: AtomicUsize,
        /// When non-zero, `/api/token/sync/` answers with this status.
        forced_status: AtomicU16,
        /// When set, `alice-sync` is no longer accepted.
        alice_revoked: std::sync::atomic::AtomicBool,
    }

    fn make_jwt(user: &str, exp: i64) -> String {
        let header = URL_SAFE_NO_PAD.encode(r#"{"alg":"HS256","typ":"JWT"}"#);
        let payload = URL_SAFE_NO_PAD.encode(format!(r#"{{"exp":{exp},"sub":"{user}"}}"#));
        format!("{header}.{payload}.sig")
    }

    fn jwt_user(jwt: &str) -> Option<String> {
        let payload = URL_SAFE_NO_PAD.decode(jwt.split('.').nth(1)?).ok()?;
        let json: serde_json::Value = serde_json::from_slice(&payload).ok()?;
        json["sub"].as_str().map(str::to_string)
    }

    async fn token_sync(
        AxumState(fake): AxumState<Arc<FakeGramps>>,
        Json(body): Json<serde_json::Value>,
    ) -> Response {
        fake.exchanges.fetch_add(1, Ordering::SeqCst);
        let forced = fake.forced_status.load(Ordering::SeqCst);
        if forced != 0 {
            return StatusCode::from_u16(forced).unwrap().into_response();
        }
        let user = match body["token"].as_str() {
            Some("alice-sync") if !fake.alice_revoked.load(Ordering::SeqCst) => "alice",
            Some("bob-sync") => "bob",
            _ => return StatusCode::UNAUTHORIZED.into_response(),
        };
        // Already inside the 30 seconds margin of the token cache: every
        // request exchanges again, which is what the revocation test needs.
        let exp = if user == "alice" {
            chrono::Utc::now().timestamp() + 10
        } else {
            9_999_999_999
        };
        Json(serde_json::json!({ "access_token": make_jwt(user, exp) })).into_response()
    }

    async fn api_whoami(headers: axum::http::HeaderMap) -> Response {
        let user = headers
            .get(header::AUTHORIZATION)
            .and_then(|v| v.to_str().ok())
            .and_then(|v| v.strip_prefix("Bearer "))
            .and_then(jwt_user);
        match user {
            Some(user) => Json(serde_json::json!({ "user": user })).into_response(),
            None => StatusCode::UNAUTHORIZED.into_response(),
        }
    }

    /// Starts the fake Gramps Web and, in front of it, a `/whoami` route
    /// behind the middleware that reports which user the attached
    /// `GrampsClient` reaches Gramps Web as.
    async fn start() -> (String, Arc<FakeGramps>) {
        let fake = Arc::new(FakeGramps::default());
        let gramps = Router::new()
            .route("/api/token/sync/", post(token_sync))
            .route("/api/whoami", get(api_whoami))
            .with_state(fake.clone());
        let gramps_url = spawn(gramps).await;

        let state = Arc::new(SyncAuthState::new(
            gramps_url.parse().unwrap(),
            reqwest::Client::new(),
            1024,
        ));
        let app = Router::new()
            .route(
                "/whoami",
                get(|req: Request| async move {
                    let client = req.extensions().get::<GrampsClient>().cloned();
                    match client {
                        Some(client) => whoami(&client).await,
                        None => "no client attached".to_string(),
                    }
                }),
            )
            .route_layer(axum::middleware::from_fn_with_state(
                state,
                identity_middleware,
            ));
        (spawn(app).await, fake)
    }

    /// Asks the fake Gramps Web who the attached client is, through the
    /// client itself: the answer is whoever its JWT was issued to.
    async fn whoami(client: &GrampsClient) -> String {
        match client.get::<serde_json::Value>("/api/whoami").await {
            Ok(body) => body["user"].as_str().unwrap_or("nobody").to_string(),
            Err(e) => format!("gramps call failed: {e}"),
        }
    }

    async fn spawn(app: Router) -> String {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });
        format!("http://{addr}")
    }

    async fn get_whoami(base_url: &str, bearer: Option<&str>) -> (StatusCode, String) {
        let mut req = reqwest::Client::new().get(format!("{base_url}/whoami"));
        if let Some(bearer) = bearer {
            req = req.bearer_auth(bearer);
        }
        let resp = req.send().await.unwrap();
        (resp.status(), resp.text().await.unwrap())
    }

    #[tokio::test]
    async fn each_sync_token_acts_as_its_own_user() {
        let (base_url, _fake) = start().await;

        let (status, body) = get_whoami(&base_url, Some("bob-sync")).await;
        assert_eq!((status, body.as_str()), (StatusCode::OK, "bob"));

        let (status, body) = get_whoami(&base_url, Some("alice-sync")).await;
        assert_eq!((status, body.as_str()), (StatusCode::OK, "alice"));

        // And back: one user's token never resolves to the other's identity.
        let (status, body) = get_whoami(&base_url, Some("bob-sync")).await;
        assert_eq!((status, body.as_str()), (StatusCode::OK, "bob"));
    }

    #[tokio::test]
    async fn exchanged_jwt_is_cached_per_token() {
        let (base_url, fake) = start().await;

        for _ in 0..3 {
            let (status, _) = get_whoami(&base_url, Some("bob-sync")).await;
            assert_eq!(status, StatusCode::OK);
        }
        assert_eq!(fake.exchanges.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn concurrent_first_requests_share_one_exchange() {
        let (base_url, fake) = start().await;

        let mut requests = tokio::task::JoinSet::new();
        for _ in 0..8 {
            let base_url = base_url.clone();
            requests.spawn(async move { get_whoami(&base_url, Some("bob-sync")).await });
        }
        while let Some(result) = requests.join_next().await {
            let (status, body) = result.unwrap();
            assert_eq!((status, body.as_str()), (StatusCode::OK, "bob"));
        }
        assert_eq!(fake.exchanges.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn missing_or_empty_bearer_is_unauthorized_without_asking_gramps() {
        let (base_url, fake) = start().await;

        let (status, _) = get_whoami(&base_url, None).await;
        assert_eq!(status, StatusCode::UNAUTHORIZED);

        let resp = reqwest::Client::new()
            .get(format!("{base_url}/whoami"))
            .header("Authorization", "Bearer ")
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::UNAUTHORIZED);
        assert_eq!(resp.headers()["www-authenticate"], "Bearer");

        assert_eq!(fake.exchanges.load(Ordering::SeqCst), 0);
    }

    #[tokio::test]
    async fn refused_token_is_unauthorized_and_not_asked_again() {
        let (base_url, fake) = start().await;

        for _ in 0..3 {
            let (status, _) = get_whoami(&base_url, Some("not-a-token")).await;
            assert_eq!(status, StatusCode::UNAUTHORIZED);
        }
        assert_eq!(fake.exchanges.load(Ordering::SeqCst), 1);

        // A refusal is remembered per token: a good one still goes through.
        let (status, body) = get_whoami(&base_url, Some("bob-sync")).await;
        assert_eq!((status, body.as_str()), (StatusCode::OK, "bob"));
    }

    #[tokio::test]
    async fn revoked_token_stops_working_at_the_next_exchange() {
        let (base_url, fake) = start().await;

        let (status, body) = get_whoami(&base_url, Some("alice-sync")).await;
        assert_eq!((status, body.as_str()), (StatusCode::OK, "alice"));

        fake.alice_revoked.store(true, Ordering::SeqCst);
        let (status, _) = get_whoami(&base_url, Some("alice-sync")).await;
        assert_eq!(status, StatusCode::UNAUTHORIZED);
    }

    #[tokio::test]
    async fn gramps_failure_is_a_bad_gateway_and_is_not_remembered() {
        for forced in [429u16, 500, 503] {
            let (base_url, fake) = start().await;

            fake.forced_status.store(forced, Ordering::SeqCst);
            let (status, _) = get_whoami(&base_url, Some("bob-sync")).await;
            assert_eq!(status, StatusCode::BAD_GATEWAY, "status {forced}");

            // Gramps Web is back: the very same token works straight away.
            fake.forced_status.store(0, Ordering::SeqCst);
            let (status, body) = get_whoami(&base_url, Some("bob-sync")).await;
            assert_eq!((status, body.as_str()), (StatusCode::OK, "bob"));
        }
    }

    #[tokio::test]
    async fn unreachable_gramps_is_a_bad_gateway() {
        let state = Arc::new(SyncAuthState::new(
            "http://127.0.0.1:9".parse().unwrap(),
            reqwest::Client::new(),
            1024,
        ));
        let app = Router::new()
            .route("/whoami", get(|| async { "reached" }))
            .route_layer(axum::middleware::from_fn_with_state(
                state,
                identity_middleware,
            ));
        let base_url = spawn(app).await;

        let (status, _) = get_whoami(&base_url, Some("bob-sync")).await;
        assert_eq!(status, StatusCode::BAD_GATEWAY);
    }

    #[tokio::test]
    async fn remembered_refusals_are_bounded() {
        let state = SyncAuthState::new(
            "http://gramps.invalid".parse().unwrap(),
            reqwest::Client::new(),
            1024,
        );
        for n in 0..(MAX_REJECTED + 10) {
            let digest: TokenDigest = Sha256::digest(n.to_string().as_bytes()).into();
            state.forget(digest, true).await;
        }
        assert_eq!(state.tokens.lock().await.rejected.len(), MAX_REJECTED);
    }
}
