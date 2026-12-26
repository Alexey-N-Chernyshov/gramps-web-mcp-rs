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

use std::collections::HashMap;

use crate::{
    client::{Error as ClientError, GrampsClient, Result},
    models::{
        event::CreateEventRequest,
        family::CreateFamilyRequest,
        person::{CreatePersonRequest, PersonName, Surname},
        place::{CreatePlaceRequest, PlaceName},
        source::CreateSourceRequest,
        Handle,
    },
    tools::{
        date::{self, invalid, DateParam},
        get,
    },
};

// ── Inputs ──────────────────────────────────────────────────────────────────
//
// What each create tool takes, as plain values, and the `build_*` function that validates
// it and builds the body Gramps Web expects. The builders make no request (`build_person`
// is handed the one thing it needs from the server, see `event_types`), so they serve one
// record as well as a batch.

/// A link from a person or family to one of its events.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EventLink {
    pub handle: Handle,
    /// `None` takes the usual role: "Primary" for a person, "Family" for a family. One of
    /// Gramps's own roles is recognised whatever its case; any other text is a custom role.
    pub role: Option<String>,
}

#[derive(Debug, Clone, Default)]
pub struct NameSpec {
    pub first_name: Option<String>,
    pub surname: Option<String>,
    pub surname_prefix: Option<String>,
    /// `None` takes "Birth Name" for the primary name, "Also Known As" for the others.
    pub name_type: Option<String>,
}

#[derive(Debug, Clone, Default)]
pub struct PersonSpec {
    pub name: NameSpec,
    pub gender: Option<i32>,
    pub alternate_names: Vec<NameSpec>,
    pub events: Vec<EventLink>,
    pub citation_handles: Vec<Handle>,
    pub note_handles: Vec<Handle>,
    pub media_handles: Vec<Handle>,
    pub tag_handles: Vec<Handle>,
}

#[derive(Debug, Clone, Default)]
pub struct FamilySpec {
    pub father_handle: Option<Handle>,
    pub mother_handle: Option<Handle>,
    pub relationship_type: Option<String>,
    pub child_handles: Vec<Handle>,
    pub events: Vec<EventLink>,
    pub citation_handles: Vec<Handle>,
}

#[derive(Debug, Clone, Default)]
pub struct EventSpec {
    pub event_type: String,
    pub description: Option<String>,
    pub date: Option<DateParam>,
    /// Only read when `date` is absent.
    pub date_text: Option<String>,
    pub place_handle: Option<Handle>,
    pub citation_handles: Vec<Handle>,
    pub note_handles: Vec<Handle>,
}

#[derive(Debug, Clone, Default)]
pub struct PlaceSpec {
    pub title: String,
    pub place_type: Option<String>,
    pub latitude: Option<f64>,
    pub longitude: Option<f64>,
    /// The place this one is part of.
    pub enclosed_by: Option<Handle>,
    pub code: Option<String>,
}

#[derive(Debug, Clone, Default)]
pub struct SourceSpec {
    pub title: String,
    pub author: Option<String>,
    pub pubinfo: Option<String>,
    pub abbrev: Option<String>,
    pub repository_handle: Option<Handle>,
    pub call_number: Option<String>,
    pub note_handles: Vec<Handle>,
}

#[derive(Debug, Clone, Default)]
pub struct CitationSpec {
    pub source_handle: Handle,
    pub page: Option<String>,
    pub confidence: Option<i32>,
    pub date: Option<DateParam>,
    pub note_handles: Vec<Handle>,
    pub media_handles: Vec<Handle>,
}

#[derive(Debug, Clone, Default)]
pub struct NoteSpec {
    pub text: String,
    pub note_type: Option<String>,
    pub tag_handles: Vec<Handle>,
}

/// A `*_list` of handles: left out when empty. A blank handle is refused, since Gramps Web
/// would store it as a reference to nothing.
fn handle_list(field: &str, handles: Vec<Handle>) -> Result<Option<Vec<Handle>>> {
    if handles.iter().any(|h| h.trim().is_empty()) {
        return Err(invalid(format!("`{field}` contains an empty handle")));
    }
    Ok((!handles.is_empty()).then_some(handles))
}

/// Like `handle_list`, for the lists Gramps keeps as reference objects (`{"ref": handle}`).
fn ref_list(field: &str, handles: Vec<Handle>) -> Result<Option<Vec<serde_json::Value>>> {
    Ok(handle_list(field, handles)?.map(|handles| {
        handles
            .into_iter()
            .map(|handle| serde_json::json!({ "ref": handle }))
            .collect()
    }))
}

/// The event roles Gramps defines, as `GET /api/types/default/event_role_types` lists them.
const EVENT_ROLES: [&str; 19] = [
    "Unknown",
    "Primary",
    "Clergy",
    "Celebrant",
    "Aide",
    "Bride",
    "Groom",
    "Witness",
    "Family",
    "Informant",
    "Godparent",
    "Father",
    "Mother",
    "Parent",
    "Child",
    "Multiple birth",
    "Friend",
    "Neighbor",
    "Officiator",
];

/// The role to store for a link. Gramps compares roles letter for letter, so "primary" would
/// be stored as a custom role, and the event would no longer count as the person's own: one
/// of Gramps's roles is therefore written its way, whatever the case it came in. Any other
/// text is a custom role, kept as written.
fn event_role<'a>(role: Option<&'a str>, default_role: &'a str) -> &'a str {
    let Some(role) = role.map(str::trim).filter(|role| !role.is_empty()) else {
        return default_role;
    };
    EVENT_ROLES
        .iter()
        .find(|standard| standard.eq_ignore_ascii_case(role))
        .copied()
        .unwrap_or(role)
}

/// `known` holds the events that exist (see [`event_types`]). Gramps Web stores a link to an
/// event that does not exist, a Gramps ID passed for a handle for instance, and on some
/// versions then fails to read the record back, so such a link is refused here.
fn event_refs(
    events: &[EventLink],
    known: &HashMap<Handle, String>,
    default_role: &str,
) -> Result<Option<Vec<serde_json::Value>>> {
    if events.iter().any(|e| e.handle.trim().is_empty()) {
        return Err(invalid("`events` contains an empty handle"));
    }
    let unknown: Vec<&str> = events
        .iter()
        .map(|e| e.handle.as_str())
        .filter(|handle| !known.contains_key(*handle))
        .collect();
    if !unknown.is_empty() {
        return Err(invalid(format!(
            "no event has the handle {}: `events` takes handles of existing events, as \
             returned by create_event",
            unknown.join(", ")
        )));
    }
    Ok((!events.is_empty()).then(|| {
        events
            .iter()
            .map(|e| {
                serde_json::json!({
                    "ref": e.handle,
                    "role": event_role(e.role.as_deref(), default_role),
                })
            })
            .collect()
    }))
}

fn person_name(name: NameSpec, default_type: &str) -> Result<PersonName> {
    if name.surname.is_none() && name.surname_prefix.is_some() {
        return Err(invalid("`surname_prefix` is given without `surname`"));
    }
    let surname_list = name
        .surname
        .map(|surname| {
            vec![Surname {
                surname: Some(surname),
                prefix: name.surname_prefix,
                ..Default::default()
            }]
        })
        .unwrap_or_default();
    Ok(PersonName {
        first_name: name.first_name,
        surname_list,
        name_type: Some(name.name_type.unwrap_or_else(|| default_type.to_string())),
        ..Default::default()
    })
}

/// Index in `events` of the person's own event of type `event_type`: the first one with the
/// "Primary" role, which is how Gramps itself picks a person's birth and death.
fn primary_index(
    events: &[EventLink],
    event_types: &HashMap<Handle, String>,
    event_type: &str,
) -> Option<i32> {
    events
        .iter()
        .position(|e| {
            event_role(e.role.as_deref(), "Primary") == "Primary"
                && event_types.get(&e.handle).map(String::as_str) == Some(event_type)
        })
        .and_then(|index| i32::try_from(index).ok())
}

/// `event_types` gives the type of each of the person's events (see [`event_types`]). It
/// serves two purposes: an event missing from it does not exist, and the person is refused;
/// and `birth_ref_index`/`death_ref_index` are set from the first primary Birth and Death.
/// Gramps Web leaves both at -1 on creation, and then shows no birth or death for the
/// person, whatever its events.
pub fn build_person(
    spec: PersonSpec,
    event_types: &HashMap<Handle, String>,
) -> Result<CreatePersonRequest> {
    let event_ref_list = event_refs(&spec.events, event_types, "Primary")?;

    let mut alternate_names = Vec::with_capacity(spec.alternate_names.len());
    for name in spec.alternate_names {
        if name.first_name.is_none() && name.surname.is_none() {
            return Err(invalid(
                "each of `alternate_names` needs `first_name` or `surname`",
            ));
        }
        alternate_names.push(person_name(name, "Also Known As")?);
    }

    Ok(CreatePersonRequest {
        primary_name: Some(person_name(spec.name, "Birth Name")?),
        gender: spec.gender,
        birth_ref_index: primary_index(&spec.events, event_types, "Birth"),
        death_ref_index: primary_index(&spec.events, event_types, "Death"),
        event_ref_list,
        alternate_names: (!alternate_names.is_empty()).then_some(alternate_names),
        citation_list: handle_list("citation_handles", spec.citation_handles)?,
        note_list: handle_list("note_handles", spec.note_handles)?,
        media_list: ref_list("media_handles", spec.media_handles)?,
        tag_list: handle_list("tag_handles", spec.tag_handles)?,
        ..Default::default()
    })
}

/// A person holds one place in a family. Gramps Web accepts the same person as father and
/// mother, or as their own child, so this is checked here. `event_types` holds the family's
/// events that exist (see [`event_types`]): one missing from it is refused, as for a person.
pub fn build_family(
    spec: FamilySpec,
    event_types: &HashMap<Handle, String>,
) -> Result<CreateFamilyRequest> {
    let mut places: HashMap<&str, &str> = HashMap::new();
    let parents = [
        ("father", spec.father_handle.as_deref()),
        ("mother", spec.mother_handle.as_deref()),
    ];
    let children = spec
        .child_handles
        .iter()
        .map(|h| ("child", Some(h.as_str())));
    for (place, handle) in parents.into_iter().chain(children) {
        let Some(handle) = handle.filter(|h| !h.is_empty()) else {
            continue;
        };
        if let Some(first) = places.insert(handle, place) {
            return Err(invalid(format!(
                "person {handle} is given twice, as {first} and as {place}: a person holds one \
                 place in a family"
            )));
        }
    }

    Ok(CreateFamilyRequest {
        family_rel_type: spec.relationship_type.map(|t| serde_json::json!(t)),
        event_ref_list: event_refs(&spec.events, event_types, "Family")?,
        child_ref_list: ref_list("child_handles", spec.child_handles)?,
        citation_list: handle_list("citation_handles", spec.citation_handles)?,
        father_handle: spec.father_handle,
        mother_handle: spec.mother_handle,
        ..Default::default()
    })
}

pub fn build_event(spec: EventSpec) -> Result<CreateEventRequest> {
    Ok(CreateEventRequest {
        event_type: Some(serde_json::json!(spec.event_type)),
        description: spec.description,
        date: date::resolve(spec.date, spec.date_text)?,
        place: spec.place_handle,
        citation_list: handle_list("citation_handles", spec.citation_handles)?,
        note_list: handle_list("note_handles", spec.note_handles)?,
    })
}

/// Gramps keeps coordinates as text and takes anything, so the range is checked here. They
/// are written in decimal degrees, the form its own conversions and the map read back.
fn coordinates(latitude: Option<f64>, longitude: Option<f64>) -> Result<Option<(String, String)>> {
    let (latitude, longitude) = match (latitude, longitude) {
        (None, None) => return Ok(None),
        (Some(latitude), Some(longitude)) => (latitude, longitude),
        _ => {
            return Err(invalid(
                "`latitude` and `longitude` go together: give both or neither",
            ))
        }
    };
    if !(-90.0..=90.0).contains(&latitude) {
        return Err(invalid(format!(
            "latitude {latitude} is out of range (-90 to 90, decimal degrees)"
        )));
    }
    if !(-180.0..=180.0).contains(&longitude) {
        return Err(invalid(format!(
            "longitude {longitude} is out of range (-180 to 180, decimal degrees)"
        )));
    }
    Ok(Some((latitude.to_string(), longitude.to_string())))
}

pub fn build_place(spec: PlaceSpec) -> Result<CreatePlaceRequest> {
    let (lat, long) = coordinates(spec.latitude, spec.longitude)?.unzip();
    Ok(CreatePlaceRequest {
        title: Some(spec.title.clone()),
        name: Some(PlaceName {
            value: Some(spec.title),
            ..Default::default()
        }),
        place_type: spec.place_type.map(|t| serde_json::json!(t)),
        lat,
        long,
        code: spec.code,
        placeref_list: ref_list(
            "enclosed_by",
            spec.enclosed_by
                .into_iter()
                .filter(|h| !h.trim().is_empty())
                .collect(),
        )?,
        ..Default::default()
    })
}

pub fn build_source(spec: SourceSpec) -> Result<CreateSourceRequest> {
    let repository = spec.repository_handle.filter(|h| !h.trim().is_empty());
    let reporef_list = match (repository, spec.call_number) {
        (Some(handle), call_number) => {
            let mut reporef = serde_json::json!({ "ref": handle });
            if let Some(call_number) = call_number {
                reporef["call_number"] = serde_json::json!(call_number);
            }
            Some(vec![reporef])
        }
        (None, Some(_)) => {
            return Err(invalid(
                "`call_number` is given without `repository_handle`: it is the source's \
                 number in that repository",
            ))
        }
        (None, None) => None,
    };
    Ok(CreateSourceRequest {
        title: Some(spec.title),
        author: spec.author,
        pubinfo: spec.pubinfo,
        abbrev: spec.abbrev,
        reporef_list,
        note_list: handle_list("note_handles", spec.note_handles)?,
    })
}

pub fn build_citation(spec: CitationSpec) -> Result<serde_json::Value> {
    let mut body = serde_json::json!({
        "source_handle": spec.source_handle,
        "page": spec.page.unwrap_or_default(),
    });
    if let Some(confidence) = spec.confidence {
        if !(0..=4).contains(&confidence) {
            return Err(invalid(format!(
                "confidence {confidence} is out of range (0 very low, 1 low, 2 normal, 3 high, \
                 4 very high)"
            )));
        }
        body["confidence"] = serde_json::json!(confidence);
    }
    if let Some(date) = date::resolve(spec.date, None)? {
        body["date"] = serde_json::json!(date);
    }
    if let Some(notes) = handle_list("note_handles", spec.note_handles)? {
        body["note_list"] = serde_json::json!(notes);
    }
    if let Some(media) = ref_list("media_handles", spec.media_handles)? {
        body["media_list"] = serde_json::json!(media);
    }
    Ok(body)
}

pub fn build_note(spec: NoteSpec) -> Result<serde_json::Value> {
    let mut body = serde_json::json!({
        "text": { "string": spec.text, "tags": [] },
        "type": spec.note_type.as_deref().unwrap_or("General"),
    });
    if let Some(tags) = handle_list("tag_handles", spec.tag_handles)? {
        body["tag_list"] = serde_json::json!(tags);
    }
    Ok(body)
}

// ── Requests ────────────────────────────────────────────────────────────────

/// The type ("Birth", "Death", ...) of each of the events `handles` name, in one request
/// (one per `get::MAX_HANDLES` handles). A handle Gramps Web does not know is absent from
/// the result.
pub async fn event_types(
    client: &GrampsClient,
    handles: &[Handle],
) -> Result<HashMap<Handle, String>> {
    let mut wanted: Vec<Handle> = handles
        .iter()
        .filter(|h| !h.trim().is_empty())
        .cloned()
        .collect();
    wanted.sort();
    wanted.dedup();

    let keys = ["handle".to_string(), "type".to_string()];
    let mut types = HashMap::new();
    for chunk in wanted.chunks(get::MAX_HANDLES) {
        let events = get::get_object_collection(
            client,
            "events",
            get::CollectionQuery {
                handles: Some(chunk),
                ..Default::default()
            },
            get::ReadOptions {
                keys: Some(&keys),
                strip: Some(false),
                ..Default::default()
            },
        )
        .await?;
        for event in events.as_array().into_iter().flatten() {
            if let Some(handle) = event["handle"].as_str() {
                let event_type = event["type"].as_str().unwrap_or_default();
                types.insert(handle.to_string(), event_type.to_string());
            }
        }
    }
    Ok(types)
}

async fn linked_event_types(
    client: &GrampsClient,
    events: &[EventLink],
) -> Result<HashMap<Handle, String>> {
    let handles: Vec<Handle> = events.iter().map(|e| e.handle.clone()).collect();
    event_types(client, &handles).await
}

/// `build_person`, after looking up what it needs to know about the person's events. No
/// request is made for a person without events.
pub async fn person_request(
    client: &GrampsClient,
    spec: PersonSpec,
) -> Result<CreatePersonRequest> {
    let event_types = linked_event_types(client, &spec.events).await?;
    build_person(spec, &event_types)
}

/// `build_family`, after looking up which of the family's events exist. No request is made
/// for a family without events.
pub async fn family_request(
    client: &GrampsClient,
    spec: FamilySpec,
) -> Result<CreateFamilyRequest> {
    let event_types = linked_event_types(client, &spec.events).await?;
    build_family(spec, &event_types)
}

pub async fn create_person(client: &GrampsClient, req: CreatePersonRequest) -> Result<Created> {
    let resp: serde_json::Value = client.post("/api/people/", &req).await?;
    extract_created(resp)
}

pub async fn create_family(client: &GrampsClient, req: CreateFamilyRequest) -> Result<Created> {
    let resp: serde_json::Value = client.post("/api/families/", &req).await?;
    extract_created(resp)
}

pub async fn create_event(client: &GrampsClient, req: CreateEventRequest) -> Result<Created> {
    let resp: serde_json::Value = client.post("/api/events/", &req).await?;
    extract_created(resp)
}

pub async fn create_place(client: &GrampsClient, req: CreatePlaceRequest) -> Result<Created> {
    let resp: serde_json::Value = client.post("/api/places/", &req).await?;
    extract_created(resp)
}

pub async fn create_source(client: &GrampsClient, req: CreateSourceRequest) -> Result<Created> {
    let resp: serde_json::Value = client.post("/api/sources/", &req).await?;
    extract_created(resp)
}

/// `body` comes from [`build_note`].
pub async fn create_note(client: &GrampsClient, body: &serde_json::Value) -> Result<Created> {
    let resp: serde_json::Value = client.post("/api/notes/", body).await?;
    extract_created(resp)
}

pub async fn create_tag(
    client: &GrampsClient,
    name: &str,
    color: Option<&str>,
    priority: Option<i32>,
) -> Result<Created> {
    let body = serde_json::json!({
        "name": name,
        "color": color.unwrap_or("#000000"),
        "priority": priority.unwrap_or(0),
    });
    let resp: serde_json::Value = client.post("/api/tags/", &body).await?;
    extract_created(resp)
}

/// `body` comes from [`build_citation`].
pub async fn create_citation(client: &GrampsClient, body: &serde_json::Value) -> Result<Created> {
    let resp: serde_json::Value = client.post("/api/citations/", body).await?;
    extract_created(resp)
}

pub async fn create_repository(
    client: &GrampsClient,
    name: &str,
    repo_type: Option<&str>,
) -> Result<Created> {
    let body = serde_json::json!({
        "name": name,
        "type": repo_type.unwrap_or("Unknown"),
    });
    let resp: serde_json::Value = client.post("/api/repositories/", &body).await?;
    extract_created(resp)
}

/// Create a media record from a server-side file path (metadata only).
///
/// POST /api/media/ treats the request body as binary file content, so path/desc/mime
/// cannot be set in one call. This function posts a placeholder and then PUTs the metadata.
pub async fn create_media_from_path(
    client: &GrampsClient,
    path: &str,
    description: Option<&str>,
    mime: Option<&str>,
) -> Result<Created> {
    let resp: serde_json::Value = client.post("/api/media/", &serde_json::Value::Null).await?;
    let created = extract_created(resp)?;
    let handle = &created.handle;

    client
        .put::<_, serde_json::Value>(
            &format!("/api/media/{handle}"),
            &serde_json::json!({
                "handle": handle,
                "path": path,
                "desc": description.unwrap_or(""),
                "mime": mime.unwrap_or(""),
            }),
        )
        .await?;

    Ok(created)
}

/// Download a file from a URL and upload it to Gramps as a media object.
///
/// POST /api/media/ with raw bytes creates the record and stores the file, populating
/// `path` and `checksum`. A follow-up GET+PUT is required to set description/mime without
/// overwriting those fields (Gramps Web API does a full object replace on PUT).
pub async fn create_media_from_url(
    client: &GrampsClient,
    url: &str,
    description: Option<&str>,
    mime: Option<&str>,
) -> Result<Created> {
    let file_resp = client
        .http_client()
        .get(url)
        .send()
        .await
        .map_err(crate::client::Error::Http)?;

    let content_type = file_resp
        .headers()
        .get(reqwest::header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .map(|s| s.split(';').next().unwrap_or(s).trim().to_string());

    let mime_type = mime
        .map(str::to_string)
        .or(content_type)
        .unwrap_or_else(|| "application/octet-stream".to_string());

    let bytes = file_resp
        .bytes()
        .await
        .map_err(crate::client::Error::Http)?;

    let resp: serde_json::Value = client
        .post_bytes("/api/media/", bytes.to_vec(), &mime_type)
        .await?;
    let created = extract_created(resp)?;
    let handle = &created.handle;

    // GET the full object so the PUT below doesn't overwrite path/checksum.
    let mut body =
        get::get_object_by_handle(client, "media", handle, get::ReadOptions::full_object()).await?;
    body["mime"] = serde_json::json!(mime_type);
    if let Some(desc) = description {
        body["desc"] = serde_json::json!(desc);
    }
    client
        .put::<_, serde_json::Value>(&format!("/api/media/{handle}"), &body)
        .await?;

    Ok(created)
}

/// What a create call reports about the new record.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Created {
    pub handle: Handle,
    /// `None` for a tag: tags have no Gramps ID.
    pub gramps_id: Option<String>,
}

/// Reads the new record out of the transaction Gramps Web answers a create with. Each
/// entry carries the whole object as `new`, so the Gramps ID comes with the handle, at no
/// extra request.
pub(crate) fn extract_created(resp: serde_json::Value) -> Result<Created> {
    let obj = if let Some(arr) = resp.as_array() {
        // The newly created object has "old": null; updates have "old": {...}
        arr.iter()
            .find(|item| item["old"].is_null())
            .or_else(|| arr.first())
            .cloned()
            .unwrap_or(serde_json::Value::Null)
    } else {
        resp
    };
    let handle = obj["handle"]
        .as_str()
        .map(str::to_string)
        .ok_or_else(|| ClientError::Parse(format!("no handle in response: {obj}")))?;
    let gramps_id = obj["new"]["gramps_id"]
        .as_str()
        .or_else(|| obj["gramps_id"].as_str())
        .filter(|id| !id.is_empty())
        .map(str::to_string);
    Ok(Created { handle, gramps_id })
}

#[cfg(test)]
mod tests {
    use super::*;

    use serde_json::json;

    fn link(handle: &str, role: Option<&str>) -> EventLink {
        EventLink {
            handle: handle.to_string(),
            role: role.map(str::to_string),
        }
    }

    fn types(pairs: &[(&str, &str)]) -> HashMap<Handle, String> {
        pairs
            .iter()
            .map(|(handle, event_type)| (handle.to_string(), event_type.to_string()))
            .collect()
    }

    fn handles(list: &[&str]) -> Vec<Handle> {
        list.iter().map(|h| h.to_string()).collect()
    }

    #[test]
    fn person_without_new_fields_builds_the_same_body_as_before() {
        let spec = PersonSpec {
            name: NameSpec {
                first_name: Some("Anna".into()),
                surname: Some("Karenina".into()),
                ..Default::default()
            },
            gender: Some(0),
            ..Default::default()
        };
        let req = build_person(spec, &HashMap::new()).unwrap();
        assert_eq!(
            serde_json::to_value(req).unwrap(),
            json!({
                "primary_name": {
                    "first_name": "Anna",
                    "surname_list": [{"surname": "Karenina"}],
                    "type": "Birth Name",
                },
                "gender": 0,
            })
        );
    }

    #[test]
    fn person_birth_and_death_are_the_first_primary_birth_and_death() {
        let spec = PersonSpec {
            events: vec![
                link("BAPT", None),
                link("WITNESSED", Some("Witness")),
                link("BIRTH", None),
                link("BIRTH2", Some("Primary")),
                link("DEATH", Some("Primary")),
            ],
            ..Default::default()
        };
        let event_types = types(&[
            ("BAPT", "Baptism"),
            ("WITNESSED", "Birth"),
            ("BIRTH", "Birth"),
            ("BIRTH2", "Birth"),
            ("DEATH", "Death"),
        ]);
        let req = serde_json::to_value(build_person(spec, &event_types).unwrap()).unwrap();
        assert_eq!(req["birth_ref_index"], json!(2));
        assert_eq!(req["death_ref_index"], json!(4));
        assert_eq!(
            req["event_ref_list"],
            json!([
                {"ref": "BAPT", "role": "Primary"},
                {"ref": "WITNESSED", "role": "Witness"},
                {"ref": "BIRTH", "role": "Primary"},
                {"ref": "BIRTH2", "role": "Primary"},
                {"ref": "DEATH", "role": "Primary"},
            ])
        );
    }

    #[test]
    fn standard_role_is_stored_in_gramps_spelling_whatever_its_case() {
        let spec = PersonSpec {
            events: vec![
                link("BIRTH", Some("primary")),
                link("DEATH", Some(" PRIMARY ")),
                link("BAPT", Some("godparent")),
                link("TWINS", Some("multiple BIRTH")),
                link("WILL", Some("executor")),
                link("CENSUS", Some("")),
            ],
            ..Default::default()
        };
        let event_types = types(&[
            ("BIRTH", "Birth"),
            ("DEATH", "Death"),
            ("BAPT", "Baptism"),
            ("TWINS", "Birth"),
            ("WILL", "Will"),
            ("CENSUS", "Census"),
        ]);
        let req = serde_json::to_value(build_person(spec, &event_types).unwrap()).unwrap();
        assert_eq!(
            req["event_ref_list"],
            json!([
                {"ref": "BIRTH", "role": "Primary"},
                {"ref": "DEATH", "role": "Primary"},
                {"ref": "BAPT", "role": "Godparent"},
                {"ref": "TWINS", "role": "Multiple birth"},
                // Not a role of Gramps: a custom one, kept as written.
                {"ref": "WILL", "role": "executor"},
                {"ref": "CENSUS", "role": "Primary"},
            ])
        );
        // A lower-case "primary" still makes the birth and the death the person's own.
        assert_eq!(req["birth_ref_index"], json!(0));
        assert_eq!(req["death_ref_index"], json!(1));

        let spec = FamilySpec {
            events: vec![link("MARR", Some("family")), link("BAPT", Some("WITNESS"))],
            ..Default::default()
        };
        let req = serde_json::to_value(
            build_family(spec, &types(&[("MARR", "Marriage"), ("BAPT", "Baptism")])).unwrap(),
        )
        .unwrap();
        assert_eq!(
            req["event_ref_list"],
            json!([
                {"ref": "MARR", "role": "Family"},
                {"ref": "BAPT", "role": "Witness"},
            ])
        );
    }

    #[test]
    fn family_with_an_unknown_event_is_refused() {
        let spec = FamilySpec {
            events: vec![link("MARR", None), link("E0001", None)],
            ..Default::default()
        };
        let err = build_family(spec, &types(&[("MARR", "Marriage")]))
            .unwrap_err()
            .to_string();
        assert!(err.contains("no event has the handle E0001"), "got: {err}");
        assert!(err.contains("Nothing was created"), "got: {err}");
    }

    #[test]
    fn person_without_a_primary_birth_leaves_the_index_to_gramps() {
        let spec = PersonSpec {
            events: vec![link("BAPT", None), link("WITNESSED", Some("Witness"))],
            ..Default::default()
        };
        let event_types = types(&[("BAPT", "Baptism"), ("WITNESSED", "Death")]);
        let req = serde_json::to_value(build_person(spec, &event_types).unwrap()).unwrap();
        assert!(req.get("birth_ref_index").is_none());
        assert!(req.get("death_ref_index").is_none());
    }

    #[test]
    fn person_with_an_unknown_event_is_refused() {
        let spec = PersonSpec {
            events: vec![link("BIRTH", None), link("E0001", None)],
            ..Default::default()
        };
        let err = build_person(spec, &types(&[("BIRTH", "Birth")]))
            .unwrap_err()
            .to_string();
        assert!(err.contains("E0001"), "got: {err}");
        assert!(!err.contains("BIRTH,"), "only the unknown one: {err}");
        assert!(err.contains("Nothing was created"), "got: {err}");
    }

    #[test]
    fn person_names_take_prefix_and_default_types() {
        let spec = PersonSpec {
            name: NameSpec {
                first_name: Some("Louise".into()),
                surname: Some("La Tour".into()),
                surname_prefix: Some("de".into()),
                name_type: None,
            },
            alternate_names: vec![
                NameSpec {
                    surname: Some("Delatour".into()),
                    ..Default::default()
                },
                NameSpec {
                    first_name: Some("Louise".into()),
                    surname: Some("Marchand".into()),
                    name_type: Some("Married Name".into()),
                    ..Default::default()
                },
            ],
            ..Default::default()
        };
        let req = serde_json::to_value(build_person(spec, &HashMap::new()).unwrap()).unwrap();
        assert_eq!(
            req["primary_name"]["surname_list"],
            json!([{"surname": "La Tour", "prefix": "de"}])
        );
        assert_eq!(req["primary_name"]["type"], json!("Birth Name"));
        assert_eq!(req["alternate_names"][0]["type"], json!("Also Known As"));
        assert_eq!(
            req["alternate_names"][0]["surname_list"],
            json!([{"surname": "Delatour"}])
        );
        assert_eq!(req["alternate_names"][1]["type"], json!("Married Name"));
        assert_eq!(req["alternate_names"][1]["first_name"], json!("Louise"));
    }

    #[test]
    fn person_name_mistakes_are_refused() {
        let spec = PersonSpec {
            name: NameSpec {
                surname_prefix: Some("de".into()),
                ..Default::default()
            },
            ..Default::default()
        };
        let err = build_person(spec, &HashMap::new()).unwrap_err().to_string();
        assert!(err.contains("surname_prefix"), "got: {err}");

        let spec = PersonSpec {
            alternate_names: vec![NameSpec::default()],
            ..Default::default()
        };
        let err = build_person(spec, &HashMap::new()).unwrap_err().to_string();
        assert!(err.contains("alternate_names"), "got: {err}");
    }

    #[test]
    fn person_lists_use_the_gramps_shapes() {
        let spec = PersonSpec {
            citation_handles: handles(&["C1"]),
            note_handles: handles(&["N1", "N2"]),
            media_handles: handles(&["M1"]),
            tag_handles: handles(&["T1"]),
            ..Default::default()
        };
        let req = serde_json::to_value(build_person(spec, &HashMap::new()).unwrap()).unwrap();
        assert_eq!(req["citation_list"], json!(["C1"]));
        assert_eq!(req["note_list"], json!(["N1", "N2"]));
        assert_eq!(req["media_list"], json!([{"ref": "M1"}]));
        assert_eq!(req["tag_list"], json!(["T1"]));
    }

    #[test]
    fn empty_handle_in_a_list_is_refused() {
        let spec = PersonSpec {
            note_handles: handles(&["N1", " "]),
            ..Default::default()
        };
        let err = build_person(spec, &HashMap::new()).unwrap_err().to_string();
        assert!(err.contains("note_handles"), "got: {err}");

        let spec = FamilySpec {
            events: vec![link("", None)],
            ..Default::default()
        };
        let err = build_family(spec, &HashMap::new()).unwrap_err().to_string();
        assert!(err.contains("events"), "got: {err}");
    }

    #[test]
    fn family_takes_type_children_events_and_citations() {
        let spec = FamilySpec {
            father_handle: Some("F".into()),
            mother_handle: Some("M".into()),
            relationship_type: Some("Married".into()),
            child_handles: handles(&["K1", "K2"]),
            events: vec![link("MARR", None), link("CENSUS", Some("Primary"))],
            citation_handles: handles(&["C1"]),
        };
        let event_types = types(&[("MARR", "Marriage"), ("CENSUS", "Census")]);
        assert_eq!(
            serde_json::to_value(build_family(spec, &event_types).unwrap()).unwrap(),
            json!({
                "father_handle": "F",
                "mother_handle": "M",
                "type": "Married",
                "child_ref_list": [{"ref": "K1"}, {"ref": "K2"}],
                "event_ref_list": [
                    {"ref": "MARR", "role": "Family"},
                    {"ref": "CENSUS", "role": "Primary"},
                ],
                "citation_list": ["C1"],
            })
        );
    }

    #[test]
    fn family_without_new_fields_builds_the_same_body_as_before() {
        let spec = FamilySpec {
            father_handle: Some("F".into()),
            ..Default::default()
        };
        assert_eq!(
            serde_json::to_value(build_family(spec, &HashMap::new()).unwrap()).unwrap(),
            json!({"father_handle": "F"})
        );
        assert_eq!(
            serde_json::to_value(build_family(FamilySpec::default(), &HashMap::new()).unwrap())
                .unwrap(),
            json!({})
        );
    }

    #[test]
    fn family_refuses_a_person_in_two_places() {
        let spec = FamilySpec {
            father_handle: Some("P".into()),
            mother_handle: Some("P".into()),
            ..Default::default()
        };
        let err = build_family(spec, &HashMap::new()).unwrap_err().to_string();
        assert!(err.contains("as father and as mother"), "got: {err}");
        assert!(err.contains("Nothing was created"), "got: {err}");

        let spec = FamilySpec {
            mother_handle: Some("P".into()),
            child_handles: handles(&["K", "P"]),
            ..Default::default()
        };
        let err = build_family(spec, &HashMap::new()).unwrap_err().to_string();
        assert!(err.contains("as mother and as child"), "got: {err}");

        let spec = FamilySpec {
            child_handles: handles(&["K", "K"]),
            ..Default::default()
        };
        let err = build_family(spec, &HashMap::new()).unwrap_err().to_string();
        assert!(err.contains("as child and as child"), "got: {err}");
    }

    #[test]
    fn event_takes_citations_notes_and_a_full_date() {
        let spec = EventSpec {
            event_type: "Birth".into(),
            date: Some(serde_json::from_value(json!({"year": 1850, "modifier": "about"})).unwrap()),
            citation_handles: handles(&["C1"]),
            note_handles: handles(&["N1"]),
            ..Default::default()
        };
        assert_eq!(
            serde_json::to_value(build_event(spec).unwrap()).unwrap(),
            json!({
                "type": "Birth",
                "date": {"dateval": [0, 0, 1850, false], "modifier": 3},
                "citation_list": ["C1"],
                "note_list": ["N1"],
            })
        );
    }

    #[test]
    fn place_coordinates_are_checked_and_written_in_decimal_degrees() {
        let spec = PlaceSpec {
            title: "Rouen".into(),
            latitude: Some(49.4431),
            longitude: Some(-1.5),
            enclosed_by: Some("PARENT".into()),
            code: Some("76000".into()),
            ..Default::default()
        };
        assert_eq!(
            serde_json::to_value(build_place(spec).unwrap()).unwrap(),
            json!({
                "title": "Rouen",
                "name": {"value": "Rouen"},
                "lat": "49.4431",
                "long": "-1.5",
                "code": "76000",
                "placeref_list": [{"ref": "PARENT"}],
            })
        );

        for (latitude, longitude, needle) in [
            (Some(90.5), Some(0.0), "latitude 90.5"),
            (Some(-91.0), Some(0.0), "latitude -91"),
            (Some(0.0), Some(180.5), "longitude 180.5"),
            (Some(f64::NAN), Some(0.0), "latitude NaN"),
            (Some(48.0), None, "go together"),
            (None, Some(2.0), "go together"),
        ] {
            let spec = PlaceSpec {
                title: "Nowhere".into(),
                latitude,
                longitude,
                ..Default::default()
            };
            let err = build_place(spec).unwrap_err().to_string();
            assert!(
                err.contains(needle),
                "{latitude:?}/{longitude:?}: got: {err}"
            );
        }

        // The poles and the antimeridian are valid.
        let spec = PlaceSpec {
            title: "Edge".into(),
            latitude: Some(-90.0),
            longitude: Some(180.0),
            ..Default::default()
        };
        let req = build_place(spec).unwrap();
        assert_eq!(req.lat.as_deref(), Some("-90"));
        assert_eq!(req.long.as_deref(), Some("180"));
    }

    #[test]
    fn source_takes_abbrev_repository_and_notes() {
        let spec = SourceSpec {
            title: "Parish register".into(),
            abbrev: Some("PR".into()),
            repository_handle: Some("REPO".into()),
            call_number: Some("5 Mi 123".into()),
            note_handles: handles(&["N1"]),
            ..Default::default()
        };
        assert_eq!(
            serde_json::to_value(build_source(spec).unwrap()).unwrap(),
            json!({
                "title": "Parish register",
                "abbrev": "PR",
                "reporef_list": [{"ref": "REPO", "call_number": "5 Mi 123"}],
                "note_list": ["N1"],
            })
        );

        let spec = SourceSpec {
            title: "Parish register".into(),
            call_number: Some("5 Mi 123".into()),
            ..Default::default()
        };
        let err = build_source(spec).unwrap_err().to_string();
        assert!(err.contains("repository_handle"), "got: {err}");
    }

    #[test]
    fn citation_takes_confidence_date_notes_and_media() {
        let spec = CitationSpec {
            source_handle: "S1".into(),
            page: Some("f. 12".into()),
            confidence: Some(3),
            date: Some(DateParam::Triple([0, 0, 1850])),
            note_handles: handles(&["N1"]),
            media_handles: handles(&["M1"]),
        };
        assert_eq!(
            build_citation(spec).unwrap(),
            json!({
                "source_handle": "S1",
                "page": "f. 12",
                "confidence": 3,
                "date": {"dateval": [0, 0, 1850, false]},
                "note_list": ["N1"],
                "media_list": [{"ref": "M1"}],
            })
        );

        // As before when nothing else is given.
        let spec = CitationSpec {
            source_handle: "S1".into(),
            ..Default::default()
        };
        assert_eq!(
            build_citation(spec).unwrap(),
            json!({"source_handle": "S1", "page": ""})
        );

        for confidence in [-1, 5] {
            let spec = CitationSpec {
                source_handle: "S1".into(),
                confidence: Some(confidence),
                ..Default::default()
            };
            let err = build_citation(spec).unwrap_err().to_string();
            assert!(err.contains("out of range"), "{confidence}: got: {err}");
        }
    }

    #[test]
    fn note_takes_tags() {
        let spec = NoteSpec {
            text: "To check".into(),
            note_type: None,
            tag_handles: handles(&["T1"]),
        };
        assert_eq!(
            build_note(spec).unwrap(),
            json!({
                "text": {"string": "To check", "tags": []},
                "type": "General",
                "tag_list": ["T1"],
            })
        );
    }

    #[test]
    fn extract_created_present() {
        let json = serde_json::json!({ "handle": "ABC123", "gramps_id": "I0001" });
        assert_eq!(extract_created(json).unwrap().handle, "ABC123");
    }

    #[test]
    fn extract_created_from_array() {
        let json = serde_json::json!([{ "handle": "ABC123", "type": "add", "old": null }]);
        assert_eq!(extract_created(json).unwrap().handle, "ABC123");
    }

    #[test]
    fn extract_created_prefers_new_object_over_updates() {
        let json = serde_json::json!([
            { "handle": "PARENT", "type": "modify", "old": { "handle": "PARENT" } },
            { "handle": "CHILD", "type": "add", "old": null }
        ]);
        assert_eq!(extract_created(json).unwrap().handle, "CHILD");
    }

    #[test]
    fn extract_created_reads_the_gramps_id_of_the_new_object() {
        // A family created with a child: the child is modified in the same transaction.
        let json = serde_json::json!([
            {
                "handle": "CHILD",
                "type": "modify",
                "old": { "handle": "CHILD", "gramps_id": "I0007" },
                "new": { "handle": "CHILD", "gramps_id": "I0007" }
            },
            {
                "handle": "FAMILY",
                "type": "add",
                "old": null,
                "new": { "handle": "FAMILY", "gramps_id": "F0003" }
            }
        ]);
        assert_eq!(
            extract_created(json).unwrap(),
            Created {
                handle: "FAMILY".into(),
                gramps_id: Some("F0003".into()),
            }
        );
    }

    #[test]
    fn extract_created_without_gramps_id_is_none() {
        // Tags have no Gramps ID.
        let json = serde_json::json!([
            { "handle": "TAG", "type": "add", "old": null, "new": { "handle": "TAG", "name": "todo" } }
        ]);
        assert_eq!(extract_created(json).unwrap().gramps_id, None);
    }

    #[test]
    fn extract_created_missing_returns_parse_error() {
        let json = serde_json::json!({ "gramps_id": "I0001" });
        let err = extract_created(json).unwrap_err();
        assert!(matches!(err, ClientError::Parse(_)));
        assert!(err.to_string().contains("no handle in response"));
    }

    #[test]
    fn extract_created_null_returns_parse_error() {
        let json = serde_json::json!({ "handle": null });
        assert!(extract_created(json).is_err());
    }
}
