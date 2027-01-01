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

//! `check_integrity`: is the tree still sound? Gramps Web stores several broken states
//! without complaint (a person listing a family that does not list them back, a handle
//! pointing to nothing, ...), and one of them is enough to break a chart.
//!
//! Two layers, kept apart so the checks can be tested without a server:
//! - [`fetch`] reads the object types the requested checks need, with the query endpoints;
//! - [`checks`] are pure functions over what was read, and [`report`] shapes the answer.
//!
//! Nothing here writes: the tool reports and suggests, it never repairs.

pub mod checks;
pub mod fetch;
pub mod model;
pub mod report;
pub mod verify;

use std::collections::HashSet;

use chrono::{DateTime, NaiveDate, NaiveDateTime};

pub use checks::Check;
use model::{Index, Kind};
pub use report::Report;
use report::{Outcome, Scope};

use crate::client::{Error, GrampsClient, Result};

/// Findings returned when the caller does not say.
pub const DEFAULT_LIMIT: usize = 50;
pub const MAX_LIMIT: usize = 1000;

#[derive(Clone, Copy, Debug, Default)]
pub struct Options<'a> {
    /// Report only findings that involve one of these objects.
    pub handles: Option<&'a [String]>,
    /// Report only findings that involve an object changed at or after this time (Unix
    /// seconds, like an object's `change`).
    pub changed_since: Option<i64>,
    /// Check names; `None` for all of them.
    pub checks: Option<&'a [String]>,
    pub limit: Option<usize>,
    /// Also run Gramps Web's own genealogical checks.
    pub verify: bool,
    /// Fetch the result of a verification an earlier call left running, and nothing else.
    pub verify_task_id: Option<&'a str>,
    pub verify_wait: verify::Wait,
}

/// Reads a `changed_since` given as text: Unix seconds, or an ISO 8601 date or date-time.
/// Without an offset the time is taken as UTC, which is what `change` is counted in.
pub fn parse_changed_since(text: &str) -> std::result::Result<i64, String> {
    let text = text.trim();
    if let Ok(seconds) = text.parse::<i64>() {
        return Ok(seconds);
    }
    if let Ok(instant) = DateTime::parse_from_rfc3339(text) {
        return Ok(instant.timestamp());
    }
    for format in ["%Y-%m-%dT%H:%M:%S", "%Y-%m-%d %H:%M:%S", "%Y-%m-%dT%H:%M"] {
        if let Ok(naive) = NaiveDateTime::parse_from_str(text, format) {
            return Ok(naive.and_utc().timestamp());
        }
    }
    if let Ok(date) = NaiveDate::parse_from_str(text, "%Y-%m-%d") {
        return Ok(date.and_time(chrono::NaiveTime::MIN).and_utc().timestamp());
    }
    Err(format!(
        "`changed_since` \"{text}\" is not a time: give Unix seconds (an object's `change`), \
         or an ISO 8601 date or date-time such as 2026-03-01 or 2026-03-01T14:00:00Z"
    ))
}

/// Reads check names into checks, in report order and without repeats.
fn parse_checks(names: &[String]) -> std::result::Result<Vec<Check>, String> {
    let mut wanted = HashSet::new();
    for name in names {
        let check = name.parse::<Check>().map_err(|_| {
            let valid: Vec<&str> = Check::ALL.iter().map(|c| c.name()).collect();
            format!(
                "unknown check \"{name}\", expected one of: {}",
                valid.join(", ")
            )
        })?;
        wanted.insert(check);
    }
    Ok(Check::ALL
        .into_iter()
        .filter(|check| wanted.contains(check))
        .collect())
}

/// Runs the integrity checks, and Gramps Web's verification if asked, read-only.
pub async fn check_integrity(client: &GrampsClient, opts: Options<'_>) -> Result<Report> {
    let limit = opts.limit.unwrap_or(DEFAULT_LIMIT);
    if limit > MAX_LIMIT {
        return Err(Error::Validation(format!(
            "`limit` must be at most {MAX_LIMIT}, got {limit}"
        )));
    }
    if opts.handles.is_some_and(<[String]>::is_empty) {
        return Err(Error::Validation(
            "`handles` is empty: omit it to check the whole tree".to_string(),
        ));
    }

    if let Some(task_id) = opts.verify_task_id {
        // A pending verification is fetched and nothing is scanned, so there is no
        // `change` to compare `changed_since` with. Refused rather than ignored: a result
        // that silently covers the whole tree would be read as the scoped one.
        if opts.changed_since.is_some() {
            return Err(Error::Validation(
                "`changed_since` cannot be used with `verify_task_id`: fetching a pending \
                 verification reads no object. Omit it (`handles` works), or start again \
                 with `verify: true` and `changed_since`"
                    .to_string(),
            ));
        }
        let mut report = Report::default();
        let outcome = verify::resume(client, task_id, opts.verify_wait, &mut report.requests).await;
        let in_scope: Option<HashSet<&str>> = opts
            .handles
            .map(|handles| handles.iter().map(String::as_str).collect());
        report.scope.whole_tree = in_scope.is_none();
        report.scope.handles = opts.handles.map(<[String]>::len);
        report.notes.push(
            "Only the pending verification was looked up: no integrity check ran.".to_string(),
        );
        report.verify = Some(verify::report(outcome, in_scope.as_ref(), limit));
        return Ok(report);
    }

    let checks = match opts.checks {
        Some(names) => parse_checks(names).map_err(Error::Validation)?,
        None => Check::ALL.to_vec(),
    };
    if checks.is_empty() && !opts.verify {
        return Err(Error::Validation(
            "nothing to do: `checks` is empty and `verify` is not set".to_string(),
        ));
    }

    let mut kinds: Vec<Kind> = Kind::ALL
        .into_iter()
        .filter(|kind| checks.iter().any(|check| check.needs().contains(kind)))
        .collect();
    // Verification findings are about people and families: `changed_since` can only be
    // applied to them if their `change` was read.
    if opts.verify && opts.changed_since.is_some() {
        for kind in [Kind::Person, Kind::Family] {
            if !kinds.contains(&kind) {
                kinds.push(kind);
            }
        }
        kinds.sort();
    }

    let find_empty_notes = checks.contains(&Check::EmptyObjects);
    let scan = fetch::scan(client, &kinds, find_empty_notes).await?;

    let index = Index::new(&scan.tree);
    let outcomes: Vec<(Check, Outcome)> = checks
        .iter()
        .map(|&check| {
            let missing: Vec<&str> = check
                .needs()
                .iter()
                .filter_map(|kind| scan.unread.get(kind).map(String::as_str))
                .collect();
            let outcome = match missing.first() {
                Some(reason) => Outcome::Skipped(reason.to_string()),
                None => Outcome::Ran(check.run(&index)),
            };
            (check, outcome)
        })
        .collect();

    let scope = Scope {
        handles: opts.handles,
        changed_since: opts.changed_since,
    };
    let read: Vec<Kind> = kinds
        .iter()
        .copied()
        .filter(|kind| scan.tree.is_loaded(*kind))
        .collect();
    let mut report = report::build(&scan.tree, &read, outcomes, &scope, limit);
    report.requests = scan.requests;
    if let Some(reason) = &scan.empty_notes_unknown {
        report
            .notes
            .push(format!("empty_objects did not look at notes: {reason}"));
    }

    if opts.verify {
        let outcome = verify::run(client, opts.verify_wait, &mut report.requests).await;
        // `handles` alone needs no tree to be applied, so it works without any check.
        let in_scope = match (opts.handles, opts.changed_since) {
            (Some(handles), None) => Some(handles.iter().map(String::as_str).collect()),
            _ => report::objects_in_scope(&scan.tree, &scope),
        };
        report.verify = Some(verify::report(outcome, in_scope.as_ref(), limit));
    }
    Ok(report)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn changed_since_accepts_seconds_and_iso_8601() {
        assert_eq!(parse_changed_since("1767225600"), Ok(1_767_225_600));
        assert_eq!(parse_changed_since(" 2026-01-01 "), Ok(1_767_225_600));
        assert_eq!(
            parse_changed_since("2026-01-01T00:00:00Z"),
            Ok(1_767_225_600)
        );
        assert_eq!(
            parse_changed_since("2026-01-01T00:00:00"),
            Ok(1_767_225_600)
        );
        assert_eq!(
            parse_changed_since("2026-01-01 00:00:00"),
            Ok(1_767_225_600)
        );
        assert_eq!(parse_changed_since("2026-01-01T00:00"), Ok(1_767_225_600));
        // An offset is honoured: 01:00 at +01:00 is midnight UTC.
        assert_eq!(
            parse_changed_since("2026-01-01T01:00:00+01:00"),
            Ok(1_767_225_600)
        );
    }

    #[test]
    fn changed_since_rejects_what_is_not_a_time() {
        let error = parse_changed_since("yesterday").unwrap_err();
        assert!(error.contains("yesterday"), "{error}");
        assert!(error.contains("ISO 8601"), "{error}");
    }

    #[test]
    fn checks_are_parsed_into_report_order_without_repeats() {
        let names = ["duplicate_media", "not_a_family", "duplicate_media"].map(String::from);
        assert_eq!(
            parse_checks(&names),
            Ok(vec![Check::NotAFamily, Check::DuplicateMedia])
        );
        let error = parse_checks(&["no_such_check".to_string()]).unwrap_err();
        assert!(error.contains("no_such_check"), "{error}");
        assert!(error.contains("family_backlinks"), "{error}");
    }
}
