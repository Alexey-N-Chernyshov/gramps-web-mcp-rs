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

//! Change history and undo, on top of Gramps Web's transaction log
//! (`/api/transactions/history/...`). Gramps Web answers with whole objects and its own
//! numeric codes; everything here turns that into the short form the tools return: object
//! types and handles as the other tools spell them, times in ISO 8601, and for a detailed
//! view only the fields that changed.

use std::{collections::HashSet, time::Duration};

use serde_json::{json, Map, Value};

use crate::client::{Error, GrampsClient, RawResponse, Result};

const HISTORY: &str = "/api/transactions/history/";

pub const DEFAULT_LIMIT: u32 = 20;
pub const MAX_LIMIT: u32 = 100;

/// Objects listed per transaction; the rest are only counted. A bulk delete or a sync from
/// Gramps desktop is one transaction that touches thousands.
const MAX_OBJECTS: usize = 25;

/// Largest transaction id sent to Gramps Web. Ids are SQLite row ids, signed 64-bit, and
/// one transaction is read as the range `id - 1 .. id + 1`: past this, Gramps Web answers
/// 500 instead of "not found".
const MAX_TRANSACTION_ID: u64 = i64::MAX as u64 - 1;

/// Longest text shown for one value; a note or a source text can run to pages.
const MAX_TEXT_CHARS: usize = 200;

/// How much unchanged text is kept before the first difference of two long texts.
const TEXT_CONTEXT_CHARS: usize = 40;

/// Waits between two looks at an undo that Gramps Web runs as a background task (it does
/// when a task queue is configured): about 20 s in all, then the tool stops waiting.
pub const TASK_POLL_DELAYS: &[Duration] = &[
    Duration::from_millis(500),
    Duration::from_secs(1),
    Duration::from_secs(1),
    Duration::from_secs(2),
    Duration::from_secs(2),
    Duration::from_secs(2),
    Duration::from_secs(3),
    Duration::from_secs(3),
    Duration::from_secs(3),
    Duration::from_secs(3),
];

/// Gramps class names, as the history endpoints spell them, with this server's
/// `object_type` names. Other classes in the log (the reference table, class "7") are
/// bookkeeping that Gramps maintains by itself and are left out.
const CLASSES: &[(&str, &str)] = &[
    ("Person", "person"),
    ("Family", "family"),
    ("Event", "event"),
    ("Place", "place"),
    ("Source", "source"),
    ("Citation", "citation"),
    ("Repository", "repository"),
    ("Media", "media"),
    ("Note", "note"),
    ("Tag", "tag"),
];

fn class_for_type(object_type: &str) -> Option<&'static str> {
    CLASSES
        .iter()
        .find(|(_, name)| *name == object_type)
        .map(|(class, _)| *class)
}

fn type_for_class(class: &str) -> Option<&'static str> {
    CLASSES
        .iter()
        .find(|(name, _)| *name == class)
        .map(|(_, object_type)| *object_type)
}

/// Gramps' transaction type codes (`TXNADD`, `TXNUPD`, `TXNDEL`).
fn change_name(trans_type: &Value) -> &'static str {
    match trans_type.as_i64() {
        Some(0) => "add",
        Some(1) => "update",
        Some(2) => "delete",
        _ => "unknown",
    }
}

// ── Arguments ──────────────────────────────────────────────────────────────

/// `get_history`'s arguments as the tool receives them.
#[derive(Debug, Default)]
pub struct HistoryArgs {
    pub object_type: Option<&'static str>,
    pub handle: Option<String>,
    pub after: Option<String>,
    pub before: Option<String>,
    pub user: Option<String>,
    pub limit: Option<u32>,
    pub page: Option<u32>,
    pub transaction_id: Option<u64>,
    pub detail: Option<bool>,
}

/// What a `get_history` call asks for, once its arguments are known to be consistent.
#[derive(Debug, PartialEq)]
pub enum HistoryRequest {
    Transaction { id: u64, detail: bool },
    List(HistoryFilter),
}

#[derive(Debug, PartialEq)]
pub struct HistoryFilter {
    /// Gramps class name and handle, for one object's history.
    pub object: Option<(&'static str, String)>,
    /// Unix timestamps, as the API takes them.
    pub after: Option<f64>,
    pub before: Option<f64>,
    pub user: Option<String>,
    pub limit: u32,
    pub page: u32,
}

/// Validates `get_history`'s arguments without making an API call. The `Err` string is the
/// user-facing tool error message.
pub fn resolve_request(args: HistoryArgs) -> std::result::Result<HistoryRequest, String> {
    let detail = args.detail.unwrap_or(false);
    if let Some(id) = args.transaction_id {
        let has_filter = args.object_type.is_some()
            || args.handle.is_some()
            || args.after.is_some()
            || args.before.is_some()
            || args.user.is_some()
            || args.limit.is_some()
            || args.page.is_some();
        if has_filter {
            return Err(
                "`transaction_id` returns that one transaction: pass it alone, or with \
                 `detail` only."
                    .into(),
            );
        }
        return Ok(HistoryRequest::Transaction { id, detail });
    }
    if detail {
        return Err(
            "`detail` needs `transaction_id`: list the history first, then ask for the \
             detail of one transaction."
                .into(),
        );
    }
    let object = match (args.object_type, args.handle) {
        (Some(object_type), Some(handle)) => {
            let class = class_for_type(object_type)
                .ok_or_else(|| format!("unknown object_type \"{object_type}\""))?;
            Some((class, valid_handle(&handle)?.to_string()))
        }
        (None, None) => None,
        _ => {
            return Err(
                "Provide both `object_type` and `handle` for one object's history, or \
                 neither for the whole tree."
                    .into(),
            )
        }
    };
    Ok(HistoryRequest::List(HistoryFilter {
        object,
        after: args
            .after
            .as_deref()
            .map(|t| parse_time("after", t))
            .transpose()?,
        before: args
            .before
            .as_deref()
            .map(|t| parse_time("before", t))
            .transpose()?,
        user: args.user,
        limit: args.limit.unwrap_or(DEFAULT_LIMIT).clamp(1, MAX_LIMIT),
        page: args.page.unwrap_or(1).max(1),
    }))
}

/// A handle is one segment of the history URL: empty, or with a `/`, or `.` or `..`, the
/// request would land on another route, or on none, and Gramps Web's "no such route" would
/// be read as "no history endpoint".
fn valid_handle(handle: &str) -> std::result::Result<&str, String> {
    let trimmed = handle.trim();
    let bad = trimmed.is_empty()
        || trimmed == "."
        || trimmed == ".."
        || trimmed
            .chars()
            .any(|c| c == '/' || c == '\\' || c.is_whitespace() || c.is_control());
    if bad {
        return Err(format!(
            "`handle` must be the handle of one object, as the search and get tools return \
             it (e.g. \"a1b2c3d4e5f6\"), got \"{handle}\""
        ));
    }
    Ok(trimmed)
}

/// Reads a date or a date-time into the Unix timestamp the history endpoints filter on.
/// Without an offset the time is taken as UTC, which is also how times are shown.
pub fn parse_time(field: &str, text: &str) -> std::result::Result<f64, String> {
    let text = text.trim();
    if let Ok(time) = chrono::DateTime::parse_from_rfc3339(text) {
        return Ok(time.timestamp_millis() as f64 / 1000.0);
    }
    if let Ok(time) = chrono::NaiveDateTime::parse_from_str(text, "%Y-%m-%dT%H:%M:%S%.f") {
        return Ok(time.and_utc().timestamp_millis() as f64 / 1000.0);
    }
    if let Some(midnight) = chrono::NaiveDate::parse_from_str(text, "%Y-%m-%d")
        .ok()
        .and_then(|date| date.and_hms_opt(0, 0, 0))
    {
        return Ok(midnight.and_utc().timestamp() as f64);
    }
    Err(format!(
        "`{field}` must be a date or a date-time, e.g. \"2026-03-01\" or \
         \"2026-03-01T14:30:00Z\" (UTC unless an offset is given), got \"{text}\""
    ))
}

/// A Unix timestamp as an ISO 8601 UTC time, to the second.
fn format_time(timestamp: &Value) -> Option<String> {
    let seconds = timestamp.as_f64()?.floor() as i64;
    chrono::DateTime::from_timestamp(seconds, 0)
        .map(|time| time.to_rfc3339_opts(chrono::SecondsFormat::Secs, true))
}

// ── Talking to the history endpoints ───────────────────────────────────────

/// What a history call was trying to do, for the error when Gramps Web refuses it.
struct Access {
    action: &'static str,
    role: &'static str,
}

const READ: Access = Access {
    action: "read the change history",
    role: "Member",
};

const UNDO: Access = Access {
    action: "undo a transaction",
    role: "Editor",
};

/// The `message` of Gramps Web's JSON error body (`{"error": {"message": ...}}`), if the
/// body is one. A route that doesn't exist answers with Flask's own 404 instead, which has
/// no such field: that is how a missing endpoint is told from a missing transaction.
fn error_message(body: &str) -> Option<String> {
    let value: Value = serde_json::from_str(body).ok()?;
    value["error"]["message"].as_str().map(str::to_string)
}

/// Turns a raw answer from a history endpoint into its JSON body and total count, or into
/// an error that says what is missing: the role, the transaction, or the endpoint itself.
fn interpret(resp: RawResponse, access: &Access) -> Result<(Value, Option<u64>)> {
    match resp.status {
        200..=299 => {
            let value = serde_json::from_str(&resp.body).map_err(|e| {
                Error::Parse(format!(
                    "unexpected history response ({e}): {}",
                    excerpt(&resp.body.chars().collect::<Vec<_>>(), 0)
                ))
            })?;
            Ok((value, resp.total_count))
        }
        403 => Err(Error::Api {
            status: 403,
            body: format!(
                "the Gramps Web account may not {}: it needs the {} role or higher",
                access.action, access.role
            ),
        }),
        404 => Err(match error_message(&resp.body) {
            Some(message) => Error::NotFound(message),
            None => Error::Unsupported(
                "this Gramps Web has no transaction history endpoint \
                 (/api/transactions/history/), so get_history, check_undo and \
                 undo_transaction cannot work with it"
                    .into(),
            ),
        }),
        405 => Err(Error::Unsupported(format!(
            "this Gramps Web cannot {} through its API",
            access.action
        ))),
        422 if resp.body.contains("user") && resp.body.contains("Unknown field") => {
            Err(Error::Unsupported(
                "the `user` filter needs Gramps Web API 3.27 or later. Call get_history \
                 without `user`: every entry names the user who made the change"
                    .into(),
            ))
        }
        status => Err(Error::Api {
            status,
            body: resp.body,
        }),
    }
}

pub async fn get_history(client: &GrampsClient, request: HistoryRequest) -> Result<Value> {
    match request {
        HistoryRequest::Transaction { id, detail } => get_transaction(client, id, detail).await,
        HistoryRequest::List(filter) => list_history(client, &filter).await,
    }
}

/// Lists transactions, newest first: the whole tree's (`GET .../history/`), or the changes
/// to one object (`GET .../history/objects/{Class}/{handle}`). Never asks for object data.
async fn list_history(client: &GrampsClient, filter: &HistoryFilter) -> Result<Value> {
    let mut query = format!("?page={}&pagesize={}&sort=-id", filter.page, filter.limit);
    if let Some(after) = filter.after {
        query.push_str(&format!("&after={after}"));
    }
    if let Some(before) = filter.before {
        query.push_str(&format!("&before={before}"));
    }
    if let Some(user) = &filter.user {
        query.push_str(&format!("&user={}", urlencoding::encode(user)));
    }
    match &filter.object {
        None => {
            let resp = client.get_raw(&format!("{HISTORY}{query}")).await?;
            let (body, total_count) = interpret(resp, &READ)?;
            let transactions: Vec<Value> =
                entries(&body)?.iter().map(compact_transaction).collect();
            Ok(json!({
                "total_count": total_count,
                "transactions": transactions,
            }))
        }
        Some((class, handle)) => {
            let path = format!(
                "{HISTORY}objects/{class}/{}{query}",
                urlencoding::encode(handle)
            );
            let (body, total_count) = interpret(client.get_raw(&path).await?, &READ)?;
            let changes: Vec<Value> = entries(&body)?.iter().map(compact_object_change).collect();
            Ok(json!({
                "object_type": type_for_class(class),
                "handle": handle,
                "total_count": total_count,
                "changes": changes,
            }))
        }
    }
}

/// One transaction, optionally with the fields each object changed. The single-transaction
/// endpoint (`GET .../history/{id}`) leaves out the description, so this asks the list for
/// the one-id range instead: one request either way, and a complete answer.
async fn get_transaction(client: &GrampsClient, id: u64, detail: bool) -> Result<Value> {
    let transaction = fetch_transaction(client, id, detail).await?;
    Ok(if detail {
        detailed_transaction(&transaction)
    } else {
        compact_transaction(&transaction)
    })
}

fn no_such_transaction(id: u64) -> Error {
    Error::NotFound(format!(
        "transaction {id} (get_history lists the existing ids)"
    ))
}

/// The transaction as Gramps Web returns it, with the old and new data of every change if
/// `data` is set.
async fn fetch_transaction(client: &GrampsClient, id: u64, data: bool) -> Result<Value> {
    if id > MAX_TRANSACTION_ID {
        return Err(no_such_transaction(id));
    }
    let mut path = format!(
        "{HISTORY}?after_id={}&before_id={}",
        id.saturating_sub(1),
        id + 1
    );
    if data {
        path.push_str("&old=true&new=true");
    }
    let (body, _) = interpret(client.get_raw(&path).await?, &READ)?;
    entries(&body)?
        .iter()
        .find(|tx| tx["id"].as_u64() == Some(id))
        .cloned()
        .ok_or_else(|| no_such_transaction(id))
}

fn entries(body: &Value) -> Result<&Vec<Value>> {
    body.as_array()
        .ok_or_else(|| Error::Parse(format!("expected a JSON array of history entries: {body}")))
}

// ── Shaping the answers ────────────────────────────────────────────────────

/// Id, time, user and description of a transaction, without its changes.
fn transaction_header(tx: &Value) -> Map<String, Value> {
    let mut out = Map::new();
    out.insert("transaction_id".into(), tx["id"].clone());
    if let Some(time) = format_time(&tx["timestamp"]) {
        out.insert("time".into(), json!(time));
    }
    if let Some(user) = tx["connection"]["user"]["name"].as_str() {
        out.insert("user".into(), json!(user));
    }
    if let Some(description) = tx["description"].as_str() {
        out.insert("description".into(), json!(description));
    }
    out
}

/// The objects of one answer: the first `MAX_OBJECTS` are built, the rest only counted,
/// so a transaction of thousands costs no more than a small one.
#[derive(Default)]
struct Objects {
    listed: Vec<Value>,
    omitted: usize,
}

impl Objects {
    fn push(&mut self, build: impl FnOnce() -> Value) {
        if self.listed.len() < MAX_OBJECTS {
            self.listed.push(build());
        } else {
            self.omitted += 1;
        }
    }

    /// Puts the objects into `out`, and says how many were left out.
    fn insert_into(self, out: &mut Map<String, Value>) {
        out.insert("objects".into(), Value::Array(self.listed));
        if self.omitted > 0 {
            out.insert("objects_omitted".into(), json!(self.omitted));
        }
    }
}

/// The changes of a transaction to the objects this server knows, as
/// (object type, change), without the bookkeeping rows.
fn object_changes(tx: &Value) -> impl Iterator<Item = (&'static str, &Value)> {
    tx["changes"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|change| {
            let object_type = change["obj_class"].as_str().and_then(type_for_class)?;
            Some((object_type, change))
        })
}

/// A transaction as the list shows it: its header and the objects it touched.
fn compact_transaction(tx: &Value) -> Value {
    let mut objects = Objects::default();
    // A transaction may write the same object more than once.
    let mut seen = HashSet::new();
    for (object_type, change) in object_changes(tx) {
        let handle = &change["obj_handle"];
        let name = change_name(&change["trans_type"]);
        if seen.insert((object_type, handle.as_str().unwrap_or_default(), name)) {
            objects.push(|| {
                json!({
                    "object_type": object_type,
                    "handle": handle,
                    "change": name,
                })
            });
        }
    }
    let mut out = transaction_header(tx);
    objects.insert_into(&mut out);
    Value::Object(out)
}

/// One entry of an object's own history. The endpoint returns changes, not transactions,
/// so there is no description here: `transaction_id` leads to it.
fn compact_object_change(change: &Value) -> Value {
    let mut out = Map::new();
    out.insert("transaction_id".into(), change["transaction_id"].clone());
    if let Some(time) = format_time(&change["timestamp"]) {
        out.insert("time".into(), json!(time));
    }
    if let Some(user) = change["connection"]["user"]["name"].as_str() {
        out.insert("user".into(), json!(user));
    }
    out.insert("change".into(), json!(change_name(&change["trans_type"])));
    Value::Object(out)
}

/// A transaction with, per object, what it changed (needs `old_data`/`new_data`).
fn detailed_transaction(tx: &Value) -> Value {
    let mut objects = Objects::default();
    for (object_type, change) in object_changes(tx) {
        objects.push(|| {
            describe_change(
                object_type,
                &change["obj_handle"],
                change_name(&change["trans_type"]),
                &change["old_data"],
                &change["new_data"],
            )
        });
    }
    let mut out = transaction_header(tx);
    objects.insert_into(&mut out);
    Value::Object(out)
}

/// What one change did to one object: the whole (trimmed) object when it was added or
/// deleted, only the fields that differ when it was updated.
fn describe_change(
    object_type: &str,
    handle: &Value,
    change: &str,
    old: &Value,
    new: &Value,
) -> Value {
    let mut out = Map::new();
    out.insert("object_type".into(), json!(object_type));
    out.insert("handle".into(), handle.clone());
    let gramps_id = [new, old].into_iter().find_map(|o| o["gramps_id"].as_str());
    if let Some(gramps_id) = gramps_id {
        out.insert("gramps_id".into(), json!(gramps_id));
    }
    out.insert("change".into(), json!(change));
    match change {
        "add" => out.insert("new".into(), whole_object(new)),
        "delete" => out.insert("old".into(), whole_object(old)),
        _ => out.insert("fields".into(), Value::Array(diff_fields(old, new))),
    };
    Value::Object(out)
}

/// An added or deleted object, trimmed, without what `describe_change` already says next
/// to it (`handle`, `gramps_id`) and without the last-modified time.
fn whole_object(object: &Value) -> Value {
    let mut object = trim(object);
    if let Some(fields) = object.as_object_mut() {
        for key in ["handle", "gramps_id", "change"] {
            fields.remove(key);
        }
    }
    object
}

/// The fields that differ between two versions of an object, one entry per field, named
/// by its path (`primary_name.first_name`, `surname_list[0].surname`):
/// `{"field", "old", "new"}`, or `{"field", "removed", "added"}` for a list that grew or
/// shrank. Objects are compared field by field at any depth; lists of the same length item
/// by item. `change`, the last-modified time Gramps stamps on every write, is left out.
pub fn diff_fields(old: &Value, new: &Value) -> Vec<Value> {
    let mut out = Vec::new();
    diff_into("", old, new, &mut out);
    out
}

fn diff_into(path: &str, old: &Value, new: &Value, out: &mut Vec<Value>) {
    if old == new {
        return;
    }
    match (old, new) {
        (Value::Object(old_fields), Value::Object(new_fields)) => {
            let added = new_fields.keys().filter(|k| !old_fields.contains_key(*k));
            for key in old_fields.keys().chain(added) {
                let child = if path.is_empty() {
                    key.clone()
                } else {
                    format!("{path}.{key}")
                };
                if child == "change" {
                    continue;
                }
                diff_into(
                    &child,
                    old_fields.get(key).unwrap_or(&Value::Null),
                    new_fields.get(key).unwrap_or(&Value::Null),
                    out,
                );
            }
        }
        (Value::Array(old_items), Value::Array(new_items)) => {
            let nested = |items: &[Value]| items.iter().any(|v| v.is_object() || v.is_array());
            if old_items.len() != new_items.len() {
                out.push(json!({
                    "field": path,
                    "removed": without(old_items, new_items),
                    "added": without(new_items, old_items),
                }));
            } else if nested(old_items) || nested(new_items) {
                for (index, (old_item, new_item)) in old_items.iter().zip(new_items).enumerate() {
                    diff_into(&format!("{path}[{index}]"), old_item, new_item, out);
                }
            } else {
                // A short list of plain values (a date's `dateval`, a list of handles)
                // reads better whole than index by index.
                out.push(json!({"field": path, "old": trim(old), "new": trim(new)}));
            }
        }
        (Value::String(old_text), Value::String(new_text)) => {
            let (old_text, new_text) = shorten_pair(old_text, new_text);
            out.push(json!({"field": path, "old": old_text, "new": new_text}));
        }
        _ => out.push(json!({"field": path, "old": trim(old), "new": trim(new)})),
    }
}

/// The items of `items` that `other` doesn't have, counting duplicates, made fit to show.
fn without(items: &[Value], other: &[Value]) -> Vec<Value> {
    let mut rest: Vec<&Value> = other.iter().collect();
    items
        .iter()
        .filter(|item| match rest.iter().position(|o| o == item) {
            Some(index) => {
                rest.swap_remove(index);
                false
            }
            None => true,
        })
        .map(trim)
        .collect()
}

/// A value made fit to show: long texts cut short, and inside objects the empty fields
/// (null, "", [], {}, a date that says nothing) and Gramps' `_class` markers dropped, much
/// as the read tools do by default.
fn trim(value: &Value) -> Value {
    match value {
        Value::String(text) => {
            let chars: Vec<char> = text.chars().collect();
            if chars.len() > MAX_TEXT_CHARS {
                json!(excerpt(&chars, 0))
            } else {
                value.clone()
            }
        }
        Value::Array(items) => Value::Array(items.iter().map(trim).collect()),
        // Gramps stores "no date" as a full Date object of zeros, e.g. on every name.
        Value::Object(fields)
            if fields.get("_class") == Some(&json!("Date"))
                && fields.get("sortval") == Some(&json!(0))
                && fields.get("text").is_none_or(is_empty) =>
        {
            Value::Null
        }
        Value::Object(fields) => Value::Object(
            fields
                .iter()
                .filter(|(key, _)| key.as_str() != "_class")
                .map(|(key, field)| (key.clone(), trim(field)))
                .filter(|(_, field)| !is_empty(field))
                .collect(),
        ),
        _ => value.clone(),
    }
}

fn is_empty(value: &Value) -> bool {
    match value {
        Value::Null => true,
        Value::String(text) => text.is_empty(),
        Value::Array(items) => items.is_empty(),
        Value::Object(fields) => fields.is_empty(),
        _ => false,
    }
}

/// Two versions of a text, cut short if long. Both excerpts start shortly before the first
/// difference: cut from the start, two long texts that differ further down would look the
/// same.
fn shorten_pair(old: &str, new: &str) -> (String, String) {
    let old: Vec<char> = old.chars().collect();
    let new: Vec<char> = new.chars().collect();
    if old.len() <= MAX_TEXT_CHARS && new.len() <= MAX_TEXT_CHARS {
        return (old.iter().collect(), new.iter().collect());
    }
    let common = old.iter().zip(&new).take_while(|(a, b)| a == b).count();
    let start = common.saturating_sub(TEXT_CONTEXT_CHARS);
    (excerpt(&old, start), excerpt(&new, start))
}

/// At most `MAX_TEXT_CHARS` of `chars` from `start`, with an ellipsis on each cut side and
/// the full length when anything was cut.
fn excerpt(chars: &[char], start: usize) -> String {
    let end = chars.len().min(start + MAX_TEXT_CHARS);
    let mut text = String::new();
    if start > 0 {
        text.push('…');
    }
    text.extend(&chars[start..end]);
    if end < chars.len() {
        text.push('…');
    }
    if start > 0 || end < chars.len() {
        text.push_str(&format!(" ({} chars)", chars.len()));
    }
    text
}

// ── Undo ───────────────────────────────────────────────────────────────────

const CONFLICT_HINT: &str = "Only the latest change to an object can be undone. Call \
get_history with the object's object_type and handle to see what happened to it since, then \
undo those transactions first (newest first), or correct the record with an update tool.";

const EMPTY_HINT: &str = "Gramps Web recorded no changes for this transaction (it records \
none for an import, for example), so there is nothing to undo this way. Correct the records \
with the update and delete tools instead.";

const CANNOT_TELL_HINT: &str = "Gramps Web's check cannot tell for this transaction: it \
wrote the same object more than once (a person merge that also merged two families does), \
and the check compares each of those writes with the object as it is now, so every write \
but the last looks like a conflict. undo_transaction lets the guard Gramps Web applies \
while undoing decide: the undo goes through if every object still is as the transaction \
left it, and is refused, with nothing written, if one was changed since.";

/// Whether a transaction can be undone, as far as the check can say.
#[derive(Debug, Clone, Copy, PartialEq)]
enum Verdict {
    /// Every object still is as the transaction left it.
    Clear,
    /// The transaction has no recorded changes: an undo would write an empty transaction.
    Empty,
    /// At least one object was changed since, or exists again.
    Conflict,
    /// Gramps Web's check reports conflicts that may be false: see [`may_be_false`].
    CannotTell,
}

/// Asks Gramps Web whether a transaction can be undone (`GET .../history/{id}/undo`):
/// nothing is written. A conflict is an object that no longer is as the transaction left
/// it, or, for a deletion, that exists again.
pub async fn check_undo(client: &GrampsClient, id: u64) -> Result<Value> {
    Ok(assess(client, id).await?.1)
}

/// The verdict on undoing a transaction, with the answer `check_undo` gives for it.
async fn assess(client: &GrampsClient, id: u64) -> Result<(Verdict, Value)> {
    if id > MAX_TRANSACTION_ID {
        return Err(no_such_transaction(id));
    }
    let path = format!("{HISTORY}{id}/undo");
    let (body, _) = interpret(client.get_raw(&path).await?, &READ)?;
    let mut verdict = verdict(&body);
    // The check does not say which write of an object conflicts: that takes the
    // transaction's own list of changes, read only in this one case.
    if verdict == Verdict::Conflict && only_object_changed(&body) {
        let transaction = fetch_transaction(client, id, false).await?;
        if may_be_false(&body, &transaction) {
            verdict = Verdict::CannotTell;
        }
    }
    Ok((verdict, compact_check(id, &body, verdict)))
}

fn conflicts(body: &Value) -> impl Iterator<Item = &Value> {
    body["conflicts"].as_array().into_iter().flatten()
}

/// What the check alone says: anything but an explicit yes with no conflict is a no.
fn verdict(body: &Value) -> Verdict {
    if body["can_undo_without_force"] != json!(true) || conflicts(body).next().is_some() {
        Verdict::Conflict
    } else if body["total_changes"] == json!(0) {
        Verdict::Empty
    } else {
        Verdict::Clear
    }
}

fn only_object_changed(body: &Value) -> bool {
    conflicts(body).next().is_some()
        && conflicts(body).all(|conflict| conflict["conflict_type"] == "object_changed")
}

/// Whether every conflict of a check can be an artefact of the check itself.
///
/// Gramps Web's check compares the state each change left an object in with the object as
/// it is now. A transaction that writes one object twice (a person merge that also merges
/// two families writes the surviving person twice) therefore always "conflicts" on the
/// first write, even when nothing touched the object since. The check does not say which
/// write it means, but it reports one conflict per write that differs: if an object has
/// fewer conflicts than the transaction has writes of it, at least one write still matches
/// the object, and whether that is the last one is for the undo itself to say (it checks
/// the writes newest first, each against what the previous step restored).
///
/// An object with as many conflicts as writes matches none of them: that is a real
/// conflict, and so is one on an object written once.
fn may_be_false(check: &Value, transaction: &Value) -> bool {
    let key = |class: &Value, handle: &Value| {
        Some((class.as_str()?.to_string(), handle.as_str()?.to_string()))
    };
    let count = |keys: Vec<Option<(String, String)>>| {
        let mut counts = std::collections::HashMap::new();
        for key in keys.into_iter().flatten() {
            *counts.entry(key).or_insert(0usize) += 1;
        }
        counts
    };
    let writes = count(
        transaction["changes"]
            .as_array()
            .into_iter()
            .flatten()
            .map(|change| key(&change["obj_class"], &change["obj_handle"]))
            .collect(),
    );
    let conflicting: Vec<_> = conflicts(check)
        .map(|conflict| key(&conflict["object_class"], &conflict["handle"]))
        .collect();
    if conflicting.is_empty() || conflicting.iter().any(Option::is_none) {
        return false;
    }
    count(conflicting)
        .iter()
        .all(|(object, conflicts)| writes.get(object).is_some_and(|writes| conflicts < writes))
}

fn compact_check(id: u64, body: &Value, verdict: Verdict) -> Value {
    let conflicts: Vec<Value> = conflicts(body)
        .map(|conflict| {
            let class = conflict["object_class"].as_str().unwrap_or_default();
            json!({
                "object_type": type_for_class(class).unwrap_or(class),
                "handle": conflict["handle"],
                "conflict": conflict["conflict_type"],
                "description": conflict["description"],
            })
        })
        .collect();
    let mut out = Map::new();
    out.insert("transaction_id".into(), json!(id));
    out.insert("changes".into(), body["total_changes"].clone());
    let (can_undo, hint) = match verdict {
        Verdict::Clear => (json!(true), None),
        Verdict::Empty => (json!(false), Some(EMPTY_HINT)),
        Verdict::Conflict => (json!(false), Some(CONFLICT_HINT)),
        Verdict::CannotTell => (json!("unknown"), Some(CANNOT_TELL_HINT)),
    };
    out.insert("can_undo".into(), can_undo);
    if let Some(hint) = hint {
        out.insert("hint".into(), json!(hint));
    }
    out.insert("conflicts".into(), Value::Array(conflicts));
    Value::Object(out)
}

/// One line per conflict of a check, for an error message.
fn conflict_lines(check: &Value) -> String {
    let mut text = String::new();
    for conflict in check["conflicts"].as_array().into_iter().flatten() {
        text.push_str(&format!(
            "\n- {} {}: {} ({})",
            conflict["object_type"].as_str().unwrap_or("object"),
            conflict["handle"].as_str().unwrap_or("?"),
            conflict["description"].as_str().unwrap_or("conflict"),
            conflict["conflict"].as_str().unwrap_or("conflict"),
        ));
    }
    text
}

/// The refusal of `undo_transaction`, from a failed check: what conflicts, that nothing
/// was written, and what to do instead.
fn refusal(id: u64, check: &Value) -> String {
    format!(
        "Transaction {id} was not undone, nothing was written: {} of its {} change(s) \
         conflict with the current data.{}\n{CONFLICT_HINT}",
        check["conflicts"].as_array().map_or(0, Vec::len),
        check["changes"],
        conflict_lines(check),
    )
}

/// What to say when Gramps Web itself refuses, while applying the undo, because an object
/// is not as the transaction left it: after a check that passed, something changed in
/// between; after a check that could not tell, this is the answer it could not give.
fn refused_while_undoing(id: u64, verdict: Verdict, check: &Value) -> Error {
    Error::Conflict(if verdict == Verdict::CannotTell {
        format!(
            "Transaction {id} was not undone, nothing was written: Gramps Web refused the \
             undo because an object is no longer as the transaction left it (it answered \
             \"Object has changed\"). The transaction wrote these objects more than once, \
             so it is one of them:{}\n{CONFLICT_HINT}",
            conflict_lines(check),
        )
    } else {
        format!(
            "Transaction {id} was not undone, nothing was written: an object changed \
             between the check and the undo (Gramps Web answered \"Object has changed\"). \
             Call check_undo to see the conflict."
        )
    })
}

/// What to say when the undo was sent and it is not known whether it was applied: no
/// answer, or an answer that does not come from Gramps Web's own refusals.
fn unknown_outcome(id: u64, what: &str) -> String {
    format!(
        "{what} — it is not known whether transaction {id} was undone. Call get_history \
         before anything else: the undo was applied if a transaction \"Undo transaction \
         {id}\" is among the newest entries. Do not call undo_transaction again before \
         checking."
    )
}

/// Undoes one transaction (`POST .../history/{id}/undo`), after checking again that it
/// can be: the POST alone is not a sufficient guard, it restores a deleted object over one
/// that exists again. The API's `force` option is never sent.
///
/// The check refuses the undo, before the POST, on any conflict but one kind: conflicts
/// that may be an artefact of the check (see [`may_be_false`]). Then the POST is sent all
/// the same, and Gramps Web's own guard decides: it refuses, writing nothing, if an object
/// is not as the transaction left it.
///
/// With a task queue Gramps Web answers 202 and undoes in the background; the task is then
/// polled after each of `poll_delays` (see [`TASK_POLL_DELAYS`]).
pub async fn undo_transaction(
    client: &GrampsClient,
    id: u64,
    poll_delays: &[Duration],
) -> Result<Value> {
    let (verdict, check) = assess(client, id).await?;
    match verdict {
        Verdict::Clear | Verdict::CannotTell => {}
        Verdict::Empty => {
            return Err(Error::Conflict(format!(
                "Transaction {id} was not undone, nothing was written: {EMPTY_HINT}"
            )))
        }
        Verdict::Conflict => return Err(Error::Conflict(refusal(id, &check))),
    }

    let message = format!("Undo transaction {id}");
    let path = format!(
        "{HISTORY}{id}/undo?message={}",
        urlencoding::encode(&message)
    );
    let resp = client.post_raw(&path).await.map_err(|e| match e {
        Error::Http(e) => Error::Unconfirmed(unknown_outcome(
            id,
            &format!("no answer to the undo request ({e})"),
        )),
        other => other,
    })?;
    let refused = error_message(&resp.body);
    // Gramps Web reports this as 400, before API 3.26 as 500.
    if matches!(resp.status, 400 | 500) && refused.as_deref() == Some("Object has changed") {
        return Err(refused_while_undoing(id, verdict, &check));
    }
    let status = resp.status;
    let (body, _) = interpret(resp, &UNDO).map_err(|e| match e {
        // A 4xx in Gramps Web's own words is a refusal, made before anything is written.
        Error::Api { status, body } if (400..500).contains(&status) && refused.is_some() => {
            Error::Api {
                status,
                body: format!(
                    "{body} — Gramps Web refused the undo of transaction {id}, nothing \
                     was written."
                ),
            }
        }
        // Anything else may come from a proxy, or from Gramps Web after the undo was
        // written (it updates its search index afterwards).
        Error::Api { status, body } if status != 403 => Error::Api {
            status,
            body: unknown_outcome(id, &body),
        },
        other => other,
    })?;
    if status == 202 {
        return wait_for_task(client, id, &body, poll_delays, verdict, &check).await;
    }
    Ok(undo_summary(id, &body))
}

/// Follows a background undo (`GET /api/tasks/{task_id}`) until it succeeds or fails, or
/// until `poll_delays` runs out: the undo is then still pending, which is not an error.
async fn wait_for_task(
    client: &GrampsClient,
    id: u64,
    accepted: &Value,
    poll_delays: &[Duration],
    verdict: Verdict,
    check: &Value,
) -> Result<Value> {
    let pending = |task_id: &str| {
        json!({
            "undone_transaction_id": id,
            "status": "pending",
            "task_id": task_id,
            "note": format!(
                "Gramps Web accepted the undo as a background task that has not finished \
                 yet. Do not call undo_transaction again: call get_history, the undo is \
                 done once a transaction \"Undo transaction {id}\" appears."
            ),
        })
    };
    let Some(task_id) = accepted["task"]["id"].as_str() else {
        return Ok(pending(""));
    };
    let path = format!("/api/tasks/{}", urlencoding::encode(task_id));
    for delay in poll_delays {
        tokio::time::sleep(*delay).await;
        let task: Value = client.get(&path).await.map_err(|e| Error::Api {
            status: 202,
            body: format!(
                "Gramps Web accepted the undo of transaction {id} as background task \
                 {task_id}, but its state could not be read ({e}). Call get_history: the \
                 undo is done once a transaction \"Undo transaction {id}\" appears."
            ),
        })?;
        match task["state"].as_str() {
            Some("SUCCESS") => return Ok(undo_summary(id, &task["result_object"])),
            Some("FAILURE") => {
                let reason = task["result"]
                    .as_str()
                    .or(task["info"].as_str())
                    .unwrap_or("no reason given");
                if reason.contains("Object has changed") {
                    return Err(refused_while_undoing(id, verdict, check));
                }
                // It may have failed after the write, while updating the search index.
                return Err(Error::Api {
                    status: 500,
                    body: unknown_outcome(
                        id,
                        &format!("the background undo of transaction {id} failed: {reason}"),
                    ),
                });
            }
            _ => {}
        }
    }
    Ok(pending(task_id))
}

/// What an undo wrote, from the changes Gramps Web reports having applied
/// (`[{"_class", "handle", "type", "old", "new"}]`).
fn undo_summary(id: u64, applied: &Value) -> Value {
    let mut objects = Objects::default();
    for change in applied.as_array().into_iter().flatten() {
        let Some(object_type) = change["_class"].as_str().and_then(type_for_class) else {
            continue;
        };
        objects.push(|| {
            describe_change(
                object_type,
                &change["handle"],
                change["type"].as_str().unwrap_or("unknown"),
                &change["old"],
                &change["new"],
            )
        });
    }
    let mut out = Map::new();
    out.insert("undone_transaction_id".into(), json!(id));
    out.insert("status".into(), json!("done"));
    objects.insert_into(&mut out);
    Value::Object(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn field<'a>(fields: &'a [Value], name: &str) -> &'a Value {
        fields
            .iter()
            .find(|f| f["field"] == name)
            .unwrap_or_else(|| panic!("no entry for `{name}` in {fields:?}"))
    }

    // ── diff_fields ────────────────────────────────────────────────────────

    #[test]
    fn diff_reports_only_changed_top_level_fields() {
        let old = json!({"gender": 1, "gramps_id": "I0001", "private": false});
        let new = json!({"gender": 2, "gramps_id": "I0001", "private": false});
        assert_eq!(
            diff_fields(&old, &new),
            vec![json!({"field": "gender", "old": 1, "new": 2})]
        );
    }

    #[test]
    fn diff_of_identical_objects_is_empty() {
        let person = json!({"gender": 1, "primary_name": {"first_name": "Aldric"}});
        assert!(diff_fields(&person, &person).is_empty());
    }

    #[test]
    fn diff_ignores_the_change_timestamp() {
        let old = json!({"change": 1700000000, "gender": 1});
        let new = json!({"change": 1700000050, "gender": 1});
        assert!(diff_fields(&old, &new).is_empty());
    }

    #[test]
    fn diff_names_nested_fields_by_path() {
        let old =
            json!({"primary_name": {"first_name": "Aldric", "call": "", "type": {"value": 2}}});
        let new =
            json!({"primary_name": {"first_name": "Alaric", "call": "", "type": {"value": 3}}});
        let fields = diff_fields(&old, &new);
        assert_eq!(fields.len(), 2, "got: {fields:?}");
        assert_eq!(
            field(&fields, "primary_name.first_name"),
            &json!({"field": "primary_name.first_name", "old": "Aldric", "new": "Alaric"})
        );
        assert_eq!(field(&fields, "primary_name.type.value")["new"], 3);
    }

    #[test]
    fn diff_compares_same_length_object_lists_item_by_item() {
        let old = json!({"surname_list": [
            {"surname": "Vantongeren", "primary": true},
            {"surname": "Quillfeather", "primary": false},
        ]});
        let new = json!({"surname_list": [
            {"surname": "Vantongeren", "primary": true},
            {"surname": "Quillfether", "primary": false},
        ]});
        assert_eq!(
            diff_fields(&old, &new),
            vec![json!({
                "field": "surname_list[1].surname",
                "old": "Quillfeather",
                "new": "Quillfether",
            })]
        );
    }

    #[test]
    fn diff_reports_added_and_removed_list_items() {
        let old = json!({"family_list": ["f1"], "note_list": ["n1", "n2", "n3"]});
        let new = json!({"family_list": ["f1", "f2"], "note_list": ["n1", "n3"]});
        let fields = diff_fields(&old, &new);
        assert_eq!(
            field(&fields, "family_list"),
            &json!({"field": "family_list", "removed": [], "added": ["f2"]})
        );
        assert_eq!(
            field(&fields, "note_list"),
            &json!({"field": "note_list", "removed": ["n2"], "added": []})
        );
    }

    #[test]
    fn diff_counts_duplicates_in_lists() {
        let old = json!({"tag_list": ["t1", "t1"]});
        let new = json!({"tag_list": ["t1"]});
        assert_eq!(
            diff_fields(&old, &new),
            vec![json!({"field": "tag_list", "removed": ["t1"], "added": []})]
        );
    }

    #[test]
    fn diff_trims_added_list_objects() {
        let old = json!({"event_ref_list": []});
        let new = json!({"event_ref_list": [{
            "_class": "EventRef",
            "attribute_list": [],
            "note_list": [],
            "private": false,
            "ref": "e1",
            "role": {"_class": "EventRoleType", "string": "", "value": 1},
        }]});
        assert_eq!(
            diff_fields(&old, &new),
            vec![json!({
                "field": "event_ref_list",
                "removed": [],
                "added": [{"private": false, "ref": "e1", "role": {"value": 1}}],
            })]
        );
    }

    #[test]
    fn diff_shows_a_list_of_plain_values_whole() {
        let old = json!({"date": {"dateval": [0, 0, 1850, false], "sortval": 2396759}});
        let new = json!({"date": {"dateval": [7, 11, 1850, false], "sortval": 2397069}});
        let fields = diff_fields(&old, &new);
        assert_eq!(
            field(&fields, "date.dateval"),
            &json!({
                "field": "date.dateval",
                "old": [0, 0, 1850, false],
                "new": [7, 11, 1850, false],
            })
        );
    }

    #[test]
    fn diff_treats_a_missing_field_as_null() {
        let old = json!({"place": "p1"});
        let new = json!({"place": "p1", "description": "Baptism"});
        assert_eq!(
            diff_fields(&old, &new),
            vec![json!({"field": "description", "old": null, "new": "Baptism"})]
        );
    }

    #[test]
    fn diff_reports_a_change_of_kind_whole() {
        let old = json!({"date": null});
        let new = json!({"date": {"_class": "Date", "text": "about 1850", "dateval": []}});
        assert_eq!(
            diff_fields(&old, &new),
            vec![json!({"field": "date", "old": null, "new": {"text": "about 1850"}})]
        );
    }

    #[test]
    fn diff_shortens_long_text_around_the_first_difference() {
        let head = "a".repeat(500);
        let old = json!({"text": {"string": format!("{head}OLD{}", "z".repeat(500))}});
        let new = json!({"text": {"string": format!("{head}NEW{}", "z".repeat(500))}});
        let fields = diff_fields(&old, &new);
        let entry = field(&fields, "text.string");
        let old_text = entry["old"].as_str().unwrap();
        let new_text = entry["new"].as_str().unwrap();
        assert!(old_text.contains("OLD") && new_text.contains("NEW"));
        assert_ne!(old_text, new_text);
        assert!(old_text.starts_with('…') && old_text.ends_with("… (1003 chars)"));
        assert!(
            old_text.chars().count() < MAX_TEXT_CHARS + 20,
            "got {} chars",
            old_text.chars().count()
        );
    }

    #[test]
    fn diff_keeps_short_text_whole() {
        let old = json!({"title": "Parish register"});
        let new = json!({"title": "Parish register of Saint-Aubin"});
        assert_eq!(
            diff_fields(&old, &new),
            vec![json!({
                "field": "title",
                "old": "Parish register",
                "new": "Parish register of Saint-Aubin",
            })]
        );
    }

    #[test]
    fn shorten_pair_cuts_on_characters_not_bytes() {
        let old = "é".repeat(300);
        let new = format!("{}è", "é".repeat(299));
        let (old, new) = shorten_pair(&old, &new);
        assert_ne!(old, new);
        assert!(new.contains('è'));
    }

    // ── trim ───────────────────────────────────────────────────────────────

    #[test]
    fn trim_drops_empty_fields_and_class_markers() {
        let person = json!({
            "_class": "Person",
            "address_list": [],
            "gender": 0,
            "gramps_id": "I0001",
            "primary_name": {"_class": "Name", "call": "", "first_name": "Bertille", "date": {"_class": "Date", "text": ""}},
            "private": false,
        });
        assert_eq!(
            trim(&person),
            json!({
                "gender": 0,
                "gramps_id": "I0001",
                "primary_name": {"first_name": "Bertille"},
                "private": false,
            })
        );
    }

    #[test]
    fn trim_drops_a_date_that_says_nothing_but_keeps_a_text_only_date() {
        let empty = json!({"_class": "Date", "calendar": 0, "dateval": [0, 0, 0, false],
            "modifier": 0, "newyear": 0, "quality": 0, "sortval": 0, "text": ""});
        let name = json!({"first_name": "Bertille", "date": empty});
        assert_eq!(trim(&name), json!({"first_name": "Bertille"}));

        let text_only = json!({"_class": "Date", "dateval": [0, 0, 0, false], "sortval": 0,
            "text": "harvest time"});
        assert_eq!(
            trim(&json!({"date": text_only})),
            json!({"date": {"dateval": [0, 0, 0, false], "sortval": 0, "text": "harvest time"}})
        );
    }

    #[test]
    fn trim_shortens_long_text() {
        let text = "x".repeat(MAX_TEXT_CHARS + 50);
        let trimmed = trim(&json!(text));
        let trimmed = trimmed.as_str().unwrap();
        assert!(trimmed.ends_with("… (250 chars)"), "got: {trimmed}");
    }

    // ── Arguments ──────────────────────────────────────────────────────────

    #[test]
    fn parse_time_accepts_dates_and_date_times() {
        assert_eq!(parse_time("after", "1970-01-02"), Ok(86400.0));
        assert_eq!(parse_time("after", "1970-01-02T00:00:10Z"), Ok(86410.0));
        assert_eq!(parse_time("after", "1970-01-02T00:00:10"), Ok(86410.0));
        assert_eq!(
            parse_time("after", "1970-01-02T01:00:00+01:00"),
            Ok(86400.0)
        );
        assert_eq!(parse_time("after", " 1970-01-01T00:00:00.5Z "), Ok(0.5));
    }

    #[test]
    fn parse_time_rejects_anything_else_naming_the_field() {
        let err = parse_time("before", "last week").unwrap_err();
        assert!(
            err.contains("`before`") && err.contains("last week"),
            "got: {err}"
        );
    }

    #[test]
    fn format_time_is_iso_utc_to_the_second() {
        assert_eq!(
            format_time(&json!(86410.75)).as_deref(),
            Some("1970-01-02T00:00:10Z")
        );
        assert_eq!(format_time(&json!(null)), None);
    }

    #[test]
    fn resolve_request_defaults_to_the_newest_page() {
        let request = resolve_request(HistoryArgs::default()).unwrap();
        assert_eq!(
            request,
            HistoryRequest::List(HistoryFilter {
                object: None,
                after: None,
                before: None,
                user: None,
                limit: DEFAULT_LIMIT,
                page: 1,
            })
        );
    }

    #[test]
    fn resolve_request_maps_the_object_type_to_its_gramps_class() {
        let request = resolve_request(HistoryArgs {
            object_type: Some("media"),
            handle: Some("m1".into()),
            limit: Some(1000),
            ..Default::default()
        })
        .unwrap();
        let HistoryRequest::List(filter) = request else {
            panic!("expected a list request");
        };
        assert_eq!(filter.object, Some(("Media", "m1".to_string())));
        assert_eq!(filter.limit, MAX_LIMIT);
    }

    #[test]
    fn resolve_request_needs_object_type_and_handle_together() {
        let err = resolve_request(HistoryArgs {
            handle: Some("p1".into()),
            ..Default::default()
        })
        .unwrap_err();
        assert!(err.contains("both"), "got: {err}");
    }

    #[test]
    fn resolve_request_ties_detail_to_one_transaction() {
        let err = resolve_request(HistoryArgs {
            detail: Some(true),
            ..Default::default()
        })
        .unwrap_err();
        assert!(err.contains("transaction_id"), "got: {err}");

        let err = resolve_request(HistoryArgs {
            transaction_id: Some(4),
            user: Some("amelie".into()),
            ..Default::default()
        })
        .unwrap_err();
        assert!(err.contains("alone"), "got: {err}");

        assert_eq!(
            resolve_request(HistoryArgs {
                transaction_id: Some(4),
                detail: Some(true),
                ..Default::default()
            }),
            Ok(HistoryRequest::Transaction {
                id: 4,
                detail: true
            })
        );
    }

    #[test]
    fn every_object_type_has_a_gramps_class() {
        for object_type in [
            "person",
            "family",
            "event",
            "place",
            "note",
            "citation",
            "source",
            "media",
            "repository",
            "tag",
        ] {
            let class = class_for_type(object_type).unwrap();
            assert_eq!(type_for_class(class), Some(object_type));
        }
    }

    // ── Shaping ────────────────────────────────────────────────────────────

    /// A transaction as `GET /api/transactions/history/` returns it for "create a family
    /// with a father": two real changes and two reference-table rows (class "7").
    fn family_transaction() -> Value {
        json!({
            "id": 9,
            "connection": {"id": 9, "timestamp": 86400.1, "user": {"name": "amelie", "full_name": "Amelie"}},
            "description": "New Family",
            "first": 1,
            "last": 4,
            "undo": false,
            "timestamp": 86400.4,
            "changes": [
                {"id": 1, "obj_class": "7", "trans_type": 0, "obj_handle": "p1", "ref_handle": "f1"},
                {"id": 2, "obj_class": "Person", "trans_type": 1, "obj_handle": "p1",
                 "old_data": {"gramps_id": "I0001", "family_list": [], "change": 1},
                 "new_data": {"gramps_id": "I0001", "family_list": ["f1"], "change": 2}},
                {"id": 3, "obj_class": "7", "trans_type": 0, "obj_handle": "f1", "ref_handle": "p1"},
                {"id": 4, "obj_class": "Family", "trans_type": 0, "obj_handle": "f1",
                 "old_data": null,
                 "new_data": {"_class": "Family", "gramps_id": "F0001", "father_handle": "p1", "child_ref_list": []}},
            ],
        })
    }

    #[test]
    fn compact_transaction_lists_objects_without_reference_rows() {
        assert_eq!(
            compact_transaction(&family_transaction()),
            json!({
                "transaction_id": 9,
                "time": "1970-01-02T00:00:00Z",
                "user": "amelie",
                "description": "New Family",
                "objects": [
                    {"object_type": "person", "handle": "p1", "change": "update"},
                    {"object_type": "family", "handle": "f1", "change": "add"},
                ],
            })
        );
    }

    #[test]
    fn compact_transaction_caps_the_object_list() {
        let changes: Vec<Value> = (0..MAX_OBJECTS + 7)
            .map(|n| json!({"obj_class": "Person", "trans_type": 2, "obj_handle": format!("p{n}")}))
            .collect();
        let compact = compact_transaction(&json!({"id": 1, "changes": changes}));
        assert_eq!(compact["objects"].as_array().unwrap().len(), MAX_OBJECTS);
        assert_eq!(compact["objects_omitted"], 7);
    }

    #[test]
    fn detailed_transaction_shows_changed_fields_and_new_objects() {
        let detailed = detailed_transaction(&family_transaction());
        assert_eq!(
            detailed["objects"],
            json!([
                {
                    "object_type": "person",
                    "handle": "p1",
                    "gramps_id": "I0001",
                    "change": "update",
                    "fields": [{"field": "family_list", "removed": [], "added": ["f1"]}],
                },
                {
                    "object_type": "family",
                    "handle": "f1",
                    "gramps_id": "F0001",
                    "change": "add",
                    "new": {"father_handle": "p1"},
                },
            ])
        );
        assert_eq!(detailed["description"], "New Family");
    }

    #[test]
    fn compact_check_reports_conflicts_with_a_hint() {
        let body = json!({
            "transaction_id": 2,
            "can_undo_without_force": false,
            "total_changes": 1,
            "conflicts_count": 1,
            "conflicts": [{
                "change_index": 0,
                "object_class": "Person",
                "handle": "p1",
                "conflict_type": "object_changed",
                "description": "Object Person with handle p1 has been modified since the original transaction",
            }],
        });
        assert_eq!(verdict(&body), Verdict::Conflict);
        let check = compact_check(2, &body, Verdict::Conflict);
        assert_eq!(check["can_undo"], false);
        assert_eq!(check["conflicts"][0]["object_type"], "person");
        assert_eq!(check["conflicts"][0]["conflict"], "object_changed");
        assert!(check["hint"].as_str().unwrap().contains("get_history"));

        let text = refusal(2, &check);
        assert!(text.contains("nothing was written"), "got: {text}");
        assert!(text.contains("person p1"), "got: {text}");
        assert!(text.contains("has been modified since"), "got: {text}");
    }

    #[test]
    fn compact_check_without_conflict_allows_the_undo() {
        let body = json!({
            "can_undo_without_force": true,
            "total_changes": 2,
            "conflicts": [],
        });
        assert_eq!(verdict(&body), Verdict::Clear);
        assert_eq!(
            compact_check(5, &body, Verdict::Clear),
            json!({"transaction_id": 5, "can_undo": true, "changes": 2, "conflicts": []})
        );
    }

    #[test]
    fn check_does_not_allow_an_undo_on_an_unexpected_answer() {
        assert_eq!(verdict(&json!({})), Verdict::Conflict);
        assert_eq!(
            compact_check(5, &json!({}), Verdict::Conflict)["can_undo"],
            false
        );
    }

    #[test]
    fn check_of_a_transaction_without_changes_says_there_is_nothing_to_undo() {
        let body = json!({
            "can_undo_without_force": true,
            "total_changes": 0,
            "conflicts": [],
        });
        assert_eq!(verdict(&body), Verdict::Empty);
        let check = compact_check(1, &body, Verdict::Empty);
        assert_eq!(check["can_undo"], false);
        assert_eq!(check["conflicts"], json!([]));
        assert!(
            check["hint"]
                .as_str()
                .unwrap()
                .contains("recorded no changes"),
            "got: {check}"
        );
    }

    fn object_changed(class: &str, handle: &str) -> Value {
        json!({
            "object_class": class,
            "handle": handle,
            "conflict_type": "object_changed",
            "description": format!("Object {class} with handle {handle} has been modified since the original transaction"),
        })
    }

    fn write(class: &str, handle: &str, trans_type: u8) -> Value {
        json!({"obj_class": class, "obj_handle": handle, "trans_type": trans_type})
    }

    /// What a person merge that also merges two families records: the survivor twice.
    fn merge_with_families() -> Value {
        json!({"id": 15, "changes": [
            write("Person", "survivor", 1),
            write("7", "survivor", 0),
            write("Person", "survivor", 1),
            write("Person", "mother", 1),
            write("Family", "f2", 2),
            write("Family", "f1", 1),
            write("Person", "duplicate", 2),
        ]})
    }

    fn failed_check(conflicts: Vec<Value>) -> Value {
        json!({"can_undo_without_force": false, "total_changes": 6, "conflicts": conflicts})
    }

    #[test]
    fn conflict_on_one_of_two_writes_of_an_object_may_be_false() {
        let check = failed_check(vec![object_changed("Person", "survivor")]);
        assert_eq!(verdict(&check), Verdict::Conflict);
        assert!(only_object_changed(&check));
        assert!(may_be_false(&check, &merge_with_families()));

        let shown = compact_check(15, &check, Verdict::CannotTell);
        assert_eq!(shown["can_undo"], "unknown", "got: {shown}");
        assert!(
            shown["hint"].as_str().unwrap().contains("cannot tell"),
            "got: {shown}"
        );
        assert_eq!(shown["conflicts"][0]["handle"], "survivor");
    }

    #[test]
    fn conflict_on_every_write_of_an_object_is_real() {
        // The survivor was edited since: neither of its two writes matches it.
        let check = failed_check(vec![
            object_changed("Person", "survivor"),
            object_changed("Person", "survivor"),
        ]);
        assert!(!may_be_false(&check, &merge_with_families()));
    }

    #[test]
    fn conflict_on_an_object_written_once_is_real() {
        let check = failed_check(vec![object_changed("Person", "mother")]);
        assert!(!may_be_false(&check, &merge_with_families()));
        // Even next to one that may be false.
        let check = failed_check(vec![
            object_changed("Person", "survivor"),
            object_changed("Person", "mother"),
        ]);
        assert!(!may_be_false(&check, &merge_with_families()));
    }

    #[test]
    fn conflict_on_an_object_the_transaction_does_not_list_is_real() {
        let check = failed_check(vec![object_changed("Person", "stranger")]);
        assert!(!may_be_false(&check, &merge_with_families()));
        // Same handle, other class.
        let check = failed_check(vec![object_changed("Family", "survivor")]);
        assert!(!may_be_false(&check, &merge_with_families()));
        assert!(!may_be_false(&failed_check(vec![]), &merge_with_families()));
        assert!(!may_be_false(
            &failed_check(vec![json!({"conflict_type": "object_changed"})]),
            &merge_with_families()
        ));
    }

    #[test]
    fn other_kinds_of_conflict_are_never_passed_to_the_undo() {
        let mut exists = object_changed("Person", "survivor");
        exists["conflict_type"] = json!("object_exists");
        assert!(!only_object_changed(&failed_check(vec![exists.clone()])));
        assert!(!only_object_changed(&failed_check(vec![
            object_changed("Person", "survivor"),
            exists,
        ])));
        let mut failed = object_changed("Person", "survivor");
        failed["conflict_type"] = json!("check_failed");
        assert!(!only_object_changed(&failed_check(vec![failed])));
        assert!(!only_object_changed(&failed_check(vec![])));
    }

    #[test]
    fn refusal_while_undoing_names_the_candidates_when_the_check_could_not_tell() {
        let check = compact_check(
            15,
            &failed_check(vec![object_changed("Person", "survivor")]),
            Verdict::CannotTell,
        );
        let text = refused_while_undoing(15, Verdict::CannotTell, &check).to_string();
        assert!(text.contains("nothing was written"), "got: {text}");
        assert!(text.contains("person survivor"), "got: {text}");
        assert!(text.contains("get_history"), "got: {text}");

        let text = refused_while_undoing(15, Verdict::Clear, &check).to_string();
        assert!(
            text.contains("between the check and the undo"),
            "got: {text}"
        );
    }

    #[test]
    fn compact_transaction_lists_an_object_once_per_kind_of_change() {
        let compact = compact_transaction(&merge_with_families());
        assert_eq!(
            compact["objects"],
            json!([
                {"object_type": "person", "handle": "survivor", "change": "update"},
                {"object_type": "person", "handle": "mother", "change": "update"},
                {"object_type": "family", "handle": "f2", "change": "delete"},
                {"object_type": "family", "handle": "f1", "change": "update"},
                {"object_type": "person", "handle": "duplicate", "change": "delete"},
            ])
        );
    }

    #[test]
    fn huge_transaction_is_capped_and_counted_without_building_every_entry() {
        let changes: Vec<Value> = (0..50_000)
            .flat_map(|i| {
                let handle = format!("h{i}");
                [write("Person", &handle, 2), write("Person", &handle, 2)]
            })
            .collect();
        let tx = json!({"id": 9, "changes": changes});
        let started = std::time::Instant::now();
        let compact = compact_transaction(&tx);
        assert!(
            started.elapsed() < Duration::from_secs(5),
            "took {:?}",
            started.elapsed()
        );
        assert_eq!(compact["objects"].as_array().unwrap().len(), MAX_OBJECTS);
        assert_eq!(compact["objects_omitted"], 50_000 - MAX_OBJECTS);

        let detailed = detailed_transaction(&tx);
        assert_eq!(detailed["objects"].as_array().unwrap().len(), MAX_OBJECTS);
        assert_eq!(detailed["objects_omitted"], 100_000 - MAX_OBJECTS);
    }

    #[test]
    fn handles_that_would_change_the_route_are_rejected() {
        for handle in ["", "  ", ".", "..", "a/b", "/", "a b", "a\\b", "../people"] {
            let error = resolve_request(HistoryArgs {
                object_type: Some("person"),
                handle: Some(handle.to_string()),
                ..Default::default()
            })
            .expect_err(handle);
            assert!(error.contains("`handle`"), "{handle:?} gave: {error}");
        }
        let request = resolve_request(HistoryArgs {
            object_type: Some("person"),
            handle: Some(" a1b2-c3_d4.e5 ".to_string()),
            ..Default::default()
        })
        .unwrap();
        let HistoryRequest::List(filter) = request else {
            panic!("expected a list request");
        };
        assert_eq!(filter.object, Some(("Person", "a1b2-c3_d4.e5".to_string())));
    }

    #[test]
    fn every_object_type_has_a_history_class() {
        for object_type in [
            "person",
            "family",
            "event",
            "place",
            "note",
            "citation",
            "source",
            "media",
            "repository",
            "tag",
        ] {
            let class = class_for_type(object_type).unwrap();
            assert_eq!(type_for_class(class), Some(object_type));
        }
        let error = resolve_request(HistoryArgs {
            object_type: Some("people"),
            handle: Some("a1".to_string()),
            ..Default::default()
        })
        .unwrap_err();
        assert!(error.contains("unknown object_type"), "got: {error}");
    }

    #[test]
    fn undo_summary_says_what_was_written() {
        let applied = json!([{
            "_class": "Person",
            "handle": "p1",
            "type": "update",
            "old": {"gramps_id": "I0001", "gender": 2},
            "new": {"gramps_id": "I0001", "gender": 1},
        }]);
        assert_eq!(
            undo_summary(3, &applied),
            json!({
                "undone_transaction_id": 3,
                "status": "done",
                "objects": [{
                    "object_type": "person",
                    "handle": "p1",
                    "gramps_id": "I0001",
                    "change": "update",
                    "fields": [{"field": "gender", "old": 2, "new": 1}],
                }],
            })
        );
    }

    // ── Errors ─────────────────────────────────────────────────────────────

    fn raw(status: u16, body: &str) -> RawResponse {
        RawResponse {
            status,
            total_count: None,
            body: body.to_string(),
        }
    }

    #[test]
    fn interpret_tells_a_missing_endpoint_from_a_missing_transaction() {
        let err = interpret(raw(404, r#"{"code":404,"status":"Not Found"}"#), &READ).unwrap_err();
        assert!(matches!(err, Error::Unsupported(_)), "got: {err:?}");
        assert!(
            err.to_string().starts_with("not supported by this server"),
            "got: {err}"
        );

        let body = r#"{"error": {"code": 404, "message": "Transaction 99 not found"}}"#;
        let err = interpret(raw(404, body), &READ).unwrap_err();
        assert!(matches!(err, Error::NotFound(_)), "got: {err:?}");
        assert!(err.to_string().contains("Transaction 99"), "got: {err}");
    }

    #[test]
    fn interpret_explains_an_unknown_user_filter() {
        let body = r#"{"error":{"code":422,"message":"query: user: Unknown field."}}"#;
        let err = interpret(raw(422, body), &READ).unwrap_err();
        assert!(matches!(err, Error::Unsupported(_)), "got: {err:?}");
        assert!(err.to_string().contains("3.27"), "got: {err}");

        let body = r#"{"error":{"code":422,"message":"query: after: Not a valid number."}}"#;
        let err = interpret(raw(422, body), &READ).unwrap_err();
        assert!(
            matches!(err, Error::Api { status: 422, .. }),
            "got: {err:?}"
        );
    }

    #[test]
    fn interpret_names_the_role_a_refused_call_needs() {
        let err = interpret(raw(403, r#"{"code":403,"status":"Forbidden"}"#), &UNDO).unwrap_err();
        assert!(err.to_string().contains("Editor"), "got: {err}");
        let err = interpret(raw(403, ""), &READ).unwrap_err();
        assert!(err.to_string().contains("Member"), "got: {err}");
    }
}
