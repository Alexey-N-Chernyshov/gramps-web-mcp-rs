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

//! A pass-through HTTP proxy to put in front of the real Gramps Web, for tests about
//! concurrent writes: it lets a second writer act at one exact point of a tool call — after
//! Gramps Web answered the tool's read, before the tool gets that answer — with no sleep and
//! no race. Everything else (headers, compression, ETags, status codes, bodies) goes through
//! untouched, so the tool under test still talks to the real API.

use std::{
    future::Future,
    sync::{
        atomic::{AtomicUsize, Ordering},
        Arc,
    },
};

use axum::{body::Body, extract::Request, response::Response};

/// Starts a proxy to `upstream` and returns its base URL.
///
/// Each time it has forwarded a `GET` of exactly `path` (no query string), and before it
/// hands Gramps Web's response back, it awaits `write(n)`, `n` counting those GETs from 1.
/// What `write` changes in the tree is therefore a write that slipped in between the read
/// and the write of whoever sent that GET.
pub async fn interleave<F, Fut>(upstream: &str, path: String, write: F) -> String
where
    F: Fn(usize) -> Fut + Send + Sync + 'static,
    Fut: Future<Output = ()> + Send + 'static,
{
    // No automatic decompression: bodies travel as Gramps Web encoded them, along with the
    // Content-Encoding header and the ETag that goes with it.
    let http = reqwest::Client::builder()
        .no_gzip()
        .no_brotli()
        .no_zstd()
        .build()
        .expect("failed to build the proxy's HTTP client");
    let upstream = upstream.to_string();
    let write = Arc::new(write);
    let seen = Arc::new(AtomicUsize::new(0));

    let app = axum::Router::new().fallback(move |request: Request| {
        let (http, upstream, path) = (http.clone(), upstream.clone(), path.clone());
        let (write, seen) = (write.clone(), seen.clone());
        async move {
            let watched = request.method() == http::Method::GET
                && request.uri().path() == path
                && request.uri().query().is_none();
            let response = forward(&http, &upstream, request).await;
            if watched {
                write(seen.fetch_add(1, Ordering::SeqCst) + 1).await;
            }
            response
        }
    });

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("failed to bind the proxy's listener");
    let addr = listener
        .local_addr()
        .expect("the proxy's listener should have an address");
    tokio::spawn(async move {
        axum::serve(listener, app)
            .await
            .expect("the proxy stopped unexpectedly");
    });
    format!("http://{addr}")
}

/// Sends `request` to `upstream` and returns its response, both as they are.
async fn forward(http: &reqwest::Client, upstream: &str, request: Request) -> Response {
    let (parts, body) = request.into_parts();
    let path_and_query = parts
        .uri
        .path_and_query()
        .map(|p| p.as_str())
        .unwrap_or("/");
    let body = axum::body::to_bytes(body, usize::MAX)
        .await
        .expect("failed to read the request body");
    let mut headers = parts.headers;
    headers.remove(http::header::HOST);

    let upstream_response = http
        .request(parts.method, format!("{upstream}{path_and_query}"))
        .headers(headers)
        .body(body)
        .send()
        .await
        .expect("failed to reach Gramps Web through the proxy");

    let mut response = Response::builder().status(upstream_response.status());
    for (name, value) in upstream_response.headers() {
        // The body is re-framed on the way out.
        if name != http::header::TRANSFER_ENCODING && name != http::header::CONNECTION {
            response = response.header(name, value);
        }
    }
    let body = upstream_response
        .bytes()
        .await
        .expect("failed to read Gramps Web's response body");
    response
        .body(Body::from(body))
        .expect("failed to build the proxied response")
}
