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

//! `add_link` / `remove_link`: one link at a time, instead of a whole list through
//! `update_*`.
//!
//! The edits themselves ([`add`], [`remove`]) are pure functions over the JSON object as a
//! plain GET returns it, so that [`read_modify_write`] can run them again on a fresh read
//! after a 412. Everything else in the object, and every other entry of the list with its
//! attributes, is sent back as it was read.

use std::{
    collections::HashMap,
    future::Future,
    ops::RangeInclusive,
    sync::{Arc, LazyLock, PoisonError},
    time::Duration,
};

use schemars::JsonSchema;
use serde::Deserialize;
use serde_json::{json, Map, Value};
use tokio::sync::{Mutex, OwnedMutexGuard};

use crate::{
    client::{Error, GrampsClient, Result},
    tools::update::{read_modify_write, Edit},
};

/// How many times [`apply`] reads the object and, if the change is not there, writes it.
const MAX_PASSES: u32 = 4;

/// Bounds of the random pause before reading again after a server error.
const SERVER_ERROR_PAUSE_MS: RangeInclusive<u64> = 100..=400;

/// The longest handle Gramps stores.
const MAX_HANDLE_LEN: usize = 50;

/// How long a call waits for its turn on an object, and how long it then has to finish.
#[derive(Clone, Copy)]
struct Limits {
    wait: Duration,
    work: Duration,
}

/// The HTTP client has no timeout, and a call holds its objects (see [`one_writer`]) across
/// several requests: without a bound, one request that Gramps Web never answers would keep
/// every later call on the same object waiting for good.
///
/// A call takes a few hundred milliseconds on an idle server. The slowest seen on the test
/// servers: eight simultaneous calls across two families and three people on the SQLite
/// tree of gramps-web-api 3.23.1, 34 to 50 s for the batch, spent on 500 answers and on
/// the calls waiting for each other (about 1.2 s on 3.26 and 3.27). 60 s to finish is
/// above any single call there, and 60 s of waiting outlasts a call that is stuck, since
/// that one is given up after 60 s.
const LIMITS: Limits = Limits {
    wait: Duration::from_secs(60),
    work: Duration::from_secs(60),
};

/// One lock per object a call of this process is writing, by handle: see [`one_writer`].
/// An entry lives only while a call holds it or waits for it. The handle alone is the key:
/// the same handle in two trees of one server shares a lock, which only makes those two
/// calls take turns.
static WRITERS: LazyLock<std::sync::Mutex<HashMap<String, Arc<Mutex<()>>>>> =
    LazyLock::new(Default::default);

/// What to do about a family and a person that disagree, appended to every
/// [`Error::BrokenLink`].
const REPAIR_ADVICE: &str = "This server never writes a person's family_list or \
parent_family_list. A child the family lists but whose parent_family_list lacks the family is \
rebuilt by remove_link then add_link on the family. Anything else needs Check and Repair on \
the tree in Gramps Web, by its owner (it also removes empty families).";

#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize, JsonSchema)]
#[serde(rename_all = "lowercase")]
pub enum LinkType {
    Citation,
    Note,
    Tag,
    Event,
    Media,
    Child,
    Father,
    Mother,
}

/// Where an object keeps a link.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Field {
    /// A list of handles (`citation_list`, `note_list`, `tag_list`).
    Handles(&'static str),
    /// A list of reference objects, the handle under `ref`, with attributes of their own
    /// (`event_ref_list`, `media_list`, `child_ref_list`).
    Refs(&'static str),
    /// One handle (`father_handle`, `mother_handle`).
    Slot(&'static str),
}

impl Field {
    pub fn key(self) -> &'static str {
        match self {
            Field::Handles(key) | Field::Refs(key) | Field::Slot(key) => key,
        }
    }
}

impl LinkType {
    pub const ALL: [LinkType; 8] = [
        LinkType::Citation,
        LinkType::Note,
        LinkType::Tag,
        LinkType::Event,
        LinkType::Media,
        LinkType::Child,
        LinkType::Father,
        LinkType::Mother,
    ];

    pub fn as_str(self) -> &'static str {
        match self {
            LinkType::Citation => "citation",
            LinkType::Note => "note",
            LinkType::Tag => "tag",
            LinkType::Event => "event",
            LinkType::Media => "media",
            LinkType::Child => "child",
            LinkType::Father => "father",
            LinkType::Mother => "mother",
        }
    }

    pub fn field(self) -> Field {
        match self {
            LinkType::Citation => Field::Handles("citation_list"),
            LinkType::Note => Field::Handles("note_list"),
            LinkType::Tag => Field::Handles("tag_list"),
            LinkType::Event => Field::Refs("event_ref_list"),
            LinkType::Media => Field::Refs("media_list"),
            LinkType::Child => Field::Refs("child_ref_list"),
            LinkType::Father => Field::Slot("father_handle"),
            LinkType::Mother => Field::Slot("mother_handle"),
        }
    }

    /// What the link points to: plural API name and singular name.
    fn target(self) -> (&'static str, &'static str) {
        match self {
            LinkType::Citation => ("citations", "citation"),
            LinkType::Note => ("notes", "note"),
            LinkType::Tag => ("tags", "tag"),
            LinkType::Event => ("events", "event"),
            LinkType::Media => ("media", "media"),
            LinkType::Child | LinkType::Father | LinkType::Mother => ("people", "person"),
        }
    }

    /// Links between a family and a person, which the person records too.
    fn is_family_member(self) -> bool {
        matches!(self, LinkType::Child | LinkType::Father | LinkType::Mother)
    }
}

use LinkType::{Child, Citation, Event, Father, Media, Mother, Note, Tag};

/// The links each object type can carry, by plural API name and singular name: the handle
/// lists, reference lists and parent handles its class has in the Gramps object model
/// (`gramps.gen.lib`), as far as [`LinkType`] names them. Only what the object holds
/// directly: a citation on a name, an attribute or an event reference is out of reach.
/// `tests/link_tests.rs` checks this table against what a real Gramps Web returns.
pub const LINKS: &[(&str, &str, &[LinkType])] = &[
    ("people", "person", &[Citation, Note, Tag, Event, Media]),
    (
        "families",
        "family",
        &[Citation, Note, Tag, Event, Media, Child, Father, Mother],
    ),
    ("events", "event", &[Citation, Note, Tag, Media]),
    ("places", "place", &[Citation, Note, Tag, Media]),
    ("sources", "source", &[Note, Tag, Media]),
    ("citations", "citation", &[Note, Tag, Media]),
    ("media", "media", &[Citation, Note, Tag]),
    ("notes", "note", &[Tag]),
    ("repositories", "repository", &[Note, Tag]),
    ("tags", "tag", &[]),
];

/// `noun` with its indefinite article.
fn a(noun: &str) -> String {
    let article = if noun.starts_with(['a', 'e', 'i', 'o', 'u']) {
        "an"
    } else {
        "a"
    };
    format!("{article} {noun}")
}

fn capitalized(text: &str) -> String {
    let mut chars = text.chars();
    match chars.next() {
        Some(first) => first.to_uppercase().chain(chars).collect(),
        None => String::new(),
    }
}

/// Checks that objects at `endpoint` carry links of `link_type`, and returns the singular
/// name of the object type. The error names what would be valid.
fn check_combination(endpoint: &str, link_type: LinkType) -> Result<&'static str> {
    let Some((_, object_type, carried)) = LINKS.iter().find(|(e, _, _)| *e == endpoint) else {
        return Err(Error::Validation(format!(
            "unknown object type \"{endpoint}\""
        )));
    };
    if carried.contains(&link_type) {
        return Ok(object_type);
    }
    let names = |types: &[LinkType]| {
        types
            .iter()
            .map(|t| t.as_str())
            .collect::<Vec<_>>()
            .join(", ")
    };
    let on_this_type = if carried.is_empty() {
        format!("{} carries no links.", capitalized(&a(object_type)))
    } else {
        format!("On {}: {}.", a(object_type), names(carried))
    };
    let carriers = LINKS
        .iter()
        .filter(|(_, _, carried)| carried.contains(&link_type))
        .map(|(_, object_type, _)| *object_type)
        .collect::<Vec<_>>()
        .join(", ");
    Err(Error::Validation(format!(
        "link_type \"{}\" is not valid on {}. {on_this_type} {} link goes on: {carriers}. \
         Nothing was written.",
        link_type.as_str(),
        a(object_type),
        capitalized(&a(link_type.as_str())),
    )))
}

/// A handle ends up as a URL path segment, where `.`, `..` and `\` are rewritten before the
/// request leaves: `/api/tags/.` is the list of tags. Only what Gramps handles are made of
/// is let through.
fn check_handle(name: &str, handle: &str) -> Result<()> {
    let is_handle_char = |c: char| c.is_ascii_alphanumeric() || matches!(c, '_' | '-');
    if handle.is_empty() || handle.len() > MAX_HANDLE_LEN || !handle.chars().all(is_handle_char) {
        return Err(Error::Validation(format!(
            "`{name}` is not a handle: {handle:?}. A handle is 1 to {MAX_HANDLE_LEN} letters, \
             digits, `_` or `-`. Nothing was written."
        )));
    }
    Ok(())
}

/// Whether `object` is the one asked for by `handle`, and not whatever else a rewritten URL
/// led to.
fn is_object(object: &Value, handle: &str) -> bool {
    object.get("handle").and_then(Value::as_str) == Some(handle)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize, JsonSchema)]
#[serde(rename_all = "lowercase")]
pub enum Position {
    First,
    Last,
}

/// Options of `add_link`. Each belongs to one link type and is refused on the others.
#[derive(Clone, Debug, Default, PartialEq, Eq, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct LinkOptions {
    /// event: role in the event. Default "Primary" on a person, "Family" on a family.
    pub role: Option<String>,
    /// child: relation to the father, e.g. "Birth" (default), "Adopted", "Stepchild", "Foster".
    pub father_relation: Option<String>,
    /// child: relation to the mother, same values.
    pub mother_relation: Option<String>,
    /// media: region of the image, [x1, y1, x2, y2] in percent.
    pub rect: Option<[u8; 4]>,
    /// media: "first" or "last" (default). A person's first media is their portrait.
    pub position: Option<Position>,
}

impl LinkOptions {
    fn check_for(&self, link_type: LinkType) -> Result<()> {
        let given = [
            ("role", self.role.is_some(), Event),
            ("father_relation", self.father_relation.is_some(), Child),
            ("mother_relation", self.mother_relation.is_some(), Child),
            ("rect", self.rect.is_some(), Media),
            ("position", self.position.is_some(), Media),
        ];
        for (name, is_given, belongs_to) in given {
            if is_given && belongs_to != link_type {
                return Err(Error::Validation(format!(
                    "option `{name}` belongs to link_type \"{}\", not \"{}\". Nothing was \
                     written.",
                    belongs_to.as_str(),
                    link_type.as_str()
                )));
            }
        }
        let texts = [
            ("role", &self.role),
            ("father_relation", &self.father_relation),
            ("mother_relation", &self.mother_relation),
        ];
        for (name, text) in texts {
            if text.as_deref().is_some_and(|t| t.trim().is_empty()) {
                return Err(Error::Validation(format!(
                    "option `{name}` is empty. Nothing was written."
                )));
            }
        }
        if let Some([x1, y1, x2, y2]) = self.rect {
            if x2 > 100 || y2 > 100 || x1 >= x2 || y1 >= y2 {
                return Err(Error::Validation(format!(
                    "option `rect` must be [x1, y1, x2, y2] in percent of the image, with x1 < \
                     x2 <= 100 and y1 < y2 <= 100, got [{x1}, {y1}, {x2}, {y2}]. Nothing was \
                     written."
                )));
            }
        }
        Ok(())
    }
}

/// One link to add, checked: [`add`] puts it on the object.
#[derive(Debug, Clone, PartialEq)]
pub struct Addition {
    link_type: LinkType,
    target: String,
    /// The reference object to insert, for a link kept in a reference list. Only the handle
    /// and the options: Gramps Web fills in the rest of the reference.
    entry: Option<Value>,
    /// The options the caller gave, as (option, key in the reference, value): what a
    /// reference already there is compared with. A default is not among them.
    asked: Vec<(&'static str, &'static str, Value)>,
    position: Option<Position>,
}

impl Addition {
    /// Checks that an object at `endpoint` can carry this link and that `options` fit it.
    pub fn new(
        endpoint: &str,
        link_type: LinkType,
        target: &str,
        options: &LinkOptions,
    ) -> Result<Self> {
        check_combination(endpoint, link_type)?;
        options.check_for(link_type)?;
        let mut asked = Vec::new();
        let mut ask = |option, key, value: &Option<String>| {
            if let Some(value) = value {
                asked.push((option, key, json!(value)));
            }
        };
        match link_type {
            Event => ask("role", "role", &options.role),
            Child => {
                ask("father_relation", "frel", &options.father_relation);
                ask("mother_relation", "mrel", &options.mother_relation);
            }
            Media => {
                if let Some(rect) = options.rect {
                    asked.push(("rect", "rect", json!(rect)));
                }
            }
            Citation | Note | Tag | Father | Mother => {}
        }
        let mut entry = Map::new();
        entry.insert("ref".to_string(), json!(target));
        if link_type == Event && options.role.is_none() {
            // Gramps Web's own default is "Primary" on a family too.
            let default = if endpoint == "families" {
                "Family"
            } else {
                "Primary"
            };
            entry.insert("role".to_string(), json!(default));
        }
        for (_, key, value) in &asked {
            entry.insert((*key).to_string(), value.clone());
        }
        Ok(Self {
            link_type,
            target: target.to_string(),
            entry: matches!(link_type.field(), Field::Refs(_)).then_some(Value::Object(entry)),
            asked,
            position: options.position,
        })
    }
}

/// What one run of [`add`] or [`remove`] found and did on the object it was given.
#[derive(Debug, Default, Clone, PartialEq)]
pub struct Outcome {
    /// Whether the object was changed, and so must be written back.
    pub changed: bool,
    /// How many links of this type the object has afterwards (lists only).
    pub count: Option<usize>,
    /// Where the link is in its list, from 0 (reference lists only, while it is there).
    pub index: Option<usize>,
    /// The reference as it is on the object (reference lists only, while it is there).
    pub entry: Option<Value>,
    /// Something the caller did not ask for but should know.
    pub note: Option<String>,
}

fn list_mut<'a>(object: &'a mut Value, key: &str) -> Result<&'a mut Vec<Value>> {
    object
        .get_mut(key)
        .and_then(Value::as_array_mut)
        .ok_or_else(|| Error::Parse(format!("expected `{key}` of the object to be a list")))
}

/// The handle in a parent slot; empty when there is none (Gramps Web sends `""`).
fn slot<'a>(object: &'a Value, key: &str) -> &'a str {
    object.get(key).and_then(Value::as_str).unwrap_or_default()
}

fn set(object: &mut Value, key: &str, value: Value) -> Result<()> {
    object
        .as_object_mut()
        .ok_or_else(|| Error::Parse("expected a JSON object".to_string()))?
        .insert(key.to_string(), value);
    Ok(())
}

fn refers_to(entry: &Value, target: &str) -> bool {
    entry.get("ref").and_then(Value::as_str) == Some(target)
}

fn has_child(family: &Value, person: &str) -> bool {
    family
        .get("child_ref_list")
        .and_then(Value::as_array)
        .is_some_and(|children| children.iter().any(|child| refers_to(child, person)))
}

/// Which of the options the caller gave an existing reference does not have. An option
/// left out asks for nothing: the reference may have any value there.
fn differences(addition: &Addition, existing: &Value, index: usize, count: usize) -> Vec<String> {
    let mut names: Vec<String> = addition
        .asked
        .iter()
        .filter(|(_, key, value)| existing.get(*key) != Some(value))
        .map(|(option, _, _)| (*option).to_string())
        .collect();
    let misplaced = match addition.position {
        Some(Position::First) => index != 0,
        Some(Position::Last) => index + 1 != count,
        None => false,
    };
    if misplaced {
        names.push("position".to_string());
    }
    names
}

/// Puts the link on `object`, the full object as a plain GET returns it.
///
/// A link that is already there leaves the object as it is (`changed` is false), whatever
/// the options say. On a family, refuses what Gramps Web would accept but should not: a
/// parent slot taken by someone else, the same person as both parents, a child who is also
/// a parent.
pub fn add(object: &mut Value, addition: &Addition) -> Result<Outcome> {
    let target = addition.target.as_str();
    match addition.link_type.field() {
        Field::Handles(key) => {
            let list = list_mut(object, key)?;
            let changed = !list.iter().any(|handle| handle.as_str() == Some(target));
            if changed {
                list.push(json!(target));
            }
            Ok(Outcome {
                changed,
                count: Some(list.len()),
                ..Outcome::default()
            })
        }
        Field::Refs(key) => {
            if addition.link_type == Child {
                for (parent, parent_key) in
                    [("father", "father_handle"), ("mother", "mother_handle")]
                {
                    if slot(object, parent_key) == target {
                        return Err(Error::Validation(format!(
                            "\"{target}\" is the {parent} of this family: a parent cannot also \
                             be a child of it. Nothing was written."
                        )));
                    }
                }
            }
            let entry = addition
                .entry
                .clone()
                .unwrap_or_else(|| json!({"ref": target}));
            let list = list_mut(object, key)?;
            let count = list.len();
            if let Some((index, existing)) = list
                .iter()
                .enumerate()
                .find(|(_, existing)| refers_to(existing, target))
            {
                let differing = differences(addition, existing, index, count);
                let note = (!differing.is_empty()).then(|| {
                    format!(
                        "already linked, with a different {}: left as it is. To change it, \
                         remove_link then add_link again (the reference's own notes, citations \
                         and attributes are not kept).",
                        differing.join(", ")
                    )
                });
                return Ok(Outcome {
                    changed: false,
                    count: Some(count),
                    index: Some(index),
                    entry: Some(existing.clone()),
                    note,
                });
            }
            let index = match addition.position {
                Some(Position::First) => 0,
                Some(Position::Last) | None => count,
            };
            list.insert(index, entry.clone());
            Ok(Outcome {
                changed: true,
                count: Some(count + 1),
                index: Some(index),
                entry: Some(entry),
                note: None,
            })
        }
        Field::Slot(key) => {
            let (parent, other, other_key) = if addition.link_type == Father {
                ("father", "mother", "mother_handle")
            } else {
                ("mother", "father", "father_handle")
            };
            let current = slot(object, key);
            if current == target {
                return Ok(Outcome::default());
            }
            if !current.is_empty() {
                return Err(Error::Validation(format!(
                    "the {parent} of this family is \"{current}\". Call remove_link on that \
                     {parent} first if \"{target}\" must take the place. Nothing was written."
                )));
            }
            if slot(object, other_key) == target {
                return Err(Error::Validation(format!(
                    "\"{target}\" is the {other} of this family: the same person cannot be \
                     both parents. Nothing was written."
                )));
            }
            if has_child(object, target) {
                return Err(Error::Validation(format!(
                    "\"{target}\" is a child of this family: a child cannot also be a parent \
                     of it. Nothing was written."
                )));
            }
            set(object, key, json!(target))?;
            Ok(Outcome {
                changed: true,
                ..Outcome::default()
            })
        }
    }
}

/// Takes the link off `object`, the full object as a plain GET returns it: every entry of
/// the list that points to `target`, or the parent slot if, and only if, it holds `target`.
/// A link that is not there leaves the object as it is.
pub fn remove(object: &mut Value, link_type: LinkType, target: &str) -> Result<Outcome> {
    match link_type.field() {
        Field::Handles(key) | Field::Refs(key) => {
            let list = list_mut(object, key)?;
            let before = list.len();
            list.retain(|entry| entry.as_str() != Some(target) && !refers_to(entry, target));
            Ok(Outcome {
                changed: list.len() != before,
                count: Some(list.len()),
                ..Outcome::default()
            })
        }
        Field::Slot(key) => {
            let current = slot(object, key);
            if current != target {
                let note = (!current.is_empty()).then(|| {
                    format!(
                        "the {} of this family is \"{current}\", not \"{target}\": left as it \
                         is.",
                        link_type.as_str()
                    )
                });
                return Ok(Outcome {
                    note,
                    ..Outcome::default()
                });
            }
            set(object, key, Value::Null)?;
            Ok(Outcome {
                changed: true,
                ..Outcome::default()
            })
        }
    }
}

/// How often `handle` appears in the list of handles at `key`.
fn occurrences(object: &Value, key: &str, handle: &str) -> usize {
    object.get(key).and_then(Value::as_array).map_or(0, |list| {
        list.iter().filter(|h| h.as_str() == Some(handle)).count()
    })
}

/// Where a family and a person disagree about each other, one sentence each; empty when
/// they agree. `family` and `person` are the two objects as read (at least the parent
/// handles and children of the one, `family_list` and `parent_family_list` of the other);
/// `person` is `None` when there is no such person.
///
/// Gramps Web adds the family to a parent's `family_list` once per parent slot and to a
/// child's `parent_family_list` once, so the two sides are compared by count.
fn disagreements(
    family_handle: &str,
    person_handle: &str,
    family: &Value,
    person: Option<&Value>,
) -> Vec<String> {
    let as_parent = ["father_handle", "mother_handle"]
        .iter()
        .filter(|key| slot(family, key) == person_handle)
        .count();
    let as_child = family
        .get("child_ref_list")
        .and_then(Value::as_array)
        .map_or(0, |children| {
            children
                .iter()
                .filter(|child| refers_to(child, person_handle))
                .count()
        });
    let Some(person) = person else {
        return if as_parent + as_child > 0 {
            vec![format!(
                "family {family_handle} refers to \"{person_handle}\", which is not a person \
                 of this tree"
            )]
        } else {
            Vec::new()
        };
    };
    let mut found = Vec::new();
    let sides = [
        ("a parent", as_parent, "family_list"),
        ("a child", as_child, "parent_family_list"),
    ];
    for (role, on_family, list) in sides {
        let on_person = occurrences(person, list, family_handle);
        if on_family == on_person {
            continue;
        }
        found.push(match (on_family, on_person) {
            (_, 0) => format!(
                "family {family_handle} has person {person_handle} as {role}, but the \
                 person's {list} does not contain the family"
            ),
            (0, _) => format!(
                "the {list} of person {person_handle} contains family {family_handle}, but \
                 the family does not have the person as {role}"
            ),
            _ => format!(
                "family {family_handle} has person {person_handle} as {role} {on_family} \
                 time(s), but the person's {list} contains the family {on_person} time(s)"
            ),
        });
    }
    found
}

/// Reads the person, and the family unless `family` is it as just read, and returns their
/// [`disagreements`].
async fn read_both_sides(
    client: &GrampsClient,
    family_handle: &str,
    person_handle: &str,
    family: Option<&Value>,
) -> Result<Vec<String>> {
    let read;
    let family = match family {
        Some(family) => family,
        None => {
            let keys = "father_handle,mother_handle,child_ref_list";
            read = client
                .get::<Value>(&format!("/api/families/{family_handle}?keys={keys}"))
                .await?;
            &read
        }
    };
    let person: Option<Value> = match client
        .get(&format!(
            "/api/people/{person_handle}?keys=family_list,parent_family_list"
        ))
        .await
    {
        Ok(person) => Some(person),
        Err(Error::NotFound(_)) => None,
        Err(e) => return Err(e),
    };
    Ok(disagreements(
        family_handle,
        person_handle,
        family,
        person.as_ref(),
    ))
}

/// What [`apply`] ended on: the object read with the change in place.
#[derive(Debug)]
struct Applied {
    /// What the edit found on that last read, where it had nothing left to change.
    outcome: Outcome,
    /// The object as that last read returned it.
    object: Value,
    /// Whether this call sent the change: a PUT was accepted, or was answered in a way
    /// that does not tell. False: no PUT, the change was in place.
    wrote: bool,
    /// What Gramps Web answered to the last write when that did not tell (see
    /// [`unknown_answer`]), and the change was there all the same.
    unsure: Option<String>,
}

fn server_error(e: &Error) -> bool {
    matches!(e, Error::Api { status, .. } if *status >= 500)
}

/// What `e` is as the answer to a write, when it does not tell whether the write was done:
/// a server error (Gramps Web answers 500 "database is locked" on either side of its
/// commit) or no answer at all. Any other error is a refusal: nothing was written.
fn unknown_answer(e: &Error) -> Option<String> {
    match e {
        Error::Api { status, .. } if *status >= 500 => Some(format!("HTTP {status}")),
        Error::Http(e) => Some(format!("no answer ({e})")),
        _ => None,
    }
}

/// `e`, an error of the API, with what is known of the outcome.
fn with_outcome(e: Error, known: &str) -> Error {
    match e {
        Error::Api { status, body } => Error::Api {
            status,
            body: format!("{body} — {known}"),
        },
        other => other,
    }
}

fn writers() -> std::sync::MutexGuard<'static, HashMap<String, Arc<Mutex<()>>>> {
    WRITERS.lock().unwrap_or_else(PoisonError::into_inner)
}

/// The turn of one call on one object. Dropping it lets the next call in, and forgets the
/// lock once no call holds it or waits for it.
struct Writer {
    handle: String,
    lock: Arc<Mutex<()>>,
    turn: Option<OwnedMutexGuard<()>>,
}

impl Writer {
    async fn new(handle: &str) -> Self {
        let lock = writers().entry(handle.to_string()).or_default().clone();
        // Built before the wait, so that a call given up while waiting cleans up too.
        let mut writer = Self {
            handle: handle.to_string(),
            lock,
            turn: None,
        };
        writer.turn = Some(writer.lock.clone().lock_owned().await);
        writer
    }
}

impl Drop for Writer {
    fn drop(&mut self) {
        self.turn.take();
        let mut writers = writers();
        // Locks are only handed out under the map's own lock, held here: two owners left
        // are the map and this call.
        if Arc::strong_count(&self.lock) == 2 {
            writers.remove(&self.handle);
        }
    }
}

/// Waits until no other call of this process is writing one of the objects `handles`, and
/// keeps the others out until the result is dropped.
///
/// Gramps Web compares `If-Match` before it opens its transaction: of two PUTs sent at the
/// same moment from the same read, both are accepted and the second overwrites the first,
/// sometimes only after the first was read back. Nothing a client sends closes that, so
/// the calls that go through this server are put one after the other. A family link takes
/// the family and the person, which Gramps Web writes in the same transaction. The locks
/// are taken in one order whatever the order of `handles`.
async fn one_writer(handles: &[&str]) -> Vec<Writer> {
    let mut handles = handles.to_vec();
    handles.sort_unstable();
    handles.dedup();
    let mut writers = Vec::with_capacity(handles.len());
    for handle in handles {
        writers.push(Writer::new(handle).await);
    }
    writers
}

/// The objects a call on `handle` writes: for a child, father or mother, the person too.
fn written<'a>(handle: &'a str, link_type: LinkType, target_handle: &'a str) -> Vec<&'a str> {
    if link_type.is_family_member() {
        vec![handle, target_handle]
    } else {
        vec![handle]
    }
}

/// Runs `work` as the only call of this process writing the objects `handles`, and gives
/// up, releasing them, when the wait or the work outlasts `limits`.
async fn exclusively<T>(
    handles: &[&str],
    limits: Limits,
    work: impl Future<Output = Result<T>>,
) -> Result<T> {
    let Ok(_writers) = tokio::time::timeout(limits.wait, one_writer(handles)).await else {
        return Err(Error::Conflict(format!(
            "another add_link or remove_link call on the same object was still running after \
             {:?}. Nothing was written. Try again in a moment.",
            limits.wait
        )));
    };
    tokio::time::timeout(limits.work, work)
        .await
        .unwrap_or_else(|_| {
            Err(Error::Unconfirmed(format!(
                "the call did not finish within {:?} and was given up: Gramps Web is not \
                 answering, or too slowly. Whether the link was written is unknown: read \
                 the object with get_object before trying again.",
                limits.work
            )))
        })
}

/// The error for a write that was sent and could not be confirmed, because reading the
/// object again failed with `e`. `unsure` is the answer to that write if it did not tell.
fn unconfirmed(unsure: Option<&str>, e: &Error) -> Error {
    Error::Unconfirmed(match unsure {
        Some(answer) => format!(
            "the write was answered with {answer}, and the object could not be read again \
             ({e}). Whether the link was written is unknown: read the object with \
             get_object before trying again."
        ),
        None => format!(
            "Gramps Web accepted the write, but the object could not be read again to \
             confirm it ({e}). Check it with get_object before trying again."
        ),
    })
}

/// The error for a change that Gramps Web accepted `accepted` times, that a later read
/// showed missing, and that could not be written again because of `e`.
fn undone(accepted: u32, e: &Error) -> Error {
    Error::Conflict(format!(
        "the change was written {accepted} time(s), each time found undone by another writer \
         on reading again, and writing it once more failed ({e}). It was not there when last \
         read. Read the object with get_object and try again."
    ))
}

/// Runs `edit` on the object at `/api/{endpoint}/{handle}` through [`read_modify_write`]
/// until a read shows the change in place, and returns that read.
///
/// One accepted PUT is not enough to say the change is there, for two reasons observed on
/// Gramps Web:
///
/// - it compares `If-Match` before opening its transaction, not inside it: of two PUTs sent
///   at the same moment from the same read, both are accepted and the second overwrites
///   the first. [`one_writer`] keeps the calls of this process apart; another process, or
///   the Gramps Web interface, can still do it;
/// - on an SQLite tree, simultaneous writes often answer 500 "database is locked",
///   sometimes after the commit went through: a server error does not say whether the
///   write was done, and neither does a request that got no answer.
///
/// So after every write, accepted or answered that way, the object is read again and
/// `edit` run on it. If it finds nothing left to change, the change is in place; otherwise
/// it is written again, [`MAX_PASSES`] passes in all. `edit` must therefore leave the
/// object alone when the link is already as wanted.
///
/// This narrows the window left to a writer outside this process and does not close it:
/// one whose PUT was accepted before ours and lands after that last read is not seen.
///
/// An error says what is known of the outcome. Returned as it came, it means this call
/// wrote nothing, or nothing that a later read still showed; [`Error::Unconfirmed`] means
/// a write was sent and could not be read back; [`Error::Conflict`] that the change is not
/// there.
async fn apply<F>(
    client: &GrampsClient,
    endpoint: &str,
    handle: &str,
    mut edit: F,
) -> Result<Applied>
where
    F: FnMut(&mut Value) -> Result<Outcome>,
{
    let path = format!("/api/{endpoint}/{handle}");
    let not_that_object = || Error::Parse(format!("GET {path} returned another object"));
    // Writes Gramps Web accepted; the answer to the last write if it did not tell whether
    // it was done; the last error that was worth another pass.
    let mut accepted = 0;
    let mut unsure: Option<String> = None;
    let mut last_error = None;
    for pass in 1..=MAX_PASSES {
        // Whether this pass read the object, whether it had a write to send, and the read
        // on which `edit` found nothing to change.
        let (mut read, mut sent, mut in_place) = (false, false, None);
        let result = read_modify_write(client, endpoint, handle, |object| {
            if !is_object(object, handle) {
                return Err(not_that_object());
            }
            read = true;
            let outcome = edit(object)?;
            if outcome.changed {
                sent = true;
                Ok(Edit::Write)
            } else {
                in_place = Some((outcome, object.clone()));
                Ok(Edit::Skip)
            }
        })
        .await;
        let e = match (result, in_place) {
            (Ok(_), Some((outcome, object))) => {
                return Ok(Applied {
                    outcome,
                    object,
                    wrote: accepted > 0 || unsure.is_some(),
                    unsure,
                })
            }
            // Accepted: the next pass reads it back.
            (Ok(_), None) => {
                accepted += 1;
                unsure = None;
                continue;
            }
            (Err(e), _) => e,
        };
        tracing::debug!("{path}: {e} (pass {pass})");
        // The failed request may be the PUT, or a read after a 412: only the first can
        // have written, and only with an answer that does not tell.
        let answer = unknown_answer(&e).filter(|_| sent);
        if let Some(answer) = answer {
            unsure = Some(answer);
        } else if !server_error(&e) {
            // A refusal, or a read that failed for good: no further pass.
            return Err(match (accepted, &unsure) {
                // Nothing sent so far that a read did not show missing.
                (0, None) => e,
                _ if !read => unconfirmed(unsure.as_deref(), &e),
                // Read, and the change was missing: what was sent before is not there.
                (0, Some(_)) => e,
                _ => undone(accepted, &e),
            });
        }
        last_error = Some(e);
        if pass < MAX_PASSES {
            let pause = rand::random_range(SERVER_ERROR_PAUSE_MS);
            tokio::time::sleep(Duration::from_millis(pause)).await;
        }
    }

    // The last pass did not end on a read: read once more to say what is true.
    let sent_something = accepted > 0 || unsure.is_some();
    let mut object = match client.get::<Value>(&path).await {
        Ok(object) if is_object(&object, handle) => object,
        Ok(_) => return Err(not_that_object()),
        Err(e) if sent_something => return Err(unconfirmed(unsure.as_deref(), &e)),
        Err(e) => {
            return Err(with_outcome(
                last_error.unwrap_or(e),
                "The object could not be read, at any attempt. Nothing was written. Try \
                 again in a moment.",
            ))
        }
    };
    let outcome = match edit(&mut object) {
        Ok(outcome) => outcome,
        Err(e) if accepted > 0 => return Err(undone(accepted, &e)),
        Err(e) => return Err(e),
    };
    if !outcome.changed {
        return Ok(Applied {
            outcome,
            object,
            wrote: sent_something,
            unsure,
        });
    }
    match last_error {
        Some(e) if accepted == 0 => {
            let known = if sent_something {
                format!(
                    "None of the writes was accepted, in {MAX_PASSES} attempts. The object \
                     was read again afterwards and the change is not there. Try again in a \
                     moment."
                )
            } else {
                format!(
                    "Gramps Web answered an error to each of the {MAX_PASSES} attempts to \
                     read the object. Nothing was written. Try again in a moment."
                )
            };
            Err(match e {
                e @ Error::Api { .. } => with_outcome(e, &known),
                // A write that got no answer.
                e => Error::Conflict(format!("{e}. {known}")),
            })
        }
        _ => Err(Error::Conflict(format!(
            "{endpoint}/{handle}: the change was written {accepted} time(s) and each time \
             found undone by another writer on reading again. It was not there when last \
             read. Read the object with get_object and try again."
        ))),
    }
}

/// "No such object" for the object a link is put on or taken off.
fn object_not_found(e: Error, object_type: &str, handle: &str) -> Error {
    match e {
        Error::NotFound(_) => Error::NotFound(format!(
            "`handle` \"{handle}\": no {object_type} with that handle in this tree. Nothing \
             was written."
        )),
        other => other,
    }
}

/// The JSON a link tool answers with.
fn report(status: &str, outcome: Outcome, unsure: Option<&str>, both_sides: bool) -> Value {
    let mut report = Map::new();
    report.insert("status".to_string(), json!(status));
    if let Some(count) = outcome.count {
        report.insert("count".to_string(), json!(count));
    }
    if let Some(index) = outcome.index {
        report.insert("index".to_string(), json!(index));
    }
    if let Some(entry) = outcome.entry {
        report.insert("entry".to_string(), entry);
    }
    if both_sides {
        report.insert("both_sides".to_string(), json!(true));
    }
    let mut notes: Vec<String> = outcome.note.into_iter().collect();
    if let Some(answer) = unsure {
        notes.push(format!(
            "The write was answered with {answer}; the object was read again and the change \
             is there."
        ));
    }
    if !notes.is_empty() {
        report.insert("note".to_string(), json!(notes.join(" ")));
    }
    Value::Object(report)
}

/// After a change of family members: reads the person again and compares it with `family`,
/// the family as just read. Fails with [`Error::BrokenLink`] if they disagree; `done` says
/// what this call did to the family. Returns whether the two could be compared, and if not,
/// a note saying so.
async fn confirm_both_sides(
    client: &GrampsClient,
    family_handle: &str,
    person_handle: &str,
    family: &Value,
    done: &str,
) -> Result<(bool, Option<String>)> {
    match read_both_sides(client, family_handle, person_handle, Some(family)).await {
        Ok(found) if found.is_empty() => Ok((true, None)),
        Ok(found) => Err(Error::BrokenLink(format!(
            "{}. On the family, this call {done}. {REPAIR_ADVICE}",
            found.join("; ")
        ))),
        Err(e) => Ok((
            false,
            Some(format!(
                "On the family, this call {done}, but the person could not be read back to \
                 compare the two sides ({e}): check it with get_object."
            )),
        )),
    }
}

/// Ends a link tool's call: checks both sides of a family link, and builds the answer.
/// `did` and `found` name what the call did to the object if it wrote (`wrote`) and what
/// it found if it did not.
async fn finish(
    client: &GrampsClient,
    handle: &str,
    link_type: LinkType,
    target_handle: &str,
    applied: Applied,
    (did, found): (&str, &str),
    (status_written, status_found): (&str, &str),
) -> Result<Value> {
    let Applied {
        mut outcome,
        object,
        wrote,
        unsure,
    } = applied;
    let mut both_sides = false;
    if link_type.is_family_member() {
        let member = link_type.as_str();
        let done = if wrote {
            format!("{did} person {target_handle} as {member} (written)")
        } else {
            format!("{found} person {target_handle} as {member} and wrote nothing")
        };
        let (compared, note) =
            confirm_both_sides(client, handle, target_handle, &object, &done).await?;
        both_sides = compared;
        if let Some(note) = note {
            outcome.note = Some(match outcome.note.take() {
                Some(earlier) => format!("{earlier} {note}"),
                None => note,
            });
        }
    }
    let status = if wrote { status_written } else { status_found };
    Ok(report(status, outcome, unsure.as_deref(), both_sides))
}

/// Checks that `target_handle` is an object of the type the link points to. Gramps Web
/// checks the people a family names, and nothing else: a handle list takes any string.
async fn check_target(
    client: &GrampsClient,
    link_type: LinkType,
    target_handle: &str,
) -> Result<()> {
    let (target_endpoint, target_type) = link_type.target();
    let target: Result<Value> = client
        .get(&format!(
            "/api/{target_endpoint}/{target_handle}?keys=handle"
        ))
        .await;
    match target {
        Ok(target) if is_object(&target, target_handle) => Ok(()),
        Ok(_) | Err(Error::NotFound(_)) => Err(Error::NotFound(format!(
            "`target_handle` \"{target_handle}\": no {target_type} with that handle in this \
             tree. Nothing was written."
        ))),
        Err(e) => Err(with_outcome(e, "Nothing was written.")),
    }
}

/// Adds one link to the object at `endpoint`/`handle` (see [`add`]).
///
/// The target must exist and be of the type the link points to. The write is conditional,
/// applied again on a fresh read after a concurrent change, and read back (see [`apply`]);
/// the calls of this process on one object go one after the other (see [`one_writer`]),
/// each within [`LIMITS`]. For a child, father or mother, set on the family, Gramps Web
/// updates the person; the person is read again afterwards, and a disagreement between the
/// two fails the call with what was written.
pub async fn add_link(
    client: &GrampsClient,
    endpoint: &str,
    handle: &str,
    link_type: LinkType,
    target_handle: &str,
    options: &LinkOptions,
) -> Result<Value> {
    add_link_within(
        LIMITS,
        client,
        endpoint,
        handle,
        link_type,
        target_handle,
        options,
    )
    .await
}

async fn add_link_within(
    limits: Limits,
    client: &GrampsClient,
    endpoint: &str,
    handle: &str,
    link_type: LinkType,
    target_handle: &str,
    options: &LinkOptions,
) -> Result<Value> {
    let object_type = check_combination(endpoint, link_type)?;
    check_handle("handle", handle)?;
    check_handle("target_handle", target_handle)?;
    let addition = Addition::new(endpoint, link_type, target_handle, options)?;

    let check = check_target(client, link_type, target_handle);
    tokio::time::timeout(limits.work, check)
        .await
        .unwrap_or_else(|_| {
            Err(Error::Conflict(format!(
                "Gramps Web did not answer within {:?} when asked for `target_handle`. Nothing \
                 was written. Try again in a moment.",
                limits.work
            )))
        })?;

    let handles = written(handle, link_type, target_handle);
    exclusively(&handles, limits, async {
        let applied = apply(client, endpoint, handle, |object| add(object, &addition))
            .await
            .map_err(|e| object_not_found(e, object_type, handle))?;
        finish(
            client,
            handle,
            link_type,
            target_handle,
            applied,
            ("set", "found"),
            ("added", "already_present"),
        )
        .await
    })
    .await
}

/// Removes one link from the object at `endpoint`/`handle` (see [`remove`]). The target
/// need not exist any more. Concurrency, time limits and the check of both sides of a
/// family link are those of [`add_link`].
pub async fn remove_link(
    client: &GrampsClient,
    endpoint: &str,
    handle: &str,
    link_type: LinkType,
    target_handle: &str,
) -> Result<Value> {
    remove_link_within(LIMITS, client, endpoint, handle, link_type, target_handle).await
}

async fn remove_link_within(
    limits: Limits,
    client: &GrampsClient,
    endpoint: &str,
    handle: &str,
    link_type: LinkType,
    target_handle: &str,
) -> Result<Value> {
    let object_type = check_combination(endpoint, link_type)?;
    check_handle("handle", handle)?;
    check_handle("target_handle", target_handle)?;

    let handles = written(handle, link_type, target_handle);
    exclusively(&handles, limits, async {
        let result = apply(client, endpoint, handle, |object| {
            remove(object, link_type, target_handle)
        })
        .await;
        let applied = match result {
            Ok(applied) => applied,
            // Gramps Web takes the family out of the former parent's family_list without
            // checking that it is there.
            Err(Error::Api { status: 400, body }) if matches!(link_type, Father | Mother) => {
                let e = Error::Api { status: 400, body };
                return Err(
                    match read_both_sides(client, handle, target_handle, None).await {
                        Ok(found) if !found.is_empty() => Error::BrokenLink(format!(
                            "{}. Gramps Web refuses to clear the {} of the family in that \
                             state ({e}): nothing was written. {REPAIR_ADVICE}",
                            found.join("; "),
                            link_type.as_str()
                        )),
                        _ => e,
                    },
                );
            }
            Err(e) => return Err(object_not_found(e, object_type, handle)),
        };
        finish(
            client,
            handle,
            link_type,
            target_handle,
            applied,
            ("removed", "did not find"),
            ("removed", "not_present"),
        )
        .await
    })
    .await
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A person as a plain GET returns it, cut down to what matters here.
    fn person() -> Value {
        json!({
            "handle": "P1",
            "gramps_id": "I0001",
            "citation_list": ["C1"],
            "note_list": [],
            "tag_list": [],
            "event_ref_list": [{
                "attribute_list": [],
                "citation_list": ["C9"],
                "note_list": ["N9"],
                "private": true,
                "ref": "E1",
                "role": "Primary",
            }],
            "media_list": [
                {"attribute_list": [], "citation_list": [], "note_list": [], "private": false,
                 "rect": [10, 20, 30, 40], "ref": "M1"},
                {"attribute_list": [], "citation_list": [], "note_list": ["N8"],
                 "private": false, "rect": [], "ref": "M2"},
            ],
            "family_list": [],
            "parent_family_list": [],
        })
    }

    fn family() -> Value {
        json!({
            "handle": "F1",
            "father_handle": "P1",
            "mother_handle": "",
            "child_ref_list": [{
                "citation_list": ["C9"],
                "frel": "Adopted",
                "mrel": "Birth",
                "note_list": [],
                "private": false,
                "ref": "P3",
            }],
            "citation_list": [],
            "note_list": [],
            "tag_list": [],
            "event_ref_list": [],
            "media_list": [],
        })
    }

    fn addition(endpoint: &str, link_type: LinkType, target: &str) -> Addition {
        Addition::new(endpoint, link_type, target, &LinkOptions::default()).unwrap()
    }

    fn addition_with(
        endpoint: &str,
        link_type: LinkType,
        target: &str,
        options: Value,
    ) -> Addition {
        let options: LinkOptions = serde_json::from_value(options).unwrap();
        Addition::new(endpoint, link_type, target, &options).unwrap()
    }

    fn validation_message(result: Result<impl std::fmt::Debug>) -> String {
        let err = result.unwrap_err();
        assert!(matches!(err, Error::Validation(_)), "got: {err:?}");
        let message = err.to_string();
        assert!(message.contains("Nothing was written"), "got: {message}");
        message
    }

    // ── Which link goes where ───────────────────────────────────────────────

    #[test]
    fn every_object_type_is_in_the_table_once() {
        let mut endpoints: Vec<&str> = LINKS.iter().map(|(endpoint, _, _)| *endpoint).collect();
        endpoints.sort_unstable();
        assert_eq!(
            endpoints,
            [
                "citations",
                "events",
                "families",
                "media",
                "notes",
                "people",
                "places",
                "repositories",
                "sources",
                "tags"
            ]
        );
    }

    #[test]
    fn family_members_go_on_a_family_only() {
        for (endpoint, _, carried) in LINKS {
            for link_type in [Child, Father, Mother] {
                assert_eq!(
                    carried.contains(&link_type),
                    *endpoint == "families",
                    "{link_type:?} on {endpoint}"
                );
            }
        }
    }

    #[test]
    fn a_link_the_object_cannot_carry_is_refused_with_the_valid_combinations() {
        let message = validation_message(check_combination("sources", Citation));
        assert!(
            message.contains("\"citation\" is not valid on a source"),
            "got: {message}"
        );
        assert!(
            message.contains("On a source: note, tag, media."),
            "got: {message}"
        );
        assert!(
            message.contains("A citation link goes on: person, family, event, place, media."),
            "got: {message}"
        );

        let message = validation_message(check_combination("people", Child));
        assert!(
            message.contains("A child link goes on: family."),
            "got: {message}"
        );

        let message = validation_message(check_combination("events", Event));
        assert!(
            message.contains("\"event\" is not valid on an event")
                && message.contains("An event link goes on: person, family."),
            "got: {message}"
        );

        let message = validation_message(check_combination("tags", Note));
        assert!(
            message.contains("A tag carries no links."),
            "got: {message}"
        );
    }

    #[test]
    fn link_type_names_are_the_ones_the_tools_take() {
        for link_type in LinkType::ALL {
            let parsed: LinkType = serde_json::from_value(json!(link_type.as_str())).unwrap();
            assert_eq!(parsed, link_type);
        }
        let err = serde_json::from_value::<LinkType>(json!("spouse")).unwrap_err();
        assert!(err.to_string().contains("father"), "got: {err}");
    }

    #[test]
    fn only_what_a_handle_is_made_of_is_accepted() {
        let too_long = "a".repeat(MAX_HANDLE_LEN + 1);
        for handle in [
            "",
            "a/b",
            "a?keys=x",
            "a b",
            "a#b",
            "a%2Fb",
            // A URL parser rewrites these three before the request leaves.
            ".",
            "..",
            "..\\people\\105af3b5b52039edb7852ba7435f",
            "a.b",
            "é",
            too_long.as_str(),
        ] {
            let message = validation_message(check_handle("target_handle", handle));
            assert!(message.contains("`target_handle`"), "got: {message}");
        }
        check_handle("handle", "105af3b5b52039edb7852ba7435f").unwrap();
        check_handle("handle", "_a1b2-c3").unwrap();
        check_handle("handle", &"a".repeat(MAX_HANDLE_LEN)).unwrap();
    }

    // ── Options ─────────────────────────────────────────────────────────────

    #[test]
    fn an_option_of_another_link_type_is_refused() {
        let cases = [
            (
                Citation,
                json!({"role": "Witness"}),
                "`role` belongs to link_type \"event\"",
            ),
            (
                Event,
                json!({"rect": [0, 0, 50, 50]}),
                "`rect` belongs to link_type \"media\"",
            ),
            (Event, json!({"position": "first"}), "`position` belongs to"),
            (
                Media,
                json!({"father_relation": "Birth"}),
                "`father_relation` belongs to",
            ),
            (
                Father,
                json!({"mother_relation": "Birth"}),
                "`mother_relation` belongs to",
            ),
        ];
        for (link_type, options, expected) in cases {
            let options: LinkOptions = serde_json::from_value(options).unwrap();
            let message = validation_message(Addition::new("families", link_type, "X1", &options));
            assert!(message.contains(expected), "got: {message}");
        }
    }

    #[test]
    fn unknown_and_malformed_options_are_refused() {
        for options in [
            json!({"rol": "Witness"}),
            json!({"position": "middle"}),
            json!({"rect": [0, 0, 50]}),
            json!({"rect": [0, 0, 50, 300]}),
            json!({"rect": [0, 0, -5, 50]}),
        ] {
            let parsed = serde_json::from_value::<LinkOptions>(options.clone());
            assert!(parsed.is_err(), "{options} should not parse");
        }
        for options in [
            json!({"rect": [0, 0, 50, 101]}),
            json!({"rect": [50, 0, 50, 80]}),
            json!({"rect": [0, 90, 50, 80]}),
        ] {
            let options: LinkOptions = serde_json::from_value(options).unwrap();
            let message = validation_message(Addition::new("people", Media, "M9", &options));
            assert!(message.contains("`rect`"), "got: {message}");
        }
        let options: LinkOptions = serde_json::from_value(json!({"role": " "})).unwrap();
        validation_message(Addition::new("people", Event, "E9", &options));
    }

    // ── add ─────────────────────────────────────────────────────────────────

    #[test]
    fn adding_a_second_citation_keeps_the_first_and_adding_it_again_changes_nothing() {
        let mut object = person();
        let second = addition("people", Citation, "C2");

        let outcome = add(&mut object, &second).unwrap();
        assert!(outcome.changed);
        assert_eq!(outcome.count, Some(2));
        assert_eq!(object["citation_list"], json!(["C1", "C2"]));

        let after_first_add = object.clone();
        let outcome = add(&mut object, &second).unwrap();
        assert!(!outcome.changed);
        assert_eq!(outcome.count, Some(2));
        assert_eq!(object, after_first_add);
    }

    #[test]
    fn adding_a_link_touches_nothing_else_on_the_object() {
        let mut object = person();
        add(&mut object, &addition("people", Tag, "T1")).unwrap();
        add(&mut object, &addition("people", Note, "N1")).unwrap();

        let mut expected = person();
        expected["tag_list"] = json!(["T1"]);
        expected["note_list"] = json!(["N1"]);
        assert_eq!(object, expected);
    }

    #[test]
    fn an_event_gets_the_role_given_or_the_default_of_the_object_type() {
        let mut object = person();
        let outcome = add(&mut object, &addition("people", Event, "E2")).unwrap();
        assert_eq!(outcome.entry, Some(json!({"ref": "E2", "role": "Primary"})));
        assert_eq!(outcome.index, Some(1));
        // The reference already there is as it was, attributes included.
        assert_eq!(object["event_ref_list"][0], person()["event_ref_list"][0]);

        let mut object = family();
        add(&mut object, &addition("families", Event, "E2")).unwrap();
        assert_eq!(
            object["event_ref_list"],
            json!([{"ref": "E2", "role": "Family"}])
        );

        let mut object = person();
        let witness = addition_with("people", Event, "E3", json!({"role": "Witness"}));
        add(&mut object, &witness).unwrap();
        assert_eq!(
            object["event_ref_list"][1],
            json!({"ref": "E3", "role": "Witness"})
        );
    }

    #[test]
    fn an_event_already_linked_is_left_alone_and_a_different_role_is_pointed_out() {
        let mut object = person();
        let outcome = add(&mut object, &addition("people", Event, "E1")).unwrap();
        assert!(!outcome.changed);
        assert_eq!(outcome.note, None);
        assert_eq!(outcome.entry.as_ref(), Some(&person()["event_ref_list"][0]));

        let witness = addition_with("people", Event, "E1", json!({"role": "Witness"}));
        let outcome = add(&mut object, &witness).unwrap();
        assert!(!outcome.changed);
        let note = outcome.note.unwrap();
        assert!(note.contains("different role"), "got: {note}");
        assert_eq!(object, person());
    }

    /// An option left out asks for nothing: a default of this server must not be held
    /// against the reference that is there.
    #[test]
    fn a_reference_already_there_is_compared_with_the_options_given_only() {
        let mut on_person = json!({"event_ref_list": [{"ref": "E1", "role": "Witness"}]});
        let mut on_family = json!({
            "event_ref_list": [{"ref": "E1", "role": "Primary"}],
            "media_list": [{"ref": "M1", "rect": [10, 10, 60, 60], "private": true}],
            "child_ref_list": [{"ref": "P3", "frel": "Adopted", "mrel": "Stepchild"}],
            "father_handle": "",
            "mother_handle": "",
        });
        let outcome = add(&mut on_person, &addition("people", Event, "E1")).unwrap();
        assert!(!outcome.changed);
        assert_eq!(outcome.note, None);
        for (link_type, target) in [(Event, "E1"), (Media, "M1"), (Child, "P3")] {
            let outcome = add(&mut on_family, &addition("families", link_type, target)).unwrap();
            assert!(!outcome.changed);
            assert_eq!(outcome.note, None, "{link_type:?}");
        }

        // Given and the same: nothing to say. Given and different: named as the option.
        let same = json!({"father_relation": "Adopted", "mother_relation": "Stepchild"});
        let same = addition_with("families", Child, "P3", same);
        assert_eq!(add(&mut on_family, &same).unwrap().note, None);
        let other = addition_with("families", Child, "P3", json!({"mother_relation": "Birth"}));
        let note = add(&mut on_family, &other).unwrap().note.unwrap();
        assert!(note.contains("different mother_relation"), "got: {note}");
        let other = addition_with("families", Media, "M1", json!({"rect": [0, 0, 50, 50]}));
        let note = add(&mut on_family, &other).unwrap().note.unwrap();
        assert!(note.contains("different rect"), "got: {note}");
    }

    #[test]
    fn media_goes_last_by_default_and_first_on_request_and_existing_rects_are_kept() {
        let mut object = person();
        let outcome = add(&mut object, &addition("people", Media, "M3")).unwrap();
        assert_eq!((outcome.index, outcome.count), (Some(2), Some(3)));
        assert_eq!(object["media_list"][2], json!({"ref": "M3"}));

        let portrait = addition_with(
            "people",
            Media,
            "M4",
            json!({"position": "first", "rect": [5, 5, 95, 95]}),
        );
        let outcome = add(&mut object, &portrait).unwrap();
        assert_eq!((outcome.index, outcome.count), (Some(0), Some(4)));
        assert_eq!(
            object["media_list"][0],
            json!({"ref": "M4", "rect": [5, 5, 95, 95]})
        );
        // The two that were there moved down one place, whole.
        assert_eq!(object["media_list"][1], person()["media_list"][0]);
        assert_eq!(object["media_list"][2], person()["media_list"][1]);
    }

    #[test]
    fn media_already_linked_is_not_moved() {
        let mut object = person();
        let first = addition_with("people", Media, "M2", json!({"position": "first"}));
        let outcome = add(&mut object, &first).unwrap();
        assert!(!outcome.changed);
        assert_eq!(outcome.index, Some(1));
        let note = outcome.note.unwrap();
        assert!(note.contains("different position"), "got: {note}");
        assert_eq!(object, person());

        // Asked for where it is: nothing to point out.
        let last = addition_with("people", Media, "M2", json!({"position": "last"}));
        assert_eq!(add(&mut object, &last).unwrap().note, None);
    }

    #[test]
    fn a_child_is_added_with_its_relations_and_never_twice() {
        let mut object = family();
        let child = addition_with(
            "families",
            Child,
            "P4",
            json!({"father_relation": "Stepchild"}),
        );
        let outcome = add(&mut object, &child).unwrap();
        assert!(outcome.changed);
        assert_eq!(
            object["child_ref_list"][1],
            json!({"ref": "P4", "frel": "Stepchild"})
        );
        assert_eq!(object["child_ref_list"][0], family()["child_ref_list"][0]);

        let outcome = add(&mut object, &addition("families", Child, "P4")).unwrap();
        assert!(!outcome.changed);
        assert_eq!(outcome.count, Some(2));
    }

    #[test]
    fn a_parent_of_the_family_is_refused_as_a_child() {
        let mut object = family();
        let message = validation_message(add(&mut object, &addition("families", Child, "P1")));
        assert!(
            message.contains("is the father of this family"),
            "got: {message}"
        );
        assert_eq!(object, family());
    }

    #[test]
    fn a_parent_is_set_in_an_empty_slot_only() {
        let mut object = family();
        let outcome = add(&mut object, &addition("families", Mother, "P2")).unwrap();
        assert!(outcome.changed);
        assert_eq!(object["mother_handle"], "P2");

        // Already that parent: nothing to do.
        let outcome = add(&mut object, &addition("families", Father, "P1")).unwrap();
        assert!(!outcome.changed);

        // Taken by someone else.
        let before = object.clone();
        let message = validation_message(add(&mut object, &addition("families", Father, "P5")));
        assert!(
            message.contains("the father of this family is \"P1\""),
            "got: {message}"
        );
        assert!(message.contains("remove_link"), "got: {message}");
        assert_eq!(object, before);
    }

    #[test]
    fn the_same_person_is_refused_as_both_parents() {
        let mut object = family();
        let message = validation_message(add(&mut object, &addition("families", Mother, "P1")));
        assert!(
            message.contains("the same person cannot be both parents"),
            "got: {message}"
        );
        assert_eq!(object, family());
    }

    #[test]
    fn a_child_of_the_family_is_refused_as_a_parent() {
        let mut object = family();
        let message = validation_message(add(&mut object, &addition("families", Mother, "P3")));
        assert!(
            message.contains("is a child of this family"),
            "got: {message}"
        );
        assert_eq!(object, family());
    }

    /// Gramps Web sends an empty parent slot as `""`; a transaction shows it as `null`.
    #[test]
    fn a_null_parent_slot_is_an_empty_one() {
        let mut object = family();
        object["mother_handle"] = Value::Null;
        add(&mut object, &addition("families", Mother, "P2")).unwrap();
        assert_eq!(object["mother_handle"], "P2");
    }

    // ── remove ──────────────────────────────────────────────────────────────

    #[test]
    fn removing_a_handle_keeps_the_others_and_is_repeatable() {
        let mut object = person();
        object["citation_list"] = json!(["C1", "C2", "C3", "C2"]);

        let outcome = remove(&mut object, Citation, "C2").unwrap();
        assert!(outcome.changed);
        assert_eq!(outcome.count, Some(2));
        assert_eq!(object["citation_list"], json!(["C1", "C3"]));

        let outcome = remove(&mut object, Citation, "C2").unwrap();
        assert!(!outcome.changed);
        assert_eq!(outcome.count, Some(2));
    }

    #[test]
    fn removing_a_reference_keeps_the_others_with_their_attributes() {
        let mut object = person();
        let outcome = remove(&mut object, Media, "M1").unwrap();
        assert!(outcome.changed);
        assert_eq!(object["media_list"], json!([person()["media_list"][1]]));

        let mut object = family();
        let outcome = remove(&mut object, Child, "P3").unwrap();
        assert!(outcome.changed);
        assert_eq!(outcome.count, Some(0));
        let outcome = remove(&mut object, Child, "P3").unwrap();
        assert!(!outcome.changed);
    }

    #[test]
    fn a_parent_slot_is_cleared_only_if_it_holds_the_target() {
        let mut object = family();
        let outcome = remove(&mut object, Father, "P5").unwrap();
        assert!(!outcome.changed);
        let note = outcome.note.unwrap();
        assert!(note.contains("is \"P1\", not \"P5\""), "got: {note}");
        assert_eq!(object, family());

        // An empty slot: nothing to say.
        let outcome = remove(&mut object, Mother, "P5").unwrap();
        assert!(!outcome.changed);
        assert_eq!(outcome.note, None);

        let outcome = remove(&mut object, Father, "P1").unwrap();
        assert!(outcome.changed);
        assert_eq!(object["father_handle"], Value::Null);
    }

    #[test]
    fn an_object_without_the_list_is_an_error_not_a_new_list() {
        let mut object = json!({"handle": "N1"});
        let err = add(&mut object, &addition("notes", Tag, "T1")).unwrap_err();
        assert!(matches!(err, Error::Parse(_)), "got: {err:?}");
        let err = remove(&mut object, Tag, "T1").unwrap_err();
        assert!(matches!(err, Error::Parse(_)), "got: {err:?}");
    }

    // ── Both sides of a family link ─────────────────────────────────────────

    #[test]
    fn a_family_and_a_person_that_agree_have_no_disagreement() {
        let father = json!({"family_list": ["F1"], "parent_family_list": []});
        assert!(disagreements("F1", "P1", &family(), Some(&father)).is_empty());

        let child = json!({"family_list": [], "parent_family_list": ["F0", "F1"]});
        assert!(disagreements("F1", "P3", &family(), Some(&child)).is_empty());

        let stranger = json!({"family_list": ["F0"], "parent_family_list": []});
        assert!(disagreements("F1", "P7", &family(), Some(&stranger)).is_empty());

        // A person who is gone and whom the family no longer names.
        assert!(disagreements("F1", "P7", &family(), None).is_empty());
    }

    #[test]
    fn a_link_on_one_side_only_is_reported_whichever_side_it_is() {
        let empty = json!({"family_list": [], "parent_family_list": []});

        let found = disagreements("F1", "P1", &family(), Some(&empty));
        assert_eq!(found.len(), 1, "got: {found:?}");
        assert!(
            found[0].contains("as a parent, but the person's family_list does not contain"),
            "got: {found:?}"
        );

        let found = disagreements("F1", "P3", &family(), Some(&empty));
        assert_eq!(found.len(), 1, "got: {found:?}");
        assert!(
            found[0].contains("as a child, but the person's parent_family_list does not"),
            "got: {found:?}"
        );

        let stale = json!({"family_list": ["F1"], "parent_family_list": ["F1"]});
        let found = disagreements("F1", "P7", &family(), Some(&stale));
        assert_eq!(found.len(), 2, "got: {found:?}");
        assert!(
            found[0].contains("family_list of person P7 contains family F1, but"),
            "got: {found:?}"
        );

        let found = disagreements("F1", "P1", &family(), None);
        assert_eq!(found.len(), 1, "got: {found:?}");
        assert!(found[0].contains("not a person"), "got: {found:?}");
    }

    /// Setting a parent whose `family_list` already held the family makes Gramps Web add
    /// it a second time.
    #[test]
    fn a_family_listed_twice_by_a_parent_is_reported() {
        let twice = json!({"family_list": ["F1", "F1"], "parent_family_list": []});
        let found = disagreements("F1", "P1", &family(), Some(&twice));
        assert_eq!(found.len(), 1, "got: {found:?}");
        assert!(
            found[0].contains("1 time(s)") && found[0].contains("2 time(s)"),
            "got: {found:?}"
        );
    }

    // ── A write whose answer is a server error ──────────────────────────────

    /// How the fake Gramps Web below answers one PUT.
    #[derive(Clone, Copy)]
    enum Put {
        /// "database is locked", the write not done.
        Locked,
        /// "database is locked", after the write was done.
        LockedAfterCommit,
        /// Accepted, then overwritten by a PUT sent at the same moment from the same read,
        /// which adds tag "T9".
        Overwritten,
        /// Refused with this status.
        Refused(u16),
        /// Accepted, after which the server is gone.
        ThenGone,
    }

    /// How the fake Gramps Web below answers one GET of the person.
    #[derive(Clone, Copy)]
    enum Get {
        /// The person.
        Normal,
        /// This status, with an empty JSON body.
        Status(u16),
        /// Never.
        Hang,
    }

    /// One person behind `GET`/`PUT /api/people/{handle}`, and any tag. PUTs are answered
    /// from `script` and GETs of the person from `reads`, then normally.
    struct FakeGramps {
        object: Value,
        version: u32,
        script: std::collections::VecDeque<Put>,
        reads: std::collections::VecDeque<Get>,
        gets: usize,
        puts: usize,
        stop: Option<tokio::sync::oneshot::Sender<()>>,
    }

    type Fake = std::sync::Arc<std::sync::Mutex<FakeGramps>>;

    async fn fake_get(
        axum::extract::State(fake): axum::extract::State<Fake>,
    ) -> axum::response::Response {
        use axum::response::IntoResponse;

        let scripted = {
            let mut fake = fake.lock().unwrap();
            fake.gets += 1;
            fake.reads.pop_front()
        };
        match scripted {
            Some(Get::Hang) => return std::future::pending().await,
            Some(Get::Status(status)) => {
                let status = axum::http::StatusCode::from_u16(status).unwrap();
                return (status, "{}").into_response();
            }
            Some(Get::Normal) | None => {}
        }
        let fake = fake.lock().unwrap();
        let mut response = fake.object.to_string().into_response();
        let etag = format!("\"v{}\"", fake.version);
        response.headers_mut().insert("ETag", etag.parse().unwrap());
        response
    }

    /// Any tag, except "ALL", answered as the list endpoint would be.
    async fn fake_tag(
        axum::extract::Path(handle): axum::extract::Path<String>,
    ) -> axum::Json<Value> {
        if handle == "ALL" {
            return axum::Json(json!([{"handle": "T1"}]));
        }
        axum::Json(json!({"handle": handle}))
    }

    async fn fake_put(
        axum::extract::State(fake): axum::extract::State<Fake>,
        headers: axum::http::HeaderMap,
        axum::Json(object): axum::Json<Value>,
    ) -> axum::response::Response {
        use axum::response::IntoResponse;

        let mut fake = fake.lock().unwrap();
        fake.puts += 1;
        let current = format!("\"v{}\"", fake.version);
        if headers.get("If-Match").and_then(|v| v.to_str().ok()) != Some(current.as_str()) {
            return (axum::http::StatusCode::PRECONDITION_FAILED, "{}").into_response();
        }
        let locked = (
            axum::http::StatusCode::INTERNAL_SERVER_ERROR,
            r#"{"error": {"code": 500, "message": "database is locked"}}"#,
        );
        match fake.script.pop_front() {
            Some(Put::Locked) => return locked.into_response(),
            Some(Put::LockedAfterCommit) => {
                fake.object = object;
                fake.version += 1;
                return locked.into_response();
            }
            Some(Put::Overwritten) => {
                let mut theirs = fake.object.clone();
                theirs["tag_list"].as_array_mut().unwrap().push(json!("T9"));
                fake.object = theirs;
                fake.version += 2;
                return axum::Json(json!([{"handle": "H1", "new": object}])).into_response();
            }
            Some(Put::Refused(status)) => {
                let status = axum::http::StatusCode::from_u16(status).unwrap();
                return (status, r#"{"error": {"message": "refused"}}"#).into_response();
            }
            Some(Put::ThenGone) => {
                if let Some(stop) = fake.stop.take() {
                    stop.send(()).unwrap();
                }
            }
            None => {}
        }
        fake.object = object.clone();
        fake.version += 1;
        axum::Json(json!([{"handle": "H1", "new": object}])).into_response()
    }

    struct StaticToken;

    #[async_trait::async_trait]
    impl crate::auth::TokenSource for StaticToken {
        async fn get_token(&self) -> crate::auth::Result<String> {
            Ok("token".to_string())
        }
    }

    async fn fake_gramps(script: Vec<Put>) -> (Fake, GrampsClient) {
        fake_gramps_reading("H1", script, Vec::new()).await
    }

    /// A fake whose person has `handle`, and whose GETs of it are answered from `reads`
    /// first.
    async fn fake_gramps_reading(
        handle: &str,
        script: Vec<Put>,
        reads: Vec<Get>,
    ) -> (Fake, GrampsClient) {
        let (stop, stopped) = tokio::sync::oneshot::channel();
        let fake = std::sync::Arc::new(std::sync::Mutex::new(FakeGramps {
            object: json!({"handle": handle, "tag_list": ["T1"]}),
            version: 1,
            script: script.into(),
            reads: reads.into(),
            gets: 0,
            puts: 0,
            stop: Some(stop),
        }));
        let app = axum::Router::new()
            .route(
                "/api/people/{handle}",
                axum::routing::get(fake_get).put(fake_put),
            )
            .route("/api/tags/{handle}", axum::routing::get(fake_tag))
            .with_state(fake.clone());
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let stopped = async move {
                stopped.await.ok();
            };
            axum::serve(listener, app)
                .with_graceful_shutdown(stopped)
                .await
                .unwrap();
        });
        let client = GrampsClient::new(
            format!("http://{addr}").parse().unwrap(),
            std::sync::Arc::new(StaticToken),
            1024,
            reqwest::Client::new(),
        );
        (fake, client)
    }

    async fn add_tag(client: &GrampsClient, tag: &str) -> Result<Applied> {
        add_tag_to(client, "H1", tag).await
    }

    async fn add_tag_to(client: &GrampsClient, handle: &str, tag: &str) -> Result<Applied> {
        let addition = addition("people", Tag, tag);
        apply(client, "people", handle, |object| add(object, &addition)).await
    }

    #[tokio::test]
    async fn a_write_is_read_back_before_it_is_reported() {
        let (fake, client) = fake_gramps(Vec::new()).await;

        let applied = add_tag(&client, "T2").await.unwrap();

        assert!(applied.wrote);
        assert_eq!(applied.unsure, None);
        assert_eq!(applied.outcome.count, Some(2));
        assert_eq!(applied.object["tag_list"], json!(["T1", "T2"]));
        let fake = fake.lock().unwrap();
        assert_eq!((fake.gets, fake.puts), (2, 1));
    }

    /// Gramps Web compares `If-Match` before its transaction: two PUTs sent together from
    /// the same read are both accepted, and the second replaces the first.
    #[tokio::test]
    async fn a_write_overwritten_by_a_simultaneous_one_is_written_again() {
        let (fake, client) = fake_gramps(vec![Put::Overwritten]).await;

        let applied = add_tag(&client, "T2").await.unwrap();

        assert!(applied.wrote);
        let fake = fake.lock().unwrap();
        assert_eq!(fake.object["tag_list"], json!(["T1", "T9", "T2"]));
        assert_eq!((fake.gets, fake.puts), (3, 2));
    }

    #[tokio::test]
    async fn a_write_overwritten_every_time_ends_on_a_conflict() {
        let (fake, client) = fake_gramps(vec![Put::Overwritten; 4]).await;

        let err = add_tag(&client, "T2").await.unwrap_err();

        assert!(matches!(err, Error::Conflict(_)), "got: {err:?}");
        let message = err.to_string();
        assert!(message.contains("written 4 time(s)"), "got: {message}");
        assert!(
            message.contains("not there when last read"),
            "got: {message}"
        );
        let fake = fake.lock().unwrap();
        assert_eq!(
            fake.object["tag_list"],
            json!(["T1", "T9", "T9", "T9", "T9"])
        );
        assert_eq!((fake.gets, fake.puts), (5, 4));
    }

    #[tokio::test]
    async fn a_write_answered_500_after_the_commit_is_found_in_place_and_not_repeated() {
        let (fake, client) = fake_gramps(vec![Put::LockedAfterCommit]).await;

        let applied = add_tag(&client, "T2").await.unwrap();

        assert!(applied.wrote);
        assert_eq!(applied.unsure.as_deref(), Some("HTTP 500"));
        assert!(!applied.outcome.changed);
        {
            let fake = fake.lock().unwrap();
            assert_eq!(fake.object["tag_list"], json!(["T1", "T2"]));
            assert_eq!(fake.puts, 1, "the write must not be sent a second time");
        }

        let report = report("added", applied.outcome, applied.unsure.as_deref(), false);
        assert_eq!(report["status"], "added");
        assert!(
            report["note"].as_str().unwrap().contains("HTTP 500"),
            "got: {report}"
        );
    }

    #[tokio::test]
    async fn a_write_answered_500_before_the_commit_is_sent_again() {
        let (fake, client) = fake_gramps(vec![Put::Locked, Put::Locked]).await;

        let applied = add_tag(&client, "T2").await.unwrap();

        assert!(applied.wrote);
        assert_eq!(applied.unsure, None);
        let fake = fake.lock().unwrap();
        assert_eq!(fake.object["tag_list"], json!(["T1", "T2"]));
        assert_eq!(fake.puts, 3);
    }

    #[tokio::test]
    async fn after_a_server_error_every_time_the_object_is_read_to_say_nothing_was_written() {
        let (fake, client) = fake_gramps(vec![Put::Locked; 4]).await;

        let err = add_tag(&client, "T2").await.unwrap_err();

        assert!(
            matches!(err, Error::Api { status: 500, .. }),
            "got: {err:?}"
        );
        let message = err.to_string();
        assert!(message.contains("database is locked"), "got: {message}");
        assert!(
            message.contains("the change is not there"),
            "got: {message}"
        );
        let fake = fake.lock().unwrap();
        assert_eq!(fake.object["tag_list"], json!(["T1"]));
        assert_eq!((fake.gets, fake.puts), (5, 4));
    }

    #[tokio::test]
    async fn a_last_server_error_after_the_commit_still_ends_on_the_link_in_place() {
        let script = vec![
            Put::Locked,
            Put::Locked,
            Put::Locked,
            Put::LockedAfterCommit,
        ];
        let (fake, client) = fake_gramps(script).await;

        let applied = add_tag(&client, "T2").await.unwrap();

        assert!(applied.wrote);
        assert_eq!(applied.unsure.as_deref(), Some("HTTP 500"));
        let fake = fake.lock().unwrap();
        assert_eq!(fake.object["tag_list"], json!(["T1", "T2"]));
        assert_eq!(fake.puts, 4);
    }

    #[tokio::test]
    async fn a_link_already_there_sends_no_write() {
        let (fake, client) = fake_gramps(Vec::new()).await;

        let applied = add_tag(&client, "T1").await.unwrap();

        assert!(!applied.wrote);
        assert_eq!(applied.unsure, None);
        assert_eq!(fake.lock().unwrap().puts, 0);
        assert_eq!(
            report("already_present", applied.outcome, None, false),
            json!({"status": "already_present", "count": 1})
        );
    }

    #[tokio::test]
    async fn a_refused_write_is_returned_as_it_came() {
        let (fake, client) = fake_gramps(vec![Put::Refused(403)]).await;

        let err = add_tag(&client, "T2").await.unwrap_err();

        assert!(
            matches!(err, Error::Api { status: 403, .. }),
            "got: {err:?}"
        );
        let fake = fake.lock().unwrap();
        assert_eq!(fake.object["tag_list"], json!(["T1"]));
        assert_eq!((fake.gets, fake.puts), (1, 1));
    }

    #[tokio::test]
    async fn a_write_undone_and_then_refused_says_both() {
        let (fake, client) = fake_gramps(vec![Put::Overwritten, Put::Refused(403)]).await;

        let err = add_tag(&client, "T2").await.unwrap_err();

        assert!(matches!(err, Error::Conflict(_)), "got: {err:?}");
        let message = err.to_string();
        assert!(message.contains("written 1 time(s)"), "got: {message}");
        assert!(message.contains("API error 403"), "got: {message}");
        assert!(
            message.contains("not there when last read"),
            "got: {message}"
        );
        assert_eq!(fake.lock().unwrap().object["tag_list"], json!(["T1", "T9"]));
    }

    // ── A read that fails ───────────────────────────────────────────────────

    fn assert_unconfirmed(err: &Error, expected: &[&str]) {
        assert!(matches!(err, Error::Unconfirmed(_)), "got: {err:?}");
        let message = err.to_string();
        assert!(message.starts_with("outcome unknown: "), "got: {message}");
        assert!(message.contains("get_object"), "got: {message}");
        for part in expected {
            assert!(message.contains(part), "no {part:?} in: {message}");
        }
        // The link may well be stored: none of this can be said.
        for wrong in ["undone", "not there", "othing was written"] {
            assert!(!message.contains(wrong), "{wrong:?} in: {message}");
        }
    }

    /// The write is stored; only reading it back failed.
    #[tokio::test]
    async fn an_accepted_write_that_cannot_be_read_back_is_not_called_undone() {
        for status in [401, 403, 408, 429] {
            let reads = vec![Get::Normal, Get::Status(status)];
            let (fake, client) = fake_gramps_reading("H1", Vec::new(), reads).await;

            let err = add_tag(&client, "T2").await.unwrap_err();

            let answer = format!("API error {status}");
            assert_unconfirmed(&err, &["accepted the write", &answer]);
            let fake = fake.lock().unwrap();
            assert_eq!(fake.object["tag_list"], json!(["T1", "T2"]));
            assert_eq!((fake.gets, fake.puts), (2, 1));
        }
    }

    #[tokio::test]
    async fn an_accepted_write_whose_read_back_gets_no_answer_is_not_called_undone() {
        let (fake, client) = fake_gramps(vec![Put::ThenGone]).await;

        let err = add_tag(&client, "T2").await.unwrap_err();

        assert_unconfirmed(&err, &["accepted the write"]);
        let fake = fake.lock().unwrap();
        assert_eq!(fake.object["tag_list"], json!(["T1", "T2"]));
        assert_eq!(fake.puts, 1);
    }

    #[tokio::test]
    async fn a_write_answered_500_that_cannot_be_read_back_is_of_unknown_outcome() {
        let reads = vec![Get::Normal, Get::Status(429)];
        let (fake, client) = fake_gramps_reading("H1", vec![Put::LockedAfterCommit], reads).await;

        let err = add_tag(&client, "T2").await.unwrap_err();

        assert_unconfirmed(
            &err,
            &["answered with HTTP 500", "API error 429", "unknown"],
        );
        assert_eq!(fake.lock().unwrap().puts, 1);
    }

    /// No PUT was sent: the link was there before this call.
    #[tokio::test]
    async fn a_link_found_in_place_after_failed_reads_was_not_added_by_this_call() {
        let reads = vec![Get::Status(500); 4];
        let (fake, client) = fake_gramps_reading("H1", Vec::new(), reads).await;

        let applied = add_tag(&client, "T1").await.unwrap();

        assert!(!applied.wrote);
        assert_eq!(applied.unsure, None);
        let fake = fake.lock().unwrap();
        assert_eq!((fake.gets, fake.puts), (5, 0));
    }

    #[tokio::test]
    async fn reads_that_fail_every_time_end_on_nothing_was_written() {
        for reads in [4, 5] {
            let reads = vec![Get::Status(500); reads];
            let (fake, client) = fake_gramps_reading("H1", Vec::new(), reads).await;

            let err = add_tag(&client, "T2").await.unwrap_err();

            assert!(
                matches!(err, Error::Api { status: 500, .. }),
                "got: {err:?}"
            );
            let message = err.to_string();
            assert!(message.contains("Nothing was written"), "got: {message}");
            let fake = fake.lock().unwrap();
            assert_eq!(fake.object["tag_list"], json!(["T1"]));
            assert_eq!((fake.gets, fake.puts), (5, 0));
        }
    }

    #[tokio::test]
    async fn an_answer_that_is_not_the_object_asked_for_is_refused() {
        let (fake, client) = fake_gramps(Vec::new()).await;

        let err = add_tag_to(&client, "H2", "T2").await.unwrap_err();

        assert!(matches!(err, Error::Parse(_)), "got: {err:?}");
        assert_eq!(fake.lock().unwrap().puts, 0);
    }

    /// A 200 is not enough for the target: it must be the object asked for.
    #[tokio::test]
    async fn a_target_answered_with_something_else_is_not_a_target() {
        let (fake, client) = fake_gramps(Vec::new()).await;
        let options = LinkOptions::default();

        let err = add_link_within(LIMITS, &client, "people", "H1", Tag, "ALL", &options)
            .await
            .unwrap_err();

        assert!(matches!(err, Error::NotFound(_)), "got: {err:?}");
        let message = err.to_string();
        assert!(
            message.contains("no tag with that handle"),
            "got: {message}"
        );
        assert_eq!(fake.lock().unwrap().puts, 0);
    }

    // ── One call at a time per object ───────────────────────────────────────

    #[tokio::test]
    async fn calls_that_write_the_same_object_wait_for_each_other() {
        let short = Duration::from_millis(50);
        let first = one_writer(&written("F1", Child, "P1")).await;

        // The person alone, and the two in the other order.
        assert!(tokio::time::timeout(short, one_writer(&["P1"]))
            .await
            .is_err());
        assert!(tokio::time::timeout(short, one_writer(&["P1", "F1"]))
            .await
            .is_err());

        // Once released, and without waiting for itself on a handle given twice.
        drop(first);
        let again = one_writer(&["P1", "F1", "P1"]);
        let again = tokio::time::timeout(Duration::from_secs(5), again).await;
        assert_eq!(again.as_ref().map(Vec::len), Ok(2));
        assert_eq!(written("P1", Tag, "T1"), ["P1"]);

        // A lock nobody holds or waits for is forgotten, the abandoned waits included.
        drop(again);
        let writers = writers();
        assert!(!writers.contains_key("P1") && !writers.contains_key("F1"));
    }

    /// The HTTP client has no timeout: without the limits, the first call would keep the
    /// object, and every later call on it, for good.
    #[tokio::test]
    async fn a_call_that_never_gets_an_answer_gives_the_object_back() {
        let limits = Limits {
            wait: Duration::from_millis(100),
            work: Duration::from_secs(2),
        };
        let options = LinkOptions::default();
        let (hung_fake, hung) = fake_gramps_reading("HUNG", Vec::new(), vec![Get::Hang]).await;
        let (fake, fine) = fake_gramps_reading("HUNG", Vec::new(), Vec::new()).await;
        let stuck = tokio::spawn(async move {
            let options = LinkOptions::default();
            add_link_within(limits, &hung, "people", "HUNG", Tag, "T2", &options).await
        });
        while hung_fake.lock().unwrap().gets == 0 {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }

        // Behind it: each call gives up waiting, having written nothing.
        let add = add_link_within(limits, &fine, "people", "HUNG", Tag, "T2", &options).await;
        let remove = remove_link_within(limits, &fine, "people", "HUNG", Tag, "T1").await;
        for err in [add.unwrap_err(), remove.unwrap_err()] {
            assert!(matches!(err, Error::Conflict(_)), "got: {err:?}");
            let message = err.to_string();
            assert!(
                message.contains("still running after 100ms"),
                "got: {message}"
            );
            assert!(message.contains("Nothing was written"), "got: {message}");
        }
        assert_eq!(fake.lock().unwrap().puts, 0);

        // The stuck call is given up, and cannot know what it did.
        let err = stuck.await.unwrap().unwrap_err();
        assert_unconfirmed(&err, &["did not finish within 2s", "unknown"]);

        // The object is free again.
        let result = add_link_within(limits, &fine, "people", "HUNG", Tag, "T2", &options)
            .await
            .unwrap();
        assert_eq!(result, json!({"status": "added", "count": 2}));
        assert!(!writers().contains_key("HUNG"));
    }

    #[tokio::test]
    async fn a_target_that_is_never_answered_for_ends_the_call_with_nothing_written() {
        let limits = Limits {
            wait: Duration::from_millis(100),
            work: Duration::from_millis(100),
        };
        let (fake, client) = fake_gramps_reading("H1", Vec::new(), vec![Get::Hang]).await;

        // A person as the target: the fake's person is the one whose read hangs.
        let err = add_link_within(
            limits,
            &client,
            "families",
            "F9",
            Child,
            "H1",
            &LinkOptions::default(),
        )
        .await
        .unwrap_err();

        assert!(matches!(err, Error::Conflict(_)), "got: {err:?}");
        assert!(
            err.to_string().contains("Nothing was written"),
            "got: {err}"
        );
        assert_eq!(fake.lock().unwrap().puts, 0);
    }
}
