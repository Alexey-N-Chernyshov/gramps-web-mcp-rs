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

use std::{ops::RangeInclusive, time::Duration};

use crate::client::{Error, GrampsClient, Result};

/// Bounds of the random pause before [`read_modify_write`] reads again after a 412, so that
/// two writers refused together do not collide again.
const RETRY_PAUSE_MS: RangeInclusive<u64> = 50..=250;

fn validate_patch<'a>(
    data: &'a serde_json::Value,
    handle: &str,
) -> Result<&'a serde_json::Map<String, serde_json::Value>> {
    let patch = data.as_object().ok_or_else(|| {
        Error::Validation(
            "`data` must be a JSON object — pass only the fields you want to change".to_string(),
        )
    })?;
    if patch.is_empty() {
        return Err(Error::Validation(
            "`data` is empty — nothing to update. Pass only the fields you want to change; \
             use get_object first if you need to see the current values"
                .to_string(),
        ));
    }
    if let Some(patch_handle) = patch.get("handle") {
        if patch_handle.as_str() != Some(handle) {
            return Err(Error::Validation(format!(
                "`data.handle` ({patch_handle}) does not match the `handle` argument \
                 (\"{handle}\") — refusing to update"
            )));
        }
    }
    Ok(patch)
}

/// The URL for update's own read-modify-write GET — deliberately never takes
/// `keys`/`strip`/`profile` (see `fetch_path_has_no_query_params` below): any such filter
/// would hand `current_obj` an incomplete object, and the PUT that follows replaces the
/// record wholesale, so whatever the GET left out is gone for good. `profile` specifically
/// is a read-only, server-computed summary — it must never round-trip into a PUT body.
fn fetch_path(endpoint: &str, handle: &str) -> String {
    format!("/api/{endpoint}/{handle}")
}

/// JSON Merge Patch (RFC 7396 §2 `MergePatch`): non-object `patch` replaces `target`
/// wholesale; object `patch` coerces `target` to an object and merges keys in recursively,
/// with `null` deleting rather than being copied in.
fn merge_patch(target: &mut serde_json::Value, patch: &serde_json::Value) {
    let Some(patch_obj) = patch.as_object() else {
        *target = patch.clone();
        return;
    };
    if target.as_object().is_none() {
        *target = serde_json::Value::Object(serde_json::Map::new());
    }
    let target_obj = target.as_object_mut().expect("just coerced to an object");
    for (key, value) in patch_obj {
        if value.is_null() {
            target_obj.remove(key);
        } else {
            merge_patch(
                target_obj
                    .entry(key.clone())
                    .or_insert(serde_json::Value::Null),
                value,
            );
        }
    }
}

/// How many times [`read_modify_write`] reads the object and tries to write it back.
pub const MAX_WRITE_ATTEMPTS: u32 = 3;

/// What the closure given to [`read_modify_write`] wants done with the object it was handed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Edit {
    /// Write the object back as the closure left it.
    Write,
    /// Nothing to change: send no PUT.
    Skip,
}

/// Read-modify-write the object at `/api/{endpoint}/{handle}` with optimistic concurrency.
///
/// Reads the full object, lets `modify` change it in place, and PUTs it back with the ETag
/// of that read as `If-Match`. If Gramps Web answers 412 — another writer got in between —
/// everything starts over from a fresh read after a short random pause, up to
/// [`MAX_WRITE_ATTEMPTS`] times in all, then fails with [`Error::Conflict`].
///
/// `modify` therefore runs once per attempt, each time on the object as just read: it must
/// work from that argument, not from an earlier read. An error from it aborts with nothing
/// written; [`Edit::Skip`] ends the call without a PUT and returns an empty transaction
/// (`[]`). Otherwise the result is Gramps Web's PUT response.
///
/// This narrows the lost-update window without closing it: Gramps Web compares the ETag
/// just before opening its own transaction, not inside it. Against a server whose GET sends
/// no usable ETag (see [`GrampsClient::get_with_etag`]) the PUT is unconditional.
pub async fn read_modify_write<F>(
    client: &GrampsClient,
    endpoint: &str,
    handle: &str,
    mut modify: F,
) -> Result<serde_json::Value>
where
    F: FnMut(&mut serde_json::Value) -> Result<Edit>,
{
    let path = fetch_path(endpoint, handle);
    for attempt in 1..=MAX_WRITE_ATTEMPTS {
        let (mut object, etag): (serde_json::Value, _) = client.get_with_etag(&path).await?;
        if !object.is_object() {
            return Err(Error::Parse(format!(
                "expected GET {path} to return a JSON object"
            )));
        }
        if modify(&mut object)? == Edit::Skip {
            return Ok(serde_json::Value::Array(Vec::new()));
        }
        match client.put_if_match(&path, &object, etag.as_deref()).await {
            Err(e) if etag.is_some() && e.is_precondition_failed() => {
                tracing::debug!("PUT {path}: changed since it was read (attempt {attempt})");
                if attempt < MAX_WRITE_ATTEMPTS {
                    let pause = rand::random_range(RETRY_PAUSE_MS);
                    tokio::time::sleep(Duration::from_millis(pause)).await;
                }
            }
            result => return result,
        }
    }
    Err(Error::Conflict(format!(
        "{endpoint}/{handle} was changed by another writer during each of the \
         {MAX_WRITE_ATTEMPTS} attempts to write it (HTTP 412 every time). Nothing was written. \
         Wait a moment, read the object again and retry."
    )))
}

/// The lists `patch` carries, as key paths from the root: the values a merge patch
/// replaces whole. Nested objects are searched, lists are not — what a list holds goes with
/// it.
fn list_paths(patch: &serde_json::Map<String, serde_json::Value>) -> Vec<Vec<&str>> {
    let mut paths = Vec::new();
    for (key, value) in patch {
        match value {
            serde_json::Value::Array(_) => paths.push(vec![key.as_str()]),
            serde_json::Value::Object(nested) => {
                paths.extend(list_paths(nested).into_iter().map(|mut path| {
                    path.insert(0, key.as_str());
                    path
                }));
            }
            _ => {}
        }
    }
    paths
}

/// The value at each of `paths` in `object` (`None` where there is none).
fn values_at(object: &serde_json::Value, paths: &[Vec<&str>]) -> Vec<Option<serde_json::Value>> {
    paths
        .iter()
        .map(|path| path.iter().try_fold(object, |value, key| value.get(key)))
        .map(|value| value.cloned())
        .collect()
}

/// The error for a patch whose lists were built from a value that is gone: names each list
/// that differs between the first read (`before`) and the latest one (`now`), with its
/// current value.
fn stale_list_conflict(
    endpoint: &str,
    handle: &str,
    paths: &[Vec<&str>],
    before: &[Option<serde_json::Value>],
    now: &[Option<serde_json::Value>],
) -> Error {
    let current: serde_json::Map<String, serde_json::Value> = paths
        .iter()
        .zip(before.iter().zip(now))
        .filter(|(_, (before, now))| before != now)
        .map(|(path, (_, now))| (path.join("."), now.clone().unwrap_or_default()))
        .collect();
    Error::Conflict(format!(
        "{endpoint}/{handle} was changed by another writer while this update was being \
         written, and a list this update replaces whole is no longer the one it was built \
         from. Nothing was written. Current value: {}. Rebuild the list from it and call the \
         tool again.",
        serde_json::Value::Object(current)
    ))
}

/// The lists in which a person records the families that name them as a parent or as a
/// child. Gramps Web keeps them in step when a family is written, and stores whatever it is
/// sent when a person is.
const PERSON_FAMILY_LISTS: [&str; 2] = ["family_list", "parent_family_list"];

/// The handles of a family list, sorted. `None` if `value` is not a list of strings.
fn sorted_handles(value: &serde_json::Value) -> Option<Vec<&str>> {
    let mut handles = value
        .as_array()?
        .iter()
        .map(serde_json::Value::as_str)
        .collect::<Option<Vec<_>>>()?;
    handles.sort_unstable();
    Some(handles)
}

/// Refuses a patch that would add a family to one of a person's [`PERSON_FAMILY_LISTS`] or
/// take one out: the family would go on saying otherwise, and the link would be broken on
/// one side. The same families in another order are accepted: the order is the person's
/// own (the first is the preferred one in Gramps), and no family says anything about it.
fn refuse_family_list_change(
    current: &serde_json::Value,
    patch: &serde_json::Map<String, serde_json::Value>,
) -> Result<()> {
    for list in PERSON_FAMILY_LISTS {
        let Some(value) = patch.get(list) else {
            continue;
        };
        let stored = current.get(list);
        let same_families = match (stored.and_then(sorted_handles), sorted_handles(value)) {
            (Some(stored), Some(sent)) => stored == sent,
            _ => stored == Some(value),
        };
        if !same_families {
            return Err(Error::Validation(format!(
                "`{list}` of a person can only be reordered here: Gramps Web derives its \
                 families from the families themselves, and adding or removing one on the \
                 person breaks the link on one side. Use add_link or remove_link on the \
                 family, with link_type \"child\", \"father\" or \"mother\". Nothing was \
                 written."
            )));
        }
    }
    Ok(())
}

/// Read-modify-write a JSON Merge Patch (RFC 7396) onto the object at
/// `/api/{endpoint}/{handle}`.
///
/// Gramps Web's PUT replaces the object wholesale, so sending just the fields the caller
/// wants to change would silently drop everything else (citation_list, note_list, ...).
/// This fetches the current object first and merges `data` onto it per RFC 7396 before
/// writing it back: nested objects merge recursively, while a list or scalar in `data`
/// replaces the corresponding value whole, and `null` removes a field.
///
/// The write is conditional on the object not having changed since it was read (see
/// [`read_modify_write`]): after a concurrent write the patch is applied again to the new
/// object. A list in `data` is the exception, since the caller built it from the value it
/// replaces: if that value is no longer the one first read, the update fails with a
/// conflict carrying the current list instead of overwriting it.
///
/// On a person, a patch that would add a family to `family_list` or `parent_family_list`,
/// or take one out, is refused (see [`refuse_family_list_change`]).
async fn update_with_merge(
    client: &GrampsClient,
    endpoint: &str,
    handle: &str,
    data: &serde_json::Value,
) -> Result<serde_json::Value> {
    let patch = validate_patch(data, handle)?;
    let lists = list_paths(patch);
    let mut lists_first_read = None;

    read_modify_write(client, endpoint, handle, |current| {
        if endpoint == "people" {
            refuse_family_list_change(current, patch)?;
        }
        let now = values_at(current, &lists);
        match &lists_first_read {
            None => lists_first_read = Some(now),
            Some(before) if *before != now => {
                return Err(stale_list_conflict(endpoint, handle, &lists, before, &now));
            }
            Some(_) => {}
        }
        merge_patch(current, data);
        Ok(Edit::Write)
    })
    .await
}

pub async fn update_person(
    client: &GrampsClient,
    handle: &str,
    data: &serde_json::Value,
) -> Result<serde_json::Value> {
    update_with_merge(client, "people", handle, data).await
}

pub async fn update_family(
    client: &GrampsClient,
    handle: &str,
    data: &serde_json::Value,
) -> Result<serde_json::Value> {
    update_with_merge(client, "families", handle, data).await
}

pub async fn update_event(
    client: &GrampsClient,
    handle: &str,
    data: &serde_json::Value,
) -> Result<serde_json::Value> {
    update_with_merge(client, "events", handle, data).await
}

pub async fn update_place(
    client: &GrampsClient,
    handle: &str,
    data: &serde_json::Value,
) -> Result<serde_json::Value> {
    update_with_merge(client, "places", handle, data).await
}

pub async fn update_source(
    client: &GrampsClient,
    handle: &str,
    data: &serde_json::Value,
) -> Result<serde_json::Value> {
    update_with_merge(client, "sources", handle, data).await
}

pub async fn update_note(
    client: &GrampsClient,
    handle: &str,
    data: &serde_json::Value,
) -> Result<serde_json::Value> {
    update_with_merge(client, "notes", handle, data).await
}

pub async fn update_citation(
    client: &GrampsClient,
    handle: &str,
    data: &serde_json::Value,
) -> Result<serde_json::Value> {
    update_with_merge(client, "citations", handle, data).await
}

pub async fn update_repository(
    client: &GrampsClient,
    handle: &str,
    data: &serde_json::Value,
) -> Result<serde_json::Value> {
    update_with_merge(client, "repositories", handle, data).await
}

pub async fn update_tag(
    client: &GrampsClient,
    handle: &str,
    data: &serde_json::Value,
) -> Result<serde_json::Value> {
    update_with_merge(client, "tags", handle, data).await
}

pub async fn update_media(
    client: &GrampsClient,
    handle: &str,
    data: &serde_json::Value,
) -> Result<serde_json::Value> {
    update_with_merge(client, "media", handle, data).await
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rejects_non_object_data() {
        let err = validate_patch(&serde_json::json!("not an object"), "H1").unwrap_err();
        assert!(matches!(err, Error::Validation(_)), "got: {err:?}");
    }

    #[test]
    fn rejects_empty_data() {
        let err = validate_patch(&serde_json::json!({}), "H1").unwrap_err();
        assert!(matches!(err, Error::Validation(_)), "got: {err:?}");
    }

    #[test]
    fn rejects_mismatched_handle_in_data() {
        let err = validate_patch(&serde_json::json!({"handle": "H2"}), "H1").unwrap_err();
        assert!(matches!(err, Error::Validation(_)), "got: {err:?}");
    }

    #[test]
    fn accepts_matching_handle_in_data() {
        let data = serde_json::json!({"handle": "H1", "gender": 1});
        let patch = validate_patch(&data, "H1").unwrap();
        assert_eq!(patch["gender"], 1);
    }

    #[test]
    fn merge_patch_merges_nested_objects_recursively() {
        let mut target = serde_json::json!({"primary_name": {"first_name": "Ivan", "surname_list": ["Petrov"], "type": "Birth Name"}});
        let patch = serde_json::json!({"primary_name": {"first_name": "Petr"}});
        merge_patch(&mut target, &patch);
        assert_eq!(
            target,
            serde_json::json!({"primary_name": {"first_name": "Petr", "surname_list": ["Petrov"], "type": "Birth Name"}})
        );
    }

    #[test]
    fn merge_patch_replaces_arrays_wholesale() {
        let mut target = serde_json::json!({"tag_list": ["a", "b", "c"]});
        let patch = serde_json::json!({"tag_list": ["z"]});
        merge_patch(&mut target, &patch);
        assert_eq!(target, serde_json::json!({"tag_list": ["z"]}));
    }

    #[test]
    fn merge_patch_null_removes_key() {
        let mut target = serde_json::json!({"a": "b", "c": "d"});
        let patch = serde_json::json!({"a": null});
        merge_patch(&mut target, &patch);
        assert_eq!(target, serde_json::json!({"c": "d"}));
    }

    #[test]
    fn merge_patch_scalar_replaces_object() {
        let mut target = serde_json::json!({"a": {"b": "c"}});
        let patch = serde_json::json!({"a": "scalar"});
        merge_patch(&mut target, &patch);
        assert_eq!(target, serde_json::json!({"a": "scalar"}));
    }

    #[test]
    fn merge_patch_object_replaces_scalar() {
        let mut target = serde_json::json!({"a": "scalar"});
        let patch = serde_json::json!({"a": {"b": "c"}});
        merge_patch(&mut target, &patch);
        assert_eq!(target, serde_json::json!({"a": {"b": "c"}}));
    }

    /// The worked example from RFC 7396 §3.
    #[test]
    fn merge_patch_rfc7396_section_3_example() {
        let mut target = serde_json::json!({
            "a": "b",
            "c": {
                "d": "e",
                "f": "g"
            }
        });
        let patch = serde_json::json!({
            "a": "z",
            "c": {
                "f": null
            }
        });
        merge_patch(&mut target, &patch);
        assert_eq!(
            target,
            serde_json::json!({
                "a": "z",
                "c": {
                    "d": "e"
                }
            })
        );
    }

    /// All 15 examples from RFC 7396 Appendix A.
    #[test]
    fn merge_patch_rfc7396_appendix_a_examples() {
        use serde_json::json;
        let cases = [
            (json!({"a":"b"}), json!({"a":"c"}), json!({"a":"c"})),
            (json!({"a":"b"}), json!({"b":"c"}), json!({"a":"b","b":"c"})),
            (json!({"a":"b"}), json!({"a":null}), json!({})),
            (
                json!({"a":"b","b":"c"}),
                json!({"a":null}),
                json!({"b":"c"}),
            ),
            (json!({"a":["b"]}), json!({"a":"c"}), json!({"a":"c"})),
            (json!({"a":"c"}), json!({"a":["b"]}), json!({"a":["b"]})),
            (
                json!({"a":{"b":"c"}}),
                json!({"a":{"b":"d","c":null}}),
                json!({"a":{"b":"d"}}),
            ),
            (json!({"a":[{"b":"c"}]}), json!({"a":[1]}), json!({"a":[1]})),
            (json!(["a", "b"]), json!(["c", "d"]), json!(["c", "d"])),
            (json!({"a":"b"}), json!(["c"]), json!(["c"])),
            (json!({"a":"foo"}), json!(null), json!(null)),
            (json!({"a":"foo"}), json!("bar"), json!("bar")),
            (json!({"e":null}), json!({"a":1}), json!({"e":null,"a":1})),
            (json!([1, 2]), json!({"a":"b","c":null}), json!({"a":"b"})),
            (
                json!({}),
                json!({"a":{"bb":{"ccc":null}}}),
                json!({"a":{"bb":{}}}),
            ),
        ];
        for (original, patch, expected) in cases {
            let mut target = original.clone();
            merge_patch(&mut target, &patch);
            assert_eq!(target, expected, "original {original}, patch {patch}");
        }
    }

    #[test]
    fn fetch_path_has_no_query_params() {
        let path = fetch_path("people", "H1");
        assert_eq!(path, "/api/people/H1");
        assert!(
            !path.contains('?'),
            "update's own read-modify-write GET must fetch the full, unfiltered object \
             (no keys/strip/etc.) — filtering it would silently drop whatever it excluded \
             once the merged object is PUT back, got: {path}"
        );
    }

    #[test]
    fn list_paths_finds_lists_at_any_depth_but_not_inside_lists() {
        let patch = serde_json::json!({
            "gender": 1,
            "tag_list": ["T1"],
            "primary_name": {
                "first_name": "Odile",
                "surname_list": [{"surname": "Marchetti", "connector_list": []}],
            },
        });
        let mut paths = list_paths(patch.as_object().unwrap());
        paths.sort();
        assert_eq!(
            paths,
            vec![vec!["primary_name", "surname_list"], vec!["tag_list"]]
        );
    }

    fn person_of_two_families() -> serde_json::Value {
        serde_json::json!({
            "handle": "H1",
            "family_list": ["F1", "F2"],
            "parent_family_list": [],
        })
    }

    #[test]
    fn refuses_a_patch_that_adds_or_removes_a_family_of_a_person() {
        for patch in [
            serde_json::json!({"family_list": []}),
            serde_json::json!({"family_list": ["F1"]}),
            serde_json::json!({"family_list": ["F1", "F2", "F3"]}),
            serde_json::json!({"family_list": ["F1", "F3"]}),
            // The same families, but not as many times each.
            serde_json::json!({"family_list": ["F1", "F1"]}),
            serde_json::json!({"family_list": ["F1", "F2", "F2"]}),
            serde_json::json!({"family_list": null}),
            serde_json::json!({"family_list": "F1"}),
            serde_json::json!({"family_list": ["F1", 2]}),
            serde_json::json!({"gender": 1, "parent_family_list": ["F1"]}),
        ] {
            let current = person_of_two_families();
            let err = refuse_family_list_change(&current, patch.as_object().unwrap())
                .expect_err(&patch.to_string());
            assert!(matches!(err, Error::Validation(_)), "got: {err:?}");
            let message = err.to_string();
            assert!(message.contains("add_link"), "got: {message}");
            assert!(message.contains("Nothing was written"), "got: {message}");
        }
    }

    /// A caller that sends a whole person back, as read, must not be turned away, and
    /// neither must one that puts another family first.
    #[test]
    fn accepts_a_patch_that_keeps_or_reorders_the_families_of_a_person() {
        for patch in [
            serde_json::json!({"gender": 1}),
            serde_json::json!({"family_list": ["F1", "F2"], "parent_family_list": []}),
            serde_json::json!({"family_list": ["F2", "F1"]}),
        ] {
            let current = person_of_two_families();
            refuse_family_list_change(&current, patch.as_object().unwrap()).unwrap();
        }
    }

    /// What the fake Gramps Web below sends as the ETag of a GET.
    #[derive(Clone, Copy, PartialEq)]
    enum Tagging {
        /// A tag of the stored object, with Flask-Compress's encoding suffix, which PUT
        /// compares `If-Match` against without the suffix: gramps-web-api 3.26.
        Object,
        /// The SHA-256 of the response body, which PUT never accepts: gramps-web-api
        /// before 3.26.
        Body,
        /// No ETag header at all.
        Absent,
    }

    /// One object behind `GET`/`PUT /api/people/H1`, with a script of concurrent writes.
    struct FakeGramps {
        object: serde_json::Value,
        version: u32,
        tagging: Tagging,
        /// Merge patches "another writer" applies, one right after each GET is answered:
        /// between this client's read and its write.
        concurrent: std::collections::VecDeque<serde_json::Value>,
        gets: usize,
        /// The `If-Match` header of every PUT received, refused ones included.
        puts: Vec<Option<String>>,
    }

    type Fake = std::sync::Arc<std::sync::Mutex<FakeGramps>>;

    async fn fake_get(
        axum::extract::State(fake): axum::extract::State<Fake>,
    ) -> axum::response::Response {
        use axum::response::IntoResponse;
        use sha2::{Digest, Sha256};

        let mut fake = fake.lock().unwrap();
        fake.gets += 1;
        let body = fake.object.to_string();
        let etag = match fake.tagging {
            Tagging::Object => Some(format!("\"v{}:gzip\"", fake.version)),
            Tagging::Body => {
                let hash: String = Sha256::digest(body.as_bytes())
                    .iter()
                    .map(|byte| format!("{byte:02x}"))
                    .collect();
                Some(format!("\"{hash}\""))
            }
            Tagging::Absent => None,
        };
        if let Some(patch) = fake.concurrent.pop_front() {
            merge_patch(&mut fake.object, &patch);
            fake.version += 1;
        }
        let mut response = body.into_response();
        if let Some(etag) = etag {
            response.headers_mut().insert("ETag", etag.parse().unwrap());
        }
        response
    }

    async fn fake_put(
        axum::extract::State(fake): axum::extract::State<Fake>,
        headers: axum::http::HeaderMap,
        axum::Json(object): axum::Json<serde_json::Value>,
    ) -> axum::response::Response {
        use axum::response::IntoResponse;

        let mut fake = fake.lock().unwrap();
        let if_match = headers
            .get("If-Match")
            .map(|v| v.to_str().unwrap().to_string());
        fake.puts.push(if_match.clone());
        let current = format!("\"v{}\"", fake.version);
        if if_match.is_some_and(|tag| fake.tagging != Tagging::Object || tag != current) {
            return (
                axum::http::StatusCode::PRECONDITION_FAILED,
                r#"{"error": {"code": 412, "message": "Resource does not match provided ETag"}}"#,
            )
                .into_response();
        }
        fake.object = object.clone();
        fake.version += 1;
        axum::Json(serde_json::json!([{"handle": "H1", "new": object}])).into_response()
    }

    struct StaticToken;

    #[async_trait::async_trait]
    impl crate::auth::TokenSource for StaticToken {
        async fn get_token(&self) -> crate::auth::Result<String> {
            Ok("token".to_string())
        }
    }

    /// Starts a [`FakeGramps`] holding one person and returns it with a client pointed at
    /// it.
    async fn fake_gramps(
        tagging: Tagging,
        concurrent: Vec<serde_json::Value>,
    ) -> (Fake, GrampsClient) {
        let fake = std::sync::Arc::new(std::sync::Mutex::new(FakeGramps {
            object: serde_json::json!({
                "handle": "H1",
                "gender": 1,
                "private": false,
                "tag_list": ["T1"],
            }),
            version: 1,
            tagging,
            concurrent: concurrent.into(),
            gets: 0,
            puts: Vec::new(),
        }));
        let app = axum::Router::new()
            .route("/api/people/H1", axum::routing::get(fake_get).put(fake_put))
            .with_state(fake.clone());
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });
        let client = GrampsClient::new(
            format!("http://{addr}").parse().unwrap(),
            std::sync::Arc::new(StaticToken),
            1024,
            reqwest::Client::new(),
        );
        (fake, client)
    }

    #[tokio::test]
    async fn retries_after_a_concurrent_write_and_keeps_both_changes() {
        let (fake, client) =
            fake_gramps(Tagging::Object, vec![serde_json::json!({"private": true})]).await;

        update_person(&client, "H1", &serde_json::json!({"gender": 0}))
            .await
            .unwrap();

        let fake = fake.lock().unwrap();
        assert_eq!(fake.object["gender"], 0);
        assert_eq!(
            fake.object["private"], true,
            "the concurrent write was lost"
        );
        assert_eq!(fake.gets, 2);
        // The ETag goes back without Flask-Compress's suffix; the first one was stale.
        assert_eq!(
            fake.puts,
            vec![Some("\"v1\"".to_string()), Some("\"v2\"".to_string())]
        );
    }

    #[tokio::test]
    async fn fails_with_a_conflict_when_a_patched_list_changed_between_reads() {
        let (fake, client) = fake_gramps(
            Tagging::Object,
            vec![serde_json::json!({"tag_list": ["T2"]})],
        )
        .await;

        let err = update_person(
            &client,
            "H1",
            &serde_json::json!({"tag_list": ["T1", "T3"]}),
        )
        .await
        .unwrap_err();

        assert!(matches!(err, Error::Conflict(_)), "got: {err:?}");
        let message = err.to_string();
        assert!(message.contains("Nothing was written"), "got: {message}");
        assert!(message.contains(r#"{"tag_list":["T2"]}"#), "got: {message}");
        let fake = fake.lock().unwrap();
        assert_eq!(fake.object["tag_list"], serde_json::json!(["T2"]));
        assert_eq!(
            fake.puts.len(),
            1,
            "only the refused PUT may have been sent"
        );
    }

    #[tokio::test]
    async fn retries_when_a_patched_list_did_not_change_between_reads() {
        let (fake, client) =
            fake_gramps(Tagging::Object, vec![serde_json::json!({"gender": 2})]).await;

        update_person(
            &client,
            "H1",
            &serde_json::json!({"tag_list": ["T1", "T3"]}),
        )
        .await
        .unwrap();

        let fake = fake.lock().unwrap();
        assert_eq!(fake.object["tag_list"], serde_json::json!(["T1", "T3"]));
        assert_eq!(fake.object["gender"], 2, "the concurrent write was lost");
    }

    #[tokio::test]
    async fn gives_up_after_three_refused_writes() {
        let concurrent = (0..5).map(|n| serde_json::json!({"gramps_id": format!("I{n}")}));
        let (fake, client) = fake_gramps(Tagging::Object, concurrent.collect()).await;

        let err = update_person(&client, "H1", &serde_json::json!({"gender": 0}))
            .await
            .unwrap_err();

        assert!(matches!(err, Error::Conflict(_)), "got: {err:?}");
        let message = err.to_string();
        assert!(message.contains("Nothing was written"), "got: {message}");
        let fake = fake.lock().unwrap();
        assert_eq!((fake.gets, fake.puts.len()), (3, 3));
        assert_eq!(fake.object["gender"], 1);
    }

    /// No ETag, or one PUT would never accept: the write is unconditional, as it always
    /// was — and a concurrent write is lost, as it always was.
    #[tokio::test]
    async fn writes_unconditionally_without_a_usable_etag() {
        for tagging in [Tagging::Absent, Tagging::Body] {
            let (fake, client) =
                fake_gramps(tagging, vec![serde_json::json!({"private": true})]).await;

            update_person(&client, "H1", &serde_json::json!({"gender": 0}))
                .await
                .unwrap();

            let fake = fake.lock().unwrap();
            assert_eq!(fake.puts, vec![None], "no If-Match must be sent");
            assert_eq!(fake.gets, 1);
            assert_eq!(fake.object["gender"], 0);
            assert_eq!(fake.object["private"], false);
        }
    }

    #[tokio::test]
    async fn read_modify_write_skip_sends_no_put() {
        let (fake, client) = fake_gramps(Tagging::Object, Vec::new()).await;

        let result = read_modify_write(&client, "people", "H1", |_| Ok(Edit::Skip))
            .await
            .unwrap();

        assert_eq!(result, serde_json::json!([]));
        assert!(fake.lock().unwrap().puts.is_empty());
    }

    #[tokio::test]
    async fn read_modify_write_error_from_modify_sends_no_put() {
        let (fake, client) = fake_gramps(Tagging::Object, Vec::new()).await;

        let err = read_modify_write(&client, "people", "H1", |_| {
            Err(Error::Validation("no".to_string()))
        })
        .await
        .unwrap_err();

        assert!(matches!(err, Error::Validation(_)), "got: {err:?}");
        assert!(fake.lock().unwrap().puts.is_empty());
    }
}
