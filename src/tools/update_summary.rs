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

//! What an `update_*` call reports back.
//!
//! Gramps Web answers a PUT with its transaction: one entry per object written, each with
//! the whole object before (`old`) and after (`new`). That is the `"full"` response. The
//! default `"summary"` response is built here, from three things the update already holds
//! — the object as read, the object as sent and that transaction — with no further request.
//!
//! The object read and the object sent are in the form `get_object` returns and `update_*`
//! takes (`"type": "Birth Name"`); the transaction is in Gramps' own form
//! (`"type": {"_class": "NameType", "string": "", "value": 2}`). The summary lists fields in
//! the first form, the one the caller reads and writes, and uses the second to check them:
//! a field sent but stored as it was is moved out of the list, and a field the server
//! changed by itself is added to it.
//!
//! The read tools leave empty members out by default, and the server fills in what a PUT
//! leaves out. A record sent back the way `get_object` printed it is therefore the record
//! the update reads in full, and is treated as such: when comparing ([`diff`]) and when
//! deciding whether there is anything to write ([`stored_as_read`]).

use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};

use serde_json::{json, Map, Value};

/// The longest text a summary shows whole, in characters. Longer text is cut, with `…` at
/// each cut and the full length after it: `…excerpt… [3012 chars]`.
const MAX_TEXT_CHARS: usize = 200;

/// How much unchanged text is kept on each side of the change when both the old and the
/// new value of a field are shown and one of them is over [`MAX_TEXT_CHARS`].
const CONTEXT_CHARS: usize = 40;

/// The field Gramps stamps with the time of every write: it differs in every transaction
/// and says nothing about what was changed.
const CHANGE_STAMP: &str = "change";

/// The marker Gramps puts on every object and record in its own form. It names the kind of
/// thing and is never a change.
const CLASS_MARKER: &str = "_class";

/// Members for which an empty text is not what Gramps Web stores when a PUT leaves them out:
/// it puts a default type or colour there, or null. Measured on Gramps Web API 3.23.1,
/// 3.26.0 and 3.27.2, on every member of every object type. (`value` is the one of a text
/// tag; an attribute's `value` shares the name and is written for nothing.)
const EMPTY_TEXT_IS_NOT_THE_DEFAULT: [&str; 10] = [
    "color",
    "format",
    "frel",
    "media_type",
    "mrel",
    "place_type",
    "role",
    "source_handle",
    "type",
    "value",
];

/// The same for null: an event's `place` left out is stored as an empty text.
const NULL_IS_NOT_THE_DEFAULT: [&str; 1] = ["place"];

/// Changed fields by dotted path (`primary_name.surname_list[0].surname`), each with what
/// to show for it.
type Changes = BTreeMap<String, Value>;

/// The result of one `update_*` call, to be rendered as a summary or as the full
/// transaction.
#[derive(Debug)]
pub struct UpdateOutcome {
    object_type: String,
    handle: String,
    /// The object as read.
    before: Value,
    /// The object with the patch merged in: what was sent, if anything was.
    after: Value,
    /// Gramps Web's answer to the PUT. `None` when `after` would be stored as `before`
    /// ([`stored_as_read`]): no PUT is sent then, which spares the tree an empty history
    /// entry and the server a cache reset.
    transaction: Option<Value>,
}

impl UpdateOutcome {
    /// `endpoint` is the plural API name the object was read from (`"people"`).
    pub(crate) fn new(
        endpoint: &str,
        handle: &str,
        before: Value,
        after: Value,
        transaction: Option<Value>,
    ) -> Self {
        Self {
            object_type: object_type(endpoint).to_string(),
            handle: handle.to_string(),
            before,
            after,
            transaction,
        }
    }

    /// The `"full"` response: Gramps Web's transaction as it came, or an empty one when
    /// nothing was sent.
    pub fn into_transaction(self) -> Value {
        self.transaction.unwrap_or_else(|| Value::Array(Vec::new()))
    }

    /// The `"summary"` response: which object, whether it was written (`status`), its
    /// fields that changed (`changed`), fields sent but stored as they were (`unchanged`)
    /// and the other objects the server wrote along with it (`also_touched`).
    pub fn summary(&self) -> Value {
        let mut summary = Map::new();
        summary.insert("object_type".into(), json!(self.object_type));
        summary.insert("handle".into(), json!(self.handle));

        let Some(transaction) = &self.transaction else {
            if let Some(id) = gramps_id(&self.after) {
                summary.insert("gramps_id".into(), json!(id));
            }
            summary.insert("status".into(), json!("no change"));
            return Value::Object(summary);
        };

        let entries = transaction.as_array().map_or(&[][..], Vec::as_slice);
        let (target, others): (Vec<&Value>, Vec<&Value>) = entries.iter().partition(|entry| {
            entry["handle"] == self.handle.as_str()
                && entry["_class"]
                    .as_str()
                    .is_some_and(|class| class.eq_ignore_ascii_case(&self.object_type))
        });
        // The object as stored before and after, if the transaction has it.
        let stored = match (target.first(), target.last()) {
            (Some(first), Some(last)) if first["old"].is_object() && last["new"].is_object() => {
                Some((&first["old"], &last["new"]))
            }
            _ => None,
        };

        let mut sent = Changes::new();
        diff("", Some(&self.before), Some(&self.after), &mut sent);
        let (changed, unchanged) = match stored {
            Some((old, new)) => {
                let mut written = Changes::new();
                diff("", Some(old), Some(new), &mut written);
                written.remove(CHANGE_STAMP);
                reconcile(sent, written)
            }
            None => (sent, Vec::new()),
        };

        if let Some(id) = stored
            .and_then(|(_, new)| gramps_id(new))
            .or_else(|| gramps_id(&self.after))
        {
            summary.insert("gramps_id".into(), json!(id));
        }
        summary.insert("status".into(), json!("updated"));
        summary.insert("changed".into(), json!(changed));
        if !unchanged.is_empty() {
            summary.insert("unchanged".into(), json!(unchanged));
        }
        let also_touched = also_touched(&others);
        if !also_touched.is_empty() {
            summary.insert("also_touched".into(), Value::Array(also_touched));
        }
        Value::Object(summary)
    }
}

/// The singular object type for a plural API endpoint name.
fn object_type(endpoint: &str) -> &str {
    match endpoint {
        "people" => "person",
        "families" => "family",
        "events" => "event",
        "places" => "place",
        "sources" => "source",
        "citations" => "citation",
        "repositories" => "repository",
        "notes" => "note",
        "tags" => "tag",
        other => other,
    }
}

fn gramps_id(object: &Value) -> Option<&str> {
    object["gramps_id"].as_str().filter(|id| !id.is_empty())
}

/// Whether sending `sent` would leave the object just `read` as it is stored, so that the
/// PUT can be skipped.
///
/// True when the two are equal, and when all that `sent` lacks is members that are empty
/// in `read` and that Gramps Web puts back empty when a PUT leaves them out: `"text": null`
/// in a patch, or a record of a list sent back the way `get_object` printed it. Anything
/// else is a write: a member `read` does not have (the server checks its name), `1.0` for
/// `1` or `0` for `false` (it stores what it is sent), and the few members whose default
/// is not the empty value read.
pub(crate) fn stored_as_read(read: &Value, sent: &Value) -> bool {
    match (read, sent) {
        (Value::Object(read), Value::Object(sent)) => {
            sent.iter()
                .all(|(key, sent)| read.get(key).is_some_and(|read| stored_as_read(read, sent)))
                && read
                    .iter()
                    .all(|(key, read)| sent.contains_key(key) || put_back_when_left_out(key, read))
        }
        (Value::Array(read), Value::Array(sent)) => {
            read.len() == sent.len()
                && read
                    .iter()
                    .zip(sent)
                    .all(|(read, sent)| stored_as_read(read, sent))
        }
        _ => read == sent,
    }
}

/// Whether Gramps Web stores the member `key`, read as `read`, the same when a PUT leaves
/// it out: it is empty, and empty is its default.
fn put_back_when_left_out(key: &str, read: &Value) -> bool {
    match read {
        Value::Null => !NULL_IS_NOT_THE_DEFAULT.contains(&key),
        Value::String(text) => text.is_empty() && !EMPTY_TEXT_IS_NOT_THE_DEFAULT.contains(&key),
        Value::Array(items) => items.is_empty(),
        Value::Bool(_) | Value::Number(_) | Value::Object(_) => false,
    }
}

/// Records under `path` every difference between `old` and `new` (`None`: no such field).
/// Objects are compared field by field, lists by [`diff_list`]; anything else that differs
/// is one entry with its `old` and `new` value — only one of the two when the field was
/// added or removed. A member left out on one side and empty on the other is no
/// difference, and neither is a `_class` marker.
fn diff(path: &str, old: Option<&Value>, new: Option<&Value>, changes: &mut Changes) {
    match (old, new) {
        (None, None) => {}
        (None, Some(value)) | (Some(value), None) if is_empty(value) => {}
        (Some(old), Some(new)) if old == new => {}
        (Some(Value::Object(old)), Some(Value::Object(new))) => {
            let added = new.keys().filter(|key| !old.contains_key(*key));
            for key in old.keys().chain(added) {
                if key == CLASS_MARKER {
                    continue;
                }
                let path = if path.is_empty() {
                    key.clone()
                } else {
                    format!("{path}.{key}")
                };
                diff(&path, old.get(key), new.get(key), changes);
            }
        }
        (Some(Value::Array(old)), Some(Value::Array(new))) if is_record_list(old, new) => {
            diff_list(path, old, new, changes);
        }
        (Some(Value::String(old)), Some(Value::String(new))) => {
            let (old, new) = shorten_pair(old, new);
            changes.insert(path.to_string(), json!({"old": old, "new": new}));
        }
        _ => {
            let mut entry = Map::new();
            if let Some(old) = old {
                entry.insert("old".into(), display(old));
            }
            if let Some(new) = new {
                entry.insert("new".into(), display(new));
            }
            changes.insert(path.to_string(), Value::Object(entry));
        }
    }
}

/// Whether two lists hold handles (all strings) or records (all objects), the two kinds
/// reported as added / removed items. Any other list — a date's `dateval`, a text tag's
/// ranges — is a single value.
fn is_record_list(old: &[Value], new: &[Value]) -> bool {
    let all = |kind: fn(&Value) -> bool| old.iter().chain(new).all(kind);
    all(Value::is_string) || all(Value::is_object)
}

/// Records how the list at `path` changed.
///
/// Items are matched as the caller sees them: two records are the same when they differ
/// only by empty members left out ([`signature`]). Records edited where they stand — same
/// number of items, and none of those that differ is found elsewhere in the other list —
/// are compared field by field under `path[index]`, so that correcting one surname reports
/// one field. Otherwise the entry lists the items `added` and `removed`, and says
/// `reordered` when the items kept are no longer in the same order; a record that still
/// points at the same object (`ref`) is kept, and compared field by field under its new
/// `path[index]`.
fn diff_list(path: &str, old: &[Value], new: &[Value], changes: &mut Changes) {
    let old_signatures: Vec<String> = old.iter().map(signature).collect();
    let new_signatures: Vec<String> = new.iter().map(signature).collect();

    if old.len() == new.len() {
        let in_old: HashSet<&str> = old_signatures.iter().map(String::as_str).collect();
        let in_new: HashSet<&str> = new_signatures.iter().map(String::as_str).collect();
        let edited_in_place = (0..old.len()).all(|index| {
            old_signatures[index] == new_signatures[index]
                || (old[index].is_object()
                    && reference(&old[index]) == reference(&new[index])
                    && !in_new.contains(old_signatures[index].as_str())
                    && !in_old.contains(new_signatures[index].as_str()))
        });
        if edited_in_place {
            for (index, (before, after)) in old.iter().zip(new).enumerate() {
                diff(
                    &format!("{path}[{index}]"),
                    Some(before),
                    Some(after),
                    changes,
                );
            }
            return;
        }
    }

    // For each item of `new`, the position in `old` of the item it is: first the items that
    // are the same, each taken once, in order.
    let mut unmatched: HashMap<&str, VecDeque<usize>> = HashMap::new();
    for (index, signature) in old_signatures.iter().enumerate() {
        unmatched.entry(signature).or_default().push_back(index);
    }
    let mut origin: Vec<Option<usize>> = new_signatures
        .iter()
        .map(|signature| unmatched.get_mut(signature.as_str())?.pop_front())
        .collect();
    let mut kept = vec![false; old.len()];
    for &index in origin.iter().flatten() {
        kept[index] = true;
    }

    // Then the records left on both sides that point at the same object, when only one on
    // each side does: the same record, edited.
    let mut left_in_old: HashMap<&str, Vec<usize>> = HashMap::new();
    for (index, item) in old.iter().enumerate() {
        if let (false, Some(reference)) = (kept[index], reference(item)) {
            left_in_old.entry(reference).or_default().push(index);
        }
    }
    let mut left_in_new: HashMap<&str, Vec<usize>> = HashMap::new();
    for (index, item) in new.iter().enumerate() {
        if let (None, Some(reference)) = (origin[index], reference(item)) {
            left_in_new.entry(reference).or_default().push(index);
        }
    }
    for (reference, positions) in left_in_new {
        if let (&[position], Some(&[old_position])) = (
            &positions[..],
            left_in_old.get(reference).map(Vec::as_slice),
        ) {
            origin[position] = Some(old_position);
            kept[old_position] = true;
            diff(
                &format!("{path}[{position}]"),
                Some(&old[old_position]),
                Some(&new[position]),
                changes,
            );
        }
    }

    let added: Vec<Value> = new
        .iter()
        .zip(&origin)
        .filter(|(_, origin)| origin.is_none())
        .map(|(item, _)| display(item))
        .collect();
    let removed: Vec<Value> = old
        .iter()
        .zip(&kept)
        .filter(|(_, kept)| !**kept)
        .map(|(item, _)| display(item))
        .collect();
    let kept_order: Vec<usize> = origin.into_iter().flatten().collect();

    let mut entry = Map::new();
    if !added.is_empty() {
        entry.insert("added".into(), Value::Array(added));
    }
    if !removed.is_empty() {
        entry.insert("removed".into(), Value::Array(removed));
    }
    if kept_order.windows(2).any(|pair| pair[0] > pair[1]) {
        entry.insert("reordered".into(), json!(true));
    }
    if !entry.is_empty() {
        changes.insert(path.to_string(), Value::Object(entry));
    }
}

/// What makes a list item the item it is, as text to look it up by: the item without its
/// `_class` markers and empty members. A record read in full and the same record as
/// `get_object` prints it have the same signature.
fn signature(item: &Value) -> String {
    present(item).to_string()
}

/// `value` without the `_class` markers and the empty members of its objects.
fn present(value: &Value) -> Value {
    match value {
        Value::Array(items) => Value::Array(items.iter().map(present).collect()),
        Value::Object(members) => Value::Object(
            members
                .iter()
                .filter(|(key, member)| *key != CLASS_MARKER && !is_empty(member))
                .map(|(key, member)| (key.clone(), present(member)))
                .collect(),
        ),
        other => other.clone(),
    }
}

/// The handle of the object a record points at, if it is a reference (an event reference,
/// a child reference…).
fn reference(item: &Value) -> Option<&str> {
    item.get("ref")?.as_str()
}

/// Sorts what was `sent` (the object as read against the object as sent) by what was
/// `written` (the transaction's old object against its new one).
///
/// The two are in different forms, so paths are matched loosely: a sent path is confirmed
/// by a written path equal to it, above it or below it (`primary_name.type` by
/// `primary_name.type.value`). Returns the confirmed fields, plus the written ones that
/// nothing sent accounts for — changed by the server itself, shown in Gramps' own form —
/// and, apart, the paths sent that the server stored as they were, such as a removed field
/// it put back at its default.
fn reconcile(sent: Changes, mut written: Changes) -> (Changes, Vec<String>) {
    let mut changed = Changes::new();
    let mut unchanged = Vec::new();
    for (path, entry) in sent {
        if written.keys().any(|other| related(other, &path)) {
            changed.insert(path, entry);
        } else {
            unchanged.push(path);
        }
    }
    written.retain(|path, _| !changed.keys().any(|other| related(other, path)));
    changed.extend(written);
    (changed, unchanged)
}

/// Whether two paths name the same field or one a part of the other.
fn related(a: &str, b: &str) -> bool {
    let within = |inner: &str, outer: &str| {
        inner
            .strip_prefix(outer)
            .is_some_and(|rest| rest.starts_with(['.', '[']))
    };
    a == b || within(a, b) || within(b, a)
}

/// The other objects in a transaction: one entry each with `object_type`, `handle`,
/// `gramps_id` when it has one, what happened to it (`action`: add, update or delete) and,
/// for an update, the names of its top-level `fields` that changed.
fn also_touched(entries: &[&Value]) -> Vec<Value> {
    // An object written twice in one transaction: its first `old` and its last `new`.
    let mut objects: Vec<(&str, &str, &Value, &Value)> = Vec::new();
    for entry in entries {
        let (Some(class), Some(handle)) = (entry["_class"].as_str(), entry["handle"].as_str())
        else {
            continue;
        };
        match objects
            .iter_mut()
            .find(|(c, h, _, _)| *c == class && *h == handle)
        {
            Some(object) => object.3 = entry,
            None => objects.push((class, handle, entry, entry)),
        }
    }

    objects
        .into_iter()
        .map(|(class, handle, first, last)| {
            let (old, new) = (&first["old"], &last["new"]);
            let mut touched = Map::new();
            touched.insert("object_type".into(), json!(class.to_lowercase()));
            touched.insert("handle".into(), json!(handle));
            if let Some(id) = gramps_id(new).or_else(|| gramps_id(old)) {
                touched.insert("gramps_id".into(), json!(id));
            }
            let action = if old.is_null() { first } else { last };
            touched.insert("action".into(), action["type"].clone());
            if let (Some(old), Some(new)) = (old.as_object(), new.as_object()) {
                let added = new.keys().filter(|key| !old.contains_key(*key));
                let fields: Vec<&String> = old
                    .keys()
                    .chain(added)
                    .filter(|key| *key != CHANGE_STAMP && old.get(*key) != new.get(*key))
                    .collect();
                if !fields.is_empty() {
                    touched.insert("fields".into(), json!(fields));
                }
            }
            Value::Object(touched)
        })
        .collect()
}

/// A value as a summary shows it: long text shortened and, inside objects, `_class`
/// markers and empty members left out, as the read tools leave empty fields out.
fn display(value: &Value) -> Value {
    match value {
        Value::String(text) => Value::String(shorten(text)),
        Value::Array(items) => Value::Array(items.iter().map(display).collect()),
        Value::Object(members) => Value::Object(
            members
                .iter()
                .filter(|(key, member)| *key != CLASS_MARKER && !is_empty(member))
                .map(|(key, member)| (key.clone(), display(member)))
                .collect(),
        ),
        other => other.clone(),
    }
}

fn is_empty(value: &Value) -> bool {
    match value {
        Value::Null => true,
        Value::String(text) => text.is_empty(),
        Value::Array(items) => items.is_empty(),
        Value::Object(members) => members.is_empty(),
        Value::Bool(_) | Value::Number(_) => false,
    }
}

/// `text`, cut after [`MAX_TEXT_CHARS`] characters if it is longer.
fn shorten(text: &str) -> String {
    let chars: Vec<char> = text.chars().collect();
    excerpt(&chars, 0, chars.len())
}

/// The old and the new text of a field. If either is over [`MAX_TEXT_CHARS`], both start
/// [`CONTEXT_CHARS`] before the first character that differs, and the long one stops as
/// far after the last one that does, so that a correction in a long note shows the words
/// around it rather than the top of the note twice.
fn shorten_pair(old: &str, new: &str) -> (String, String) {
    let old: Vec<char> = old.chars().collect();
    let new: Vec<char> = new.chars().collect();
    if old.len() <= MAX_TEXT_CHARS && new.len() <= MAX_TEXT_CHARS {
        return (old.iter().collect(), new.iter().collect());
    }
    let prefix = old.iter().zip(&new).take_while(|(a, b)| a == b).count();
    let suffix = old[prefix..]
        .iter()
        .rev()
        .zip(new[prefix..].iter().rev())
        .take_while(|(a, b)| a == b)
        .count();
    let start = prefix.saturating_sub(CONTEXT_CHARS);
    (
        excerpt(&old, start, old.len() - suffix),
        excerpt(&new, start, new.len() - suffix),
    )
}

/// `chars` whole if it fits in [`MAX_TEXT_CHARS`]. Otherwise the part from `start` to
/// [`CONTEXT_CHARS`] past `changed_end`, [`MAX_TEXT_CHARS`] at most, with `…` at each end
/// that was cut and the full length in brackets after it.
fn excerpt(chars: &[char], start: usize, changed_end: usize) -> String {
    if chars.len() <= MAX_TEXT_CHARS {
        return chars.iter().collect();
    }
    let end = (changed_end + CONTEXT_CHARS)
        .min(start + MAX_TEXT_CHARS)
        .min(chars.len());
    let mut text = String::new();
    if start > 0 {
        text.push('…');
    }
    text.extend(&chars[start..end]);
    if end < chars.len() {
        text.push('…');
    }
    text.push_str(&format!(" [{} chars]", chars.len()));
    text
}

#[cfg(test)]
mod tests {
    use super::*;

    fn changes(old: &Value, new: &Value) -> Value {
        let mut changes = Changes::new();
        diff("", Some(old), Some(new), &mut changes);
        json!(changes)
    }

    /// A person the way `GET /api/people/{handle}` returns it.
    fn person() -> Value {
        json!({
            "handle": "H1",
            "gramps_id": "I0001",
            "change": 1700000000,
            "gender": 0,
            "private": false,
            "birth_ref_index": -1,
            "citation_list": ["C1"],
            "event_ref_list": [],
            "primary_name": {
                "first_name": "Odile",
                "surname_list": [
                    {"connector": "", "origintype": "", "prefix": "", "primary": true, "surname": "Marchetti"},
                ],
                "date": {"dateval": [0, 0, 0, false], "text": "", "year": 0},
                "type": "Birth Name",
            },
        })
    }

    /// The same person the way a transaction holds it: `_class` markers, typed values as
    /// objects, no computed `year`.
    fn stored_person() -> Value {
        json!({
            "_class": "Person",
            "handle": "H1",
            "gramps_id": "I0001",
            "change": 1700000000,
            "gender": 0,
            "private": false,
            "birth_ref_index": -1,
            "citation_list": ["C1"],
            "event_ref_list": [],
            "primary_name": {
                "_class": "Name",
                "first_name": "Odile",
                "surname_list": [{
                    "_class": "Surname",
                    "connector": "",
                    "origintype": {"_class": "NameOriginType", "string": "", "value": 1},
                    "prefix": "",
                    "primary": true,
                    "surname": "Marchetti",
                }],
                "date": {"_class": "Date", "dateval": [0, 0, 0, false], "text": ""},
                "type": {"_class": "NameType", "string": "", "value": 2},
            },
        })
    }

    /// `person()` and `stored_person()` after `edit` was applied to each, as an outcome
    /// whose transaction also stamps a new `change` and carries `others`.
    fn outcome(
        edit_sent: impl Fn(&mut Value),
        edit_stored: impl Fn(&mut Value),
        others: Vec<Value>,
    ) -> UpdateOutcome {
        let mut after = person();
        edit_sent(&mut after);
        let mut new = stored_person();
        new["change"] = json!(1700000123);
        edit_stored(&mut new);
        let mut transaction = others;
        // Gramps Web lists the object asked for last, after those it updated along with it.
        transaction.push(json!({
            "_class": "Person", "handle": "H1", "type": "update",
            "old": stored_person(), "new": new,
        }));
        UpdateOutcome::new("people", "H1", person(), after, Some(json!(transaction)))
    }

    #[test]
    fn nested_field_is_reported_by_dotted_path() {
        let mut new = person();
        new["primary_name"]["first_name"] = json!("Odette");
        new["gender"] = json!(2);
        assert_eq!(
            changes(&person(), &new),
            json!({
                "gender": {"old": 0, "new": 2},
                "primary_name.first_name": {"old": "Odile", "new": "Odette"},
            })
        );
    }

    #[test]
    fn field_added_or_removed_has_one_side_only() {
        let old = json!({"a": 1, "nested": {"b": "x"}});
        let new = json!({"nested": {"c": [1, 2]}, "d": false});
        assert_eq!(
            changes(&old, &new),
            json!({
                "a": {"old": 1},
                "d": {"new": false},
                "nested.b": {"old": "x"},
                "nested.c": {"new": [1, 2]},
            })
        );
    }

    #[test]
    fn member_left_out_on_one_side_and_empty_on_the_other_is_no_difference() {
        let full = json!({
            "_class": "Event",
            "description": "",
            "place": null,
            "note_list": [],
            "date": {"_class": "Date", "text": "", "format": null, "quality": 0},
        });
        let short = json!({"date": {"quality": 0}});
        assert_eq!(changes(&full, &short), json!({}));
        assert_eq!(changes(&short, &full), json!({}));

        // Emptied, or filled: a difference, with both sides shown.
        let filled = json!({"description": "Baptism", "date": {"quality": 0}});
        assert_eq!(
            changes(&filled, &full),
            json!({"description": {"old": "Baptism", "new": ""}})
        );
        assert_eq!(
            changes(&short, &filled),
            json!({"description": {"new": "Baptism"}})
        );
        // One kind of empty for another is not the same value.
        assert_eq!(
            changes(&json!({"place": null}), &json!({"place": ""})),
            json!({"place": {"old": null, "new": ""}})
        );
    }

    #[test]
    fn handle_list_reports_added_removed_and_reordered() {
        let list = |handles: &[&str]| json!({ "note_list": handles });
        let cases = [
            (vec!["A"], vec!["A", "B"], json!({"added": ["B"]})),
            (vec![], vec!["A"], json!({"added": ["A"]})),
            (
                vec!["A", "B", "C"],
                vec!["A", "C"],
                json!({"removed": ["B"]}),
            ),
            (
                vec!["A", "B"],
                vec!["C", "B"],
                json!({"added": ["C"], "removed": ["A"]}),
            ),
            (
                vec!["A", "B", "C"],
                vec!["C", "A", "B"],
                json!({"reordered": true}),
            ),
            (
                vec!["A", "B", "C", "D"],
                vec!["A", "D", "C", "E"],
                json!({"added": ["E"], "removed": ["B"], "reordered": true}),
            ),
            // The same handle twice is two items: one of them was removed.
            (
                vec!["A", "A", "B"],
                vec!["A", "B"],
                json!({"removed": ["A"]}),
            ),
            (
                vec!["A", "B"],
                vec!["B", "A", "A"],
                json!({"added": ["A"], "reordered": true}),
            ),
        ];
        for (old, new, expected) in cases {
            assert_eq!(
                changes(&list(&old), &list(&new)),
                json!({ "note_list": expected }),
                "{old:?} -> {new:?}"
            );
        }
    }

    #[test]
    fn record_edited_in_place_is_reported_field_by_field() {
        let old = json!({"event_ref_list": [
            {"ref": "E1", "role": "Primary", "private": false},
            {"ref": "E2", "role": "Primary", "private": false},
        ]});
        let mut new = old.clone();
        new["event_ref_list"][1]["role"] = json!("Witness");
        new["event_ref_list"][1]["private"] = json!(true);
        assert_eq!(
            changes(&old, &new),
            json!({
                "event_ref_list[1].private": {"old": false, "new": true},
                "event_ref_list[1].role": {"old": "Primary", "new": "Witness"},
            })
        );
    }

    #[test]
    fn records_added_removed_or_moved_are_listed_without_class_or_empty_members() {
        let child = |handle: &str| {
            json!({
                "_class": "ChildRef", "ref": handle, "private": false,
                "citation_list": [], "note_list": [], "frel": "Birth", "mrel": "",
            })
        };
        let shown = |handle: &str| json!({"ref": handle, "private": false, "frel": "Birth"});

        let old = json!({ "child_ref_list": [child("P1"), child("P2")] });
        let new = json!({ "child_ref_list": [child("P1"), child("P2"), child("P3")] });
        assert_eq!(
            changes(&old, &new),
            json!({"child_ref_list": {"added": [shown("P3")]}})
        );

        // Same length, but the first record moved to the end: not an edit in place.
        let new = json!({ "child_ref_list": [child("P2"), child("P1")] });
        assert_eq!(
            changes(&old, &new),
            json!({"child_ref_list": {"reordered": true}})
        );

        // One record replaced while the other moved: the edit shows as removed and added.
        let new = json!({ "child_ref_list": [child("P2"), child("P4")] });
        assert_eq!(
            changes(&old, &new),
            json!({"child_ref_list": {"added": [shown("P4")], "removed": [shown("P1")]}})
        );
    }

    /// An event reference the way the update reads it, every member there.
    fn event_ref(handle: &str, role: &str) -> Value {
        json!({
            "ref": handle, "role": role, "private": false,
            "attribute_list": [], "citation_list": [], "note_list": [],
        })
    }

    /// The same reference the way `get_object` prints it: empty members left out.
    fn short_event_ref(handle: &str, role: &str) -> Value {
        json!({"ref": handle, "role": role, "private": false})
    }

    #[test]
    fn record_sent_back_without_its_empty_members_is_the_same_record() {
        let old = json!({"event_ref_list": [
            event_ref("E1", "Primary"),
            event_ref("E2", "Primary"),
            event_ref("E3", "Witness"),
        ]});

        let same = json!({"event_ref_list": [
            short_event_ref("E1", "Primary"),
            short_event_ref("E2", "Primary"),
            short_event_ref("E3", "Witness"),
        ]});
        assert_eq!(changes(&old, &same), json!({}));

        let one_more = json!({"event_ref_list": [
            short_event_ref("E1", "Primary"),
            short_event_ref("E2", "Primary"),
            short_event_ref("E3", "Witness"),
            short_event_ref("E4", "Primary"),
        ]});
        assert_eq!(
            changes(&old, &one_more),
            json!({"event_ref_list": {"added": [short_event_ref("E4", "Primary")]}})
        );

        let first_gone = json!({"event_ref_list": [
            short_event_ref("E2", "Primary"),
            short_event_ref("E3", "Witness"),
        ]});
        assert_eq!(
            changes(&old, &first_gone),
            json!({"event_ref_list": {"removed": [short_event_ref("E1", "Primary")]}})
        );

        let one_edited = json!({"event_ref_list": [
            short_event_ref("E1", "Primary"),
            short_event_ref("E2", "Witness"),
            short_event_ref("E3", "Witness"),
        ]});
        assert_eq!(
            changes(&old, &one_edited),
            json!({"event_ref_list[1].role": {"old": "Primary", "new": "Witness"}})
        );
    }

    #[test]
    fn record_pointing_at_the_same_object_is_kept_whatever_else_moves() {
        let old = json!({"event_ref_list": [
            event_ref("E1", "Witness"),
            event_ref("E2", "Primary"),
        ]});

        // Edited and moved behind the other one.
        let new = json!({"event_ref_list": [
            short_event_ref("E2", "Primary"),
            short_event_ref("E1", "Primary"),
        ]});
        assert_eq!(
            changes(&old, &new),
            json!({
                "event_ref_list": {"reordered": true},
                "event_ref_list[1].role": {"old": "Witness", "new": "Primary"},
            })
        );

        // Edited while another one is added and a third removed.
        let new = json!({"event_ref_list": [
            short_event_ref("E3", "Primary"),
            short_event_ref("E1", "Primary"),
        ]});
        assert_eq!(
            changes(&old, &new),
            json!({
                "event_ref_list": {
                    "added": [short_event_ref("E3", "Primary")],
                    "removed": [short_event_ref("E2", "Primary")],
                },
                "event_ref_list[1].role": {"old": "Witness", "new": "Primary"},
            })
        );
    }

    #[test]
    fn record_pointing_at_another_object_is_another_record() {
        let old = json!({"event_ref_list": [
            event_ref("E1", "Primary"),
            event_ref("E2", "Primary"),
        ]});
        let new = json!({"event_ref_list": [
            event_ref("E1", "Primary"),
            event_ref("E3", "Primary"),
        ]});
        assert_eq!(
            changes(&old, &new),
            json!({"event_ref_list": {
                "added": [short_event_ref("E3", "Primary")],
                "removed": [short_event_ref("E2", "Primary")],
            }})
        );
    }

    #[test]
    fn object_referenced_twice_is_not_paired_by_guess() {
        let old = json!({"event_ref_list": [
            event_ref("E1", "Primary"),
            event_ref("E1", "Witness"),
            event_ref("E2", "Primary"),
        ]});
        let new = json!({"event_ref_list": [
            event_ref("E2", "Primary"),
            event_ref("E1", "Clergy"),
        ]});
        assert_eq!(
            changes(&old, &new),
            json!({"event_ref_list": {
                "added": [short_event_ref("E1", "Clergy")],
                "removed": [short_event_ref("E1", "Primary"), short_event_ref("E1", "Witness")],
            }})
        );
    }

    #[test]
    fn stored_as_read_when_equal_or_short_of_empty_members_only() {
        let read = json!({
            "handle": "H1",
            "gender": 1,
            "private": false,
            "description": "",
            "place": "",
            "note_list": [],
            "date": {"dateval": [3, 4, 1867, false], "text": "", "format": null},
            "event_ref_list": [event_ref("E1", "Primary")],
        });
        assert!(stored_as_read(&read, &read));

        let mut sent = read.clone();
        sent["event_ref_list"] = json!([short_event_ref("E1", "Primary")]);
        for member in ["description", "place", "note_list"] {
            sent.as_object_mut().expect("an object").remove(member);
        }
        for member in ["text", "format"] {
            sent["date"]
                .as_object_mut()
                .expect("an object")
                .remove(member);
        }
        assert!(stored_as_read(&read, &sent));

        type Edit = fn(&mut Value);
        let written: [(&str, Edit); 9] = [
            ("a value changed", |sent| sent["gender"] = json!(2)),
            ("a float for an integer", |sent| sent["gender"] = json!(1.0)),
            ("a number for a boolean", |sent| sent["private"] = json!(0)),
            ("0 for false in a date", |sent| {
                sent["date"]["dateval"] = json!([3, 4, 1867, 0]);
            }),
            ("a member that is not empty left out", |sent| {
                sent.as_object_mut().expect("an object").remove("gender");
            }),
            ("a member the object read does not have", |sent| {
                sent["nickname"] = json!("");
            }),
            ("one kind of empty for another", |sent| {
                sent["description"] = json!(null)
            }),
            ("a record more", |sent| {
                sent["event_ref_list"] = json!([
                    short_event_ref("E1", "Primary"),
                    short_event_ref("E2", "Primary"),
                ]);
            }),
            ("a record less", |sent| sent["event_ref_list"] = json!([])),
        ];
        for (what, edit) in written {
            let mut sent = read.clone();
            edit(&mut sent);
            assert!(!stored_as_read(&read, &sent), "{what}");
        }
    }

    #[test]
    fn stored_as_read_is_not_assumed_where_empty_is_not_the_default() {
        // Left out, these come back as something else than the empty value read.
        let cases = [
            json!({"type": ""}),
            json!({"color": ""}),
            json!({"place": null}),
            json!({"date": {"format": ""}}),
            json!({"event_ref_list": [{"ref": "E1", "role": ""}]}),
            json!({"child_ref_list": [{"ref": "P1", "frel": "", "mrel": "Birth"}]}),
            // An empty object was never seen in what the server returns.
            json!({"rect": {}}),
        ];
        for read in cases {
            let mut sent = read.clone();
            let emptied = leave_out_first_empty(&mut sent);
            assert!(emptied, "nothing to leave out in {read}");
            assert!(!stored_as_read(&read, &sent), "{read} against {sent}");
        }

        // The usual empty of the same members is the default.
        let read = json!({"place": "", "date": {"format": null}});
        assert!(stored_as_read(&read, &json!({"date": {}})));
    }

    /// Removes the first empty member found in `value`; whether there was one.
    fn leave_out_first_empty(value: &mut Value) -> bool {
        match value {
            Value::Object(members) => {
                let empty = members
                    .iter()
                    .find(|(_, member)| is_empty(member))
                    .map(|(key, _)| key.clone());
                match empty {
                    Some(key) => members.remove(&key).is_some(),
                    None => members.values_mut().any(leave_out_first_empty),
                }
            }
            Value::Array(items) => items.iter_mut().any(leave_out_first_empty),
            _ => false,
        }
    }

    #[test]
    fn list_of_plain_values_is_one_value() {
        let old = json!({"date": {"dateval": [0, 0, 0, false]}, "mixed": ["A"]});
        let new = json!({"date": {"dateval": [3, 4, 1867, false]}, "mixed": ["A", {"ref": "B"}]});
        assert_eq!(
            changes(&old, &new),
            json!({
                "date.dateval": {"old": [0, 0, 0, false], "new": [3, 4, 1867, false]},
                "mixed": {"old": ["A"], "new": ["A", {"ref": "B"}]},
            })
        );
    }

    #[test]
    fn text_up_to_the_limit_is_shown_whole() {
        let text = "é".repeat(MAX_TEXT_CHARS);
        assert_eq!(shorten(&text), text);
        assert_eq!(
            shorten_pair(&text, "short"),
            (text.clone(), "short".to_string())
        );
    }

    #[test]
    fn long_text_is_cut_and_marked_with_its_length() {
        let text = "é".repeat(MAX_TEXT_CHARS + 1);
        assert_eq!(
            shorten(&text),
            format!("{}… [201 chars]", "é".repeat(MAX_TEXT_CHARS))
        );
        // Inside a record too.
        assert_eq!(
            display(&json!({"_class": "Url", "desc": text, "path": ""})),
            json!({"desc": format!("{}… [201 chars]", "é".repeat(MAX_TEXT_CHARS))})
        );
    }

    #[test]
    fn long_text_pair_is_cut_around_the_change() {
        let head = "a".repeat(300);
        let tail = "z".repeat(300);
        let (old, new) = shorten_pair(
            &format!("{head}Marcheti{tail}"),
            &format!("{head}Marchetti{tail}"),
        );
        // The texts part after "Marchet" and meet again at "i": 40 characters are kept
        // before the first point and 40 after the second.
        let (before, after) = ("a".repeat(CONTEXT_CHARS - 7), "z".repeat(CONTEXT_CHARS - 1));
        assert_eq!(old, format!("…{before}Marcheti{after}… [608 chars]"));
        assert_eq!(new, format!("…{before}Marchetti{after}… [609 chars]"));
    }

    #[test]
    fn long_text_pair_marks_only_the_ends_that_were_cut() {
        let long = "b".repeat(500);
        // Differs from the first character: nothing cut at the start. The short side is
        // shown whole.
        assert_eq!(
            shorten_pair("short", &long),
            (
                "short".to_string(),
                format!("{}… [500 chars]", "b".repeat(MAX_TEXT_CHARS))
            )
        );
        // Text appended: the old one ends where the change starts, nothing cut after it.
        let (old, new) = shorten_pair(&long, &format!("{long} and more"));
        assert_eq!(old, format!("…{} [500 chars]", "b".repeat(CONTEXT_CHARS)));
        assert_eq!(
            new,
            format!("…{} and more [509 chars]", "b".repeat(CONTEXT_CHARS))
        );
    }

    #[test]
    fn paths_are_related_only_at_a_field_boundary() {
        assert!(related("primary_name.type", "primary_name.type"));
        assert!(related("primary_name.type", "primary_name.type.value"));
        assert!(related("event_ref_list[0].role.value", "event_ref_list"));
        assert!(!related("note", "note_list"));
        assert!(!related("primary_name.first_name", "primary_name.type"));
    }

    #[test]
    fn summary_without_a_put_says_no_change() {
        let outcome = UpdateOutcome::new("people", "H1", person(), person(), None);
        assert_eq!(
            outcome.summary(),
            json!({
                "object_type": "person",
                "handle": "H1",
                "gramps_id": "I0001",
                "status": "no change",
            })
        );
        assert_eq!(outcome.into_transaction(), json!([]));
    }

    #[test]
    fn full_response_is_the_transaction_untouched() {
        let transaction = json!([{"anything": ["the", "server"], "sent": 1.0}]);
        let outcome = UpdateOutcome::new(
            "people",
            "H1",
            person(),
            person(),
            Some(transaction.clone()),
        );
        assert_eq!(outcome.into_transaction(), transaction);
    }

    #[test]
    fn summary_of_a_rename_is_that_one_field() {
        let rename = |person: &mut Value| person["primary_name"]["first_name"] = json!("Odette");
        assert_eq!(
            outcome(rename, rename, Vec::new()).summary(),
            json!({
                "object_type": "person",
                "handle": "H1",
                "gramps_id": "I0001",
                "status": "updated",
                "changed": {
                    "primary_name.first_name": {"old": "Odile", "new": "Odette"},
                },
            })
        );
    }

    /// A typed value is a string on one side and an object on the other: the summary shows
    /// the string, and the object's change confirms it.
    #[test]
    fn summary_shows_values_in_the_form_they_were_sent() {
        let outcome = outcome(
            |person| {
                person["primary_name"]["type"] = json!("Married Name");
                person["gramps_id"] = json!("I0777");
            },
            |person| {
                person["primary_name"]["type"]["value"] = json!(3);
                person["gramps_id"] = json!("I0777");
            },
            Vec::new(),
        );
        let summary = outcome.summary();
        assert_eq!(summary["gramps_id"], "I0777");
        assert_eq!(
            summary["changed"],
            json!({
                "gramps_id": {"old": "I0001", "new": "I0777"},
                "primary_name.type": {"old": "Birth Name", "new": "Married Name"},
            })
        );
        assert_eq!(summary.get("unchanged"), None);
    }

    #[test]
    fn summary_sets_apart_what_the_server_stored_as_it_was() {
        let outcome = outcome(
            |person| {
                person["gender"] = json!(1);
                person
                    .as_object_mut()
                    .expect("a person is an object")
                    .remove("private");
                person["primary_name"]["date"]["year"] = json!(1867);
            },
            |person| person["gender"] = json!(1),
            Vec::new(),
        );
        let summary = outcome.summary();
        assert_eq!(summary["changed"], json!({"gender": {"old": 0, "new": 1}}));
        assert_eq!(
            summary["unchanged"],
            json!(["primary_name.date.year", "private"])
        );
    }

    #[test]
    fn summary_adds_what_the_server_changed_by_itself() {
        let outcome = outcome(
            |person| person["event_ref_list"] = json!([{"ref": "E1", "role": "Primary"}]),
            |person| {
                person["event_ref_list"] = json!([{
                    "_class": "EventRef", "ref": "E1", "note_list": [],
                    "role": {"_class": "EventRoleType", "string": "", "value": 1},
                }]);
                person["birth_ref_index"] = json!(0);
            },
            Vec::new(),
        );
        assert_eq!(
            outcome.summary()["changed"],
            json!({
                "birth_ref_index": {"old": -1, "new": 0},
                "event_ref_list": {"added": [{"ref": "E1", "role": "Primary"}]},
            })
        );
    }

    #[test]
    fn summary_lists_the_other_objects_of_the_transaction() {
        let touched = |handle: &str, kind: &str, old: Value, new: Value| json!({"_class": "Person", "handle": handle, "type": kind, "old": old, "new": new});
        let others = vec![
            touched(
                "P2",
                "update",
                json!({"gramps_id": "I0002", "change": 1, "family_list": [], "gender": 1}),
                json!({"gramps_id": "I0002", "change": 2, "family_list": ["F1"], "gender": 1}),
            ),
            json!({
                "_class": "Tag", "handle": "T1", "type": "add",
                "old": null, "new": {"name": "to check"},
            }),
            touched("P3", "delete", json!({"gramps_id": "I0003"}), Value::Null),
            // Written twice: one entry, with the fields that differ from first to last.
            touched(
                "P2",
                "update",
                json!({"gramps_id": "I0002", "change": 2, "family_list": ["F1"], "gender": 1}),
                json!({"gramps_id": "I0002", "change": 2, "family_list": ["F1"], "gender": 0}),
            ),
            json!("not an entry"),
        ];
        let rename = |person: &mut Value| person["primary_name"]["first_name"] = json!("Odette");
        assert_eq!(
            outcome(rename, rename, others).summary()["also_touched"],
            json!([
                {
                    "object_type": "person", "handle": "P2", "gramps_id": "I0002",
                    "action": "update", "fields": ["family_list", "gender"],
                },
                {"object_type": "tag", "handle": "T1", "action": "add"},
                {"object_type": "person", "handle": "P3", "gramps_id": "I0003", "action": "delete"},
            ])
        );
    }

    /// An answer that is not the transaction expected (another server, a proxy): the
    /// summary falls back on what was sent rather than failing a write that went through.
    #[test]
    fn summary_survives_an_unexpected_transaction() {
        let mut after = person();
        after["gender"] = json!(1);
        for transaction in [
            json!({"message": "ok"}),
            json!([]),
            json!([{"_class": "Person", "handle": "H1", "type": "update"}]),
            json!([{"_class": "Family", "handle": "H1", "old": {}, "new": {"gender": 5}}]),
        ] {
            let outcome =
                UpdateOutcome::new("people", "H1", person(), after.clone(), Some(transaction));
            let summary = outcome.summary();
            assert_eq!(summary["status"], "updated");
            assert_eq!(summary["changed"], json!({"gender": {"old": 0, "new": 1}}));
            assert_eq!(summary.get("unchanged"), None);
        }
    }

    #[test]
    fn object_type_is_the_singular_of_every_endpoint() {
        let endpoints = [
            ("people", "person"),
            ("families", "family"),
            ("events", "event"),
            ("places", "place"),
            ("sources", "source"),
            ("citations", "citation"),
            ("repositories", "repository"),
            ("notes", "note"),
            ("tags", "tag"),
            ("media", "media"),
        ];
        for (endpoint, expected) in endpoints {
            assert_eq!(object_type(endpoint), expected);
        }
    }
}
