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
    /// The Gramps Web server has no such endpoint or parameter (an older API version).
    #[error("not supported by this server: {0}")]
    Unsupported(String),
    /// A write was refused because the data it relies on changed in the meantime.
    #[error("{0}")]
    Conflict(String),
    /// A write was sent and got no answer: it may or may not have been applied.
    #[error("{0}")]
    Unconfirmed(String),
}

pub type Result<T> = std::result::Result<T, Error>;

/// A response handed back as Gramps Web sent it, whatever its status — see
/// [`GrampsClient::get_raw`].
#[derive(Debug)]
pub struct RawResponse {
    pub status: u16,
    /// The `X-Total-Count` header, when present and numeric.
    pub total_count: Option<u64>,
    pub body: String,
}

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
        tracing::debug!("PUT {path}");
        let token = self.bearer().await?;
        let resp = self
            .http
            .put(self.url(path))
            .header("Authorization", format!("Bearer {token}"))
            .json(body)
            .send()
            .await?;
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

    /// GET /api/{path} without interpreting the status. For callers that must tell apart
    /// answers `get` folds together: every 404 becomes `Error::NotFound` there and its body
    /// is dropped, which hides whether the object or the endpoint itself is missing.
    pub async fn get_raw(&self, path: &str) -> Result<RawResponse> {
        tracing::debug!("GET {path}");
        let token = self.bearer().await?;
        let resp = self
            .http
            .get(self.url(path))
            .header("Authorization", format!("Bearer {token}"))
            .send()
            .await?;
        Self::raw(resp).await
    }

    /// POST /api/{path} with an empty body, without interpreting the status — see `get_raw`.
    pub async fn post_raw(&self, path: &str) -> Result<RawResponse> {
        tracing::debug!("POST {path}");
        let token = self.bearer().await?;
        let resp = self
            .http
            .post(self.url(path))
            .header("Authorization", format!("Bearer {token}"))
            .send()
            .await?;
        Self::raw(resp).await
    }

    async fn raw(resp: reqwest::Response) -> Result<RawResponse> {
        let status = resp.status().as_u16();
        let total_count = resp
            .headers()
            .get("X-Total-Count")
            .and_then(|v| v.to_str().ok())
            .and_then(|s| s.parse::<u64>().ok());
        let body = resp.text().await?;
        Ok(RawResponse {
            status,
            total_count,
            body,
        })
    }

    async fn parse<T: DeserializeOwned>(&self, resp: reqwest::Response) -> Result<T> {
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
        serde_json::from_str(&body).map_err(|e| {
            tracing::error!(%e, "failed to deserialize API response");
            Error::Api {
                status: status.as_u16(),
                body: format!("JSON parse error ({e}); raw body: {body}"),
            }
        })
    }
}
