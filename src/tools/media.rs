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

//! Media bytes, whether sent by the client or downloaded from a URL: creation (with an
//! optional look for a copy already stored), in-place binary replacement, and the
//! size-limited binary readback shared by both.

use std::fmt;

use md5::{Digest as _, Md5};
use sha2::Sha256;

use crate::{
    client::{Error, GrampsClient, Result},
    models::Handle,
    tools::{create, get},
    url_fetch::{Download, UrlFetcher},
};

fn to_hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

pub(crate) fn compute_md5_hex(bytes: &[u8]) -> String {
    let mut hasher = Md5::new();
    hasher.update(bytes);
    to_hex(&hasher.finalize())
}

pub(crate) fn compute_sha256_hex(bytes: &[u8]) -> String {
    let mut hasher = Sha256::new();
    hasher.update(bytes);
    to_hex(&hasher.finalize())
}

fn normalize_mime(mime: &str) -> String {
    mime.split(';')
        .next()
        .unwrap_or(mime)
        .trim()
        .to_ascii_lowercase()
}

/// Resolves the MIME type to store, cross-checking the caller's claim against the file's
/// actual content (via magic-byte sniffing) so a mislabeled upload (e.g. an HTML error page
/// saved as "image/jpeg") is rejected instead of silently corrupting the media record.
pub(crate) fn resolve_mime(bytes: &[u8], caller_mime: Option<&str>) -> Result<String> {
    let sniffed = infer::get(bytes).map(|t| t.mime_type().to_string());
    match (caller_mime, sniffed) {
        (None, Some(sniffed_mime)) => Ok(sniffed_mime),
        (None, None) => Ok("application/octet-stream".to_string()),
        (Some(claimed), None) => Ok(normalize_mime(claimed)),
        (Some(claimed), Some(sniffed_mime)) => {
            let claimed_norm = normalize_mime(claimed);
            if claimed_norm == sniffed_mime || refines_sniffed_xml(&claimed_norm, &sniffed_mime) {
                Ok(claimed_norm)
            } else {
                Err(Error::Validation(format!(
                    "declared MIME type \"{claimed}\" does not match the file's actual \
                     content, which looks like \"{sniffed_mime}\""
                )))
            }
        }
    }
}

/// An XML declaration only tells sniffing "this is XML" (`text/xml`). That does not
/// contradict a more specific XML-based type such as `image/svg+xml`.
fn refines_sniffed_xml(mime: &str, sniffed: &str) -> bool {
    sniffed == "text/xml" && (mime == "application/xml" || mime.ends_with("+xml"))
}

pub(crate) fn check_size(bytes: &[u8], limit: u64) -> Result<()> {
    let len = bytes.len() as u64;
    if len > limit {
        return Err(Error::Validation(format!(
            "file is {len} bytes, which exceeds the configured limit of {limit} bytes"
        )));
    }
    Ok(())
}

/// A media write that may have partially succeeded: the binary may already be stored even
/// though metadata could not be applied, or vice versa. Callers get the handle (when one
/// exists) plus the underlying error so the record can be inspected or retried instead of
/// being silently lost.
#[derive(Debug)]
pub struct MediaUploadError {
    pub handle: Option<Handle>,
    pub source: Error,
}

impl fmt::Display for MediaUploadError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match &self.handle {
            Some(handle) => write!(
                f,
                "media {handle}: {}. Call update_media with this handle to fix metadata, \
                 or get_media_file to inspect what was actually saved.",
                self.source
            ),
            None => write!(f, "{}", self.source),
        }
    }
}

impl std::error::Error for MediaUploadError {}

impl From<Error> for MediaUploadError {
    fn from(source: Error) -> Self {
        Self {
            handle: None,
            source,
        }
    }
}

/// Creates a media record from client-provided bytes. Privacy, description and MIME are
/// applied in the same call, right after the upload: Gramps Web only takes the file on
/// `POST /api/media/`, so the record exists with default metadata until the `PUT` that
/// follows.
pub async fn create_media_from_bytes(
    client: &GrampsClient,
    bytes: Vec<u8>,
    description: Option<&str>,
    mime: Option<&str>,
    is_private: Option<bool>,
) -> std::result::Result<Handle, MediaUploadError> {
    check_size(&bytes, client.max_media_bytes())?;
    let resolved_mime = resolve_mime(&bytes, mime)?;

    let resp: serde_json::Value = client
        .post_bytes("/api/media/", bytes, &resolved_mime)
        .await?;
    let handle = create::extract_handle(resp)?;

    if let Err(e) =
        apply_media_metadata(client, &handle, &resolved_mime, description, is_private).await
    {
        return Err(MediaUploadError {
            handle: Some(handle),
            source: e,
        });
    }
    Ok(handle)
}

/// What a creation that looks for an existing copy first ended up doing.
#[derive(Debug, PartialEq, Eq)]
pub enum MediaCreated {
    New(Handle),
    /// The same bytes were already stored under this handle; nothing was uploaded and the
    /// existing object was left as it is.
    AlreadyExists(Handle),
}

/// Like [`create_media_from_bytes`], but unless `allow_duplicate` is set, first looks for a
/// media object holding the same bytes (Gramps Web itself stores a second copy under a new
/// handle every time) and returns that one instead of uploading again.
pub async fn store_media_bytes(
    client: &GrampsClient,
    bytes: Vec<u8>,
    description: Option<&str>,
    mime: Option<&str>,
    is_private: Option<bool>,
    allow_duplicate: bool,
) -> std::result::Result<MediaCreated, MediaUploadError> {
    if !allow_duplicate {
        // Same checks as the upload, first: an invalid file is an error, not a lookup.
        check_size(&bytes, client.max_media_bytes())?;
        resolve_mime(&bytes, mime)?;
        if let Some(handle) = find_media_by_checksum(client, &compute_md5_hex(&bytes)).await {
            return Ok(MediaCreated::AlreadyExists(handle));
        }
    }
    create_media_from_bytes(client, bytes, description, mime, is_private)
        .await
        .map(MediaCreated::New)
}

/// Downloads `url` and stores it the same way as client-provided bytes. Nothing is sent to
/// Gramps Web until the download has passed every check: a failed, oversized or refused
/// download, or a web page where a file was expected, leaves no media object behind.
pub async fn create_media_from_url(
    client: &GrampsClient,
    fetcher: &UrlFetcher,
    url: &str,
    description: Option<&str>,
    mime: Option<&str>,
    is_private: Option<bool>,
    allow_duplicate: bool,
) -> std::result::Result<MediaCreated, MediaUploadError> {
    let download = fetcher
        .fetch(url, client.max_media_bytes())
        .await
        .map_err(|e| match e {
            Error::Download(reason) => {
                Error::Download(format!("{reason}. No media object was created."))
            }
            other => other,
        })?;
    let mime = mime_for_download(&download, mime)?;
    store_media_bytes(
        client,
        download.bytes,
        description,
        mime.as_deref(),
        is_private,
        allow_duplicate,
    )
    .await
}

/// Types whose files always start with a signature that sniffing knows. Content that
/// carries one of these labels and no signature is not that kind of file.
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

/// Picks the MIME type to declare for a download, and refuses what is not the file the
/// caller meant: a link to a viewer, a block page or an API error answers 200 too, and
/// would otherwise be stored as the document, under the label of the file it stands for.
///
/// The caller's `mime` always wins (and is then cross-checked against the content by
/// [`resolve_mime`]). Without it, recognizable content speaks for itself, and the server's
/// `Content-Type` is only trusted for content that sniffing cannot identify, or identifies
/// as no more than "XML".
fn mime_for_download(download: &Download, caller_mime: Option<&str>) -> Result<Option<String>> {
    let sniffed = infer::get(&download.bytes);
    // Sniffing does not look past a byte order mark, and pages do start with one.
    let after_bom = download
        .bytes
        .strip_prefix(UTF8_BOM)
        .unwrap_or(&download.bytes);
    let announced_html = matches!(
        download.content_type.as_deref(),
        Some("text/html" | "application/xhtml+xml")
    );
    let looks_like_page = infer::text::is_html(after_bom)
        || match sniffed {
            // Announced as a page, and nothing in the content says it is a real file
            // after all (an image served with the wrong header is still an image).
            Some(kind) => announced_html && kind.matcher_type() == infer::MatcherType::Text,
            None => announced_html,
        };
    let wants_page = caller_mime.is_some_and(|m| normalize_mime(m) == "text/html");
    if looks_like_page && !wants_page {
        return Err(Error::Validation(
            "The URL returned a web page, not a file. No media object was created. Use the \
             direct link to the file itself, or pass mime \"text/html\" to store the page"
                .to_string(),
        ));
    }

    let mime = match (caller_mime, sniffed) {
        (Some(claimed), _) => Some(claimed.to_string()),
        (None, Some(kind)) => download
            .content_type
            .clone()
            .filter(|announced| refines_sniffed_xml(announced, kind.mime_type())),
        (None, None) => download.content_type.clone(),
    };
    // `resolve_mime` takes the label's word for content it cannot identify. For a
    // download that is not good enough: an error message served as image/jpeg is not one.
    if sniffed.is_none() {
        if let Some(label) = mime.as_deref().map(normalize_mime) {
            if TYPES_WITH_A_SIGNATURE.contains(&label.as_str()) {
                return Err(Error::Validation(format!(
                    "The content at the URL is labelled \"{label}\" but has no \"{label}\" \
                     signature (most likely an error message or a block page). No media \
                     object was created. Check the link in a browser and use the direct \
                     link to the file, or send the file with data_base64"
                )));
            }
        }
    }
    Ok(mime)
}

/// Looks for a media object whose file has this MD5 (the `checksum` Gramps Web computes on
/// upload). Best effort: if the query cannot be run, the answer is "none" and the caller
/// uploads as before.
async fn find_media_by_checksum(client: &GrampsClient, md5: &str) -> Option<Handle> {
    let query = serde_json::json!({
        "select": ["handle"],
        "where_expr": format!("checksum == \"{md5}\""),
        "limit": 1,
    });
    match client
        .post::<_, serde_json::Value>("/api/media/query/", &query)
        .await
    {
        Ok(found) => found["items"][0]["handle"].as_str().map(str::to_string),
        Err(e) => {
            tracing::debug!(%e, "media checksum lookup failed, uploading without it");
            None
        }
    }
}

async fn apply_media_metadata(
    client: &GrampsClient,
    handle: &str,
    mime: &str,
    description: Option<&str>,
    is_private: Option<bool>,
) -> Result<()> {
    let mut body =
        get::get_object_by_handle(client, "media", handle, get::ReadOptions::full_object()).await?;
    body["mime"] = serde_json::json!(mime);
    if let Some(desc) = description {
        body["desc"] = serde_json::json!(desc);
    }
    if let Some(private) = is_private {
        body["private"] = serde_json::json!(private);
    }
    client
        .put::<_, serde_json::Value>(&format!("/api/media/{handle}"), &body)
        .await?;
    Ok(())
}

/// Bytes read back from Gramps, plus the hashes needed to verify them against a local original.
#[derive(Debug)]
pub struct MediaFile {
    pub bytes: Vec<u8>,
    pub mime: String,
    pub size_bytes: u64,
    pub md5: String,
    pub sha256: String,
}

/// Size-limited binary readback. Private media is refused unless `allow_private` is set —
/// the Gramps Web API itself does not gate file download on the `private` flag, so this MCP
/// server owns that policy explicitly.
pub async fn get_media_file(
    client: &GrampsClient,
    handle: &str,
    max_bytes: Option<u64>,
    allow_private: bool,
) -> Result<MediaFile> {
    let metadata =
        get::get_object_by_handle(client, "media", handle, get::ReadOptions::full_object()).await?;

    let is_private = metadata["private"].as_bool().unwrap_or(false);
    if is_private && !allow_private {
        return Err(Error::Validation(format!(
            "media {handle} is private; pass allow_private=true to read its bytes"
        )));
    }

    let server_limit = client.max_media_bytes();
    let effective_limit = match max_bytes {
        Some(requested) if requested > server_limit => {
            return Err(Error::Validation(format!(
                "requested max_bytes ({requested}) exceeds the server limit of {server_limit} bytes"
            )));
        }
        Some(requested) => requested,
        None => server_limit,
    };

    let (bytes, content_type) = client
        .get_bytes(&format!("/api/media/{handle}/file"))
        .await?;
    let size_bytes = bytes.len() as u64;
    if size_bytes > effective_limit {
        return Err(Error::Validation(format!(
            "media {handle} is {size_bytes} bytes, which exceeds the limit of {effective_limit} bytes"
        )));
    }

    let mime = metadata["mime"]
        .as_str()
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .or(content_type)
        .unwrap_or_else(|| "application/octet-stream".to_string());

    Ok(MediaFile {
        md5: compute_md5_hex(&bytes),
        sha256: compute_sha256_hex(&bytes),
        size_bytes,
        bytes,
        mime,
    })
}

/// A digest of a just-written media file. Excludes the bytes themselves — the caller already
/// has them, since they are what was just uploaded.
#[derive(Debug)]
pub struct MediaReplaceSummary {
    pub mime: String,
    pub size_bytes: u64,
    pub md5: String,
    pub sha256: String,
}

/// Replaces the binary file of an existing Media object in place, preserving its handle,
/// `gramps_id`, privacy, description and attributes (Gramps only updates `checksum`/`path`/
/// `mime` on the existing object; it is never recreated). An `If-Match` precondition against
/// the current checksum is sent for optimistic concurrency.
pub async fn replace_media_file(
    client: &GrampsClient,
    handle: &str,
    bytes: Vec<u8>,
    mime: Option<&str>,
    expected_md5: Option<&str>,
    expected_sha256: Option<&str>,
) -> std::result::Result<MediaReplaceSummary, MediaUploadError> {
    let wrap = |e: Error| MediaUploadError {
        handle: Some(handle.to_string()),
        source: e,
    };

    check_size(&bytes, client.max_media_bytes()).map_err(wrap)?;
    let resolved_mime = resolve_mime(&bytes, mime).map_err(wrap)?;

    let md5 = compute_md5_hex(&bytes);
    let sha256 = compute_sha256_hex(&bytes);
    if let Some(expected) = expected_md5 {
        if !expected.eq_ignore_ascii_case(&md5) {
            return Err(wrap(Error::Validation(format!(
                "expected_md5 \"{expected}\" does not match the computed MD5 \"{md5}\" \
                 of the supplied bytes"
            ))));
        }
    }
    if let Some(expected) = expected_sha256 {
        if !expected.eq_ignore_ascii_case(&sha256) {
            return Err(wrap(Error::Validation(format!(
                "expected_sha256 \"{expected}\" does not match the computed SHA-256 \"{sha256}\" \
                 of the supplied bytes"
            ))));
        }
    }

    let metadata =
        get::get_object_by_handle(client, "media", handle, get::ReadOptions::full_object())
            .await
            .map_err(wrap)?;
    let old_checksum = metadata["checksum"].as_str();
    let size_bytes = bytes.len() as u64;

    client
        .put_bytes::<serde_json::Value>(
            &format!("/api/media/{handle}/file"),
            bytes,
            &resolved_mime,
            old_checksum,
        )
        .await
        .map_err(wrap)?;

    Ok(MediaReplaceSummary {
        mime: resolved_mime,
        size_bytes,
        md5,
        sha256,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    const JPEG_MAGIC: &[u8] = &[0xFF, 0xD8, 0xFF, 0xE0];
    const PDF_MAGIC: &[u8] = b"%PDF-1.4\n";
    const PNG_MAGIC: &[u8] = &[0x89, 0x50, 0x4E, 0x47, 0x0D, 0x0A, 0x1A, 0x0A];

    #[test]
    fn resolve_mime_sniffs_jpeg_when_no_mime_given() {
        let bytes = [JPEG_MAGIC, b"rest of a fake jpeg"].concat();
        assert_eq!(resolve_mime(&bytes, None).unwrap(), "image/jpeg");
    }

    #[test]
    fn resolve_mime_sniffs_pdf_signature() {
        let bytes = [PDF_MAGIC, b"1 0 obj ..."].concat();
        assert_eq!(resolve_mime(&bytes, None).unwrap(), "application/pdf");
    }

    #[test]
    fn resolve_mime_rejects_html_claiming_to_be_jpeg() {
        let bytes = b"<html><body>Access denied</body></html>".to_vec();
        let err = resolve_mime(&bytes, Some("image/jpeg")).unwrap_err();
        assert!(matches!(err, Error::Validation(_)), "got: {err:?}");
    }

    #[test]
    fn resolve_mime_accepts_matching_claim() {
        let bytes = [JPEG_MAGIC, b"rest"].concat();
        assert_eq!(
            resolve_mime(&bytes, Some("image/jpeg")).unwrap(),
            "image/jpeg"
        );
    }

    #[test]
    fn resolve_mime_trusts_claim_for_unrecognized_content() {
        let bytes = b"just some opaque bytes, not a known signature".to_vec();
        assert_eq!(
            resolve_mime(&bytes, Some("application/octet-stream")).unwrap(),
            "application/octet-stream"
        );
    }

    #[test]
    fn resolve_mime_rejects_generic_claim_contradicted_by_sniffed_content() {
        let bytes = [PNG_MAGIC, b"rest of a fake png"].concat();
        let err = resolve_mime(&bytes, Some("application/octet-stream")).unwrap_err();
        assert!(matches!(err, Error::Validation(_)), "got: {err:?}");
    }

    fn download(bytes: &[u8], content_type: Option<&str>) -> Download {
        Download {
            bytes: bytes.to_vec(),
            content_type: content_type.map(str::to_string),
        }
    }

    #[test]
    fn download_that_sniffs_as_html_is_refused_whatever_its_label() {
        let page = b"<!DOCTYPE html><html><body>Please verify you are human</body></html>";
        for content_type in [None, Some("image/jpeg"), Some("text/html")] {
            for caller_mime in [None, Some("image/jpeg")] {
                let err = mime_for_download(&download(page, content_type), caller_mime)
                    .unwrap_err()
                    .to_string();
                assert!(
                    err.contains("returned a web page, not a file"),
                    "{content_type:?}/{caller_mime:?}: {err}"
                );
            }
        }
    }

    /// Bodies that are not HTML as far as plain sniffing can tell, each seen in place of an
    /// image: a page behind a byte order mark, a page that starts with a tag sniffing does
    /// not know, and an API error.
    const NOT_THE_FILE: &[&[u8]] = &[
        b"\xEF\xBB\xBF<!DOCTYPE html><html><body>Just a moment...</body></html>",
        b"<meta charset=\"utf-8\"><title>Just a moment...</title><p>Checking</p>",
        b"{\"error\":\"rate limited\"}",
    ];

    #[test]
    fn download_labelled_as_a_signed_type_without_its_signature_is_refused() {
        for body in NOT_THE_FILE {
            for (content_type, caller_mime) in [
                (Some("image/jpeg"), None),
                (Some("image/jpeg"), Some("image/jpeg")),
                (Some("application/octet-stream"), Some("image/jpeg")),
                (None, Some("IMAGE/JPEG; q=1")),
                (Some("application/pdf"), None),
                (Some("image/png"), None),
            ] {
                let err = mime_for_download(&download(body, content_type), caller_mime)
                    .unwrap_err()
                    .to_string();
                assert!(
                    err.contains("No media object was created"),
                    "{content_type:?}/{caller_mime:?}: {err}"
                );
                assert!(
                    err.contains("not a file") || err.contains("signature"),
                    "{content_type:?}/{caller_mime:?}: {err}"
                );
            }
        }
    }

    #[test]
    fn page_behind_a_byte_order_mark_is_a_web_page() {
        for content_type in [None, Some("image/jpeg"), Some("text/plain")] {
            let err = mime_for_download(&download(NOT_THE_FILE[0], content_type), None)
                .unwrap_err()
                .to_string();
            assert!(
                err.contains("returned a web page"),
                "{content_type:?}: {err}"
            );
        }
        assert!(mime_for_download(&download(NOT_THE_FILE[0], None), Some("text/html")).is_ok());
    }

    #[test]
    fn unsniffable_content_keeps_a_label_that_has_no_signature() {
        // The signature rule is only for types that always have one: text-like files are
        // still stored under the type their server gives them.
        let json = NOT_THE_FILE[2];
        let mime = mime_for_download(&download(json, Some("application/json")), None).unwrap();
        assert_eq!(mime.as_deref(), Some("application/json"));

        let svg = b"<svg xmlns=\"http://www.w3.org/2000/svg\"/>";
        let mime = mime_for_download(&download(svg, Some("image/svg+xml")), None).unwrap();
        assert_eq!(mime.as_deref(), Some("image/svg+xml"));

        let mime = mime_for_download(&download(json, None), Some("text/plain")).unwrap();
        assert_eq!(mime.as_deref(), Some("text/plain"));
    }

    #[test]
    fn download_announced_as_html_is_refused_even_when_not_sniffable() {
        let text = b"Access denied";
        for content_type in ["text/html", "application/xhtml+xml"] {
            assert!(mime_for_download(&download(text, Some(content_type)), None).is_err());
        }
        let xhtml = b"<?xml version=\"1.0\"?><html xmlns=\"http://www.w3.org/1999/xhtml\"/>";
        assert!(mime_for_download(&download(xhtml, Some("text/html")), None).is_err());
    }

    #[test]
    fn web_page_is_accepted_when_the_caller_asks_for_one() {
        let page = b"<html><body>A saved parish register index</body></html>";
        let mime = mime_for_download(
            &download(page, Some("text/html")),
            Some("text/html; charset=utf-8"),
        )
        .unwrap();
        assert_eq!(mime.as_deref(), Some("text/html; charset=utf-8"));
    }

    #[test]
    fn real_file_served_with_an_html_header_is_not_a_web_page() {
        let bytes = [JPEG_MAGIC, b"rest of a fake jpeg"].concat();
        let mime = mime_for_download(&download(&bytes, Some("text/html")), None).unwrap();
        // None: `resolve_mime` then stores what the content sniffs as.
        assert_eq!(mime, None);
        assert_eq!(resolve_mime(&bytes, mime.as_deref()).unwrap(), "image/jpeg");
    }

    #[test]
    fn announced_type_is_only_used_for_content_that_cannot_be_sniffed() {
        // A PNG served as image/jpeg is stored as what it is, not rejected as a mismatch.
        let png = [PNG_MAGIC, b"rest of a fake png"].concat();
        let mime = mime_for_download(&download(&png, Some("image/jpeg")), None).unwrap();
        assert_eq!(resolve_mime(&png, mime.as_deref()).unwrap(), "image/png");

        let text = b"0 HEAD\n1 GEDC\n";
        let mime = mime_for_download(&download(text, Some("text/plain")), None).unwrap();
        assert_eq!(mime.as_deref(), Some("text/plain"));

        let mime = mime_for_download(&download(text, None), None).unwrap();
        assert_eq!(
            resolve_mime(text, mime.as_deref()).unwrap(),
            "application/octet-stream"
        );
    }

    const SVG_WITH_DECLARATION: &[u8] =
        b"<?xml version=\"1.0\"?><svg xmlns=\"http://www.w3.org/2000/svg\"/>";

    #[test]
    fn resolve_mime_accepts_a_specific_xml_type_for_content_sniffed_as_xml() {
        assert_eq!(
            resolve_mime(SVG_WITH_DECLARATION, Some("image/svg+xml")).unwrap(),
            "image/svg+xml"
        );
        assert_eq!(
            resolve_mime(SVG_WITH_DECLARATION, None).unwrap(),
            "text/xml"
        );
        assert!(resolve_mime(SVG_WITH_DECLARATION, Some("image/jpeg")).is_err());
        // Only XML is refined this way: HTML is still not whatever it claims to be.
        assert!(resolve_mime(b"<html><body>hi</body></html>", Some("image/svg+xml")).is_err());
    }

    #[test]
    fn announced_xml_type_is_kept_for_content_sniffed_as_xml() {
        let svg = download(SVG_WITH_DECLARATION, Some("image/svg+xml"));
        let mime = mime_for_download(&svg, None).unwrap();
        assert_eq!(mime.as_deref(), Some("image/svg+xml"));
        assert_eq!(
            resolve_mime(SVG_WITH_DECLARATION, mime.as_deref()).unwrap(),
            "image/svg+xml"
        );

        // An announced type that is not XML-based does not override the sniffed one.
        let mislabelled = download(SVG_WITH_DECLARATION, Some("image/png"));
        assert_eq!(mime_for_download(&mislabelled, None).unwrap(), None);
    }

    #[test]
    fn caller_mime_wins_over_the_announced_type_and_is_still_cross_checked() {
        let png = [PNG_MAGIC, b"rest of a fake png"].concat();
        let mime =
            mime_for_download(&download(&png, Some("image/png")), Some("image/jpeg")).unwrap();
        assert_eq!(mime.as_deref(), Some("image/jpeg"));
        assert!(resolve_mime(&png, mime.as_deref()).is_err());
    }

    #[test]
    fn md5_and_sha256_match_known_digests() {
        // echo -n "gramps-mcp-rs" | md5sum / sha256sum
        let input = b"gramps-mcp-rs";
        assert_eq!(compute_md5_hex(input), "c86b8efedbf7b523586d6b58c4ca7b42");
        assert_eq!(
            compute_sha256_hex(input),
            "761c0659e35a2551b1f014f859f58948e1435bee9244e251db1bf0ab281200ce"
        );
    }

    #[test]
    fn check_size_rejects_oversized_input() {
        let bytes = vec![0u8; 10];
        let err = check_size(&bytes, 5).unwrap_err();
        let msg = err.to_string();
        assert!(
            msg.contains("10"),
            "message should mention actual size: {msg}"
        );
        assert!(msg.contains('5'), "message should mention the limit: {msg}");
    }

    #[test]
    fn check_size_accepts_input_within_limit() {
        let bytes = vec![0u8; 5];
        assert!(check_size(&bytes, 5).is_ok());
    }
}
