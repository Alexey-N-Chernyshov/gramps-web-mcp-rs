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

//! `PUT {prefix}/upload/{ticket}`: the HTTP half of one-time upload links.
//! No bearer token here — the ticket in the path is the credential — so the
//! order of operations is the security model: `Host`/`Origin` checks first
//! (same lists as `/mcp`), then the ticket is consumed, and only then is a
//! single byte of the body read, with the size limit enforced as it streams.

use std::{pin::Pin, sync::Arc, time::Duration};

use axum::{
    body::{Body, HttpBody},
    extract::{rejection::PathRejection, Path, Request, State},
    http::{header, HeaderMap, HeaderValue, StatusCode, Uri},
    response::{IntoResponse, Response},
    routing::put,
    Json, Router,
};

use super::{Attempt, BeginError, UploadLinks, TICKET_TTL};
use crate::{
    client::Error,
    models::Handle,
    tools::{get, media},
};

/// How long the route waits on the other end of each of its connections. An
/// upload in flight holds one of the few places the server has (see
/// `MAX_UPLOADING_TOTAL`), so none of these waits may be open-ended.
#[derive(Debug, Clone, Copy)]
pub struct Timeouts {
    /// Longest silence tolerated in the middle of a body: a client that
    /// stops sending loses its place after this long.
    pub idle: Duration,
    /// Longest time for the whole body to arrive, however steadily.
    pub body: Duration,
    /// Longest time for Gramps Web to take the file: the Gramps client has no
    /// timeout of its own.
    pub write: Duration,
}

impl Default for Timeouts {
    fn default() -> Self {
        Self {
            idle: Duration::from_secs(30),
            body: TICKET_TTL,
            write: Duration::from_secs(5 * 60),
        }
    }
}

/// Reading the Gramps ID back is a courtesy after the write: it gets little
/// time, and the answer does without it if Gramps Web is slow.
const READ_BACK_TIMEOUT: Duration = Duration::from_secs(10);

/// Seconds a client is told to wait before retrying when the server has no
/// room for one more upload.
const BUSY_RETRY_AFTER: &str = "5";

/// A duration as an error message says it.
fn spoken(duration: Duration) -> String {
    match duration.as_secs() {
        0 => format!("{} ms", duration.as_millis()),
        secs if secs >= 120 && secs % 60 == 0 => format!("{} minutes", secs / 60),
        secs => format!("{secs} seconds"),
    }
}

/// The `Host` and `Origin` rules of `/mcp`, applied to the upload route:
/// rmcp enforces them inside its own service and doesn't expose the check,
/// so `build_app` hands this the very lists it configured rmcp with.
#[derive(Debug, Clone)]
pub struct RequestGuard {
    /// Host names or `host:port` authorities. Empty allows any host.
    allowed_hosts: Vec<String>,
    /// `MCP_ALLOWED_ORIGINS`, parsed. A request carrying an `Origin` header
    /// that isn't on it is refused; an empty list refuses every `Origin`.
    allowed_origins: Vec<String>,
}

impl RequestGuard {
    pub fn new(allowed_hosts: Vec<String>, allowed_origins: Vec<String>) -> Self {
        Self {
            allowed_hosts,
            allowed_origins,
        }
    }

    fn check(&self, uri: &Uri, headers: &HeaderMap) -> Result<(), (StatusCode, &'static str)> {
        // HTTP/2 carries the host in `:authority`, which lands in the URI.
        let authority = match headers.get(header::HOST) {
            Some(host) => host
                .to_str()
                .ok()
                .and_then(|host| host.parse::<axum::http::uri::Authority>().ok()),
            None => uri.authority().cloned(),
        };
        let Some(authority) = authority else {
            return Err((
                StatusCode::BAD_REQUEST,
                "missing or invalid Host header. The upload link was not used.",
            ));
        };
        if !host_is_allowed(authority.host(), authority.port_u16(), &self.allowed_hosts) {
            tracing::warn!(
                host = %authority,
                "upload rejected: disallowed Host header (possible DNS rebinding attempt)"
            );
            return Err((
                StatusCode::FORBIDDEN,
                "this Host header is not allowed. The upload link was not used.",
            ));
        }

        if let Some(origin) = headers.get(header::ORIGIN) {
            let allowed = origin
                .to_str()
                .is_ok_and(|origin| crate::config::origin_matches(origin, &self.allowed_origins));
            if !allowed {
                tracing::warn!(?origin, "upload rejected: disallowed Origin header");
                return Err((
                    StatusCode::FORBIDDEN,
                    "this Origin header is not allowed: upload links are not for web pages. \
                     The upload link was not used.",
                ));
            }
        }
        Ok(())
    }
}

fn normalize_host(host: &str) -> String {
    host.trim_matches(['[', ']']).to_ascii_lowercase()
}

/// Same matching as rmcp's own allowed-hosts check: host names compare
/// case-insensitively, and an entry without a port allows any port.
fn host_is_allowed(host: &str, port: Option<u16>, allowed_hosts: &[String]) -> bool {
    if allowed_hosts.is_empty() {
        return true;
    }
    let host = normalize_host(host);
    allowed_hosts.iter().any(|allowed| {
        let allowed = allowed.trim();
        match allowed.parse::<axum::http::uri::Authority>() {
            Ok(authority) => {
                normalize_host(authority.host()) == host
                    && authority
                        .port_u16()
                        .is_none_or(|allowed_port| port == Some(allowed_port))
            }
            Err(_) => normalize_host(allowed) == host,
        }
    })
}

/// The request URI as it may be logged: an upload link's ticket is a
/// credential, so everything after `/upload/` is replaced.
pub fn redact_uri(uri: &Uri) -> String {
    const MARKER: &str = "/upload/";
    let path = uri.path();
    match path.find(MARKER) {
        Some(at) => format!("{}<redacted>", &path[..at + MARKER.len()]),
        None => uri.to_string(),
    }
}

struct RouteState {
    links: UploadLinks,
    guard: RequestGuard,
    timeouts: Timeouts,
}

/// The upload route, mounted under the path of the server's public URL (the
/// same way the OAuth routes follow their issuer's path). Merge it next to
/// `/mcp`, outside any bearer-token middleware.
pub fn router(links: UploadLinks, guard: RequestGuard) -> Router {
    router_with_timeouts(links, guard, Timeouts::default())
}

/// Like [`router`] with other waits than [`Timeouts::default`], for tests
/// that need one to run out.
pub fn router_with_timeouts(links: UploadLinks, guard: RequestGuard, timeouts: Timeouts) -> Router {
    let path = format!("{}/upload/{{ticket}}", links.route_prefix());
    Router::new()
        .route(&path, put(upload).fallback(method_not_allowed))
        .with_state(Arc::new(RouteState {
            links,
            guard,
            timeouts,
        }))
}

/// Any method but `PUT` on an upload link. The ticket is not looked at.
async fn method_not_allowed() -> Response {
    let mut response = error_body(
        StatusCode::METHOD_NOT_ALLOWED,
        "an upload link only takes PUT, with the file's raw bytes as the body. The link was \
         not used.",
        None,
    );
    response
        .headers_mut()
        .insert(header::ALLOW, HeaderValue::from_static("PUT"));
    response
}

fn error_body(status: StatusCode, message: &str, handle: Option<&str>) -> Response {
    let mut body = serde_json::json!({ "error": message });
    if let Some(handle) = handle {
        body["handle"] = handle.into();
    }
    (status, Json(body)).into_response()
}

/// Records the failure on the ticket and answers with it. `handle` names the
/// media record that exists despite the failure, if one does.
fn fail(attempt: Attempt, status: StatusCode, reason: String, handle: Option<Handle>) -> Response {
    tracing::warn!(status = status.as_u16(), "upload failed: {reason}");
    let response = error_body(status, &reason, handle.as_deref());
    attempt.failed(reason, handle);
    response
}

/// [`fail`] for an upload refused before anything was sent to Gramps Web.
fn refuse(attempt: Attempt, status: StatusCode, reason: String) -> Response {
    fail(attempt, status, reason, None)
}

fn unknown_link() -> Response {
    error_body(
        StatusCode::NOT_FOUND,
        "unknown upload link. Nothing was written. Call create_upload_link for a new one.",
        None,
    )
}

async fn upload(
    State(state): State<Arc<RouteState>>,
    ticket: Result<Path<String>, PathRejection>,
    request: Request,
) -> Response {
    if let Err((status, message)) = state.guard.check(request.uri(), request.headers()) {
        return error_body(status, message, None);
    }
    // A path segment that doesn't decode to text is no ticket this server issued.
    let Ok(Path(ticket)) = ticket else {
        return unknown_link();
    };

    // Consume the ticket before anything else: of two requests racing on the
    // same link, exactly one gets past this line.
    let attempt = match state.links.begin(&ticket) {
        Ok(attempt) => attempt,
        Err(BeginError::Unknown) => return unknown_link(),
        Err(BeginError::Busy) => {
            let mut response = error_body(
                StatusCode::SERVICE_UNAVAILABLE,
                "the server is receiving as many uploads as it takes at once. This link was \
                 not used and still works: send the same request again in a few seconds.",
                None,
            );
            response.headers_mut().insert(
                header::RETRY_AFTER,
                HeaderValue::from_static(BUSY_RETRY_AFTER),
            );
            return response;
        }
        Err(BeginError::Expired) => {
            return error_body(
                StatusCode::GONE,
                "this upload link has expired. Nothing was written. Call create_upload_link \
                 for a new one.",
                None,
            )
        }
        Err(BeginError::AlreadyUsed) => {
            return error_body(
                StatusCode::CONFLICT,
                "this upload link was already used (a link works once). This request wrote \
                 nothing. Call get_upload_status with its ticket for the result of the first \
                 upload, or create_upload_link for a new link.",
                None,
            )
        }
    };

    let timeouts = state.timeouts;
    let limit = state.links.max_bytes();
    let declared = request
        .headers()
        .get(header::CONTENT_LENGTH)
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.parse::<u64>().ok());
    if let Some(declared) = declared.filter(|declared| *declared > limit) {
        return refuse(
            attempt,
            StatusCode::PAYLOAD_TOO_LARGE,
            too_large(Some(declared), limit),
        );
    }

    // The link acts as whoever asked for it. If that identity is gone (in
    // OAuth mode: the access token the link was created with has expired),
    // say so before the client sends the file rather than after.
    let identity = tokio::time::timeout(timeouts.write, attempt.client.user_id()).await;
    let Ok(identity) = identity else {
        return refuse(
            attempt,
            StatusCode::GATEWAY_TIMEOUT,
            format!(
                "Gramps Web did not answer within {} when asked to confirm the session this \
                 link was created in. Nothing was written. Call create_upload_link again for a \
                 new link.",
                spoken(timeouts.write)
            ),
        );
    };
    match identity {
        Ok(user_id) if user_id == attempt.owner => {}
        Ok(_) => {
            return refuse(
                attempt,
                StatusCode::UNAUTHORIZED,
                "the session this link was created in now belongs to another Gramps user. \
                 Nothing was written. Call create_upload_link again."
                    .to_string(),
            )
        }
        Err(e) => {
            return refuse(
                attempt,
                StatusCode::UNAUTHORIZED,
                format!(
                    "the session this link was created in can no longer sign in to Gramps Web \
                     ({e}). Nothing was written. Call create_upload_link again for a new link."
                ),
            )
        }
    }

    let body = request.into_body();
    let received = tokio::time::timeout(
        timeouts.body,
        read_body(body, limit, declared, timeouts.idle),
    )
    .await;
    let bytes = match received {
        Ok(Ok(bytes)) => bytes,
        Ok(Err(BodyError::TooLarge)) => {
            return refuse(
                attempt,
                StatusCode::PAYLOAD_TOO_LARGE,
                too_large(None, limit),
            )
        }
        Ok(Err(BodyError::Interrupted)) => {
            return refuse(
                attempt,
                StatusCode::BAD_REQUEST,
                "the upload was cut off before the whole file was received. Nothing was \
                 written. Call create_upload_link again for a new link."
                    .to_string(),
            )
        }
        Ok(Err(BodyError::Stalled)) => {
            return refuse(
                attempt,
                StatusCode::REQUEST_TIMEOUT,
                format!(
                    "the upload stalled: nothing arrived for {}. Nothing was written. Call \
                     create_upload_link again for a new link.",
                    spoken(timeouts.idle)
                ),
            )
        }
        Err(_) => {
            return refuse(
                attempt,
                StatusCode::REQUEST_TIMEOUT,
                format!(
                    "the file did not arrive within {}. Nothing was written. Call \
                     create_upload_link again for a new link.",
                    spoken(timeouts.body)
                ),
            )
        }
    };
    if bytes.is_empty() {
        return refuse(
            attempt,
            StatusCode::BAD_REQUEST,
            "the request body is empty: send the file's raw bytes as the PUT body. Nothing was \
             written. Call create_upload_link again for a new link."
                .to_string(),
        );
    }

    // From here the write runs to its end even if the client hangs up: it is
    // a detached task, and its outcome is recorded on the ticket, where
    // get_upload_status finds it when this response never arrives.
    let write = tokio::spawn(store(attempt, bytes, timeouts.write));
    match write.await {
        Ok(response) => response,
        Err(_) => error_body(
            StatusCode::INTERNAL_SERVER_ERROR,
            "the server failed while handling this upload. Call get_upload_status with the \
             link's ticket before uploading the file again.",
            None,
        ),
    }
}

fn too_large(declared: Option<u64>, limit: u64) -> String {
    let size = match declared {
        Some(declared) => format!("the file is {declared} bytes"),
        None => "the file is larger than the limit".to_string(),
    };
    format!(
        "{size}, and this server accepts at most {limit} bytes (MCP_MAX_MEDIA_BYTES). Nothing \
         was written. A smaller file needs a new link from create_upload_link."
    )
}

#[derive(Debug, PartialEq)]
enum BodyError {
    TooLarge,
    Interrupted,
    /// Nothing arrived for the idle timeout.
    Stalled,
}

/// Reads the body frame by frame, giving up as soon as it outgrows `limit`:
/// `Content-Length` is only a hint (it can be absent, with chunked encoding),
/// so the count that matters is the bytes that actually arrive. Also gives up
/// when the client goes silent for `idle`: a connection that promised a file
/// and then sends nothing must not keep its place.
async fn read_body(
    mut body: Body,
    limit: u64,
    declared: Option<u64>,
    idle: Duration,
) -> Result<Vec<u8>, BodyError> {
    let capacity = declared.unwrap_or(0).min(limit);
    let mut bytes = Vec::with_capacity(usize::try_from(capacity).unwrap_or(0));
    loop {
        let next = std::future::poll_fn(|cx| Pin::new(&mut body).poll_frame(cx));
        let frame = match tokio::time::timeout(idle, next).await {
            Ok(Some(frame)) => frame,
            Ok(None) => break,
            Err(_) => return Err(BodyError::Stalled),
        };
        let frame = frame.map_err(|_| BodyError::Interrupted)?;
        if let Ok(data) = frame.into_data() {
            if (bytes.len() + data.len()) as u64 > limit {
                return Err(BodyError::TooLarge);
            }
            bytes.extend_from_slice(&data);
        }
    }
    Ok(bytes)
}

/// Types whose files always start with a signature that sniffing knows.
/// Content that carries one of these labels and no signature is not that kind
/// of file.
const TYPES_WITH_A_SIGNATURE: &[&str] = &[
    "image/jpeg",
    "image/png",
    "image/gif",
    "image/webp",
    "image/tiff",
    "image/bmp",
    "application/pdf",
];

const UTF8_BOM: &[u8] = &[0xEF, 0xBB, 0xBF];

fn normalize_mime(mime: &str) -> String {
    mime.split(';')
        .next()
        .unwrap_or(mime)
        .trim()
        .to_ascii_lowercase()
}

/// Refuses what `media::resolve_mime` lets through and an upload should not:
/// it takes the declared type's word for content it cannot identify, so an
/// error message saved as `scan.pdf` (or a web page behind a byte order mark,
/// which sniffing does not look past) would be stored as a PDF. Returns the
/// type to declare to `resolve_mime`, which still does the cross-check of
/// content it recognizes.
fn vet_declared_mime(bytes: &[u8], declared: Option<&str>) -> Result<Option<String>, String> {
    if infer::get(bytes).is_some() {
        return Ok(declared.map(str::to_string));
    }
    let label = declared.map(normalize_mime);
    let after_bom = bytes.strip_prefix(UTF8_BOM).unwrap_or(bytes);
    if after_bom.len() < bytes.len() && infer::text::is_html(after_bom) {
        return match label.as_deref() {
            None | Some("text/html") => Ok(Some("text/html".to_string())),
            Some(label) => Err(format!(
                "declared MIME type \"{label}\" does not match the file's actual content, which \
                 looks like \"text/html\""
            )),
        };
    }
    match label {
        Some(label) if TYPES_WITH_A_SIGNATURE.contains(&label.as_str()) => Err(format!(
            "declared MIME type \"{label}\" does not match the file's actual content, which has \
             no \"{label}\" signature (it looks like text, or an error message saved under the \
             file's name)"
        )),
        _ => Ok(declared.map(str::to_string)),
    }
}

/// Writes the received bytes to Gramps Web as the user the link belongs to,
/// records the outcome on the ticket, and builds the HTTP response.
async fn store(mut attempt: Attempt, bytes: Vec<u8>, write_timeout: Duration) -> Response {
    let client = attempt.client.clone();
    let target = attempt.target.clone();

    // Checked here although the media functions check it again, so that a
    // mislabeled file is refused with a plain "nothing was written".
    let mime = vet_declared_mime(&bytes, target.mime.as_deref()).and_then(|declared| {
        media::resolve_mime(&bytes, declared.as_deref()).map_err(|e| e.to_string())
    });
    let mime = match mime {
        Ok(mime) => mime,
        Err(e) => {
            return refuse(
                attempt,
                StatusCode::UNPROCESSABLE_ENTITY,
                format!(
                    "{e}. Nothing was written. Call create_upload_link again with the right \
                     mime (or none, to have it detected)."
                ),
            )
        }
    };
    let size_bytes = bytes.len() as u64;
    let md5 = media::compute_md5_hex(&bytes);
    let sha256 = media::compute_sha256_hex(&bytes);

    // Gramps Web gets a bounded time for the write: while it runs, this upload
    // holds one of the server's few places.
    attempt.writing = true;
    let (handle, created) = match &target.replace_handle {
        Some(handle) => {
            let replaced = tokio::time::timeout(
                write_timeout,
                media::replace_media_file(&client, handle, bytes, Some(&mime), None, None),
            )
            .await;
            let unconfirmed = format!(
                "The file of media {handle} was not confirmed replaced: read its checksum with \
                 get_object to see which file it holds now (the upload's MD5 is {md5}), then \
                 call create_upload_link again to retry."
            );
            match replaced {
                Ok(Ok(_)) => {}
                Ok(Err(e)) => {
                    let reason = format!("{}. {unconfirmed}", e.source);
                    return fail_write(attempt, &e.source, reason, None);
                }
                Err(_) => {
                    let reason = format!(
                        "Gramps Web did not answer within {}. {unconfirmed}",
                        spoken(write_timeout)
                    );
                    return fail(attempt, StatusCode::GATEWAY_TIMEOUT, reason, None);
                }
            }
            (handle.clone(), false)
        }
        None => {
            let stored = tokio::time::timeout(
                write_timeout,
                media::create_media_from_bytes(
                    &client,
                    bytes,
                    target.description.as_deref(),
                    Some(&mime),
                    target.is_private,
                ),
            )
            .await;
            match stored {
                Ok(Ok(handle)) => (handle, true),
                Ok(Err(e)) => {
                    let reason = match &e.handle {
                        Some(handle) => format!(
                            "the file was stored as media {handle}, but its description, MIME \
                             type or privacy could not be set: {}. Do not upload it again: call \
                             update_media with this handle to set them.",
                            e.source
                        ),
                        None => format!(
                            "{}. No media was created. Call create_upload_link again to retry.",
                            e.source
                        ),
                    };
                    return fail_write(attempt, &e.source, reason, e.handle.clone());
                }
                Err(_) => {
                    let reason = format!(
                        "Gramps Web did not answer within {}, so the media may or may not have \
                         been created. Look for it (list_objects on media, newest first; its \
                         checksum would be {md5}) before uploading the file again with a new \
                         link.",
                        spoken(write_timeout)
                    );
                    return fail(attempt, StatusCode::GATEWAY_TIMEOUT, reason, None);
                }
            }
        }
    };

    // The write is done; a failure to read the Gramps ID back must not turn
    // it into an error.
    let keys = ["gramps_id".to_string()];
    let read_back = get::get_object_by_handle(
        &client,
        "media",
        &handle,
        get::ReadOptions {
            keys: Some(&keys),
            ..Default::default()
        },
    );
    let gramps_id = tokio::time::timeout(READ_BACK_TIMEOUT, read_back)
        .await
        .ok()
        .and_then(Result::ok)
        .and_then(|object| object["gramps_id"].as_str().map(str::to_string));

    let result = serde_json::json!({
        "handle": handle,
        "gramps_id": gramps_id,
        "mime": mime,
        "size_bytes": size_bytes,
        "md5": md5,
        "sha256": sha256,
    });
    tracing::info!(%handle, size_bytes, created, "upload link: media file stored");
    attempt.done(result.clone());
    let status = if created {
        StatusCode::CREATED
    } else {
        StatusCode::OK
    };
    (status, Json(result)).into_response()
}

fn fail_write(
    attempt: Attempt,
    source: &Error,
    reason: String,
    handle: Option<Handle>,
) -> Response {
    let status = match source {
        Error::Validation(_) => StatusCode::UNPROCESSABLE_ENTITY,
        Error::Auth(_) => StatusCode::UNAUTHORIZED,
        _ => StatusCode::BAD_GATEWAY,
    };
    fail(attempt, status, reason, handle)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn guard(hosts: &[&str], origins: &[&str]) -> RequestGuard {
        RequestGuard::new(
            hosts.iter().map(|h| h.to_string()).collect(),
            origins.iter().map(|o| o.to_string()).collect(),
        )
    }

    fn headers(pairs: &[(header::HeaderName, &str)]) -> HeaderMap {
        let mut map = HeaderMap::new();
        for (name, value) in pairs {
            map.insert(name.clone(), value.parse().unwrap());
        }
        map
    }

    fn check(guard: &RequestGuard, pairs: &[(header::HeaderName, &str)]) -> Option<StatusCode> {
        let uri: Uri = "/upload/abc".parse().unwrap();
        guard
            .check(&uri, &headers(pairs))
            .err()
            .map(|(status, _)| status)
    }

    #[test]
    fn guard_allows_listed_host_with_any_port_when_entry_has_none() {
        let guard = guard(&["mcp.example.com", "localhost"], &[]);
        assert_eq!(check(&guard, &[(header::HOST, "mcp.example.com")]), None);
        assert_eq!(
            check(&guard, &[(header::HOST, "MCP.Example.com:8443")]),
            None
        );
        assert_eq!(check(&guard, &[(header::HOST, "localhost:3000")]), None);
    }

    #[test]
    fn guard_matches_the_port_when_the_entry_names_one() {
        let guard = guard(&["mcp.example.com:8443"], &[]);
        assert_eq!(
            check(&guard, &[(header::HOST, "mcp.example.com:8443")]),
            None
        );
        assert_eq!(
            check(&guard, &[(header::HOST, "mcp.example.com")]),
            Some(StatusCode::FORBIDDEN)
        );
        assert_eq!(
            check(&guard, &[(header::HOST, "mcp.example.com:9000")]),
            Some(StatusCode::FORBIDDEN)
        );
    }

    #[test]
    fn guard_rejects_unlisted_and_missing_hosts() {
        let guard = guard(&["localhost", "127.0.0.1", "::1"], &[]);
        assert_eq!(
            check(&guard, &[(header::HOST, "evil.example")]),
            Some(StatusCode::FORBIDDEN)
        );
        assert_eq!(check(&guard, &[]), Some(StatusCode::BAD_REQUEST));
        assert_eq!(check(&guard, &[(header::HOST, "[::1]:3000")]), None);
    }

    #[test]
    fn guard_rejects_any_origin_unless_listed() {
        let closed = guard(&["localhost"], &[]);
        assert_eq!(
            check(
                &closed,
                &[
                    (header::HOST, "localhost"),
                    (header::ORIGIN, "https://app.example.com")
                ]
            ),
            Some(StatusCode::FORBIDDEN)
        );

        let open = guard(&["localhost"], &["https://app.example.com"]);
        assert_eq!(
            check(
                &open,
                &[
                    (header::HOST, "localhost"),
                    (header::ORIGIN, "https://app.example.com")
                ]
            ),
            None
        );
        assert_eq!(
            check(
                &open,
                &[
                    (header::HOST, "localhost"),
                    (header::ORIGIN, "https://evil.example")
                ]
            ),
            Some(StatusCode::FORBIDDEN)
        );
    }

    #[test]
    fn redact_uri_hides_the_ticket_and_nothing_else() {
        let uri: Uri = "/upload/SECRET-ticket".parse().unwrap();
        assert_eq!(redact_uri(&uri), "/upload/<redacted>");

        let nested: Uri = "/mcp/upload/SECRET-ticket?x=SECRET".parse().unwrap();
        assert_eq!(redact_uri(&nested), "/mcp/upload/<redacted>");

        let other: Uri = "/mcp?session=1".parse().unwrap();
        assert_eq!(redact_uri(&other), "/mcp?session=1");
    }

    const IDLE: Duration = Duration::from_secs(5);

    #[test]
    fn signed_type_without_its_signature_is_refused() {
        let not_the_file: &[&[u8]] = &[
            b"{\"error\": \"file not found\"}",
            b"<center><h1>403 Forbidden</h1></center>",
            b"The document you asked for is not available.",
        ];
        for bytes in not_the_file {
            for label in ["application/pdf", "image/jpeg", "Image/PNG; charset=binary"] {
                let err = vet_declared_mime(bytes, Some(label)).unwrap_err();
                assert!(err.contains("signature"), "got: {err}");
            }
            // A type with no signature of its own keeps the caller's word, and so does
            // an upload that declares nothing.
            assert_eq!(
                vet_declared_mime(bytes, Some("text/plain")),
                Ok(Some("text/plain".to_string()))
            );
            assert_eq!(vet_declared_mime(bytes, None), Ok(None));
        }
    }

    #[test]
    fn web_page_behind_a_byte_order_mark_is_still_a_web_page() {
        let page = b"\xEF\xBB\xBF<!DOCTYPE html><html><body>Sign in</body></html>";
        let err = vet_declared_mime(page, Some("application/pdf")).unwrap_err();
        assert!(err.contains("text/html"), "got: {err}");
        let err = vet_declared_mime(page, Some("text/plain")).unwrap_err();
        assert!(err.contains("text/html"), "got: {err}");
        assert_eq!(
            vet_declared_mime(page, Some("text/html")),
            Ok(Some("text/html".to_string()))
        );
        assert_eq!(
            vet_declared_mime(page, None),
            Ok(Some("text/html".to_string()))
        );
    }

    #[test]
    fn recognized_content_is_left_to_resolve_mime() {
        let pdf = b"%PDF-1.4\n1 0 obj";
        assert_eq!(
            vet_declared_mime(pdf, Some("application/pdf")),
            Ok(Some("application/pdf".to_string()))
        );
        // A mismatch between two recognized types is resolve_mime's to refuse.
        assert_eq!(
            vet_declared_mime(pdf, Some("image/jpeg")),
            Ok(Some("image/jpeg".to_string()))
        );
        assert!(media::resolve_mime(pdf, Some("image/jpeg")).is_err());
    }

    #[test]
    fn durations_are_spoken_in_their_natural_unit() {
        assert_eq!(spoken(Duration::from_millis(300)), "300 ms");
        assert_eq!(spoken(Duration::from_secs(30)), "30 seconds");
        assert_eq!(spoken(Duration::from_secs(300)), "5 minutes");
        assert_eq!(spoken(Duration::from_secs(600)), "10 minutes");
    }

    #[tokio::test]
    async fn read_body_accepts_a_body_up_to_the_limit() {
        let bytes = read_body(Body::from(vec![7u8; 16]), 16, Some(16), IDLE)
            .await
            .unwrap();
        assert_eq!(bytes, vec![7u8; 16]);
    }

    #[tokio::test]
    async fn read_body_stops_at_the_limit_whatever_content_length_said() {
        // A declared length under the limit must not let a longer body through.
        let result = read_body(Body::from(vec![7u8; 17]), 16, Some(4), IDLE).await;
        assert_eq!(result, Err(BodyError::TooLarge));
        let result = read_body(Body::from(vec![7u8; 17]), 16, None, IDLE).await;
        assert_eq!(result, Err(BodyError::TooLarge));
    }
}
