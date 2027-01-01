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

use std::sync::Arc;

use serde::de::DeserializeOwned;
use sha2::{Digest, Sha256};
use url::Url;

use crate::auth::TokenSource;

#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error(transparent)]
    Auth(#[from] crate::auth::Error),
    #[error("API error {status}: {body}")]
    Api { status: u16, body: String },
    #[error("not found: {0}")]
    NotFound(String),
    #[error(transparent)]
    Http(#[from] reqwest::Error),
    #[error("parse error: {0}")]
    Parse(String),
    #[error("invalid input: {0}")]
    Validation(String),
    /// A write given up because another writer changed the object in the meantime. Nothing
    /// was written.
    #[error("conflict: {0}")]
    Conflict(String),
    /// A family and a person that disagree about each other, as found by `add_link` or
    /// `remove_link` on reading both again. The message says what the call wrote.
    #[error("broken link: {0}")]
    BrokenLink(String),
    /// A write by `add_link` or `remove_link` that was sent and could not be read back.
    /// The message says what is known; the link may or may not be stored.
    #[error("outcome unknown: {0}")]
    Unconfirmed(String),
}

impl Error {
    /// Whether this is Gramps Web's 412 answer to a PUT whose `If-Match` no longer matches
    /// the object.
    pub fn is_precondition_failed(&self) -> bool {
        matches!(self, Error::Api { status: 412, .. })
    }
}

pub type Result<T> = std::result::Result<T, Error>;

/// Low-level HTTP client for the Gramps Web REST API.
#[derive(Clone)]
pub struct GrampsClient {
    base_url: String,
    http: reqwest::Client,
    auth: Arc<dyn TokenSource>,
    max_media_bytes: u64,
}

impl GrampsClient {
    pub fn new(
        api_url: Url,
        auth: Arc<dyn TokenSource>,
        max_media_bytes: u64,
        http: reqwest::Client,
    ) -> Self {
        Self {
            base_url: api_url.as_str().trim_end_matches('/').to_string(),
            http,
            auth,
            max_media_bytes,
        }
    }

    pub fn http_client(&self) -> &reqwest::Client {
        &self.http
    }

    pub fn max_media_bytes(&self) -> u64 {
        self.max_media_bytes
    }

    fn url(&self, path: &str) -> String {
        format!("{}{}", self.base_url, path)
    }

    async fn bearer(&self) -> Result<String> {
        Ok(self.auth.get_token().await?)
    }

    /// GET /api/{path} and deserialise the response body.
    pub async fn get<T: DeserializeOwned>(&self, path: &str) -> Result<T> {
        tracing::debug!("GET {path}");
        let token = self.bearer().await?;
        let resp = self
            .http
            .get(self.url(path))
            .header("Authorization", format!("Bearer {token}"))
            .send()
            .await?;
        self.parse(resp).await
    }

    /// GET /api/{path} like [`get`](Self::get), also returning the object's ETag (unquoted)
    /// for a later [`put_if_match`](Self::put_if_match).
    ///
    /// Only a bare `/api/{type}/{handle}` gets one. The ETag is `None` when `path` has a
    /// query string (`keys`, `extend`, `strip`, ...: Gramps Web then tags the response, not
    /// the stored object), when the response carries none, and when it carries one that
    /// Gramps Web's PUT would never accept: a weak one, or the hash of the response body
    /// that gramps-web-api sends before 3.26.
    pub async fn get_with_etag<T: DeserializeOwned>(
        &self,
        path: &str,
    ) -> Result<(T, Option<String>)> {
        tracing::debug!("GET {path}");
        let token = self.bearer().await?;
        let resp = self
            .http
            .get(self.url(path))
            .header("Authorization", format!("Bearer {token}"))
            .send()
            .await?;
        let header = resp
            .headers()
            .get(reqwest::header::ETAG)
            .and_then(|v| v.to_str().ok())
            .map(str::to_owned);
        let (status, body) = Self::read_body(resp).await?;
        let etag = header
            .as_deref()
            .and_then(|header| if_match_etag(path, header, &body));
        if let (Some(header), None) = (&header, &etag) {
            tracing::debug!("GET {path}: ETag {header} is not usable as If-Match");
        }
        Ok((Self::decode(status, &body)?, etag))
    }

    /// POST /api/{path} with a JSON body, return deserialised response.
    pub async fn post<B: serde::Serialize, T: DeserializeOwned>(
        &self,
        path: &str,
        body: &B,
    ) -> Result<T> {
        tracing::debug!("POST {path}");
        let token = self.bearer().await?;
        let resp = self
            .http
            .post(self.url(path))
            .header("Authorization", format!("Bearer {token}"))
            .json(body)
            .send()
            .await?;
        self.parse(resp).await
    }

    /// POST /api/{path} with a JSON body; if the response carries `X-Total-Count`, merge it
    /// into the returned object as `"total_count"`.
    pub async fn post_with_count(
        &self,
        path: &str,
        body: &serde_json::Value,
    ) -> Result<serde_json::Value> {
        tracing::debug!("POST {path}");
        let token = self.bearer().await?;
        let resp = self
            .http
            .post(self.url(path))
            .header("Authorization", format!("Bearer {token}"))
            .json(body)
            .send()
            .await?;
        let total_count = resp
            .headers()
            .get("X-Total-Count")
            .and_then(|v| v.to_str().ok())
            .and_then(|s| s.parse::<u64>().ok());
        let mut value: serde_json::Value = self.parse(resp).await?;
        if let (Some(tc), Some(obj)) = (total_count, value.as_object_mut()) {
            obj.insert("total_count".into(), serde_json::json!(tc));
        }
        Ok(value)
    }

    /// PUT /api/{path} with a JSON body.
    pub async fn put<B: serde::Serialize, T: DeserializeOwned>(
        &self,
        path: &str,
        body: &B,
    ) -> Result<T> {
        self.put_if_match(path, body, None).await
    }

    /// PUT /api/{path} with a JSON body, for optimistic concurrency: `if_match` is the ETag
    /// [`get_with_etag`](Self::get_with_etag) returned, sent as the `If-Match` header.
    /// Gramps Web answers 412 if the object changed since that read (see
    /// [`Error::is_precondition_failed`]). `None` writes unconditionally.
    pub async fn put_if_match<B: serde::Serialize, T: DeserializeOwned>(
        &self,
        path: &str,
        body: &B,
        if_match: Option<&str>,
    ) -> Result<T> {
        tracing::debug!("PUT {path}");
        let token = self.bearer().await?;
        let mut req = self
            .http
            .put(self.url(path))
            .header("Authorization", format!("Bearer {token}"));
        if let Some(etag) = if_match {
            req = req.header("If-Match", format!("\"{etag}\""));
        }
        let resp = req.json(body).send().await?;
        self.parse(resp).await
    }

    /// POST /api/{path} with raw bytes and explicit Content-Type, return deserialised response.
    pub async fn post_bytes<T: DeserializeOwned>(
        &self,
        path: &str,
        bytes: Vec<u8>,
        content_type: &str,
    ) -> Result<T> {
        tracing::debug!("POST {path} (bytes, content-type={content_type})");
        let token = self.bearer().await?;
        let resp = self
            .http
            .post(self.url(path))
            .header("Authorization", format!("Bearer {token}"))
            .header("Content-Type", content_type)
            .body(bytes)
            .send()
            .await?;
        self.parse(resp).await
    }

    /// PUT /api/{path} with raw bytes and explicit Content-Type, return deserialised response.
    ///
    /// `if_match` sets the `If-Match` header, for optimistic concurrency against an etag
    /// (Gramps media uses the current checksum as its etag).
    pub async fn put_bytes<T: DeserializeOwned>(
        &self,
        path: &str,
        bytes: Vec<u8>,
        content_type: &str,
        if_match: Option<&str>,
    ) -> Result<T> {
        tracing::debug!("PUT {path} (bytes, content-type={content_type})");
        let token = self.bearer().await?;
        let mut req = self
            .http
            .put(self.url(path))
            .header("Authorization", format!("Bearer {token}"))
            .header("Content-Type", content_type);
        if let Some(etag) = if_match {
            req = req.header("If-Match", format!("\"{etag}\""));
        }
        let resp = req.body(bytes).send().await?;
        self.parse(resp).await
    }

    /// GET /api/{path} and return the raw response body bytes plus its Content-Type header,
    /// without attempting JSON decoding.
    pub async fn get_bytes(&self, path: &str) -> Result<(Vec<u8>, Option<String>)> {
        tracing::debug!("GET {path} (bytes)");
        let token = self.bearer().await?;
        let resp = self
            .http
            .get(self.url(path))
            .header("Authorization", format!("Bearer {token}"))
            .send()
            .await?;
        let status = resp.status();
        if status == reqwest::StatusCode::NOT_FOUND {
            tracing::debug!(path = resp.url().path(), "not found");
            return Err(Error::NotFound(resp.url().path().to_string()));
        }
        let content_type = resp
            .headers()
            .get(reqwest::header::CONTENT_TYPE)
            .and_then(|v| v.to_str().ok())
            .map(|s| s.split(';').next().unwrap_or(s).trim().to_string());
        if !status.is_success() {
            let body = resp.text().await.unwrap_or_default();
            tracing::warn!(status = status.as_u16(), %body, "API error response");
            return Err(Error::Api {
                status: status.as_u16(),
                body,
            });
        }
        let bytes = resp.bytes().await?;
        Ok((bytes.to_vec(), content_type))
    }

    /// DELETE /api/{path}, expects no response body.
    pub async fn delete(&self, path: &str) -> Result<()> {
        tracing::debug!("DELETE {path}");
        let token = self.bearer().await?;
        let resp = self
            .http
            .delete(self.url(path))
            .header("Authorization", format!("Bearer {token}"))
            .send()
            .await?;
        let status = resp.status();
        if status == reqwest::StatusCode::NOT_FOUND {
            tracing::debug!(path, "not found");
            return Err(Error::NotFound(resp.url().path().to_string()));
        }
        if !status.is_success() {
            let body = resp.text().await.unwrap_or_default();
            tracing::warn!(status = status.as_u16(), %body, "API error response");
            return Err(Error::Api {
                status: status.as_u16(),
                body,
            });
        }
        Ok(())
    }

    async fn parse<T: DeserializeOwned>(&self, resp: reqwest::Response) -> Result<T> {
        let (status, body) = Self::read_body(resp).await?;
        Self::decode(status, &body)
    }

    /// Maps a non-success status to its error, otherwise returns the body as text.
    async fn read_body(resp: reqwest::Response) -> Result<(reqwest::StatusCode, String)> {
        let status = resp.status();
        if status == reqwest::StatusCode::NOT_FOUND {
            tracing::debug!(path = resp.url().path(), "not found");
            return Err(Error::NotFound(resp.url().path().to_string()));
        }
        if !status.is_success() {
            let body = resp.text().await.unwrap_or_default();
            tracing::warn!(status = status.as_u16(), %body, "API error response");
            return Err(Error::Api {
                status: status.as_u16(),
                body,
            });
        }
        let body = resp.text().await.map_err(|e| Error::Api {
            status: status.as_u16(),
            body: format!("failed to read body: {e}"),
        })?;
        Ok((status, body))
    }

    fn decode<T: DeserializeOwned>(status: reqwest::StatusCode, body: &str) -> Result<T> {
        serde_json::from_str(body).map_err(|e| {
            tracing::error!(%e, "failed to deserialize API response");
            Error::Api {
                status: status.as_u16(),
                body: format!("JSON parse error ({e}); raw body: {body}"),
            }
        })
    }
}

/// The value of a GET's `ETag` header as a later `If-Match` can carry it (unquoted), or
/// `None` when Gramps Web's PUT would never accept it:
///
/// - `path` has a query string: the tag is then one of the response (from gramps-web-api
///   3.26 on, a hash of the server's cache key), not of the stored object;
/// - a weak tag (`W/"..."`): `If-Match` compares strongly, a weak tag matches nothing;
/// - the SHA-256 of the response body. gramps-web-api before 3.26 sends that, while its PUT
///   compares `If-Match` against a hash of the stored object: sent back, it would be
///   refused with 412 every time.
///
/// Flask-Compress appends the content encoding to the tag of a compressed response
/// (`"<hash>:gzip"`), and only gramps-web-api 3.27.1+ strips it again on PUT, so it is
/// dropped here.
fn if_match_etag(path: &str, header: &str, body: &str) -> Option<String> {
    if path.contains('?') {
        return None;
    }
    let tag = header.trim().strip_prefix('"')?.strip_suffix('"')?;
    let tag = match tag.rsplit_once(':') {
        Some((hash, "br" | "deflate" | "gzip" | "zstd")) => hash,
        _ => tag,
    };
    (!tag.is_empty() && !tag.eq_ignore_ascii_case(&sha256_hex(body))).then(|| tag.to_string())
}

fn sha256_hex(text: &str) -> String {
    Sha256::digest(text.as_bytes())
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    const PATH: &str = "/api/people/H1";
    const BODY: &str = r#"{"handle": "H1"}"#;

    #[test]
    fn if_match_etag_unquotes_a_strong_tag() {
        assert_eq!(
            if_match_etag(PATH, r#""abc123""#, BODY).as_deref(),
            Some("abc123")
        );
    }

    #[test]
    fn if_match_etag_drops_the_content_encoding_suffix() {
        for encoding in ["br", "deflate", "gzip", "zstd"] {
            let header = format!(r#""abc123:{encoding}""#);
            assert_eq!(
                if_match_etag(PATH, &header, BODY).as_deref(),
                Some("abc123")
            );
        }
        // Not an encoding Flask-Compress knows: part of the tag.
        assert_eq!(
            if_match_etag(PATH, r#""abc123:v2""#, BODY).as_deref(),
            Some("abc123:v2")
        );
    }

    #[test]
    fn if_match_etag_rejects_weak_and_malformed_tags() {
        assert_eq!(if_match_etag(PATH, r#"W/"abc123""#, BODY), None);
        assert_eq!(if_match_etag(PATH, "abc123", BODY), None);
        assert_eq!(if_match_etag(PATH, r#""""#, BODY), None);
        assert_eq!(if_match_etag(PATH, r#"":gzip""#, BODY), None);
    }

    /// A filtered or extended GET is tagged as a response; PUT compares with the object.
    #[test]
    fn if_match_etag_rejects_the_tag_of_a_get_with_a_query_string() {
        for path in ["/api/people/H1?strip=1", "/api/people/H1?keys=handle"] {
            assert_eq!(if_match_etag(path, r#""abc123""#, BODY), None);
        }
    }

    /// gramps-web-api before 3.26: the tag is the hash of the response body, compressed or
    /// not, which its PUT never accepts.
    #[test]
    fn if_match_etag_rejects_the_hash_of_the_body() {
        let hash = sha256_hex(BODY);
        assert_eq!(if_match_etag(PATH, &format!(r#""{hash}""#), BODY), None);
        assert_eq!(
            if_match_etag(PATH, &format!(r#""{hash}:zstd""#), BODY),
            None
        );
        assert_eq!(
            if_match_etag(PATH, &format!(r#""{hash}""#), r#"{"handle": "H2"}"#),
            Some(hash)
        );
    }
}
