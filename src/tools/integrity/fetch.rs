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

//! Reading a tree for the integrity checks: `POST /api/{type}/query/` with `select`,
//! 1000 rows a page, one type after the other. No object is fetched by itself, and the
//! pages are not requested in parallel: the server may be a small board.

use std::collections::{BTreeMap, HashSet};

use serde_json::Value;

use super::model::{Kind, Tree};
use crate::{
    client::{Error, GrampsClient, Result},
    tools::query,
};

/// The most rows `POST .../query/` returns at once.
const PAGE_SIZE: u32 = 1000;

/// Rows of one type after which the scan of that type is abandoned. A check then reports
/// itself as not run rather than run on part of the tree: a half-read table would turn
/// into false "does not exist" findings.
pub const MAX_ROWS: usize = 500_000;

/// What a scan read.
#[derive(Debug, Default)]
pub struct Scan {
    pub tree: Tree,
    /// HTTP requests made.
    pub requests: usize,
    /// The types that could not be read in full, and why.
    pub unread: BTreeMap<Kind, String>,
    /// Empty notes could not be looked for (they need a filtered query of their own).
    pub empty_notes_unknown: Option<String>,
}

/// Reads every object of `kinds`. `find_empty_notes` adds the query that tells which
/// notes have no text, which the note rows themselves do not say.
///
/// A type this server cannot serve (no query endpoint, or a column it does not know) is
/// recorded in [`Scan::unread`]; any other failure stops the scan with that error.
pub async fn scan(client: &GrampsClient, kinds: &[Kind], find_empty_notes: bool) -> Result<Scan> {
    scan_bounded(client, kinds, find_empty_notes, MAX_ROWS).await
}

/// [`scan`] with the bound on the rows of one type given by the caller ([`MAX_ROWS`]
/// otherwise), so that a test can reach it.
pub async fn scan_bounded(
    client: &GrampsClient,
    kinds: &[Kind],
    find_empty_notes: bool,
    max_rows: usize,
) -> Result<Scan> {
    let mut scan = Scan::default();
    for &kind in kinds {
        let tree = &mut scan.tree;
        let read = read_pages(
            client,
            kind,
            kind.select(),
            None,
            max_rows,
            &mut scan.requests,
            |rows| tree.add_rows(kind, rows),
        )
        .await?;
        match read {
            Ok(()) => scan.tree.mark_loaded(kind),
            Err(reason) => {
                tracing::warn!(kind = kind.name(), %reason, "integrity scan: type not read");
                scan.tree.discard(kind);
                scan.unread.insert(kind, reason);
            }
        }
    }
    if find_empty_notes && scan.tree.is_loaded(Kind::Note) {
        let mut handles = HashSet::new();
        let read = read_pages(
            client,
            Kind::Note,
            &["handle"],
            Some(r#"text.string == """#),
            max_rows,
            &mut scan.requests,
            |rows| {
                handles.extend(
                    rows.iter()
                        .filter_map(|row| row["handle"].as_str())
                        .map(str::to_string),
                );
            },
        )
        .await?;
        match read {
            Ok(()) => scan.tree.mark_notes_without_text(&handles),
            Err(reason) => scan.empty_notes_unknown = Some(reason),
        }
    }
    Ok(scan)
}

/// Pages through one query, handing each page of rows to `sink`. The inner `Err` is the
/// reason this server cannot answer the query at all; the outer one is a failure.
async fn read_pages(
    client: &GrampsClient,
    kind: Kind,
    select: &[&str],
    where_expr: Option<&str>,
    max_rows: usize,
    requests: &mut usize,
    mut sink: impl FnMut(&[Value]),
) -> Result<std::result::Result<(), String>> {
    let endpoint = kind.endpoint();
    let select: Vec<String> = select.iter().map(|column| column.to_string()).collect();
    let mut after: Option<String> = None;
    let mut rows = 0;
    loop {
        *requests += 1;
        let page = query::query_object(
            client,
            endpoint,
            Some(select.clone()),
            where_expr.map(str::to_string),
            None,
            Some(PAGE_SIZE),
            after.clone(),
            None,
        )
        .await;
        let page = match page {
            Ok(page) => page,
            // The first page passed with the same query, so a 422 on a later one is about
            // the cursor: the row it names was deleted between the two pages.
            Err(Error::Api { status: 422, body }) if after.is_some() => {
                return Ok(Err(format!(
                    "the tree changed while {endpoint} was being read (the server no \
                     longer accepts the page cursor: {}): run check_integrity again",
                    excerpt(&body)
                )));
            }
            Err(e) => {
                return match unsupported(&e, endpoint) {
                    Some(reason) => Ok(Err(reason)),
                    None => Err(e),
                }
            }
        };
        let items = page["items"].as_array().ok_or_else(|| {
            Error::Parse(format!(
                "POST /api/{endpoint}/query/ answered without an `items` list"
            ))
        })?;
        sink(items);
        rows += items.len();
        match page["next_after"].as_str().filter(|next| !next.is_empty()) {
            None => return Ok(Ok(())),
            Some(next) if after.as_deref() == Some(next) => {
                return Err(Error::Parse(format!(
                    "POST /api/{endpoint}/query/ returned the same `next_after` twice"
                )));
            }
            Some(_) if rows >= max_rows => {
                return Ok(Err(format!(
                    "the scan of {endpoint} was stopped after {rows} rows"
                )));
            }
            Some(next) => after = Some(next.to_string()),
        }
    }
}

/// Why this server cannot answer a query, if that is what `error` says: the endpoint is
/// missing (older Gramps Web), or it does not accept the columns asked for.
fn unsupported(error: &Error, endpoint: &str) -> Option<String> {
    match error {
        Error::NotFound(_)
        | Error::Api {
            status: 405 | 501, ..
        } => Some(format!(
            "not supported by this server: no POST /api/{endpoint}/query/"
        )),
        Error::Api { status: 422, body } => Some(format!(
            "not supported by this server: POST /api/{endpoint}/query/ rejects the query \
             ({})",
            excerpt(body)
        )),
        _ => None,
    }
}

/// The start of an error body: a query error can list every column of a type.
pub(super) fn excerpt(body: &str) -> String {
    const MAX: usize = 300;
    let body = body.trim();
    match body.char_indices().nth(MAX) {
        Some((cut, _)) => format!("{}...", &body[..cut]),
        None => body.to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_missing_endpoint_or_column_is_unsupported_not_fatal() {
        let reason = unsupported(&Error::NotFound("/api/notes/query/".into()), "notes").unwrap();
        assert!(reason.contains("not supported by this server"), "{reason}");
        assert!(reason.contains("/api/notes/query/"), "{reason}");

        let rejected = Error::Api {
            status: 422,
            body: "unknown field 'checksum' on Media".into(),
        };
        let reason = unsupported(&rejected, "media").unwrap();
        assert!(reason.contains("unknown field 'checksum'"), "{reason}");
    }

    #[test]
    fn other_failures_stop_the_scan() {
        for status in [401, 403, 500, 502] {
            let error = Error::Api {
                status,
                body: String::new(),
            };
            assert!(unsupported(&error, "people").is_none(), "{status}");
        }
        assert!(unsupported(&Error::Parse("x".into()), "people").is_none());
    }

    #[test]
    fn excerpt_cuts_long_bodies_on_a_character_boundary() {
        assert_eq!(excerpt("  short  "), "short");
        let long = "é".repeat(400);
        let cut = excerpt(&long);
        assert_eq!(cut.chars().count(), 303);
        assert!(cut.ends_with("..."));
    }
}
