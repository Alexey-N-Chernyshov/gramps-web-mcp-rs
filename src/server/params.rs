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

use schemars::JsonSchema;
use serde::Deserialize;

#[derive(JsonSchema, Clone, Copy, Debug, strum::IntoStaticStr)]
#[serde(rename_all = "lowercase")]
#[strum(serialize_all = "lowercase")]
pub enum ObjectType {
    Person,
    Family,
    Event,
    Place,
    Note,
    Citation,
    Source,
    Media,
    Repository,
    Tag,
}

const VALID_OBJECT_TYPES: &str =
    "\"person\", \"family\", \"event\", \"place\", \"note\", \"citation\", \"source\", \"media\", \"repository\", \"tag\"";

impl<'de> serde::Deserialize<'de> for ObjectType {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct Visitor;
        impl<'de> serde::de::Visitor<'de> for Visitor {
            type Value = ObjectType;
            fn expecting(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
                write!(f, "one of: {VALID_OBJECT_TYPES}")
            }
            fn visit_str<E: serde::de::Error>(self, v: &str) -> Result<ObjectType, E> {
                match v {
                    "person" => Ok(ObjectType::Person),
                    "family" => Ok(ObjectType::Family),
                    "event" => Ok(ObjectType::Event),
                    "place" => Ok(ObjectType::Place),
                    "note" => Ok(ObjectType::Note),
                    "citation" => Ok(ObjectType::Citation),
                    "source" => Ok(ObjectType::Source),
                    "media" => Ok(ObjectType::Media),
                    "repository" => Ok(ObjectType::Repository),
                    "tag" => Ok(ObjectType::Tag),
                    _ => Err(E::custom(format!(
                        "unknown object_type \"{v}\", expected one of: {VALID_OBJECT_TYPES}"
                    ))),
                }
            }
            fn visit_unit<E: serde::de::Error>(self) -> Result<ObjectType, E> {
                Err(E::custom(format!(
                    "`object_type` is required, expected one of: {VALID_OBJECT_TYPES}"
                )))
            }
        }
        deserializer.deserialize_any(Visitor)
    }
}

impl ObjectType {
    pub fn as_endpoint(self) -> &'static str {
        match self {
            Self::Person => "people",
            Self::Family => "families",
            Self::Event => "events",
            Self::Place => "places",
            Self::Note => "notes",
            Self::Citation => "citations",
            Self::Source => "sources",
            Self::Media => "media",
            Self::Repository => "repositories",
            Self::Tag => "tags",
        }
    }

    pub fn as_str(self) -> &'static str {
        self.into()
    }
}

#[derive(Deserialize, JsonSchema, Clone, Copy, Debug, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum ProfileSection {
    All,
    #[serde(rename = "self")]
    SelfSummary,
    Families,
    Events,
    Age,
    Span,
    Ratings,
    References,
    Participants,
}

impl ProfileSection {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::All => "all",
            Self::SelfSummary => "self",
            Self::Families => "families",
            Self::Events => "events",
            Self::Age => "age",
            Self::Span => "span",
            Self::Ratings => "ratings",
            Self::References => "references",
            Self::Participants => "participants",
        }
    }
}

#[derive(Deserialize, JsonSchema)]
pub struct SearchInput {
    pub query: String,
    /// Narrow search to a specific object type, as a quoted string (e.g. "person", "family", "place"). Omit to search all types.
    pub object_type: Option<ObjectType>,
    /// Page number (1-based). Defaults to 1.
    pub page: Option<u32>,
    /// Results per page. Defaults to 20.
    pub pagesize: Option<u32>,
}

#[derive(Deserialize, JsonSchema, Debug)]
pub struct GetObjectInput {
    /// Required. A quoted string, one of: "person", "family", "event", "place", "note", "citation", "source", "media", "repository", "tag".
    #[schemars(required)]
    pub object_type: Option<ObjectType>,
    /// Handle of a specific, already-known object. Exactly one of `handle`/`gramps_id` is required.
    pub handle: Option<String>,
    /// Gramps ID of a specific, already-known object (e.g. "I0001"). Exactly one of
    /// `handle`/`gramps_id` is required. Not supported for "tag" — tags have no Gramps ID.
    pub gramps_id: Option<String>,
    /// Top-level field names only, no paths, e.g. ["gramps_id", "primary_name", "parent_family_list"] — a requested nested field is returned whole. All other top-level fields are omitted; omit `keys` entirely to return the full object.
    pub keys: Option<Vec<String>>,
    /// Empty fields are omitted by default; pass false to include them.
    pub strip: Option<bool>,
    /// Adds a pre-formatted `profile` summary; "self" is usually enough for lists.
    pub profile: Option<Vec<ProfileSection>>,
}

#[derive(Deserialize, JsonSchema, Debug)]
pub struct ListObjectsInput {
    /// Required. A quoted string, one of: "person", "family", "event", "place", "note", "citation", "source", "media", "repository", "tag".
    #[schemars(required)]
    pub object_type: Option<ObjectType>,
    /// Native Gramps filter rule expression. Simplest form wraps a GOQL expression:
    /// {"rules": [{"name": "MatchesQuery", "values": ["<goql expr>"]}]}
    /// (call get_goql_reference for GOQL syntax). For the full native rule catalog call
    /// get_filter_rules. Full shape: {"function": "and"|"or"|"one", "invert": bool,
    /// "rules": [{"name": str, "values": [...], "regex": bool}]}. Omit to browse all objects
    /// of this type.
    #[serde(default)]
    #[schemars(schema_with = "json_object_or_null_schema")]
    pub rules: Option<serde_json::Value>,
    /// Page number (1-based). Defaults to 1 if `pagesize` is given.
    pub page: Option<u32>,
    /// Results per page (default 20).
    pub pagesize: Option<u32>,
    /// Top-level field names only, no paths, e.g. ["gramps_id", "primary_name", "parent_family_list"] — a requested nested field is returned whole. All other top-level fields are omitted; omit `keys` entirely to return full objects.
    pub keys: Option<Vec<String>>,
    /// Empty fields are omitted by default; pass false to include them.
    pub strip: Option<bool>,
    /// Adds a pre-formatted `profile` summary to each object; "self" is usually enough for lists.
    pub profile: Option<Vec<ProfileSection>>,
    /// Fetch these specific, already-known objects in one call, in the given order; unknown
    /// handles are skipped rather than erroring. Cannot be combined with `rules`/`page`/`pagesize`/`sort`.
    pub handles: Option<Vec<String>>,
    /// Sort keys, "-" prefix for descending, e.g. ["-birth"]. All types: gramps_id, change,
    /// private. person: surname, name, soundex, birth, death, gender; family: surname, type,
    /// soundex; event: date, type, description, place; place: title, type, latitude,
    /// longitude; source: title, author, pubinfo, abbrev; media: title, path, mime, date; tag:
    /// name, color, priority (as of Gramps Web API 3.23).
    pub sort: Option<Vec<String>>,
}

#[derive(Deserialize, JsonSchema, Debug)]
pub struct OrderBySpec {
    pub column: String,
    /// "asc" or "desc". Defaults to "asc".
    pub direction: Option<String>,
}

#[derive(Deserialize, JsonSchema, Debug)]
pub struct QueryObjectInput {
    /// Required. A quoted string, one of: "person", "family", "event", "place", "note", "citation", "source", "media", "repository", "tag".
    #[schemars(required)]
    pub object_type: Option<ObjectType>,
    /// Columns to return. Omit to return all columns.
    pub select: Option<Vec<String>>,
    /// "Almost Python" filter expression, e.g.
    /// `gender == 1 and primary_name.surname_list[0].surname == "Smith"`.
    /// Call get_goql_reference for the full grammar. Leave empty to match everything.
    pub where_expr: Option<String>,
    /// Sort order, applied in list order.
    pub order_by: Option<Vec<OrderBySpec>>,
    /// Max rows to return (1-1000, default 50).
    pub limit: Option<u32>,
    /// Cursor from a previous response's `next_after`, for paging past `limit` rows.
    pub after: Option<String>,
    /// Include a total row count (adds `total_count` to the response). Slightly slower.
    pub count: Option<bool>,
}

/// A point in time, as a number or as text.
#[derive(Deserialize, JsonSchema, Debug)]
#[serde(untagged)]
pub enum ChangedSince {
    /// Unix seconds, like an object's `change`.
    Seconds(i64),
    /// ISO 8601 date or date-time, e.g. "2026-03-01" or "2026-03-01T14:00:00Z".
    Text(String),
}

/// The names come from the checks themselves, so the schema cannot drift from them.
fn integrity_checks_schema(_: &mut schemars::SchemaGenerator) -> schemars::Schema {
    let names: Vec<&str> = crate::tools::integrity::Check::ALL
        .iter()
        .map(|check| check.name())
        .collect();
    schemars::json_schema!({
        "type": ["array", "null"],
        "items": { "type": "string", "enum": names }
    })
}

#[derive(Deserialize, JsonSchema, Debug)]
pub struct CheckIntegrityInput {
    /// Report only findings that involve one of these objects (handles, any type). Omit
    /// for the whole tree.
    pub handles: Option<Vec<String>>,
    /// Report only findings that involve an object changed at or after this time: Unix
    /// seconds (an object's `change`), or an ISO 8601 date or date-time (UTC unless it
    /// has an offset), e.g. "2026-03-01T14:00:00Z".
    pub changed_since: Option<ChangedSince>,
    /// Checks to run. Omit for all; fewer checks read fewer object types.
    #[serde(default)]
    #[schemars(schema_with = "integrity_checks_schema")]
    pub checks: Option<Vec<String>>,
    /// Max findings returned (default 50, max 1000; 0 for counts only). Counts per check
    /// are complete whatever the limit.
    pub limit: Option<u32>,
    /// Also run Gramps Web's own genealogical checks (impossible ages, marriage before
    /// birth, ...). Reported apart, under `verify`.
    pub verify: Option<bool>,
    /// `task_id` of a verification an earlier call left running: fetch its result, and
    /// run nothing else. `handles` still narrows it; `changed_since` cannot be combined.
    pub verify_task_id: Option<String>,
}

#[derive(Deserialize, JsonSchema, Debug)]
pub struct ObjectTypeInput {
    /// Required. A quoted string, one of: "person", "family", "event", "place", "note", "citation", "source", "media", "repository".
    #[schemars(required)]
    pub object_type: Option<ObjectType>,
}

#[derive(Deserialize, JsonSchema)]
pub struct HandleInput {
    pub handle: String,
}

#[derive(Deserialize, JsonSchema)]
pub struct DeleteObjectInput {
    /// Required. A quoted string, one of: "person", "family", "event", "place", "note", "citation", "source", "media", "repository", "tag".
    #[schemars(required)]
    pub object_type: Option<ObjectType>,
    pub handle: String,
}

#[derive(Deserialize, JsonSchema)]
pub struct CreatePersonInput {
    pub first_name: Option<String>,
    pub surname: Option<String>,
    /// Gender: 0=female, 1=male, 2=unknown, 3=other
    pub gender: Option<i32>,
}

#[derive(Deserialize, JsonSchema)]
pub struct CreateFamilyInput {
    pub father_handle: Option<String>,
    pub mother_handle: Option<String>,
}

#[derive(Deserialize, JsonSchema)]
pub struct CreateEventInput {
    pub event_type: String,
    pub description: Option<String>,
    /// Structured date as [day, month, year]. Use 0 for unknown parts, e.g. [0, 0, 1867] for
    /// year-only, [7, 11, 1867] for 7 November 1867. Preferred over date_text — enables sorting
    /// and filtering.
    pub date: Option<[i32; 3]>,
    /// Free-text date for approximate or unparsable dates, e.g. "circa 1850". Ignored if date
    /// is provided.
    pub date_text: Option<String>,
    pub place_handle: Option<String>,
}

#[derive(Deserialize, JsonSchema)]
pub struct CreatePlaceInput {
    pub title: String,
    pub place_type: Option<String>,
}

#[derive(Deserialize, JsonSchema)]
pub struct CreateSourceInput {
    pub title: String,
    pub author: Option<String>,
    pub pubinfo: Option<String>,
}

#[derive(Deserialize, JsonSchema)]
pub struct CreateNoteInput {
    pub text: String,
    pub note_type: Option<String>,
}

/// survivor_handle (phoenix) survives; duplicate_handle (titanic) is deleted.
#[derive(Deserialize, JsonSchema)]
pub struct MergeInput {
    pub survivor_handle: String,
    pub duplicate_handle: String,
}

#[derive(Deserialize, JsonSchema)]
pub struct MergePersonInput {
    pub survivor_handle: String,
    pub duplicate_handle: String,
    /// If true (default), also merge duplicate spouse/parent families.
    pub family_merger: Option<bool>,
}

#[derive(Deserialize, JsonSchema)]
pub struct MergeFamilyInput {
    pub survivor_handle: String,
    pub duplicate_handle: String,
    /// Handle of the person to keep as father. Defaults to survivor family's father.
    pub phoenix_father_handle: Option<String>,
    /// Handle of the person to keep as mother. Defaults to survivor family's mother.
    pub phoenix_mother_handle: Option<String>,
}

fn json_object_schema(_: &mut schemars::SchemaGenerator) -> schemars::Schema {
    schemars::json_schema!({ "type": "object" })
}

/// Like `json_object_schema`, but also accepts `null` — for `Option<Value>` fields where a
/// `schema_with` override would otherwise make the field show as required (a plain
/// `{"type": "object"}` subschema doesn't admit null, so schemars can't tell it's optional).
fn json_object_or_null_schema(_: &mut schemars::SchemaGenerator) -> schemars::Schema {
    schemars::json_schema!({ "type": ["object", "null"] })
}

#[derive(Deserialize, JsonSchema)]
pub struct UpdateInput {
    pub handle: String,
    /// Only the fields to change; everything else on the record is left untouched. Applied
    /// as a JSON Merge Patch (RFC 7396): nested objects merge field-by-field, but a list you
    /// include (e.g. citation_list, surname_list) replaces the existing value as a whole —
    /// to add to a list, read it first via get_object and send back the complete list. A
    /// `null` value removes that field. Must not be empty, and if it includes `handle`, it
    /// must match the `handle` argument.
    /// For dates: "date": {"dateval": [day, month, year, 0], "text": null}, e.g.
    /// [15, 6, 1867, 0] for June 15, 1867. Use 0 for day/month if unknown.
    #[schemars(schema_with = "json_object_schema")]
    pub data: serde_json::Value,
}

#[derive(Deserialize, JsonSchema)]
pub struct HandlePairInput {
    pub handle1: String,
    pub handle2: String,
}

#[derive(Deserialize, JsonSchema)]
pub struct CreateTagInput {
    pub name: String,
    pub color: Option<String>,
    pub priority: Option<i32>,
}

#[derive(Deserialize, JsonSchema)]
pub struct CreateCitationInput {
    pub source_handle: String,
    pub page: Option<String>,
}

#[derive(Deserialize, JsonSchema)]
pub struct CreateRepositoryInput {
    pub name: String,
    pub repo_type: Option<String>,
}

#[derive(Deserialize, JsonSchema)]
pub struct CreateMediaInput {
    /// Path to an existing file on the Gramps server (relative to media directory).
    pub path: Option<String>,
    /// Must be a direct link to the file itself, not a webpage that displays it —
    /// use the URL that serves the raw bytes (Content-Type: image/... or similar),
    /// not a gallery or viewer page that returns HTML.
    pub url: Option<String>,
    /// Base64-encoded file bytes. Use this to upload a file that exists only on the MCP
    /// client's side — `path` only works for files already on the Gramps server, and `url`
    /// requires the file to be reachable by the MCP server itself. Exactly one of `path`,
    /// `url`, or `data_base64` must be provided.
    pub data_base64: Option<String>,
    pub description: Option<String>,
    /// MIME type, e.g. "image/jpeg". Detected automatically for URL downloads and for
    /// `data_base64` uploads (and cross-checked against the actual file content).
    pub mime: Option<String>,
    /// Whether the media should be marked private. Only applies to `data_base64` uploads;
    /// set at creation time so there is no window where the record is public.
    pub is_private: Option<bool>,
}

#[derive(Deserialize, JsonSchema)]
pub struct GetMediaFileInput {
    pub handle: String,
    /// Maximum number of bytes to return. Must not exceed the server's configured media size
    /// limit. Defaults to that server limit if omitted.
    pub max_bytes: Option<u64>,
    /// Must be explicitly set to true to read the bytes of media marked private.
    pub allow_private: Option<bool>,
}

#[derive(Deserialize, JsonSchema)]
pub struct ReplaceMediaFileInput {
    /// Handle of the existing Media object whose binary file is being replaced.
    pub handle: String,
    /// Base64-encoded replacement file bytes.
    pub data_base64: String,
    /// MIME type of the replacement file. Cross-checked against the actual file content.
    pub mime: Option<String>,
    /// If given, the upload is rejected unless it matches the MD5 of `data_base64` exactly.
    pub expected_md5: Option<String>,
    /// If given, the upload is rejected unless it matches the SHA-256 of `data_base64` exactly.
    pub expected_sha256: Option<String>,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn get_object_null_type_deserializes_to_none() {
        let json = r#"{"object_type": null, "handle": "abc123"}"#;
        let input: GetObjectInput = serde_json::from_str(json).unwrap();
        assert!(
            input.object_type.is_none(),
            "null object_type should deserialize to None so the handler can return a visible tool error"
        );
    }

    #[test]
    fn get_object_missing_type_deserializes_to_none() {
        let json = r#"{"handle": "abc123"}"#;
        let input: GetObjectInput = serde_json::from_str(json).unwrap();
        assert!(input.object_type.is_none());
    }

    #[test]
    fn get_object_valid_types_deserialize() {
        for (s, expected) in [
            ("person", ObjectType::Person),
            ("family", ObjectType::Family),
            ("event", ObjectType::Event),
            ("place", ObjectType::Place),
            ("note", ObjectType::Note),
            ("citation", ObjectType::Citation),
            ("source", ObjectType::Source),
            ("media", ObjectType::Media),
            ("repository", ObjectType::Repository),
            ("tag", ObjectType::Tag),
        ] {
            let json = format!(r#"{{"object_type": "{s}", "handle": "h"}}"#);
            let input: GetObjectInput = serde_json::from_str(&json).unwrap();
            assert_eq!(
                input.object_type.unwrap().as_endpoint(),
                expected.as_endpoint(),
                "object_type \"{s}\" should deserialize correctly"
            );
        }
    }

    #[test]
    fn get_object_invalid_type_returns_helpful_error() {
        let json = r#"{"object_type": "dinosaur", "handle": "h"}"#;
        let msg = serde_json::from_str::<GetObjectInput>(json)
            .unwrap_err()
            .to_string();
        assert!(
            msg.contains("dinosaur"),
            "error should echo the bad value: {msg}"
        );
        assert!(
            msg.contains("person"),
            "error should list valid values: {msg}"
        );
    }

    #[test]
    fn create_person_gender_schema_matches_gramps_constants() {
        let schema = schemars::schema_for!(CreatePersonInput);
        let schema_json = serde_json::to_value(&schema).unwrap();
        assert_eq!(
            schema_json["properties"]["gender"]["description"],
            "Gender: 0=female, 1=male, 2=unknown, 3=other"
        );
    }

    #[test]
    fn update_input_accepts_json_object() {
        let json = r#"{"handle": "abc123", "data": {"gramps_id": "I0001"}}"#;
        let input: UpdateInput = serde_json::from_str(json).unwrap();
        assert!(input.data.is_object());
    }

    #[test]
    fn update_input_accepts_json_string_as_data() {
        // serde accepts strings (schema hint + runtime check in server.rs catches this)
        let json = r#"{"handle": "abc123", "data": "{\"gramps_id\":\"I0001\"}"}"#;
        let input: UpdateInput = serde_json::from_str(json).unwrap();
        assert!(input.data.is_string(), "deserialized as string, not object");
    }

    #[test]
    fn update_input_data_schema_is_object_type() {
        let schema = schemars::schema_for!(UpdateInput);
        let schema_json = serde_json::to_value(&schema).unwrap();
        let data_schema = &schema_json["properties"]["data"];
        assert_eq!(
            data_schema["type"].as_str(),
            Some("object"),
            "data field schema must constrain type to 'object', got: {data_schema}"
        );
    }

    #[test]
    fn check_integrity_takes_no_required_argument_and_lists_its_checks() {
        let schema = schemars::schema_for!(CheckIntegrityInput);
        let schema_json = serde_json::to_value(&schema).unwrap();
        assert!(
            schema_json.get("required").is_none(),
            "every argument must stay optional, got: {}",
            schema_json["required"]
        );
        let names = schema_json["properties"]["checks"]["items"]["enum"]
            .as_array()
            .unwrap();
        assert_eq!(names.len(), crate::tools::integrity::Check::ALL.len());
        assert!(names.contains(&serde_json::json!("family_backlinks")));
    }

    #[test]
    fn check_integrity_changed_since_accepts_a_number_or_text() {
        let input: CheckIntegrityInput =
            serde_json::from_str(r#"{"changed_since": 1767225600}"#).unwrap();
        assert!(matches!(
            input.changed_since,
            Some(ChangedSince::Seconds(1_767_225_600))
        ));
        let input: CheckIntegrityInput =
            serde_json::from_str(r#"{"changed_since": "2026-01-01"}"#).unwrap();
        assert!(matches!(input.changed_since, Some(ChangedSince::Text(t)) if t == "2026-01-01"));
        let input: CheckIntegrityInput = serde_json::from_str("{}").unwrap();
        assert!(input.changed_since.is_none() && input.checks.is_none());
    }

    #[test]
    fn get_object_schema_only_requires_object_type() {
        let schema = schemars::schema_for!(GetObjectInput);
        let schema_json = serde_json::to_value(&schema).unwrap();
        let required: Vec<&str> = schema_json["required"]
            .as_array()
            .map(|a| a.iter().filter_map(|v| v.as_str()).collect())
            .unwrap_or_default();
        assert_eq!(
            required,
            vec!["object_type"],
            "handle/gramps_id must stay optional in the schema (exactly-one-of is enforced \
             at the handler level), got required: {required:?}"
        );
    }

    #[test]
    fn list_objects_schema_only_requires_object_type() {
        let schema = schemars::schema_for!(ListObjectsInput);
        let schema_json = serde_json::to_value(&schema).unwrap();
        let required: Vec<&str> = schema_json["required"]
            .as_array()
            .map(|a| a.iter().filter_map(|v| v.as_str()).collect())
            .unwrap_or_default();
        assert_eq!(
            required,
            vec!["object_type"],
            "rules/page/pagesize must not show as required (regression: a bare \
             `schema_with` object schema doesn't admit null, so schemars can't tell \
             Option<Value> is optional), got required: {required:?}"
        );
    }
}
