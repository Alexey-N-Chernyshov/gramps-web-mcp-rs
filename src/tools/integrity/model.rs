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

//! The tree as the integrity checks see it: one small record per object, parsed from the
//! rows of `POST /api/{type}/query/`. A row is raw Gramps JSON (an event type is
//! `{"_class": "EventType", "value": 12, ...}`, not `"Birth"`), so everything the checks
//! need is extracted here once and the JSON is dropped.

use std::collections::{HashMap, HashSet};

use serde_json::Value;

/// The ten Gramps object types.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum Kind {
    Person,
    Family,
    Event,
    Place,
    Citation,
    Source,
    Repository,
    Media,
    Note,
    Tag,
}

impl Kind {
    pub const ALL: [Kind; 10] = [
        Kind::Person,
        Kind::Family,
        Kind::Event,
        Kind::Place,
        Kind::Citation,
        Kind::Source,
        Kind::Repository,
        Kind::Media,
        Kind::Note,
        Kind::Tag,
    ];

    /// The type as the tools name it (`object_type`, `update_<name>`).
    pub fn name(self) -> &'static str {
        match self {
            Self::Person => "person",
            Self::Family => "family",
            Self::Event => "event",
            Self::Place => "place",
            Self::Citation => "citation",
            Self::Source => "source",
            Self::Repository => "repository",
            Self::Media => "media",
            Self::Note => "note",
            Self::Tag => "tag",
        }
    }

    pub fn endpoint(self) -> &'static str {
        match self {
            Self::Person => "people",
            Self::Family => "families",
            Self::Event => "events",
            Self::Place => "places",
            Self::Citation => "citations",
            Self::Source => "sources",
            Self::Repository => "repositories",
            Self::Media => "media",
            Self::Note => "notes",
            Self::Tag => "tags",
        }
    }

    /// The columns a scan asks for: identity, `change`, every field that can hold a
    /// reference, and the few that tell an empty record from a filled one. Note text is
    /// left out on purpose (a transcription can be long): empty notes are found by a
    /// second, filtered query instead. Its tags are read, since a link in the text of a
    /// note (`gramps://Event/handle/...`) is a use of what it points to.
    pub fn select(self) -> &'static [&'static str] {
        match self {
            Self::Person => &[
                "handle",
                "gramps_id",
                "change",
                "family_list",
                "parent_family_list",
                "event_ref_list",
                "birth_ref_index",
                "death_ref_index",
                "person_ref_list",
                "media_list",
                "citation_list",
                "note_list",
                "tag_list",
                "primary_name",
                "alternate_names",
                "attribute_list",
                "address_list",
                "urls",
                "lds_ord_list",
            ],
            Self::Family => &[
                "handle",
                "gramps_id",
                "change",
                "father_handle",
                "mother_handle",
                "child_ref_list",
                "event_ref_list",
                "media_list",
                "citation_list",
                "note_list",
                "tag_list",
                "attribute_list",
                "lds_ord_list",
            ],
            Self::Event => &[
                "handle",
                "gramps_id",
                "change",
                "type",
                "date",
                "place",
                "description",
                "media_list",
                "citation_list",
                "note_list",
                "tag_list",
                "attribute_list",
            ],
            Self::Place => &[
                "handle",
                "gramps_id",
                "change",
                "name",
                "title",
                "lat",
                "long",
                "code",
                "placeref_list",
                "alt_names",
                "urls",
                "media_list",
                "citation_list",
                "note_list",
                "tag_list",
            ],
            Self::Citation => &[
                "handle",
                "gramps_id",
                "change",
                "source_handle",
                "page",
                "date",
                "media_list",
                "note_list",
                "tag_list",
                "attribute_list",
            ],
            Self::Source => &[
                "handle",
                "gramps_id",
                "change",
                "title",
                "author",
                "pubinfo",
                "abbrev",
                "reporef_list",
                "media_list",
                "note_list",
                "tag_list",
                "attribute_list",
            ],
            Self::Repository => &[
                "handle",
                "gramps_id",
                "change",
                "name",
                "address_list",
                "urls",
                "note_list",
                "tag_list",
            ],
            Self::Media => &[
                "handle",
                "gramps_id",
                "change",
                "path",
                "mime",
                "desc",
                "checksum",
                "citation_list",
                "note_list",
                "tag_list",
                "attribute_list",
            ],
            Self::Note => &["handle", "gramps_id", "change", "tag_list", NOTE_TAGS],
            Self::Tag => &["handle", "name", "change"],
        }
    }
}

/// The styled-text tags of a note, as a query column and as the field a link is found in.
pub const NOTE_TAGS: &str = "text.tags";

/// One outgoing reference found in a row: `field` is where it was found
/// (`event_ref_list`, `primary_name.citation_list`, ...), without list indexes.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Ref {
    pub target: Kind,
    /// Empty when a handle list holds `""`, which Gramps Web stores as sent.
    pub handle: String,
    pub field: String,
}

/// What every object has, whatever its type.
#[derive(Clone, Debug, Default)]
pub struct Base {
    pub handle: String,
    /// Empty for tags, which have none.
    pub gramps_id: String,
    pub change: i64,
    /// Every reference the row holds, at any depth, the family links of a person included.
    pub refs: Vec<Ref>,
    /// Links in a note's text that name their target by Gramps ID
    /// (`gramps://Event/gramps_id/E0001`) instead of by handle.
    pub id_links: Vec<(Kind, String)>,
    /// Whether the record says anything by itself: a name, a title, a date, a text...
    /// Links are not content; they are in `refs`.
    pub has_content: bool,
}

impl Base {
    /// Whether the record points to anything.
    pub fn has_links(&self) -> bool {
        !self.refs.is_empty() || !self.id_links.is_empty()
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct EventRef {
    pub handle: String,
    pub primary: bool,
}

#[derive(Clone, Debug, Default)]
pub struct Person {
    pub base: Base,
    /// As stored, empty handles included.
    pub family_list: Vec<String>,
    pub parent_family_list: Vec<String>,
    pub event_refs: Vec<EventRef>,
    pub birth_ref_index: i64,
    pub death_ref_index: i64,
}

#[derive(Clone, Debug, Default)]
pub struct Family {
    pub base: Base,
    pub father: Option<String>,
    pub mother: Option<String>,
    pub children: Vec<String>,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum EventType {
    Birth,
    Death,
    #[default]
    Other,
}

#[derive(Clone, Debug, Default)]
pub struct Event {
    pub base: Base,
    pub event_type: EventType,
}

#[derive(Clone, Debug, Default)]
pub struct Source {
    pub base: Base,
    pub title: String,
    pub author: String,
}

#[derive(Clone, Debug, Default)]
pub struct Media {
    pub base: Base,
    pub checksum: String,
}

/// Everything a scan read. A type that was not read (not needed by the requested checks,
/// or not readable on this server) is simply empty and absent from `loaded`.
#[derive(Debug, Default)]
pub struct Tree {
    pub people: Vec<Person>,
    pub families: Vec<Family>,
    pub events: Vec<Event>,
    pub places: Vec<Base>,
    pub citations: Vec<Base>,
    pub sources: Vec<Source>,
    pub repositories: Vec<Base>,
    pub media: Vec<Media>,
    pub notes: Vec<Base>,
    pub tags: Vec<Base>,
    loaded: HashSet<Kind>,
}

impl Tree {
    /// Parses one page of query rows of `kind` and adds them.
    pub fn add_rows(&mut self, kind: Kind, rows: &[Value]) {
        for row in rows {
            let base = parse_base(kind, row);
            match kind {
                Kind::Person => self.people.push(parse_person(base, row)),
                Kind::Family => self.families.push(parse_family(base, row)),
                Kind::Event => self.events.push(Event {
                    base,
                    event_type: event_type(&row["type"]),
                }),
                Kind::Place => self.places.push(base),
                Kind::Citation => self.citations.push(base),
                Kind::Source => self.sources.push(Source {
                    base,
                    title: text(row, "title").to_string(),
                    author: text(row, "author").to_string(),
                }),
                Kind::Repository => self.repositories.push(base),
                Kind::Media => self.media.push(Media {
                    base,
                    checksum: text(row, "checksum").to_string(),
                }),
                Kind::Note => self.notes.push(base),
                Kind::Tag => self.tags.push(base),
            }
        }
    }

    /// Records that every object of `kind` was read: only then can a check tell "does not
    /// exist" from "was not read".
    pub fn mark_loaded(&mut self, kind: Kind) {
        self.loaded.insert(kind);
    }

    pub fn is_loaded(&self, kind: Kind) -> bool {
        self.loaded.contains(&kind)
    }

    /// Drops the rows of a type whose scan did not reach the end.
    pub fn discard(&mut self, kind: Kind) {
        self.loaded.remove(&kind);
        match kind {
            Kind::Person => self.people.clear(),
            Kind::Family => self.families.clear(),
            Kind::Event => self.events.clear(),
            Kind::Place => self.places.clear(),
            Kind::Citation => self.citations.clear(),
            Kind::Source => self.sources.clear(),
            Kind::Repository => self.repositories.clear(),
            Kind::Media => self.media.clear(),
            Kind::Note => self.notes.clear(),
            Kind::Tag => self.tags.clear(),
        }
    }

    /// Flags the notes whose text is empty. Note rows carry no text (see `Kind::select`),
    /// so they count as filled until the filtered query says otherwise.
    pub fn mark_notes_without_text(&mut self, handles: &HashSet<String>) {
        for note in &mut self.notes {
            if handles.contains(&note.handle) {
                note.has_content = false;
            }
        }
    }

    pub fn count(&self, kind: Kind) -> usize {
        match kind {
            Kind::Person => self.people.len(),
            Kind::Family => self.families.len(),
            Kind::Event => self.events.len(),
            Kind::Place => self.places.len(),
            Kind::Citation => self.citations.len(),
            Kind::Source => self.sources.len(),
            Kind::Repository => self.repositories.len(),
            Kind::Media => self.media.len(),
            Kind::Note => self.notes.len(),
            Kind::Tag => self.tags.len(),
        }
    }

    /// The common part of every object of `kind`, in the order the server returned them.
    pub fn bases(&self, kind: Kind) -> Box<dyn Iterator<Item = &Base> + '_> {
        match kind {
            Kind::Person => Box::new(self.people.iter().map(|p| &p.base)),
            Kind::Family => Box::new(self.families.iter().map(|f| &f.base)),
            Kind::Event => Box::new(self.events.iter().map(|e| &e.base)),
            Kind::Place => Box::new(self.places.iter()),
            Kind::Citation => Box::new(self.citations.iter()),
            Kind::Source => Box::new(self.sources.iter().map(|s| &s.base)),
            Kind::Repository => Box::new(self.repositories.iter()),
            Kind::Media => Box::new(self.media.iter().map(|m| &m.base)),
            Kind::Note => Box::new(self.notes.iter()),
            Kind::Tag => Box::new(self.tags.iter()),
        }
    }

    /// Every object read, with its type.
    pub fn all(&self) -> impl Iterator<Item = (Kind, &Base)> + '_ {
        Kind::ALL
            .into_iter()
            .flat_map(move |kind| self.bases(kind).map(move |base| (kind, base)))
    }
}

/// Lookups over a [`Tree`], built once for a run of checks.
pub struct Index<'a> {
    pub tree: &'a Tree,
    by_handle: HashMap<(Kind, &'a str), &'a Base>,
    by_id: HashMap<(Kind, &'a str), &'a str>,
    people: HashMap<&'a str, &'a Person>,
    families: HashMap<&'a str, &'a Family>,
    events: HashMap<&'a str, &'a Event>,
    /// Every `(type, handle)` some object points to, whether or not it exists.
    referenced: HashSet<(Kind, &'a str)>,
}

impl<'a> Index<'a> {
    pub fn new(tree: &'a Tree) -> Self {
        let mut by_handle = HashMap::new();
        let mut by_id = HashMap::new();
        for (kind, base) in tree.all() {
            by_handle.insert((kind, base.handle.as_str()), base);
            if !base.gramps_id.is_empty() {
                by_id.insert((kind, base.gramps_id.as_str()), base.handle.as_str());
            }
        }
        let mut referenced = HashSet::new();
        for (kind, base) in tree.all() {
            let targets = base
                .refs
                .iter()
                .map(|r| (r.target, r.handle.as_str()))
                .chain(base.id_links.iter().filter_map(|(target, id)| {
                    Some((*target, *by_id.get(&(*target, id.as_str()))?))
                }));
            for (target, handle) in targets {
                // An object pointing at itself is not being used by anything.
                if target != kind || handle != base.handle {
                    referenced.insert((target, handle));
                }
            }
        }
        Self {
            tree,
            by_handle,
            by_id,
            people: tree
                .people
                .iter()
                .map(|p| (p.base.handle.as_str(), p))
                .collect(),
            families: tree
                .families
                .iter()
                .map(|f| (f.base.handle.as_str(), f))
                .collect(),
            events: tree
                .events
                .iter()
                .map(|e| (e.base.handle.as_str(), e))
                .collect(),
            referenced,
        }
    }

    pub fn get(&self, kind: Kind, handle: &str) -> Option<&'a Base> {
        self.by_handle.get(&(kind, handle)).copied()
    }

    pub fn exists(&self, kind: Kind, handle: &str) -> bool {
        self.by_handle.contains_key(&(kind, handle))
    }

    /// Whether an object of `kind` has this Gramps ID.
    pub fn id_exists(&self, kind: Kind, gramps_id: &str) -> bool {
        self.by_id.contains_key(&(kind, gramps_id))
    }

    pub fn person(&self, handle: &str) -> Option<&'a Person> {
        self.people.get(handle).copied()
    }

    pub fn family(&self, handle: &str) -> Option<&'a Family> {
        self.families.get(handle).copied()
    }

    pub fn event(&self, handle: &str) -> Option<&'a Event> {
        self.events.get(handle).copied()
    }

    /// Whether any other object points to this one.
    pub fn is_referenced(&self, kind: Kind, handle: &str) -> bool {
        self.referenced.contains(&(kind, handle))
    }

    /// The type of a handle that is not what a field expects, if it is some other object.
    pub fn kind_of(&self, handle: &str) -> Option<Kind> {
        Kind::ALL
            .into_iter()
            .find(|kind| self.exists(*kind, handle))
    }
}

fn text<'a>(row: &'a Value, key: &str) -> &'a str {
    row[key].as_str().unwrap_or_default()
}

fn has_text(row: &Value, key: &str) -> bool {
    !text(row, key).trim().is_empty()
}

fn has_items(row: &Value, key: &str) -> bool {
    row[key].as_array().is_some_and(|a| !a.is_empty())
}

/// A plain list of handles, as stored: Gramps Web keeps an empty string sent in such a
/// list (`family_list: [""]`), and that entry is a finding, not nothing.
fn strings(value: &Value) -> Vec<String> {
    value
        .as_array()
        .map(|items| {
            items
                .iter()
                .filter_map(|v| v.as_str())
                .map(str::to_string)
                .collect()
        })
        .unwrap_or_default()
}

/// A single-valued reference (`father_handle`, `place`, the `ref` of a reference
/// object): there an empty string is how Gramps says "none".
fn handle_of(value: &Value) -> Option<String> {
    value.as_str().filter(|s| !s.is_empty()).map(str::to_string)
}

/// `{"dateval": [0, 0, 0, false], "text": ""}` is how Gramps stores "no date".
fn date_is_set(date: &Value) -> bool {
    has_text(date, "text")
        || date["dateval"]
            .as_array()
            .is_some_and(|parts| parts.iter().any(|p| p.as_i64().is_some_and(|n| n != 0)))
}

fn name_is_set(name: &Value) -> bool {
    ["first_name", "call", "nick", "famnick", "title", "suffix"]
        .iter()
        .any(|key| has_text(name, key))
        || name["surname_list"].as_array().is_some_and(|surnames| {
            surnames
                .iter()
                .any(|s| has_text(s, "surname") || has_text(s, "prefix"))
        })
}

/// A Gramps typed value (`EventType`, `EventRoleType`): `value` is the built-in code, 0
/// meaning a custom type named by `string`. The REST endpoints also accept and return the
/// bare name, so that form is understood too.
fn typed_value_is(value: &Value, code: i64, name: &str) -> bool {
    match value {
        Value::String(s) => s == name,
        Value::Object(map) => match map.get("value").and_then(Value::as_i64) {
            Some(0) | None => map.get("string").and_then(Value::as_str) == Some(name),
            Some(v) => v == code,
        },
        _ => false,
    }
}

fn event_type(value: &Value) -> EventType {
    // gramps.gen.lib.EventType: BIRTH = 12, DEATH = 13.
    if typed_value_is(value, 12, "Birth") {
        EventType::Birth
    } else if typed_value_is(value, 13, "Death") {
        EventType::Death
    } else {
        EventType::Other
    }
}

fn has_content(kind: Kind, row: &Value) -> bool {
    match kind {
        Kind::Person => {
            name_is_set(&row["primary_name"])
                || [
                    "alternate_names",
                    "attribute_list",
                    "address_list",
                    "urls",
                    "lds_ord_list",
                ]
                .iter()
                .any(|key| has_items(row, key))
        }
        Kind::Family => has_items(row, "attribute_list") || has_items(row, "lds_ord_list"),
        Kind::Event => {
            has_text(row, "description")
                || date_is_set(&row["date"])
                || has_items(row, "attribute_list")
        }
        Kind::Place => {
            has_text(&row["name"], "value")
                || ["title", "lat", "long", "code"]
                    .iter()
                    .any(|key| has_text(row, key))
                || has_items(row, "alt_names")
                || has_items(row, "urls")
        }
        Kind::Citation => {
            has_text(row, "page") || date_is_set(&row["date"]) || has_items(row, "attribute_list")
        }
        Kind::Source => {
            ["title", "author", "pubinfo", "abbrev"]
                .iter()
                .any(|key| has_text(row, key))
                || has_items(row, "attribute_list")
        }
        Kind::Repository => {
            has_text(row, "name") || has_items(row, "address_list") || has_items(row, "urls")
        }
        Kind::Media => ["path", "desc", "checksum"]
            .iter()
            .any(|key| has_text(row, key)),
        // A scan does not select `text`; when a row has it anyway, use it.
        Kind::Note => match row.get("text") {
            Some(text) => has_text(text, "string"),
            None => true,
        },
        Kind::Tag => has_text(row, "name"),
    }
}

fn parse_base(kind: Kind, row: &Value) -> Base {
    let mut refs = Vec::new();
    collect_refs(row, "", &mut refs);
    let mut id_links = Vec::new();
    if kind == Kind::Note {
        // The column as selected, or the tags of a full `text` when a row has it.
        for tags in [&row[NOTE_TAGS], &row["text"]["tags"]] {
            collect_note_links(tags, &mut refs, &mut id_links);
        }
    }
    Base {
        handle: text(row, "handle").to_string(),
        gramps_id: text(row, "gramps_id").to_string(),
        change: row["change"].as_i64().unwrap_or_default(),
        refs,
        id_links,
        has_content: has_content(kind, row),
    }
}

/// The links to Gramps objects among the styled-text tags of a note. A link tag carries
/// `gramps://<Class>/handle/<handle>` or `gramps://<Class>/gramps_id/<id>` as its value;
/// any other tag (bold, a web link, ...) is skipped.
fn collect_note_links(tags: &Value, refs: &mut Vec<Ref>, id_links: &mut Vec<(Kind, String)>) {
    for tag in tags.as_array().into_iter().flatten() {
        let Some(link) = tag["value"]
            .as_str()
            .and_then(|v| v.strip_prefix("gramps://"))
        else {
            continue;
        };
        let mut parts = link.splitn(3, '/');
        let (Some(class), Some(by), Some(value)) = (parts.next(), parts.next(), parts.next())
        else {
            continue;
        };
        let target = match class {
            "Person" => Kind::Person,
            "Family" => Kind::Family,
            "Event" => Kind::Event,
            "Place" => Kind::Place,
            "Citation" => Kind::Citation,
            "Source" => Kind::Source,
            "Repository" => Kind::Repository,
            "Media" => Kind::Media,
            "Note" => Kind::Note,
            _ => continue,
        };
        if value.is_empty() {
            continue;
        }
        match by {
            "handle" => refs.push(Ref {
                target,
                handle: value.to_string(),
                field: NOTE_TAGS.to_string(),
            }),
            "gramps_id" => id_links.push((target, value.to_string())),
            _ => {}
        }
    }
}

fn parse_person(base: Base, row: &Value) -> Person {
    let event_refs = row["event_ref_list"]
        .as_array()
        .map(|items| {
            items
                .iter()
                .filter_map(|item| {
                    Some(EventRef {
                        handle: handle_of(&item["ref"])?,
                        // gramps.gen.lib.EventRoleType: PRIMARY = 1.
                        primary: typed_value_is(&item["role"], 1, "Primary"),
                    })
                })
                .collect()
        })
        .unwrap_or_default();
    Person {
        base,
        family_list: strings(&row["family_list"]),
        parent_family_list: strings(&row["parent_family_list"]),
        event_refs,
        birth_ref_index: row["birth_ref_index"].as_i64().unwrap_or(-1),
        death_ref_index: row["death_ref_index"].as_i64().unwrap_or(-1),
    }
}

fn parse_family(base: Base, row: &Value) -> Family {
    Family {
        base,
        father: handle_of(&row["father_handle"]),
        mother: handle_of(&row["mother_handle"]),
        children: row["child_ref_list"]
            .as_array()
            .map(|items| {
                items
                    .iter()
                    .filter_map(|item| handle_of(&item["ref"]))
                    .collect()
            })
            .unwrap_or_default(),
    }
}

/// Walks a row and collects every reference it holds, at any depth. Gramps names its
/// reference fields the same way wherever they appear (a `citation_list` is a list of
/// citation handles on a person, on a name, on an attribute or on an event reference), so
/// the field name alone tells what a handle should point to.
fn collect_refs(value: &Value, path: &str, out: &mut Vec<Ref>) {
    match value {
        Value::Object(map) => {
            for (key, child) in map {
                let field = if path.is_empty() {
                    key.clone()
                } else {
                    format!("{path}.{key}")
                };
                match key.as_str() {
                    "citation_list" => push_handles(child, Kind::Citation, &field, out),
                    "note_list" => push_handles(child, Kind::Note, &field, out),
                    "tag_list" => push_handles(child, Kind::Tag, &field, out),
                    "family_list" | "parent_family_list" => {
                        push_handles(child, Kind::Family, &field, out)
                    }
                    "event_ref_list" => push_ref_objects(child, Kind::Event, &field, out),
                    "media_list" => push_ref_objects(child, Kind::Media, &field, out),
                    "person_ref_list" | "child_ref_list" => {
                        push_ref_objects(child, Kind::Person, &field, out)
                    }
                    "placeref_list" => push_ref_objects(child, Kind::Place, &field, out),
                    "reporef_list" => push_ref_objects(child, Kind::Repository, &field, out),
                    "father_handle" | "mother_handle" => {
                        push_handle(child, Kind::Person, &field, out)
                    }
                    "source_handle" => push_handle(child, Kind::Source, &field, out),
                    // An event's place, or an LDS ordinance's.
                    "place" if child.is_string() => push_handle(child, Kind::Place, &field, out),
                    "famc" => push_handle(child, Kind::Family, &field, out),
                    _ => collect_refs(child, &field, out),
                }
            }
        }
        Value::Array(items) => {
            for item in items {
                collect_refs(item, path, out);
            }
        }
        _ => {}
    }
}

fn push_handle(value: &Value, target: Kind, field: &str, out: &mut Vec<Ref>) {
    if let Some(handle) = handle_of(value) {
        out.push(Ref {
            target,
            handle,
            field: field.to_string(),
        });
    }
}

/// A plain list of handles. An empty string is kept (see [`strings`]).
fn push_handles(value: &Value, target: Kind, field: &str, out: &mut Vec<Ref>) {
    for handle in value.as_array().into_iter().flatten() {
        if let Some(handle) = handle.as_str() {
            out.push(Ref {
                target,
                handle: handle.to_string(),
                field: field.to_string(),
            });
        }
    }
}

/// A list of reference objects (`{"ref": handle, "note_list": [...], ...}`): the reference
/// itself, then whatever the reference object carries.
fn push_ref_objects(value: &Value, target: Kind, field: &str, out: &mut Vec<Ref>) {
    for item in value.as_array().into_iter().flatten() {
        push_handle(&item["ref"], target, field, out);
        collect_refs(item, field, out);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    /// Sorted, so the tests do not depend on the order serde_json walks an object in.
    fn refs_of(kind: Kind, row: Value) -> Vec<(Kind, String, String)> {
        let mut refs: Vec<_> = parse_base(kind, &row)
            .refs
            .into_iter()
            .map(|r| (r.target, r.handle, r.field))
            .collect();
        refs.sort();
        refs
    }

    #[test]
    fn collects_references_at_any_depth() {
        let refs = refs_of(
            Kind::Person,
            json!({
                "handle": "p1",
                "family_list": ["f1"],
                "parent_family_list": ["f2"],
                "citation_list": ["c1"],
                "note_list": ["n1"],
                "tag_list": ["t1"],
                "event_ref_list": [
                    {"ref": "e1", "note_list": ["n2"], "attribute_list": [{"citation_list": ["c2"]}]}
                ],
                "media_list": [{"ref": "m1", "citation_list": ["c3"]}],
                "person_ref_list": [{"ref": "p2", "rel": "Godfather"}],
                "primary_name": {"first_name": "Anselm", "citation_list": ["c4"], "note_list": []},
                "lds_ord_list": [{"place": "pl1", "famc": "f3"}],
            }),
        );
        for expected in [
            (Kind::Family, "f1", "family_list"),
            (Kind::Family, "f2", "parent_family_list"),
            (Kind::Citation, "c1", "citation_list"),
            (Kind::Note, "n1", "note_list"),
            (Kind::Tag, "t1", "tag_list"),
            (Kind::Event, "e1", "event_ref_list"),
            (Kind::Note, "n2", "event_ref_list.note_list"),
            (
                Kind::Citation,
                "c2",
                "event_ref_list.attribute_list.citation_list",
            ),
            (Kind::Media, "m1", "media_list"),
            (Kind::Citation, "c3", "media_list.citation_list"),
            (Kind::Person, "p2", "person_ref_list"),
            (Kind::Citation, "c4", "primary_name.citation_list"),
            (Kind::Place, "pl1", "lds_ord_list.place"),
            (Kind::Family, "f3", "lds_ord_list.famc"),
        ] {
            let expected = (expected.0, expected.1.to_string(), expected.2.to_string());
            assert!(refs.contains(&expected), "missing {expected:?} in {refs:?}");
        }
        assert_eq!(refs.len(), 14, "unexpected extra references: {refs:?}");
    }

    #[test]
    fn collects_references_of_the_other_types() {
        assert_eq!(
            refs_of(
                Kind::Family,
                json!({"father_handle": "p1", "mother_handle": null,
                       "child_ref_list": [{"ref": "p2"}, {"ref": ""}]}),
            ),
            vec![
                (Kind::Person, "p1".to_string(), "father_handle".to_string()),
                (Kind::Person, "p2".to_string(), "child_ref_list".to_string()),
            ]
        );
        assert_eq!(
            refs_of(Kind::Event, json!({"place": "pl1", "description": "x"})),
            vec![(Kind::Place, "pl1".to_string(), "place".to_string())]
        );
        assert_eq!(
            refs_of(Kind::Citation, json!({"source_handle": "s1"})),
            vec![(Kind::Source, "s1".to_string(), "source_handle".to_string())]
        );
        assert_eq!(
            refs_of(
                Kind::Source,
                json!({"reporef_list": [{"ref": "r1", "note_list": ["n1"]}]})
            ),
            vec![
                (
                    Kind::Repository,
                    "r1".to_string(),
                    "reporef_list".to_string()
                ),
                (
                    Kind::Note,
                    "n1".to_string(),
                    "reporef_list.note_list".to_string()
                ),
            ]
        );
        assert_eq!(
            refs_of(Kind::Place, json!({"placeref_list": [{"ref": "pl2"}]})),
            vec![(Kind::Place, "pl2".to_string(), "placeref_list".to_string())]
        );
    }

    #[test]
    fn an_empty_handle_is_kept_in_a_list_and_is_none_in_a_single_field() {
        // Gramps Web stores `""` in a plain handle list as sent: it has to reach the checks.
        assert_eq!(
            refs_of(
                Kind::Person,
                json!({"family_list": [""], "note_list": ["", "n1"],
                       "primary_name": {"citation_list": [""]}}),
            ),
            vec![
                (Kind::Family, String::new(), "family_list".to_string()),
                (
                    Kind::Citation,
                    String::new(),
                    "primary_name.citation_list".to_string()
                ),
                (Kind::Note, String::new(), "note_list".to_string()),
                (Kind::Note, "n1".to_string(), "note_list".to_string()),
            ]
        );
        let mut tree = Tree::default();
        tree.add_rows(
            Kind::Person,
            &[json!({"handle": "p1", "family_list": ["", "f1"], "parent_family_list": [""]})],
        );
        assert_eq!(tree.people[0].family_list, vec!["", "f1"]);
        assert_eq!(tree.people[0].parent_family_list, vec![""]);

        // In a single-valued field an empty string is how Gramps says "none".
        assert!(refs_of(
            Kind::Family,
            json!({"father_handle": "", "mother_handle": "",
                   "lds_ord_list": [{"famc": "", "place": ""}]}),
        )
        .is_empty());
        assert!(refs_of(Kind::Event, json!({"place": ""})).is_empty());
        assert!(refs_of(Kind::Citation, json!({"source_handle": ""})).is_empty());
    }

    #[test]
    fn links_in_the_text_of_a_note_are_references() {
        let link = |value: &str| {
            json!({"_class": "StyledTextTag", "ranges": [[0, 3]], "value": value,
                   "name": {"_class": "StyledTextTagType", "value": 8, "string": ""}})
        };
        let row = json!({
            "handle": "n1",
            "text.tags": [
                link("gramps://Event/handle/e1"),
                link("gramps://Person/gramps_id/I0001"),
                link("https://example.com/register"),
                link("gramps://Event/handle/"),
                link("gramps://Spaceship/handle/x1"),
                {"_class": "StyledTextTag", "ranges": [[4, 8]], "value": null,
                 "name": {"_class": "StyledTextTagType", "value": 0, "string": ""}},
            ],
        });
        let base = parse_base(Kind::Note, &row);
        assert_eq!(
            base.refs,
            vec![Ref {
                target: Kind::Event,
                handle: "e1".to_string(),
                field: "text.tags".to_string(),
            }]
        );
        assert_eq!(base.id_links, vec![(Kind::Person, "I0001".to_string())]);
        assert!(base.has_links());
        // Tags are only looked at on notes.
        assert!(parse_base(Kind::Event, &row).refs.is_empty());

        let mut tree = Tree::default();
        tree.add_rows(Kind::Note, &[row]);
        tree.add_rows(
            Kind::Person,
            &[
                json!({"handle": "p1", "gramps_id": "I0001"}),
                json!({"handle": "p2", "gramps_id": "I0002"}),
            ],
        );
        let index = Index::new(&tree);
        assert!(index.is_referenced(Kind::Event, "e1"));
        assert!(index.is_referenced(Kind::Person, "p1"));
        assert!(!index.is_referenced(Kind::Person, "p2"));
        assert!(index.id_exists(Kind::Person, "I0002"));
        assert!(!index.id_exists(Kind::Event, "I0002"));
    }

    #[test]
    fn a_place_name_object_is_not_a_reference() {
        // `name` on a place is an object, and nothing in it is a handle.
        assert!(refs_of(
            Kind::Place,
            json!({"name": {"value": "Thornwick", "lang": ""}})
        )
        .is_empty());
    }

    #[test]
    fn reads_raw_and_named_event_types_and_roles() {
        assert_eq!(
            event_type(&json!({"_class": "EventType", "value": 12, "string": ""})),
            EventType::Birth
        );
        assert_eq!(
            event_type(&json!({"_class": "EventType", "value": 13, "string": ""})),
            EventType::Death
        );
        assert_eq!(event_type(&json!("Birth")), EventType::Birth);
        assert_eq!(
            event_type(&json!({"value": 0, "string": "Death"})),
            EventType::Death
        );
        assert_eq!(
            event_type(&json!({"value": 1, "string": ""})),
            EventType::Other
        );

        let mut tree = Tree::default();
        tree.add_rows(
            Kind::Person,
            &[json!({
                "handle": "p1",
                "event_ref_list": [
                    {"ref": "e1", "role": {"_class": "EventRoleType", "value": 1, "string": ""}},
                    {"ref": "e2", "role": {"_class": "EventRoleType", "value": 5, "string": ""}},
                    {"ref": "e3", "role": "Primary"},
                ],
            })],
        );
        let roles: Vec<bool> = tree.people[0]
            .event_refs
            .iter()
            .map(|e| e.primary)
            .collect();
        assert_eq!(roles, vec![true, false, true]);
        assert_eq!(tree.people[0].birth_ref_index, -1);
    }

    #[test]
    fn tells_an_empty_record_from_a_filled_one() {
        let empty_date = json!({"dateval": [0, 0, 0, false], "text": ""});
        for (kind, empty, filled) in [
            (
                Kind::Person,
                json!({"primary_name": {"first_name": "", "surname_list": [{"surname": ""}]}}),
                json!({"primary_name": {"surname_list": [{"surname": "Quillfeather"}]}}),
            ),
            (
                Kind::Event,
                json!({"description": "", "date": empty_date}),
                json!({"date": {"dateval": [0, 0, 1867, false], "text": ""}}),
            ),
            (
                Kind::Place,
                json!({"name": {"value": ""}, "title": ""}),
                json!({"name": {"value": "Thornwick"}}),
            ),
            (
                Kind::Citation,
                json!({"page": "", "date": empty_date}),
                json!({"page": "f. 12"}),
            ),
            (
                Kind::Source,
                json!({"title": " ", "author": ""}),
                json!({"author": "Parish of Thornwick"}),
            ),
            (
                Kind::Repository,
                json!({"name": ""}),
                json!({"name": "Thornwick archive"}),
            ),
            (
                Kind::Note,
                json!({"text": {"string": ""}}),
                json!({"text": {"string": "Baptism entry"}}),
            ),
        ] {
            assert!(!has_content(kind, &empty), "{kind:?} should be empty");
            assert!(has_content(kind, &filled), "{kind:?} should be filled");
        }
        // A note row without `text` (what a scan selects) is not judged empty.
        assert!(has_content(Kind::Note, &json!({"handle": "n1"})));
    }

    #[test]
    fn index_ignores_self_references_and_knows_kinds() {
        let mut tree = Tree::default();
        tree.add_rows(
            Kind::Place,
            &[json!({"handle": "pl1", "placeref_list": [{"ref": "pl1"}]})],
        );
        tree.add_rows(Kind::Event, &[json!({"handle": "e1", "place": "pl2"})]);
        let index = Index::new(&tree);
        assert!(!index.is_referenced(Kind::Place, "pl1"));
        assert!(index.is_referenced(Kind::Place, "pl2"));
        assert!(!index.exists(Kind::Place, "pl2"));
        assert_eq!(index.kind_of("e1"), Some(Kind::Event));
        assert_eq!(index.kind_of("nope"), None);
    }
}
