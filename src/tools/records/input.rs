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

//! The input of `create_records`. The doc comments are the tool's JSON schema, sent to the
//! model in every conversation: they stay short, the long form is in
//! `docs/create-records.md`.

use std::fmt;

use schemars::JsonSchema;
use serde::{
    de::{self, value::MapAccessDeserializer, MapAccess, Visitor},
    Deserialize, Deserializer, Serialize,
};

// The object types `create_records` creates and links. (Not a doc comment: it would be
// repeated in the tool's schema, where the enum says it all.)
#[derive(
    Deserialize, Serialize, JsonSchema, Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord,
)]
#[serde(rename_all = "lowercase")]
pub enum Kind {
    Source,
    Citation,
    Place,
    Event,
    Person,
    Family,
    Note,
}

impl Kind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Source => "source",
            Self::Citation => "citation",
            Self::Place => "place",
            Self::Event => "event",
            Self::Person => "person",
            Self::Family => "family",
            Self::Note => "note",
        }
    }

    /// The name with its article, for messages: "an event", "a person".
    pub fn with_article(self) -> String {
        let article = if self == Self::Event { "an" } else { "a" };
        format!("{article} {}", self.as_str())
    }

    /// The plural name of the type in Gramps Web's API paths.
    pub fn endpoint(self) -> &'static str {
        match self {
            Self::Source => "sources",
            Self::Citation => "citations",
            Self::Place => "places",
            Self::Event => "events",
            Self::Person => "people",
            Self::Family => "families",
            Self::Note => "notes",
        }
    }

    /// The `_class` of the type in `POST /api/objects/`.
    pub fn class(self) -> &'static str {
        match self {
            Self::Source => "Source",
            Self::Citation => "Citation",
            Self::Place => "Place",
            Self::Event => "Event",
            Self::Person => "Person",
            Self::Family => "Family",
            Self::Note => "Note",
        }
    }
}

#[derive(Deserialize, JsonSchema, Debug, Clone, Default)]
#[serde(deny_unknown_fields)]
pub struct CreateRecordsInput {
    /// Names this piece of work, e.g. "register-12/image-45/marriage-3". Repeat a call with
    /// the same key; never reuse a key for other content.
    pub idempotency_key: String,
    /// Objects to create, all or none.
    #[serde(default)]
    pub records: Vec<RecordInput>,
    /// Links to add to objects already in the tree, after the creation.
    #[serde(default)]
    pub attach: Vec<AttachInput>,
    /// Validate and return the plan without writing.
    pub dry_run: Option<bool>,
}

/// One object to create. A link is "@ref" (a record of this call) or an existing handle.
#[derive(Deserialize, JsonSchema, Debug, Clone)]
#[serde(deny_unknown_fields)]
pub struct RecordInput {
    /// Local name, unique in this call, e.g. "groom" (linked as "@groom").
    #[serde(rename = "ref")]
    pub reference: String,
    #[serde(rename = "type")]
    pub kind: Kind,
    /// source, place (required).
    pub title: Option<String>,
    /// source.
    pub author: Option<String>,
    /// source.
    pub pubinfo: Option<String>,
    /// citation (required): link to its source.
    pub source: Option<String>,
    /// citation.
    pub page: Option<String>,
    /// place.
    pub place_type: Option<String>,
    /// place: link to the place it lies in.
    pub enclosed_by: Option<String>,
    /// event (required), e.g. "Birth", "Death", "Marriage".
    pub event_type: Option<String>,
    /// event: [day, month, year], 0 for an unknown day or month.
    pub date: Option<[i32; 3]>,
    /// event: free-text date, instead of `date`.
    pub date_text: Option<String>,
    /// event.
    pub description: Option<String>,
    /// event: link to a place.
    pub place: Option<String>,
    /// person.
    pub first_name: Option<String>,
    /// person.
    pub surname: Option<String>,
    /// person: 0=female, 1=male, 2=unknown, 3=other.
    pub gender: Option<i32>,
    /// family: link to a person.
    pub father: Option<String>,
    /// family: link to a person.
    pub mother: Option<String>,
    /// family: links to people.
    pub children: Option<Vec<String>>,
    /// person, family: links to events.
    pub events: Option<Vec<EventLink>>,
    /// place, event, person, family: links to citations.
    pub citations: Option<Vec<String>>,
    /// Any type but note: links to notes.
    pub notes: Option<Vec<String>>,
    /// note (required).
    pub text: Option<String>,
    /// note.
    pub note_type: Option<String>,
}

/// A link to an event, or {"event": link, "role": "Witness"}. Default role: "Primary" on a
/// person, "Family" on a family.
#[derive(JsonSchema, Debug, Clone)]
#[serde(untagged, deny_unknown_fields)]
pub enum EventLink {
    Plain(String),
    WithRole { event: String, role: Option<String> },
}

// Read by hand rather than derived: an untagged enum only says "data did not match any
// variant", where a misspelt `role` must be named. It would otherwise be dropped, and the
// witness of an event recorded as its principal.
impl<'de> Deserialize<'de> for EventLink {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        #[derive(Deserialize)]
        #[serde(deny_unknown_fields)]
        struct WithRole {
            event: String,
            role: Option<String>,
        }

        struct LinkVisitor;

        impl<'de> Visitor<'de> for LinkVisitor {
            type Value = EventLink;

            fn expecting(&self, formatter: &mut fmt::Formatter) -> fmt::Result {
                formatter.write_str(
                    "a link to an event (a string), or an object with `event` and `role`",
                )
            }

            fn visit_str<E: de::Error>(self, link: &str) -> Result<EventLink, E> {
                Ok(EventLink::Plain(link.to_string()))
            }

            fn visit_map<A: MapAccess<'de>>(self, map: A) -> Result<EventLink, A::Error> {
                let WithRole { event, role } =
                    WithRole::deserialize(MapAccessDeserializer::new(map))?;
                Ok(EventLink::WithRole { event, role })
            }
        }

        deserializer.deserialize_any(LinkVisitor)
    }
}

/// Links to add to one object already in the tree.
#[derive(Deserialize, JsonSchema, Debug, Clone)]
#[serde(deny_unknown_fields)]
pub struct AttachInput {
    /// Handle of the existing object.
    pub to: String,
    #[serde(rename = "type")]
    pub kind: Kind,
    /// person, family.
    pub events: Option<Vec<EventLink>>,
    /// place, event, person, family.
    pub citations: Option<Vec<String>>,
    /// Any type but note.
    pub notes: Option<Vec<String>>,
    /// family.
    pub children: Option<Vec<String>>,
}

impl RecordInput {
    /// The names of the optional fields this record carries.
    pub(super) fn given_fields(&self) -> Vec<&'static str> {
        [
            ("title", self.title.is_some()),
            ("author", self.author.is_some()),
            ("pubinfo", self.pubinfo.is_some()),
            ("source", self.source.is_some()),
            ("page", self.page.is_some()),
            ("place_type", self.place_type.is_some()),
            ("enclosed_by", self.enclosed_by.is_some()),
            ("event_type", self.event_type.is_some()),
            ("date", self.date.is_some()),
            ("date_text", self.date_text.is_some()),
            ("description", self.description.is_some()),
            ("place", self.place.is_some()),
            ("first_name", self.first_name.is_some()),
            ("surname", self.surname.is_some()),
            ("gender", self.gender.is_some()),
            ("father", self.father.is_some()),
            ("mother", self.mother.is_some()),
            ("children", self.children.is_some()),
            ("events", self.events.is_some()),
            ("citations", self.citations.is_some()),
            ("notes", self.notes.is_some()),
            ("text", self.text.is_some()),
            ("note_type", self.note_type.is_some()),
        ]
        .into_iter()
        .filter_map(|(name, given)| given.then_some(name))
        .collect()
    }

    /// How many links this record holds.
    pub(super) fn link_count(&self) -> usize {
        let single = [
            &self.source,
            &self.enclosed_by,
            &self.place,
            &self.father,
            &self.mother,
        ];
        single.into_iter().flatten().count()
            + self.children.as_ref().map_or(0, Vec::len)
            + self.events.as_ref().map_or(0, Vec::len)
            + self.citations.as_ref().map_or(0, Vec::len)
            + self.notes.as_ref().map_or(0, Vec::len)
    }

    /// The fields a record of `kind` may carry.
    pub(super) fn allowed_fields(kind: Kind) -> &'static [&'static str] {
        match kind {
            Kind::Source => &["title", "author", "pubinfo", "notes"],
            Kind::Citation => &["source", "page", "notes"],
            Kind::Place => &["title", "place_type", "enclosed_by", "citations", "notes"],
            Kind::Event => &[
                "event_type",
                "date",
                "date_text",
                "description",
                "place",
                "citations",
                "notes",
            ],
            Kind::Person => &[
                "first_name",
                "surname",
                "gender",
                "events",
                "citations",
                "notes",
            ],
            Kind::Family => &[
                "father",
                "mother",
                "children",
                "events",
                "citations",
                "notes",
            ],
            Kind::Note => &["text", "note_type"],
        }
    }
}

impl AttachInput {
    pub(super) fn given_fields(&self) -> Vec<&'static str> {
        [
            ("events", self.events.is_some()),
            ("citations", self.citations.is_some()),
            ("notes", self.notes.is_some()),
            ("children", self.children.is_some()),
        ]
        .into_iter()
        .filter_map(|(name, given)| given.then_some(name))
        .collect()
    }

    /// How many links this entry holds.
    pub(super) fn link_count(&self) -> usize {
        self.events.as_ref().map_or(0, Vec::len)
            + self.citations.as_ref().map_or(0, Vec::len)
            + self.notes.as_ref().map_or(0, Vec::len)
            + self.children.as_ref().map_or(0, Vec::len)
    }

    /// The link lists that can be attached to an object of `kind`.
    pub(super) fn allowed_fields(kind: Kind) -> &'static [&'static str] {
        match kind {
            Kind::Source | Kind::Citation => &["notes"],
            Kind::Place | Kind::Event => &["citations", "notes"],
            Kind::Person => &["events", "citations", "notes"],
            Kind::Family => &["children", "events", "citations", "notes"],
            Kind::Note => &[],
        }
    }
}
