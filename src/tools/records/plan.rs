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

//! The planning half of `create_records`: everything that is decided before the first
//! write, with no I/O.
//!
//! [`Draft::new`] reads the input, checks all it can check on its own and derives the
//! handles. The caller then looks up the handles the input refers to in the tree
//! ([`Draft::references`]) and hands what it found to [`Draft::finish`], which returns the
//! [`Plan`]: the objects in the order they are sent, and the links to attach. The problems
//! of both steps are collected and reported together. `dry_run` returns the plan as it is.

use std::collections::HashMap;

use serde::Serialize;
use serde_json::{json, Map, Value};
use sha2::{Digest, Sha256};

use super::input::{AttachInput, CreateRecordsInput, EventLink, Kind, RecordInput};

/// Most records one call may create. Gramps Web creates them in one request, tens of
/// milliseconds each (more for people and families, more on a small board): a request of
/// thousands outlives the timeout of whatever stands in front of the server, which then
/// answers 500 for objects that do get created. A hundred stays a matter of seconds.
pub const MAX_RECORDS: usize = 100;
/// Most objects one call may attach links to: each one is a GET and a PUT.
pub const MAX_ATTACH: usize = 50;
/// Most links one call may hold, in `records` and `attach` together. Each link to an
/// object of the tree is a handle to look up before anything is written.
pub const MAX_LINKS: usize = 500;
const MAX_KEY_LENGTH: usize = 200;
const MAX_REF_LENGTH: usize = 64;
/// Length of a derived handle, in hex digits (128 bits of the SHA-256).
pub const HANDLE_LENGTH: usize = 32;
/// Gramps' JSON schema refuses a longer handle (checked on gramps-web-api 3.23 to 3.27).
const MAX_HANDLE_LENGTH: usize = 50;

/// The handle of the record `reference` of type `kind` in the call named `key`: the first
/// [`HANDLE_LENGTH`] hex digits of a SHA-256 over the three, each preceded by its length so
/// that no two triples hash the same bytes.
pub fn derive_handle(key: &str, kind: Kind, reference: &str) -> String {
    let mut hasher = Sha256::new();
    for part in [key, kind.as_str(), reference] {
        hasher.update((part.len() as u64).to_be_bytes());
        hasher.update(part.as_bytes());
    }
    let mut handle: String = hasher
        .finalize()
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect();
    handle.truncate(HANDLE_LENGTH);
    handle
}

/// Whether `handle` can name an object in the requests this tool sends: it goes into a
/// comma-separated query parameter and into a URL path, so anything but letters, digits,
/// `_` and `-` is refused rather than escaped.
fn is_valid_handle(handle: &str) -> bool {
    !handle.is_empty()
        && handle.len() <= MAX_HANDLE_LENGTH
        && handle
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || byte == b'_' || byte == b'-')
}

/// `value` as it is quoted in a problem: whole when short, cut otherwise.
fn shown(value: &str) -> String {
    const MAX_SHOWN: usize = 60;
    if value.chars().count() <= MAX_SHOWN {
        value.to_string()
    } else {
        let cut: String = value.chars().take(MAX_SHOWN).collect();
        format!("{cut}...")
    }
}

/// Builds the Gramps `Date` of an event from the two date fields `create_event` takes.
///
/// This is the one place where a date is built and validated: swap it for a shared builder
/// when the `create_*` tools gain richer dates (ranges, qualities, calendars).
pub(super) fn build_date(
    date: Option<[i32; 3]>,
    date_text: Option<&str>,
) -> Result<Option<Value>, String> {
    match (date, date_text) {
        (Some(_), Some(_)) => Err("give `date` or `date_text`, not both".to_string()),
        (Some([day, month, year]), None) => {
            validate_day_month_year(day, month, year)?;
            Ok(Some(json!({ "dateval": [day, month, year, false] })))
        }
        (None, Some(text)) => {
            if text.trim().is_empty() {
                return Err("`date_text` is empty".to_string());
            }
            // Gramps only displays the text of a date whose modifier is "text only" (6).
            Ok(Some(json!({ "modifier": 6, "text": text })))
        }
        (None, None) => Ok(None),
    }
}

/// Gramps Web stores any three numbers (31 February included), so the calendar is checked
/// here.
fn validate_day_month_year(day: i32, month: i32, year: i32) -> Result<(), String> {
    let date = format!("`date` [{day}, {month}, {year}]");
    if year == 0 || !(-9999..=9999).contains(&year) {
        return Err(format!(
            "{date}: the year must be between -9999 and 9999 and not 0 (use `date_text` for \
             a date without a year)"
        ));
    }
    if !(0..=12).contains(&month) {
        return Err(format!(
            "{date}: the month must be 1 to 12, or 0 if unknown"
        ));
    }
    if day != 0 && month == 0 {
        return Err(format!("{date}: a day needs a month"));
    }
    let days_in_month = match month {
        // Every fourth year, as in the Julian calendar: old registers are dated in it, and
        // it only allows more than the Gregorian rule.
        2 if year % 4 == 0 => 29,
        2 => 28,
        4 | 6 | 9 | 11 => 30,
        _ => 31,
    };
    if !(0..=days_in_month).contains(&day) {
        return Err(format!(
            "{date}: month {month} of {year} has no day {day} (0 if unknown)"
        ));
    }
    Ok(())
}

/// A handle the input refers to as already in the tree, to be looked up before anything is
/// written.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Reference {
    pub kind: Kind,
    pub handle: String,
    /// Where the input names it, for the problem reported if it does not exist.
    origin: String,
}

/// What the tree holds of the handles a [`Draft`] refers to.
#[derive(Debug, Default)]
pub struct Known {
    /// For each object found, the type of the event when it is one.
    objects: HashMap<(Kind, String), Option<String>>,
    /// For each family found, its father and its mother.
    parents: HashMap<String, [Option<String>; 2]>,
}

impl Known {
    /// Records that an object of type `kind` with this handle exists; `event_type` is its
    /// type when it is an event.
    pub fn insert(&mut self, kind: Kind, handle: &str, event_type: Option<String>) {
        self.objects.insert((kind, handle.to_string()), event_type);
    }

    /// Records the father and the mother of a family of the tree.
    pub fn set_parents(&mut self, family: &str, father: Option<&str>, mother: Option<&str>) {
        let parent = |handle: Option<&str>| handle.filter(|h| !h.is_empty()).map(str::to_string);
        self.parents
            .insert(family.to_string(), [parent(father), parent(mother)]);
    }

    /// "father" or "mother" when `person` is that parent of `family`.
    fn parent_role(&self, family: &str, person: &str) -> Option<&'static str> {
        let [father, mother] = self.parents.get(family)?;
        if father.as_deref() == Some(person) {
            Some("father")
        } else if mother.as_deref() == Some(person) {
            Some("mother")
        } else {
            None
        }
    }

    fn contains(&self, kind: Kind, handle: &str) -> bool {
        self.objects.contains_key(&(kind, handle.to_string()))
    }

    fn event_type(&self, handle: &str) -> Option<&str> {
        self.objects
            .get(&(Kind::Event, handle.to_string()))
            .and_then(|event_type| event_type.as_deref())
    }
}

/// What a link points at.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Target {
    handle: String,
    /// The record of this call it names, as its index in the input.
    local: Option<usize>,
}

/// The links of one record or one attach entry, resolved.
#[derive(Debug, Default)]
struct Links {
    source: Option<Target>,
    place: Option<Target>,
    enclosed_by: Option<Target>,
    father: Option<Target>,
    mother: Option<Target>,
    children: Vec<Target>,
    /// Each with its role.
    events: Vec<(Target, String)>,
    citations: Vec<Target>,
    notes: Vec<Target>,
}

impl Links {
    /// The records of this call these links point at.
    fn local_targets(&self) -> Vec<usize> {
        let single = [
            &self.source,
            &self.place,
            &self.enclosed_by,
            &self.father,
            &self.mother,
        ];
        single
            .into_iter()
            .flatten()
            .chain(&self.children)
            .chain(self.events.iter().map(|(target, _)| target))
            .chain(&self.citations)
            .chain(&self.notes)
            .filter_map(|target| target.local)
            .collect()
    }
}

/// Resolves the links of the input, collecting the handles to look up and the problems.
struct Resolver<'a> {
    records: &'a [RecordInput],
    by_ref: HashMap<&'a str, usize>,
    /// The derived handle of each record.
    handles: Vec<String>,
    references: Vec<Reference>,
    problems: Vec<String>,
}

impl Resolver<'_> {
    /// Resolves one link expected to point at a `kind`: `"@ref"` names a record of this
    /// call, anything else is the handle of an object of the tree.
    fn link(&mut self, origin: &str, field: &str, value: &str, kind: Kind) -> Option<Target> {
        let Some(name) = value.strip_prefix('@') else {
            if !is_valid_handle(value) {
                self.problems.push(format!(
                    "{origin}: {field}: \"{}\" is neither \"@ref\" nor a handle (letters, \
                     digits, \"_\" and \"-\", at most {MAX_HANDLE_LENGTH})",
                    shown(value)
                ));
                return None;
            }
            self.references.push(Reference {
                kind,
                handle: value.to_string(),
                origin: format!("{origin}: {field}"),
            });
            return Some(Target {
                handle: value.to_string(),
                local: None,
            });
        };
        let Some(&index) = self.by_ref.get(name) else {
            self.problems.push(format!(
                "{origin}: {field}: no record with ref \"{}\" in this call",
                shown(name)
            ));
            return None;
        };
        let found = self.records[index].kind;
        if found != kind {
            self.problems.push(format!(
                "{origin}: {field}: \"@{name}\" is {}, expected {}",
                found.with_article(),
                kind.with_article()
            ));
            return None;
        }
        Some(Target {
            handle: self.handles[index].clone(),
            local: Some(index),
        })
    }

    fn optional_link(
        &mut self,
        origin: &str,
        field: &str,
        value: Option<&String>,
        kind: Kind,
    ) -> Option<Target> {
        value.and_then(|value| self.link(origin, field, value, kind))
    }

    /// Resolves a list of links; the same target twice is a problem.
    fn links(
        &mut self,
        origin: &str,
        field: &str,
        values: Option<&Vec<String>>,
        kind: Kind,
    ) -> Vec<Target> {
        let mut targets: Vec<Target> = Vec::new();
        for value in values.into_iter().flatten() {
            let Some(target) = self.link(origin, field, value, kind) else {
                continue;
            };
            if targets.iter().any(|seen| seen.handle == target.handle) {
                self.problems.push(format!(
                    "{origin}: {field}: \"{}\" is listed twice",
                    shown(value)
                ));
            } else {
                targets.push(target);
            }
        }
        targets
    }

    /// Resolves the event links of a person or a family, each with its role
    /// (`default_role` where none is given).
    fn events(
        &mut self,
        origin: &str,
        values: Option<&Vec<EventLink>>,
        default_role: &str,
    ) -> Vec<(Target, String)> {
        let mut events: Vec<(Target, String)> = Vec::new();
        for link in values.into_iter().flatten() {
            let (value, role) = match link {
                EventLink::Plain(value) => (value, None),
                EventLink::WithRole { event, role } => (event, role.as_deref()),
            };
            let role = role.unwrap_or(default_role);
            if role.trim().is_empty() {
                self.problems
                    .push(format!("{origin}: events: the role of an event is empty"));
                continue;
            }
            let Some(target) = self.link(origin, "events", value, Kind::Event) else {
                continue;
            };
            if events
                .iter()
                .any(|(seen, seen_role)| seen.handle == target.handle && seen_role == role)
            {
                self.problems.push(format!(
                    "{origin}: events: \"{}\" is listed twice with the role \"{role}\"",
                    shown(value)
                ));
            } else {
                events.push((target, role.to_string()));
            }
        }
        events
    }

    /// Reports the fields given that an object of `kind` does not take.
    fn check_fields(
        &mut self,
        origin: &str,
        kind: Kind,
        given: &[&'static str],
        allowed: &[&'static str],
    ) {
        for field in given {
            if !allowed.contains(field) {
                self.problems.push(format!(
                    "{origin}: `{field}` does not apply to {} (it takes: {})",
                    kind.with_article(),
                    allowed.join(", ")
                ));
            }
        }
    }

    /// Reports a missing or blank required text field.
    fn require_text(&mut self, origin: &str, field: &str, value: Option<&String>) {
        if value.is_none_or(|value| value.trim().is_empty()) {
            self.problems
                .push(format!("{origin}: `{field}` is required"));
        }
    }

    /// The same person in two places of one family: Gramps Web stores it as sent.
    fn check_family(&mut self, origin: &str, links: &Links) {
        if let (Some(father), Some(mother)) = (&links.father, &links.mother) {
            if father.handle == mother.handle {
                self.problems.push(format!(
                    "{origin}: `father` and `mother` are the same person"
                ));
            }
        }
        for (role, parent) in [("father", &links.father), ("mother", &links.mother)] {
            let Some(parent) = parent else { continue };
            if links
                .children
                .iter()
                .any(|child| child.handle == parent.handle)
            {
                self.problems
                    .push(format!("{origin}: the {role} is also listed in `children`"));
            }
        }
    }
}

/// One record, checked and resolved.
#[derive(Debug)]
struct Node {
    links: Links,
    date: Option<Value>,
}

/// One attach entry, checked and resolved.
#[derive(Debug)]
struct AttachNode {
    /// Its position in the input, for the problems found once the tree is known.
    index: usize,
    to: String,
    kind: Kind,
    links: Links,
}

/// The input once read: handles derived, links resolved, everything checked that needs no
/// knowledge of the tree.
#[derive(Debug)]
pub struct Draft<'a> {
    records: &'a [RecordInput],
    handles: Vec<String>,
    nodes: Vec<Node>,
    /// Indexes of the records in the order they are sent.
    order: Vec<usize>,
    attach: Vec<AttachNode>,
    references: Vec<Reference>,
    problems: Vec<String>,
}

impl<'a> Draft<'a> {
    pub fn new(input: &'a CreateRecordsInput) -> Self {
        let records = input.records.as_slice();
        let key = input.idempotency_key.as_str();
        let mut problems = Vec::new();

        if key.trim().is_empty() {
            problems.push("`idempotency_key` is empty".to_string());
        } else if key.len() > MAX_KEY_LENGTH {
            problems.push(format!(
                "`idempotency_key` is longer than {MAX_KEY_LENGTH} bytes"
            ));
        }
        if records.is_empty() && input.attach.is_empty() {
            problems.push("nothing to do: `records` and `attach` are both empty".to_string());
        }
        if records.len() > MAX_RECORDS {
            problems.push(format!(
                "`records` has {} entries, the limit is {MAX_RECORDS}: split the work into \
                 several calls, each with its own idempotency_key",
                records.len()
            ));
        }
        if input.attach.len() > MAX_ATTACH {
            problems.push(format!(
                "`attach` has {} entries, the limit is {MAX_ATTACH}",
                input.attach.len()
            ));
        }
        let links = records.iter().map(RecordInput::link_count).sum::<usize>()
            + input
                .attach
                .iter()
                .map(AttachInput::link_count)
                .sum::<usize>();
        if links > MAX_LINKS {
            problems.push(format!(
                "the call holds {links} links, the limit is {MAX_LINKS}: split the work into \
                 several calls, each with its own idempotency_key"
            ));
        }
        // An oversized call is not read further: nothing of it is looked up in the tree.
        let oversized =
            records.len() > MAX_RECORDS || input.attach.len() > MAX_ATTACH || links > MAX_LINKS;
        let (records, attach_input) = if oversized {
            (&records[..0], &input.attach[..0])
        } else {
            (records, input.attach.as_slice())
        };

        let mut by_ref: HashMap<&str, usize> = HashMap::new();
        for (index, record) in records.iter().enumerate() {
            let name = record.reference.as_str();
            if name.trim().is_empty() || name.starts_with('@') || name.len() > MAX_REF_LENGTH {
                problems.push(format!(
                    "records[{index}]: `ref` \"{}\" must be a name of 1 to {MAX_REF_LENGTH} \
                     bytes without the leading \"@\" (the \"@\" marks a link to it)",
                    shown(name)
                ));
            } else if let Some(first) = by_ref.get(name) {
                problems.push(format!(
                    "records[{index}]: `ref` \"{name}\" is already used by records[{first}]"
                ));
            } else {
                by_ref.insert(name, index);
            }
        }

        let mut resolver = Resolver {
            records,
            by_ref,
            handles: records
                .iter()
                .map(|record| derive_handle(key, record.kind, &record.reference))
                .collect(),
            references: Vec::new(),
            problems,
        };

        let nodes: Vec<Node> = records
            .iter()
            .enumerate()
            .map(|(index, record)| read_record(&mut resolver, index, record))
            .collect();

        let dependencies: Vec<Vec<usize>> = nodes
            .iter()
            .map(|node| node.links.local_targets())
            .collect();
        let order = match dependency_order(&dependencies) {
            Ok(order) => order,
            Err(cycle) => {
                let names: Vec<String> = cycle
                    .iter()
                    .map(|&index| format!("\"@{}\"", records[index].reference))
                    .collect();
                resolver.problems.push(format!(
                    "these records link to each other in a cycle, or to a record that does: {}",
                    names.join(", ")
                ));
                Vec::new()
            }
        };

        let mut attach: Vec<AttachNode> = Vec::new();
        for (index, entry) in attach_input.iter().enumerate() {
            if let Some(node) = read_attach(&mut resolver, index, entry, &attach) {
                attach.push(node);
            }
        }

        Self {
            records,
            handles: resolver.handles,
            nodes,
            order,
            attach,
            references: resolver.references,
            problems: resolver.problems,
        }
    }

    /// The handles the input refers to as already in the tree.
    pub fn references(&self) -> &[Reference] {
        &self.references
    }

    /// The problems found so far, without looking at the tree.
    pub fn problems(&self) -> &[String] {
        &self.problems
    }

    /// Completes the plan with `known`, what the tree holds of [`Draft::references`], or
    /// returns every problem of the input: those found on reading it, and each handle that
    /// does not exist.
    pub fn finish(self, known: &Known) -> Result<Plan, Vec<String>> {
        let mut problems = self.problems;
        for reference in &self.references {
            if !known.contains(reference.kind, &reference.handle) {
                problems.push(format!(
                    "{}: no {} with handle \"{}\" in the tree",
                    reference.origin,
                    reference.kind.as_str(),
                    reference.handle
                ));
            }
        }
        // A parent attached as a child of their own family: refused in `records`, and only
        // visible here once the family has been read.
        for node in self.attach.iter().filter(|node| node.kind == Kind::Family) {
            for child in &node.links.children {
                if let Some(role) = known.parent_role(&node.to, &child.handle) {
                    problems.push(format!(
                        "attach[{}]: children: \"{}\" is the {role} of this family",
                        node.index, child.handle
                    ));
                }
            }
        }
        if !problems.is_empty() {
            return Err(problems);
        }

        let event_types = EventTypes {
            records: self.records,
            known,
        };

        let records = self
            .order
            .iter()
            .map(|&index| {
                let record = &self.records[index];
                let handle = &self.handles[index];
                PlannedRecord {
                    reference: record.reference.clone(),
                    kind: record.kind,
                    handle: handle.clone(),
                    object: build_object(record, handle, &self.nodes[index], &event_types),
                }
            })
            .collect();

        let attach = self
            .attach
            .iter()
            .map(|node| PlannedAttach {
                to: node.to.clone(),
                kind: node.kind,
                links: attach_links(&node.links),
            })
            .collect();

        Ok(Plan { records, attach })
    }
}

/// Checks one record and resolves its links.
fn read_record(resolver: &mut Resolver, index: usize, record: &RecordInput) -> Node {
    let kind = record.kind;
    let origin = format!("records[{index}] (\"{}\")", shown(&record.reference));
    let origin = origin.as_str();
    resolver.check_fields(
        origin,
        kind,
        &record.given_fields(),
        RecordInput::allowed_fields(kind),
    );

    let mut links = Links::default();
    let mut date = None;
    match kind {
        Kind::Source => resolver.require_text(origin, "title", record.title.as_ref()),
        Kind::Citation => {
            if record.source.is_none() {
                resolver
                    .problems
                    .push(format!("{origin}: `source` is required"));
            }
            links.source =
                resolver.optional_link(origin, "source", record.source.as_ref(), Kind::Source);
        }
        Kind::Place => {
            resolver.require_text(origin, "title", record.title.as_ref());
            links.enclosed_by = resolver.optional_link(
                origin,
                "enclosed_by",
                record.enclosed_by.as_ref(),
                Kind::Place,
            );
        }
        Kind::Event => {
            resolver.require_text(origin, "event_type", record.event_type.as_ref());
            match build_date(record.date, record.date_text.as_deref()) {
                Ok(built) => date = built,
                Err(problem) => resolver.problems.push(format!("{origin}: {problem}")),
            }
            links.place =
                resolver.optional_link(origin, "place", record.place.as_ref(), Kind::Place);
        }
        Kind::Person => {
            if record
                .gender
                .is_some_and(|gender| !(0..=3).contains(&gender))
            {
                resolver.problems.push(format!(
                    "{origin}: `gender` must be 0 (female), 1 (male), 2 (unknown) or 3 (other)"
                ));
            }
            links.events = resolver.events(origin, record.events.as_ref(), "Primary");
        }
        Kind::Family => {
            links.father =
                resolver.optional_link(origin, "father", record.father.as_ref(), Kind::Person);
            links.mother =
                resolver.optional_link(origin, "mother", record.mother.as_ref(), Kind::Person);
            links.children =
                resolver.links(origin, "children", record.children.as_ref(), Kind::Person);
            links.events = resolver.events(origin, record.events.as_ref(), "Family");
            resolver.check_family(origin, &links);
        }
        Kind::Note => resolver.require_text(origin, "text", record.text.as_ref()),
    }
    if matches!(
        kind,
        Kind::Place | Kind::Event | Kind::Person | Kind::Family
    ) {
        links.citations = resolver.links(
            origin,
            "citations",
            record.citations.as_ref(),
            Kind::Citation,
        );
    }
    if kind != Kind::Note {
        links.notes = resolver.links(origin, "notes", record.notes.as_ref(), Kind::Note);
    }
    Node { links, date }
}

/// Checks one attach entry and resolves its links. `earlier` are the entries before it.
fn read_attach(
    resolver: &mut Resolver,
    index: usize,
    entry: &AttachInput,
    earlier: &[AttachNode],
) -> Option<AttachNode> {
    let kind = entry.kind;
    let origin = format!("attach[{index}]");
    let origin = origin.as_str();

    let mut usable = true;
    if entry.to.starts_with('@') {
        resolver.problems.push(format!(
            "{origin}: `to` must be the handle of an object already in the tree; a record \
             of this call takes its links in its own fields"
        ));
        usable = false;
    } else if !is_valid_handle(&entry.to) {
        resolver.problems.push(format!(
            "{origin}: `to`: \"{}\" is not a handle (letters, digits, \"_\" and \"-\", at \
             most {MAX_HANDLE_LENGTH})",
            shown(&entry.to)
        ));
        usable = false;
    } else if let Some(record) = resolver
        .records
        .iter()
        .zip(&resolver.handles)
        .find_map(|(record, handle)| (*handle == entry.to).then_some(record))
    {
        resolver.problems.push(format!(
            "{origin}: `to` is the record \"@{}\" of this call: a record takes its links in \
             its own fields",
            shown(&record.reference)
        ));
        usable = false;
    } else if earlier
        .iter()
        .any(|node| node.kind == kind && node.to == entry.to)
    {
        resolver.problems.push(format!(
            "{origin}: the {} \"{}\" already has an entry: put all its links in one",
            kind.as_str(),
            entry.to
        ));
        usable = false;
    } else {
        resolver.references.push(Reference {
            kind,
            handle: entry.to.clone(),
            origin: format!("{origin}: to"),
        });
    }

    let allowed = AttachInput::allowed_fields(kind);
    if allowed.is_empty() {
        resolver.problems.push(format!(
            "{origin}: nothing can be attached to a {}",
            kind.as_str()
        ));
        return None;
    }
    resolver.check_fields(origin, kind, &entry.given_fields(), allowed);

    let mut links = Links::default();
    match kind {
        Kind::Person => links.events = resolver.events(origin, entry.events.as_ref(), "Primary"),
        Kind::Family => {
            links.events = resolver.events(origin, entry.events.as_ref(), "Family");
            links.children =
                resolver.links(origin, "children", entry.children.as_ref(), Kind::Person);
        }
        _ => {}
    }
    if allowed.contains(&"citations") {
        links.citations = resolver.links(
            origin,
            "citations",
            entry.citations.as_ref(),
            Kind::Citation,
        );
    }
    links.notes = resolver.links(origin, "notes", entry.notes.as_ref(), Kind::Note);

    let listed = [
        entry.events.as_ref().map_or(0, Vec::len),
        entry.citations.as_ref().map_or(0, Vec::len),
        entry.notes.as_ref().map_or(0, Vec::len),
        entry.children.as_ref().map_or(0, Vec::len),
    ];
    let fields = ["events", "citations", "notes", "children"];
    let nothing_listed = fields
        .iter()
        .zip(listed)
        .all(|(field, count)| count == 0 || !allowed.contains(field));
    if nothing_listed {
        resolver
            .problems
            .push(format!("{origin}: no link to attach"));
        usable = false;
    }
    usable.then(|| AttachNode {
        index,
        to: entry.to.clone(),
        kind,
        links,
    })
}

/// Orders the nodes so that each comes after those it depends on (`dependencies[i]` are the
/// nodes `i` links to), keeping the input order wherever the links allow. Gramps Web
/// requires it for the people of a family; the other links are simply sent in the order
/// they can be read.
///
/// On a cycle, returns the nodes that could not be placed.
fn dependency_order(dependencies: &[Vec<usize>]) -> Result<Vec<usize>, Vec<usize>> {
    let count = dependencies.len();
    let mut placed = vec![false; count];
    let mut order = Vec::with_capacity(count);
    while let Some(next) = (0..count).find(|&node| {
        !placed[node]
            && dependencies[node]
                .iter()
                .all(|&dependency| dependency < count && placed[dependency])
    }) {
        placed[next] = true;
        order.push(next);
    }
    if order.len() == count {
        Ok(order)
    } else {
        Err((0..count).filter(|&node| !placed[node]).collect())
    }
}

fn handles(targets: &[Target]) -> Value {
    targets
        .iter()
        .map(|target| Value::String(target.handle.clone()))
        .collect()
}

fn event_refs(events: &[(Target, String)]) -> Value {
    events
        .iter()
        .map(|(target, role)| json!({ "ref": target.handle, "role": role }))
        .collect()
}

/// The type of an event a link points at, whether the call creates it or the tree holds it.
struct EventTypes<'a> {
    records: &'a [RecordInput],
    known: &'a Known,
}

impl<'a> EventTypes<'a> {
    fn of(&self, target: &Target) -> Option<&'a str> {
        match target.local {
            Some(index) => self.records[index].event_type.as_deref(),
            None => self.known.event_type(&target.handle),
        }
    }

    /// The position, among `events`, of the first one of type `event_type` in which the
    /// person has the primary role: what Gramps keeps in `birth_ref_index` and
    /// `death_ref_index`.
    fn primary_index(&self, events: &[(Target, String)], event_type: &str) -> Option<usize> {
        events
            .iter()
            .position(|(target, role)| role == "Primary" && self.of(target) == Some(event_type))
    }
}

/// Builds the object sent to `POST /api/objects/` for one record. Only the fields the
/// record sets are present: Gramps Web completes the rest.
fn build_object(
    record: &RecordInput,
    handle: &str,
    node: &Node,
    event_types: &EventTypes,
) -> Value {
    let links = &node.links;
    let mut object = Map::new();
    object.insert("_class".into(), json!(record.kind.class()));
    object.insert("handle".into(), json!(handle));
    let mut set = |key: &str, value: Value| {
        object.insert(key.to_string(), value);
    };
    let text = |value: &Option<String>| json!(value.as_deref().unwrap_or_default());

    match record.kind {
        Kind::Source => {
            set("title", text(&record.title));
            if record.author.is_some() {
                set("author", text(&record.author));
            }
            if record.pubinfo.is_some() {
                set("pubinfo", text(&record.pubinfo));
            }
        }
        Kind::Citation => {
            if let Some(source) = &links.source {
                set("source_handle", json!(source.handle));
            }
            set("page", text(&record.page));
        }
        Kind::Place => {
            set("title", text(&record.title));
            set("name", json!({ "value": text(&record.title) }));
            if record.place_type.is_some() {
                set("place_type", text(&record.place_type));
            }
            if let Some(parent) = &links.enclosed_by {
                set("placeref_list", json!([{ "ref": parent.handle }]));
            }
        }
        Kind::Event => {
            set("type", text(&record.event_type));
            if record.description.is_some() {
                set("description", text(&record.description));
            }
            if let Some(date) = &node.date {
                set("date", date.clone());
            }
            if let Some(place) = &links.place {
                set("place", json!(place.handle));
            }
        }
        Kind::Person => {
            let mut name = Map::new();
            if let Some(first_name) = &record.first_name {
                name.insert("first_name".into(), json!(first_name));
            }
            let surnames: Vec<Value> = record
                .surname
                .iter()
                .map(|surname| json!({ "surname": surname }))
                .collect();
            name.insert("surname_list".into(), Value::Array(surnames));
            name.insert("type".into(), json!("Birth Name"));
            set("primary_name", Value::Object(name));
            if let Some(gender) = record.gender {
                set("gender", json!(gender));
            }
            if !links.events.is_empty() {
                set("event_ref_list", event_refs(&links.events));
            }
            // Gramps Web does not compute these on creation: left out, they stay at -1 and
            // the person shows no birth and no death.
            if let Some(index) = event_types.primary_index(&links.events, "Birth") {
                set("birth_ref_index", json!(index));
            }
            if let Some(index) = event_types.primary_index(&links.events, "Death") {
                set("death_ref_index", json!(index));
            }
        }
        Kind::Family => {
            if let Some(father) = &links.father {
                set("father_handle", json!(father.handle));
            }
            if let Some(mother) = &links.mother {
                set("mother_handle", json!(mother.handle));
            }
            if !links.children.is_empty() {
                let children: Vec<Value> = links
                    .children
                    .iter()
                    .map(|child| json!({ "ref": child.handle }))
                    .collect();
                set("child_ref_list", Value::Array(children));
            }
            if !links.events.is_empty() {
                set("event_ref_list", event_refs(&links.events));
            }
        }
        Kind::Note => {
            set("text", json!({ "string": text(&record.text) }));
            set(
                "type",
                json!(record.note_type.as_deref().unwrap_or("General")),
            );
        }
    }
    if !links.citations.is_empty() {
        set("citation_list", handles(&links.citations));
    }
    if !links.notes.is_empty() {
        set("note_list", handles(&links.notes));
    }
    Value::Object(object)
}

fn attach_links(links: &Links) -> Vec<AttachLink> {
    let children = links.children.iter().map(|child| AttachLink::Child {
        child: child.handle.clone(),
    });
    let events = links.events.iter().map(|(event, role)| AttachLink::Event {
        event: event.handle.clone(),
        role: role.clone(),
    });
    let citations = links.citations.iter().map(|citation| AttachLink::Citation {
        citation: citation.handle.clone(),
    });
    let notes = links.notes.iter().map(|note| AttachLink::Note {
        note: note.handle.clone(),
    });
    children
        .chain(events)
        .chain(citations)
        .chain(notes)
        .collect()
}

/// What a call does, decided before the first write. `dry_run` returns it as it is.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Plan {
    /// The objects to create, in the order they are sent.
    pub records: Vec<PlannedRecord>,
    /// The links to add to objects of the tree, once the records exist.
    pub attach: Vec<PlannedAttach>,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct PlannedRecord {
    #[serde(rename = "ref")]
    pub reference: String,
    #[serde(rename = "type")]
    pub kind: Kind,
    pub handle: String,
    /// The object as it is sent to `POST /api/objects/`.
    pub object: Value,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct PlannedAttach {
    pub to: String,
    #[serde(rename = "type")]
    pub kind: Kind,
    pub links: Vec<AttachLink>,
}

/// One link to add to an object of the tree, by the handle it points at.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(untagged)]
pub enum AttachLink {
    Child { child: String },
    Event { event: String, role: String },
    Citation { citation: String },
    Note { note: String },
}

impl AttachLink {
    /// The list of the object this link belongs to.
    fn list(&self) -> &'static str {
        match self {
            Self::Child { .. } => "child_ref_list",
            Self::Event { .. } => "event_ref_list",
            Self::Citation { .. } => "citation_list",
            Self::Note { .. } => "note_list",
        }
    }

    /// Whether `item`, an entry of that list, is this link.
    fn is(&self, item: &Value) -> bool {
        match self {
            Self::Child { child } => item["ref"] == **child,
            Self::Event { event, role } => item["ref"] == **event && item["role"] == **role,
            Self::Citation { citation: handle } | Self::Note { note: handle } => item == handle,
        }
    }

    /// This link as an entry of that list.
    fn entry(&self) -> Value {
        match self {
            Self::Child { child } => json!({ "ref": child }),
            Self::Event { event, role } => json!({ "ref": event, "role": role }),
            Self::Citation { citation: handle } | Self::Note { note: handle } => json!(handle),
        }
    }
}

/// What [`PlannedAttach::apply`] did to an object.
#[derive(Debug, Default, PartialEq)]
pub struct Applied {
    pub added: Vec<AttachLink>,
    pub already_present: Vec<AttachLink>,
}

impl PlannedAttach {
    /// Adds to `object`, as read from Gramps Web, the links it does not hold yet. Nothing
    /// else is touched: for a person, Gramps Web recomputes `birth_ref_index` and
    /// `death_ref_index` itself on every PUT.
    pub fn apply(&self, object: &mut Value) -> Result<Applied, String> {
        let mut applied = Applied::default();
        for link in &self.links {
            let list = object
                .as_object_mut()
                .ok_or("the object read is not a JSON object")?
                .entry(link.list())
                .or_insert_with(|| Value::Array(Vec::new()))
                .as_array_mut()
                .ok_or_else(|| format!("`{}` of the object read is not a list", link.list()))?;
            if list.iter().any(|item| link.is(item)) {
                applied.already_present.push(link.clone());
            } else {
                list.push(link.entry());
                applied.added.push(link.clone());
            }
        }
        Ok(applied)
    }
}

/// The lists whose entries are links. Other writers add to them, so a stored list may hold
/// more than the call gives it (see [`Plan::differences`]).
const LINK_LISTS: [&str; 5] = [
    "child_ref_list",
    "citation_list",
    "event_ref_list",
    "note_list",
    "placeref_list",
];

/// Left out of the comparison: `_class` is not stored, and the two indexes are recomputed
/// by Gramps Web each time the person is written.
const NOT_COMPARED: [&str; 3] = ["_class", "birth_ref_index", "death_ref_index"];

/// For each type, the fields a record may leave out, as Gramps Web names them, and its
/// link lists. A field left out is expected empty in the tree, and a list to hold no
/// other record of the call: the same key with less content is not the same call.
fn optional_fields(kind: Kind) -> (&'static [&'static str], &'static [&'static str]) {
    match kind {
        Kind::Source => (&["author", "pubinfo"], &["note_list"]),
        Kind::Citation => (&[], &["note_list"]),
        Kind::Place => (
            &["place_type"],
            &["placeref_list", "citation_list", "note_list"],
        ),
        Kind::Event => (
            &["description", "date", "place"],
            &["citation_list", "note_list"],
        ),
        Kind::Person => (
            &["gender"],
            &["event_ref_list", "citation_list", "note_list"],
        ),
        Kind::Family => (
            &["father_handle", "mother_handle"],
            &[
                "child_ref_list",
                "event_ref_list",
                "citation_list",
                "note_list",
            ],
        ),
        Kind::Note => (&[], &[]),
    }
}

/// `object`, as it is sent, completed for the comparison: `null` for each optional field
/// the record leaves out, and an empty list for each link list it does not use.
fn with_omissions(kind: Kind, object: &Value) -> Value {
    let mut expected = object.clone();
    let Some(fields) = expected.as_object_mut() else {
        return expected;
    };
    let (scalars, lists) = optional_fields(kind);
    for key in scalars {
        fields.entry(*key).or_insert(Value::Null);
    }
    for key in lists {
        fields.entry(*key).or_insert_with(|| json!([]));
    }
    if let Some(name) = fields
        .get_mut("primary_name")
        .and_then(Value::as_object_mut)
    {
        name.entry("first_name").or_insert(Value::Null);
    }
    expected
}

/// Whether the tree holds nothing in a field the record leaves out: what Gramps Web
/// stores by default there (checked on gramps-web-api 3.23 to 3.27).
fn is_left_empty(key: &str, stored: &Value) -> bool {
    match stored {
        Value::Null => true,
        Value::String(text) if text.is_empty() => true,
        Value::Array(items) if items.is_empty() => true,
        // Person.UNKNOWN
        Value::Number(gender) if key == "gender" => gender.as_i64() == Some(2),
        Value::String(place_type) if key == "place_type" => place_type == "Unknown",
        // An empty Date: no day, month or year, and no text.
        Value::Object(date) if key == "date" => {
            let numbers = date.get("dateval").and_then(Value::as_array);
            let no_value = numbers.is_none_or(|numbers| {
                numbers
                    .iter()
                    .take(3)
                    .all(|number| number.as_i64() == Some(0))
            });
            let no_text = date
                .get("text")
                .is_none_or(|text| text.is_null() || text == "");
            no_value && no_text
        }
        _ => false,
    }
}

/// The name under which Gramps stores a type given by its display name. The two differ
/// for one type only, among those this tool sets (event, note and place types, event
/// roles): the event type shown as "Bat Mitzvah" is stored, and read back, as
/// "Bas Mitzvah" (`EventType._DATAMAP` in Gramps 6.0).
fn stored_type_name(name: &str) -> &str {
    match name {
        "Bat Mitzvah" => "Bas Mitzvah",
        other => other,
    }
}

/// The handle an entry of a link list points at.
fn link_target(item: &Value) -> Option<&str> {
    item.as_str().or_else(|| item["ref"].as_str())
}

/// A field of a stored object that is not what the call would create.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Difference {
    /// Path of the field in the object, e.g. `primary_name.first_name`.
    pub field: String,
    /// What the call would create: `null` for a field it leaves out, and, for a list of
    /// links, the link that is missing (`null` when `found` is a link it does not give).
    pub expected: Value,
    /// What the tree holds; `null` when it holds nothing there.
    pub found: Value,
}

impl Plan {
    /// Compares `record`, as this plan would create it, with `stored`, the object of the
    /// same handle read from the tree. The differences come sorted by field.
    ///
    /// Compared: every field the tool sets, whether the record gives it or leaves it out
    /// (a field left out must be empty in the tree). Ignored: what Gramps Web adds or
    /// computes (change time, Gramps ID, back-references, the two indexes of a person).
    ///
    /// A list of links must hold every link of the record. It may hold more, since other
    /// calls and other people link to an object for as long as it lives: an event attached
    /// to a person later must not make the call that created the person fail. One kind of
    /// extra link is known not to come from elsewhere and is a difference: a link to
    /// another record of this call, which only this key can have created.
    pub fn differences(&self, record: &PlannedRecord, stored: &Value) -> Vec<Difference> {
        let own: Vec<&str> = self
            .records
            .iter()
            .map(|record| record.handle.as_str())
            .collect();
        let expected = with_omissions(record.kind, &record.object);
        let mut found = Vec::new();
        compare(&expected, stored, "", &own, &mut found);
        found.sort_by(|a, b| a.field.cmp(&b.field));
        found
    }
}

/// Whether `stored` holds everything `expected` sets: see [`Plan::differences`]. `own` are
/// the handles of the records of the call.
fn matches(expected: &Value, stored: &Value, own: &[&str]) -> bool {
    let mut found = Vec::new();
    compare(expected, stored, "", own, &mut found);
    found.is_empty()
}

fn compare(expected: &Value, stored: &Value, path: &str, own: &[&str], out: &mut Vec<Difference>) {
    match (expected, stored) {
        (Value::Object(expected), Value::Object(stored)) => {
            for (key, value) in expected {
                if NOT_COMPARED.contains(&key.as_str()) {
                    continue;
                }
                let path = if path.is_empty() {
                    key.clone()
                } else {
                    format!("{path}.{key}")
                };
                let stored = stored.get(key).unwrap_or(&Value::Null);
                match (value, stored) {
                    (Value::Null, stored) => {
                        if !is_left_empty(key, stored) {
                            out.push(Difference {
                                field: path,
                                expected: Value::Null,
                                found: stored.clone(),
                            });
                        }
                    }
                    (Value::Array(links), Value::Array(_) | Value::Null)
                        if LINK_LISTS.contains(&key.as_str()) =>
                    {
                        let held = stored.as_array().map_or(&[][..], Vec::as_slice);
                        for link in links {
                            if !held.iter().any(|item| matches(link, item, own)) {
                                out.push(Difference {
                                    field: path.clone(),
                                    expected: link.clone(),
                                    found: Value::Null,
                                });
                            }
                        }
                        for item in held {
                            let from_this_call =
                                link_target(item).is_some_and(|target| own.contains(&target));
                            if from_this_call && !links.iter().any(|link| matches(link, item, own))
                            {
                                out.push(Difference {
                                    field: path.clone(),
                                    expected: Value::Null,
                                    found: item.clone(),
                                });
                            }
                        }
                    }
                    _ => compare(value, stored, &path, own, out),
                }
            }
        }
        (Value::Array(items), Value::Array(held)) if items.len() == held.len() => {
            for (index, (item, held)) in items.iter().zip(held).enumerate() {
                compare(item, held, &format!("{path}[{index}]"), own, out);
            }
        }
        (Value::String(name), Value::String(held))
            if path == "type" && stored_type_name(name) == held => {}
        _ if expected != stored => out.push(Difference {
            field: path.to_string(),
            expected: expected.clone(),
            found: stored.clone(),
        }),
        _ => {}
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const KEY: &str = "register-12/image-45/marriage-3";

    fn input(value: Value) -> CreateRecordsInput {
        serde_json::from_value(value).expect("the test input should parse")
    }

    fn records(records: Value) -> CreateRecordsInput {
        input(json!({ "idempotency_key": KEY, "records": records }))
    }

    /// Plans `input` against a tree holding `known`.
    fn plan_with(input: &CreateRecordsInput, known: &Known) -> Result<Plan, Vec<String>> {
        Draft::new(input).finish(known)
    }

    fn plan(input: &CreateRecordsInput) -> Plan {
        plan_with(input, &Known::default()).expect("the input should be valid")
    }

    fn problems(input: &CreateRecordsInput) -> Vec<String> {
        plan_with(input, &Known::default()).expect_err("the input should be refused")
    }

    fn object<'a>(plan: &'a Plan, reference: &str) -> &'a Value {
        &plan
            .records
            .iter()
            .find(|record| record.reference == reference)
            .expect("no such record in the plan")
            .object
    }

    fn handle(kind: Kind, reference: &str) -> String {
        derive_handle(KEY, kind, reference)
    }

    /// How the record `reference` of `plan` differs from `stored`, an object read under
    /// the handle of that record.
    fn differences(plan: &Plan, reference: &str, stored: &Value) -> Vec<Difference> {
        let record = plan
            .records
            .iter()
            .find(|record| record.reference == reference)
            .expect("no such record in the plan");
        let mut stored = stored.clone();
        stored["handle"] = json!(record.handle);
        plan.differences(record, &stored)
    }

    /// A marriage as a register gives it: the act, the couple and their four parents.
    fn marriage() -> CreateRecordsInput {
        records(json!([
            {"ref": "couple", "type": "family", "father": "@groom", "mother": "@bride",
             "events": ["@wedding"]},
            {"ref": "groom-parents", "type": "family", "father": "@groom-father",
             "mother": "@groom-mother", "children": ["@groom"]},
            {"ref": "bride-parents", "type": "family", "father": "@bride-father",
             "mother": "@bride-mother", "children": ["@bride"]},
            {"ref": "groom", "type": "person", "first_name": "Anselme", "surname": "Verdier",
             "gender": 1, "events": ["@groom-birth", {"event": "@wedding", "role": "Groom"}]},
            {"ref": "bride", "type": "person", "first_name": "Odile", "surname": "Marchetti",
             "gender": 0, "events": ["@bride-birth"]},
            {"ref": "groom-father", "type": "person", "first_name": "Basile",
             "surname": "Verdier", "gender": 1},
            {"ref": "groom-mother", "type": "person", "first_name": "Lucie",
             "surname": "Fontanel", "gender": 0},
            {"ref": "bride-father", "type": "person", "first_name": "Ignace",
             "surname": "Marchetti", "gender": 1},
            {"ref": "bride-mother", "type": "person", "first_name": "Colombe",
             "surname": "Rastoin", "gender": 0},
            {"ref": "wedding", "type": "event", "event_type": "Marriage",
             "date": [14, 2, 1845], "place": "@church", "citations": ["@act"]},
            {"ref": "groom-birth", "type": "event", "event_type": "Birth",
             "date": [3, 5, 1820], "citations": ["@act"]},
            {"ref": "bride-birth", "type": "event", "event_type": "Birth",
             "date": [0, 0, 1823], "citations": ["@act"]},
            {"ref": "act", "type": "citation", "source": "@register", "page": "f. 12"},
            {"ref": "church", "type": "place", "title": "Saint-Aubin", "place_type": "Parish"},
            {"ref": "register", "type": "source", "title": "Marriages 1840-1850"},
        ]))
    }

    #[test]
    fn derived_handles_are_stable_and_fit_gramps() {
        let first = derive_handle(KEY, Kind::Person, "groom");
        assert_eq!(first, derive_handle(KEY, Kind::Person, "groom"));
        assert_eq!(first.len(), HANDLE_LENGTH);
        assert!(is_valid_handle(&first));
        assert!(first.bytes().all(|byte| byte.is_ascii_hexdigit()));
    }

    #[test]
    fn derived_handles_differ_by_key_type_and_ref() {
        let all = vec![
            derive_handle(KEY, Kind::Person, "groom"),
            derive_handle("another key", Kind::Person, "groom"),
            derive_handle(KEY, Kind::Event, "groom"),
            derive_handle(KEY, Kind::Person, "bride"),
            // The same bytes split differently between the three parts.
            derive_handle("ab", Kind::Person, "c"),
            derive_handle("a", Kind::Person, "bc"),
        ];
        let distinct: std::collections::HashSet<&String> = all.iter().collect();
        assert_eq!(distinct.len(), all.len(), "got: {all:?}");
    }

    #[test]
    fn a_marriage_is_planned_with_dependencies_first() {
        let plan = plan(&marriage());
        assert_eq!(plan.records.len(), 15);
        assert!(plan.attach.is_empty());

        let position = |reference: &str| {
            plan.records
                .iter()
                .position(|record| record.reference == reference)
                .expect("no such record in the plan")
        };
        for (before, after) in [
            ("groom", "couple"),
            ("bride", "couple"),
            ("wedding", "couple"),
            ("groom-father", "groom-parents"),
            ("groom", "groom-parents"),
            ("bride-mother", "bride-parents"),
            ("groom-birth", "groom"),
            ("church", "wedding"),
            ("act", "wedding"),
            ("register", "act"),
        ] {
            assert!(
                position(before) < position(after),
                "{before} must be sent before {after}"
            );
        }
    }

    #[test]
    fn records_already_in_order_keep_their_order() {
        let input = records(json!([
            {"ref": "register", "type": "source", "title": "Marriages"},
            {"ref": "act", "type": "citation", "source": "@register"},
            {"ref": "child", "type": "person"},
            {"ref": "parents", "type": "family", "children": ["@child"]},
        ]));
        let order: Vec<String> = plan(&input)
            .records
            .into_iter()
            .map(|record| record.reference)
            .collect();
        assert_eq!(order, ["register", "act", "child", "parents"]);
    }

    #[test]
    fn objects_carry_the_derived_handles_of_what_they_link_to() {
        let plan = plan(&marriage());

        let couple = object(&plan, "couple");
        assert_eq!(couple["_class"], "Family");
        assert_eq!(couple["handle"], handle(Kind::Family, "couple"));
        assert_eq!(couple["father_handle"], handle(Kind::Person, "groom"));
        assert_eq!(couple["mother_handle"], handle(Kind::Person, "bride"));
        assert_eq!(
            couple["event_ref_list"],
            json!([{"ref": handle(Kind::Event, "wedding"), "role": "Family"}])
        );

        assert_eq!(
            object(&plan, "groom-parents")["child_ref_list"],
            json!([{"ref": handle(Kind::Person, "groom")}])
        );

        let wedding = object(&plan, "wedding");
        assert_eq!(wedding["type"], "Marriage");
        assert_eq!(wedding["date"], json!({"dateval": [14, 2, 1845, false]}));
        assert_eq!(wedding["place"], handle(Kind::Place, "church"));
        assert_eq!(
            wedding["citation_list"],
            json!([handle(Kind::Citation, "act")])
        );

        let act = object(&plan, "act");
        assert_eq!(act["source_handle"], handle(Kind::Source, "register"));
        assert_eq!(act["page"], "f. 12");

        let church = object(&plan, "church");
        assert_eq!(church["title"], "Saint-Aubin");
        assert_eq!(church["name"], json!({"value": "Saint-Aubin"}));
        assert_eq!(church["place_type"], "Parish");

        let groom = object(&plan, "groom");
        assert_eq!(
            groom["primary_name"],
            json!({
                "first_name": "Anselme",
                "surname_list": [{"surname": "Verdier"}],
                "type": "Birth Name",
            })
        );
        assert_eq!(groom["gender"], 1);
    }

    #[test]
    fn birth_and_death_indexes_point_at_the_primary_events() {
        let input = records(json!([
            {"ref": "witnessed", "type": "event", "event_type": "Death"},
            {"ref": "baptism", "type": "event", "event_type": "Baptism"},
            {"ref": "birth", "type": "event", "event_type": "Birth"},
            {"ref": "second-birth", "type": "event", "event_type": "Birth"},
            {"ref": "death", "type": "event", "event_type": "Death"},
            {"ref": "person", "type": "person", "events": [
                {"event": "@witnessed", "role": "Witness"},
                "@baptism",
                "@birth",
                "@second-birth",
                "@death",
            ]},
            {"ref": "bystander", "type": "person", "events": [
                {"event": "@birth", "role": "Witness"},
            ]},
        ]));
        let plan = plan(&input);

        let person = object(&plan, "person");
        assert_eq!(person["birth_ref_index"], 2);
        assert_eq!(person["death_ref_index"], 4);

        // No primary birth or death: the fields are left to Gramps Web's default (-1).
        let bystander = object(&plan, "bystander");
        assert!(bystander.get("birth_ref_index").is_none());
        assert!(bystander.get("death_ref_index").is_none());
    }

    #[test]
    fn indexes_use_the_type_of_events_already_in_the_tree() {
        let input = records(json!([
            {"ref": "person", "type": "person", "events": ["EXISTINGDEATH", "EXISTINGBIRTH"]},
        ]));
        let mut known = Known::default();
        known.insert(Kind::Event, "EXISTINGDEATH", Some("Death".to_string()));
        known.insert(Kind::Event, "EXISTINGBIRTH", Some("Birth".to_string()));

        let plan = plan_with(&input, &known).expect("the input should be valid");
        let person = object(&plan, "person");
        assert_eq!(person["birth_ref_index"], 1);
        assert_eq!(person["death_ref_index"], 0);
        assert_eq!(
            person["event_ref_list"],
            json!([
                {"ref": "EXISTINGDEATH", "role": "Primary"},
                {"ref": "EXISTINGBIRTH", "role": "Primary"},
            ])
        );
    }

    #[test]
    fn existing_handles_are_listed_for_lookup_with_their_type() {
        let input = input(json!({
            "idempotency_key": KEY,
            "records": [
                {"ref": "act", "type": "citation", "source": "SOURCE1"},
                {"ref": "death", "type": "event", "event_type": "Death", "place": "PLACE1",
                 "citations": ["@act"]},
            ],
            "attach": [
                {"to": "PERSON1", "type": "person", "events": ["@death"], "notes": ["NOTE1"]},
            ],
        }));
        let draft = Draft::new(&input);
        assert!(draft.problems().is_empty(), "got: {:?}", draft.problems());
        let wanted: Vec<(Kind, &str)> = draft
            .references()
            .iter()
            .map(|reference| (reference.kind, reference.handle.as_str()))
            .collect();
        assert_eq!(
            wanted,
            [
                (Kind::Source, "SOURCE1"),
                (Kind::Place, "PLACE1"),
                (Kind::Person, "PERSON1"),
                (Kind::Note, "NOTE1"),
            ]
        );
    }

    #[test]
    fn handles_missing_from_the_tree_are_all_reported() {
        let input = input(json!({
            "idempotency_key": KEY,
            "records": [
                {"ref": "act", "type": "citation", "source": "SOURCE1"},
                {"ref": "death", "type": "event", "event_type": "Death", "place": "PLACE1"},
            ],
            "attach": [{"to": "PERSON1", "type": "person", "events": ["@death"]}],
        }));
        let mut known = Known::default();
        known.insert(Kind::Place, "PLACE1", None);
        // A person with the handle given for the source does not make it a source.
        known.insert(Kind::Person, "SOURCE1", None);

        let problems = plan_with(&input, &known).expect_err("the input should be refused");
        assert_eq!(
            problems,
            [
                "records[0] (\"act\"): source: no source with handle \"SOURCE1\" in the tree",
                "attach[0]: to: no person with handle \"PERSON1\" in the tree",
            ]
        );
    }

    #[test]
    fn every_problem_of_the_input_is_reported_at_once() {
        let input = input(json!({
            "idempotency_key": " ",
            "records": [
                {"ref": "register", "type": "source"},
                {"ref": "register", "type": "source", "title": "Twice"},
                {"ref": "@act", "type": "citation", "source": "@register"},
                {"ref": "act", "type": "citation", "source": "@nowhere", "first_name": "Odile"},
                {"ref": "birth", "type": "event", "date": [31, 2, 1820], "place": "@register"},
                {"ref": "person", "type": "person", "gender": 7, "events": ["not a handle!"]},
                {"ref": "note", "type": "note", "text": "", "notes": ["@note"]},
            ],
            "attach": [{"to": "@person", "type": "person", "citations": ["@act"]}],
        }));
        let problems = problems(&input);
        let expected = [
            "`idempotency_key` is empty",
            "records[1]: `ref` \"register\" is already used by records[0]",
            "records[2]: `ref` \"@act\" must be a name",
            "records[0] (\"register\"): `title` is required",
            "records[3] (\"act\"): `first_name` does not apply to a citation",
            "records[3] (\"act\"): source: no record with ref \"nowhere\" in this call",
            "records[4] (\"birth\"): `event_type` is required",
            "records[4] (\"birth\"): `date` [31, 2, 1820]: month 2 of 1820 has no day 31",
            "records[4] (\"birth\"): place: \"@register\" is a source, expected a place",
            "records[5] (\"person\"): `gender` must be 0",
            "records[5] (\"person\"): events: \"not a handle!\" is neither \"@ref\" nor a handle",
            "records[6] (\"note\"): `notes` does not apply to a note",
            "records[6] (\"note\"): `text` is required",
            "attach[0]: `to` must be the handle of an object already in the tree",
        ];
        for start in expected {
            assert!(
                problems.iter().any(|problem| problem.starts_with(start)),
                "missing problem \"{start}\" in: {problems:#?}"
            );
        }
        assert_eq!(problems.len(), expected.len(), "got: {problems:#?}");
    }

    #[test]
    fn the_same_person_twice_in_a_family_is_refused() {
        let input = records(json!([
            {"ref": "one", "type": "person"},
            {"ref": "two", "type": "person"},
            {"ref": "couple", "type": "family", "father": "@one", "mother": "@one"},
            {"ref": "siblings", "type": "family", "children": ["@one", "@two", "@one"]},
            {"ref": "own-child", "type": "family", "mother": "@two", "children": ["@two"]},
        ]));
        assert_eq!(
            problems(&input),
            [
                "records[2] (\"couple\"): `father` and `mother` are the same person",
                "records[3] (\"siblings\"): children: \"@one\" is listed twice",
                "records[4] (\"own-child\"): the mother is also listed in `children`",
            ]
        );
    }

    /// The same person once by ref and once by the handle that ref derives to.
    #[test]
    fn the_same_person_by_ref_and_by_handle_is_still_the_same() {
        let one = handle(Kind::Person, "one");
        let input = records(json!([
            {"ref": "one", "type": "person"},
            {"ref": "couple", "type": "family", "father": "@one", "mother": one},
        ]));
        let mut known = Known::default();
        known.insert(Kind::Person, &one, None);
        let problems = plan_with(&input, &known).expect_err("the input should be refused");
        assert_eq!(
            problems,
            ["records[1] (\"couple\"): `father` and `mother` are the same person"]
        );
    }

    #[test]
    fn duplicate_links_are_refused() {
        let input = records(json!([
            {"ref": "act", "type": "citation", "source": "SOURCE1"},
            {"ref": "birth", "type": "event", "event_type": "Birth",
             "citations": ["@act", "@act"]},
            {"ref": "person", "type": "person", "events": [
                "@birth",
                {"event": "@birth", "role": "Primary"},
                {"event": "@birth", "role": "Witness"},
            ]},
        ]));
        let mut known = Known::default();
        known.insert(Kind::Source, "SOURCE1", None);
        let problems = plan_with(&input, &known).expect_err("the input should be refused");
        assert_eq!(
            problems,
            [
                "records[1] (\"birth\"): citations: \"@act\" is listed twice",
                "records[2] (\"person\"): events: \"@birth\" is listed twice with the role \
                 \"Primary\"",
            ]
        );
    }

    #[test]
    fn a_cycle_between_places_is_refused() {
        let input = records(json!([
            {"ref": "parish", "type": "place", "title": "Parish", "enclosed_by": "@town"},
            {"ref": "town", "type": "place", "title": "Town", "enclosed_by": "@county"},
            {"ref": "county", "type": "place", "title": "County", "enclosed_by": "@parish"},
            {"ref": "hamlet", "type": "place", "title": "Hamlet", "enclosed_by": "@parish"},
            {"ref": "elsewhere", "type": "place", "title": "Elsewhere"},
            {"ref": "island", "type": "place", "title": "Island", "enclosed_by": "@island"},
        ]));
        assert_eq!(
            problems(&input),
            [
                "these records link to each other in a cycle, or to a record that does: \
                 \"@parish\", \"@town\", \"@county\", \"@hamlet\", \"@island\""
            ]
        );
    }

    #[test]
    fn dependency_order_places_each_node_after_what_it_links_to() {
        assert_eq!(
            dependency_order(&[vec![2], vec![], vec![1], vec![0, 1]]),
            Ok(vec![1, 2, 0, 3])
        );
        assert_eq!(dependency_order(&[]), Ok(vec![]));
        assert_eq!(
            dependency_order(&[vec![1], vec![0], vec![]]),
            Err(vec![0, 1])
        );
    }

    #[test]
    fn dates_are_validated() {
        let valid = [
            [14, 2, 1845],
            [0, 0, 1845],
            [0, 2, 1845],
            [29, 2, 1844],
            // A leap year in the Julian calendar only.
            [29, 2, 1700],
            [31, 12, 9999],
            [1, 1, -44],
        ];
        for date in valid {
            assert_eq!(
                build_date(Some(date), None),
                Ok(Some(json!({"dateval": [date[0], date[1], date[2], false]}))),
                "{date:?} should be accepted"
            );
        }
        let invalid = [
            [0, 0, 0],
            [14, 2, 0],
            [14, 0, 1845],
            [29, 2, 1845],
            [31, 4, 1845],
            [32, 1, 1845],
            [-1, 1, 1845],
            [1, 13, 1845],
            [1, -1, 1845],
            [1, 1, 10000],
        ];
        for date in invalid {
            let problem = build_date(Some(date), None).expect_err("should be refused");
            assert!(problem.starts_with("`date` ["), "{date:?} gave: {problem}");
        }
    }

    #[test]
    fn a_text_date_is_marked_text_only_so_that_gramps_displays_it() {
        assert_eq!(
            build_date(None, Some("around Easter 1845")),
            Ok(Some(json!({"modifier": 6, "text": "around Easter 1845"})))
        );
        assert_eq!(build_date(None, None), Ok(None));
        assert!(build_date(None, Some("  ")).is_err());
        assert!(build_date(Some([1, 1, 1845]), Some("1845")).is_err());
    }

    #[test]
    fn limits_are_enforced() {
        let many: Vec<Value> = (0..=MAX_RECORDS)
            .map(|n| json!({"ref": format!("n{n}"), "type": "note", "text": "x"}))
            .collect();
        let too_many = problems(&records(Value::Array(many)));
        assert_eq!(too_many.len(), 1, "got: {too_many:?}");
        assert!(
            too_many[0].contains("the limit is 100"),
            "got: {too_many:?}"
        );

        let empty = input(json!({"idempotency_key": KEY}));
        assert_eq!(
            problems(&empty),
            ["nothing to do: `records` and `attach` are both empty"]
        );

        let long_key = input(json!({
            "idempotency_key": "k".repeat(MAX_KEY_LENGTH + 1),
            "records": [{"ref": "n", "type": "note", "text": "x"}],
        }));
        assert!(problems(&long_key)[0].starts_with("`idempotency_key` is longer"));
    }

    #[test]
    fn unknown_fields_and_types_are_refused_when_the_input_is_parsed() {
        let unknown_field: Result<CreateRecordsInput, _> = serde_json::from_value(json!({
            "idempotency_key": KEY,
            "records": [{"ref": "p", "type": "person", "nickname": "Dilou"}],
        }));
        let message = unknown_field.expect_err("should be refused").to_string();
        assert!(message.contains("nickname"), "got: {message}");

        let unknown_type: Result<CreateRecordsInput, _> = serde_json::from_value(json!({
            "idempotency_key": KEY,
            "records": [{"ref": "t", "type": "tag"}],
        }));
        let message = unknown_type.expect_err("should be refused").to_string();
        assert!(message.contains("tag"), "got: {message}");
    }

    #[test]
    fn attach_is_planned_with_the_handles_of_new_and_existing_objects() {
        let input = input(json!({
            "idempotency_key": KEY,
            "records": [
                {"ref": "death", "type": "event", "event_type": "Death"},
                {"ref": "child", "type": "person"},
            ],
            "attach": [
                {"to": "PERSON1", "type": "person", "events": ["@death"],
                 "citations": ["CITATION1"], "notes": ["NOTE1"]},
                {"to": "FAMILY1", "type": "family", "children": ["@child"],
                 "events": [{"event": "EVENT1", "role": "Witness"}]},
            ],
        }));
        let mut known = Known::default();
        known.insert(Kind::Person, "PERSON1", None);
        known.insert(Kind::Family, "FAMILY1", None);
        known.insert(Kind::Citation, "CITATION1", None);
        known.insert(Kind::Note, "NOTE1", None);
        known.insert(Kind::Event, "EVENT1", Some("Marriage".to_string()));

        let plan = plan_with(&input, &known).expect("the input should be valid");
        assert_eq!(
            serde_json::to_value(&plan.attach).expect("the plan should serialize"),
            json!([
                {"to": "PERSON1", "type": "person", "links": [
                    {"event": handle(Kind::Event, "death"), "role": "Primary"},
                    {"citation": "CITATION1"},
                    {"note": "NOTE1"},
                ]},
                {"to": "FAMILY1", "type": "family", "links": [
                    {"child": handle(Kind::Person, "child")},
                    {"event": "EVENT1", "role": "Witness"},
                ]},
            ])
        );
    }

    #[test]
    fn attach_entries_are_validated() {
        let input = input(json!({
            "idempotency_key": KEY,
            "attach": [
                {"to": "NOTE1", "type": "note", "notes": ["NOTE2"]},
                {"to": "SOURCE1", "type": "source", "citations": ["CITATION1"]},
                {"to": "PERSON1", "type": "person"},
                {"to": "PERSON2", "type": "person", "notes": ["NOTE2"]},
                {"to": "PERSON2", "type": "person", "notes": ["NOTE3"]},
                {"to": "has space", "type": "event", "notes": ["NOTE2"]},
            ],
        }));
        let draft = Draft::new(&input);
        assert_eq!(
            draft.problems(),
            [
                "attach[0]: nothing can be attached to a note",
                "attach[1]: `citations` does not apply to a source (it takes: notes)",
                "attach[1]: no link to attach",
                "attach[2]: no link to attach",
                "attach[4]: the person \"PERSON2\" already has an entry: put all its links in \
                 one",
                "attach[5]: `to`: \"has space\" is not a handle (letters, digits, \"_\" and \
                 \"-\", at most 50)",
            ]
        );
    }

    fn person_attach(links: Vec<AttachLink>) -> PlannedAttach {
        PlannedAttach {
            to: "PERSON1".to_string(),
            kind: Kind::Person,
            links,
        }
    }

    #[test]
    fn apply_adds_only_the_links_that_are_missing() {
        let attach = person_attach(vec![
            AttachLink::Event {
                event: "DEATH".to_string(),
                role: "Primary".to_string(),
            },
            AttachLink::Event {
                event: "BIRTH".to_string(),
                role: "Primary".to_string(),
            },
            AttachLink::Citation {
                citation: "CITATION1".to_string(),
            },
            AttachLink::Note {
                note: "NOTE1".to_string(),
            },
        ]);
        // As Gramps Web returns a person: the event reference carries more than we set.
        let mut person = json!({
            "handle": "PERSON1",
            "gender": 1,
            "event_ref_list": [
                {"ref": "BIRTH", "role": "Primary", "private": false, "note_list": []},
            ],
            "citation_list": ["CITATION0"],
            "note_list": ["NOTE1"],
        });

        let applied = attach
            .apply(&mut person)
            .expect("the person should be usable");
        assert_eq!(
            applied.added,
            [attach.links[0].clone(), attach.links[2].clone()]
        );
        assert_eq!(
            applied.already_present,
            [attach.links[1].clone(), attach.links[3].clone()]
        );
        assert_eq!(
            person,
            json!({
                "handle": "PERSON1",
                "gender": 1,
                "event_ref_list": [
                    {"ref": "BIRTH", "role": "Primary", "private": false, "note_list": []},
                    {"ref": "DEATH", "role": "Primary"},
                ],
                "citation_list": ["CITATION0", "CITATION1"],
                "note_list": ["NOTE1"],
            })
        );

        // Applied again to its own result: nothing left to add.
        let again = attach
            .apply(&mut person)
            .expect("the person should be usable");
        assert!(again.added.is_empty());
        assert_eq!(again.already_present.len(), 4);
    }

    #[test]
    fn apply_treats_the_same_event_in_another_role_as_another_link() {
        let attach = person_attach(vec![AttachLink::Event {
            event: "WEDDING".to_string(),
            role: "Witness".to_string(),
        }]);
        let mut person = json!({"event_ref_list": [{"ref": "WEDDING", "role": "Primary"}]});
        let applied = attach
            .apply(&mut person)
            .expect("the person should be usable");
        assert_eq!(applied.added.len(), 1);
        assert_eq!(
            person["event_ref_list"].as_array().expect("a list").len(),
            2
        );
    }

    #[test]
    fn apply_adds_children_to_a_family_and_creates_missing_lists() {
        let attach = PlannedAttach {
            to: "FAMILY1".to_string(),
            kind: Kind::Family,
            links: vec![AttachLink::Child {
                child: "CHILD1".to_string(),
            }],
        };
        let mut family = json!({"handle": "FAMILY1"});
        attach
            .apply(&mut family)
            .expect("the family should be usable");
        assert_eq!(family["child_ref_list"], json!([{"ref": "CHILD1"}]));

        let mut broken = json!({"child_ref_list": "not a list"});
        assert!(attach.apply(&mut broken).is_err());
        assert!(attach.apply(&mut json!([])).is_err());
    }

    /// What Gramps Web returns for the groom of [`marriage`] once created, cut down to the
    /// shape that matters: the fields we set, completed with defaults and computed values.
    fn stored_groom() -> Value {
        json!({
            "handle": handle(Kind::Person, "groom"),
            "gramps_id": "I0001",
            "change": 1798282230,
            "gender": 1,
            "birth_ref_index": 0,
            "death_ref_index": -1,
            "family_list": [handle(Kind::Family, "couple")],
            "parent_family_list": [handle(Kind::Family, "groom-parents")],
            "event_ref_list": [
                {"ref": handle(Kind::Event, "groom-birth"), "role": "Primary",
                 "private": false, "attribute_list": [], "citation_list": [], "note_list": []},
                {"ref": handle(Kind::Event, "wedding"), "role": "Groom",
                 "private": false, "attribute_list": [], "citation_list": [], "note_list": []},
            ],
            "primary_name": {
                "first_name": "Anselme",
                "surname_list": [{"surname": "Verdier", "primary": true, "prefix": ""}],
                "type": "Birth Name",
                "call": "",
                "date": {"dateval": [0, 0, 0, false], "sortval": 0},
            },
            "citation_list": [],
            "note_list": [],
        })
    }

    #[test]
    fn an_object_as_gramps_stores_it_does_not_differ() {
        let plan = plan(&marriage());
        assert!(differences(&plan, "groom", &stored_groom()).is_empty());

        let stored_wedding = json!({
            "handle": handle(Kind::Event, "wedding"),
            "gramps_id": "E0000",
            "type": "Marriage",
            "description": "",
            "date": {"calendar": 0, "dateval": [14, 2, 1845, false], "modifier": 0,
                     "quality": 0, "sortval": 2394981, "text": "", "year": 1845},
            "place": handle(Kind::Place, "church"),
            "citation_list": [handle(Kind::Citation, "act")],
        });
        assert!(differences(&plan, "wedding", &stored_wedding).is_empty());
    }

    #[test]
    fn links_added_since_and_recomputed_indexes_are_not_differences() {
        let plan = plan(&marriage());
        let mut stored = stored_groom();
        // A death attached later: one more event reference, and Gramps Web's own index.
        stored["event_ref_list"]
            .as_array_mut()
            .expect("a list")
            .insert(0, json!({"ref": "LATERDEATH", "role": "Primary"}));
        stored["birth_ref_index"] = json!(1);
        stored["death_ref_index"] = json!(0);
        stored["citation_list"] = json!(["LATERCITATION"]);
        assert!(differences(&plan, "groom", &stored).is_empty());
    }

    #[test]
    fn changed_fields_and_missing_links_are_reported_by_path() {
        let plan = plan(&marriage());
        let mut stored = stored_groom();
        stored["gender"] = json!(0);
        stored["primary_name"]["first_name"] = json!("Anselm");
        stored["primary_name"]["surname_list"][0]["surname"] = json!("Verdié");
        stored["event_ref_list"][1]["role"] = json!("Witness");

        assert_eq!(
            differences(&plan, "groom", &stored),
            [
                Difference {
                    field: "event_ref_list".to_string(),
                    expected: json!({"ref": handle(Kind::Event, "wedding"), "role": "Groom"}),
                    found: Value::Null,
                },
                // The wedding is a record of the call: as a witness, it is a link the
                // call does not give.
                Difference {
                    field: "event_ref_list".to_string(),
                    expected: Value::Null,
                    found: stored["event_ref_list"][1].clone(),
                },
                Difference {
                    field: "gender".to_string(),
                    expected: json!(1),
                    found: json!(0),
                },
                Difference {
                    field: "primary_name.first_name".to_string(),
                    expected: json!("Anselme"),
                    found: json!("Anselm"),
                },
                Difference {
                    field: "primary_name.surname_list[0].surname".to_string(),
                    expected: json!("Verdier"),
                    found: json!("Verdié"),
                },
            ]
        );
    }

    #[test]
    fn a_list_of_another_length_and_a_missing_field_are_differences() {
        let expected = json!({
            "primary_name": {"surname_list": [{"surname": "Verdier"}]},
            "date": {"dateval": [14, 2, 1845, false]},
            "page": "f. 12",
        });
        let stored = json!({
            "primary_name": {"surname_list": []},
            "date": {"dateval": [14, 2, 1846, false]},
        });
        let mut found = Vec::new();
        compare(&expected, &stored, "", &[], &mut found);
        let mut fields: Vec<String> = found
            .into_iter()
            .map(|difference| difference.field)
            .collect();
        fields.sort();
        assert_eq!(
            fields,
            ["date.dateval[2]", "page", "primary_name.surname_list"]
        );
    }

    /// One record of each type with nothing but what is required, and what Gramps Web
    /// stores for it (gramps-web-api 3.23 to 3.27).
    fn bare_records() -> (Plan, Vec<(&'static str, Value)>) {
        let plan = plan(&records(json!([
            {"ref": "source", "type": "source", "title": "Marriages 1840-1850"},
            {"ref": "citation", "type": "citation", "source": "@source"},
            {"ref": "place", "type": "place", "title": "Saint-Aubin"},
            {"ref": "event", "type": "event", "event_type": "Birth"},
            {"ref": "person", "type": "person"},
            {"ref": "family", "type": "family"},
            {"ref": "note", "type": "note", "text": "Blacksmith."},
        ])));
        let empty_date = json!({"calendar": 0, "dateval": [0, 0, 0, false], "format": null,
            "modifier": 0, "newyear": 0, "quality": 0, "sortval": 0, "text": "", "year": 0});
        let stored = vec![
            (
                "source",
                json!({"title": "Marriages 1840-1850", "author": "", "pubinfo": "",
                    "note_list": []}),
            ),
            (
                "citation",
                json!({"source_handle": handle(Kind::Source, "source"), "page": "",
                    "note_list": []}),
            ),
            (
                "place",
                json!({"title": "Saint-Aubin", "name": {"value": "Saint-Aubin", "lang": ""},
                    "place_type": "Unknown", "placeref_list": [], "citation_list": [],
                    "note_list": []}),
            ),
            (
                "event",
                json!({"type": "Birth", "description": "", "date": empty_date, "place": "",
                    "citation_list": [], "note_list": []}),
            ),
            (
                "person",
                json!({"gender": 2, "primary_name": {"first_name": "", "surname_list": [],
                    "type": "Birth Name"}, "event_ref_list": [], "citation_list": [],
                    "note_list": []}),
            ),
            (
                "family",
                json!({"father_handle": "", "mother_handle": "", "child_ref_list": [],
                    "event_ref_list": [], "citation_list": [], "note_list": []}),
            ),
            (
                "note",
                json!({"text": {"string": "Blacksmith."}, "type": "General"}),
            ),
        ];
        (plan, stored)
    }

    #[test]
    fn what_a_record_leaves_out_is_empty_in_the_tree_by_default() {
        let (plan, stored) = bare_records();
        for (reference, stored) in &stored {
            assert_eq!(
                differences(&plan, reference, stored),
                [],
                "the bare {reference} should be what Gramps Web stores for it"
            );
        }
    }

    /// The same key with less content: each field the second call drops is reported.
    #[test]
    fn a_field_left_out_that_the_tree_holds_is_a_difference() {
        let (plan, stored) = bare_records();
        let filled = [
            ("source", "author", json!("Parish of Saint-Aubin")),
            ("source", "pubinfo", json!("Manuscript")),
            ("place", "place_type", json!("Parish")),
            ("event", "description", json!("Born at home")),
            (
                "event",
                "date",
                json!({"dateval": [3, 5, 1820, false], "text": ""}),
            ),
            (
                "event",
                "date",
                json!({"dateval": [0, 0, 0, false], "text": "about 1823"}),
            ),
            ("event", "place", json!("PLACE1")),
            ("person", "gender", json!(0)),
            ("family", "father_handle", json!("PERSON1")),
            ("family", "mother_handle", json!("PERSON2")),
        ];
        for (reference, field, value) in filled {
            let mut stored = stored
                .iter()
                .find(|(name, _)| *name == reference)
                .expect("a stored object")
                .1
                .clone();
            stored[field] = value.clone();
            assert_eq!(
                differences(&plan, reference, &stored),
                [Difference {
                    field: field.to_string(),
                    expected: Value::Null,
                    found: value,
                }],
                "`{field}` of the {reference}"
            );
        }

        let mut named = stored[4].1.clone();
        named["primary_name"]["first_name"] = json!("Odile");
        named["primary_name"]["surname_list"] = json!([{"surname": "Marchetti"}]);
        let fields: Vec<String> = differences(&plan, "person", &named)
            .into_iter()
            .map(|difference| difference.field)
            .collect();
        assert_eq!(
            fields,
            ["primary_name.first_name", "primary_name.surname_list"]
        );
    }

    /// A link to another record of the call can only come from this key: held by an
    /// object whose record does not give it, it is what an earlier call said and this one
    /// does not. A link to anything else may have been added since, and is left alone.
    #[test]
    fn a_link_to_a_record_of_the_call_that_its_record_does_not_give_is_a_difference() {
        let plan = plan(&records(json!([
            {"ref": "birth", "type": "event", "event_type": "Birth"},
            {"ref": "transcript", "type": "note", "text": "Born at home."},
            {"ref": "child", "type": "person", "first_name": "Odile"},
        ])));
        let birth = json!({"ref": handle(Kind::Event, "birth"), "role": "Primary"});
        let stored = json!({
            "gender": 2,
            "primary_name": {"first_name": "Odile", "surname_list": [], "type": "Birth Name"},
            "event_ref_list": [birth, {"ref": "LATERDEATH", "role": "Primary"}],
            "citation_list": ["LATERCITATION"],
            "note_list": [handle(Kind::Note, "transcript"), "LATERNOTE"],
        });
        assert_eq!(
            differences(&plan, "child", &stored),
            [
                Difference {
                    field: "event_ref_list".to_string(),
                    expected: Value::Null,
                    found: birth,
                },
                Difference {
                    field: "note_list".to_string(),
                    expected: Value::Null,
                    found: json!(handle(Kind::Note, "transcript")),
                },
            ]
        );
    }

    /// Gramps stores a type under its own name for it, which is not always the name it
    /// shows: the call that created the event must still recognise it.
    #[test]
    fn an_event_type_stored_under_another_name_is_not_a_difference() {
        let plan = plan(&records(json!([
            {"ref": "ceremony", "type": "event", "event_type": "Bat Mitzvah"},
        ])));
        let mut stored = json!({"type": "Bas Mitzvah", "description": "", "place": ""});
        assert_eq!(differences(&plan, "ceremony", &stored), []);

        stored["type"] = json!("Bar Mitzvah");
        assert_eq!(
            differences(&plan, "ceremony", &stored),
            [Difference {
                field: "type".to_string(),
                expected: json!("Bat Mitzvah"),
                found: json!("Bar Mitzvah"),
            }]
        );
    }

    #[test]
    fn a_parent_cannot_be_attached_as_a_child_of_their_own_family() {
        let input = input(json!({
            "idempotency_key": KEY,
            "records": [{"ref": "child", "type": "person", "first_name": "Odile"}],
            "attach": [
                {"to": "FAMILY1", "type": "family", "children": ["FATHER1", "@child", "MOTHER1"]},
                {"to": "FAMILY2", "type": "family", "children": ["FATHER1"]},
            ],
        }));
        let mut known = Known::default();
        for person in ["FATHER1", "MOTHER1"] {
            known.insert(Kind::Person, person, None);
        }
        known.insert(Kind::Family, "FAMILY1", None);
        known.insert(Kind::Family, "FAMILY2", None);
        known.set_parents("FAMILY1", Some("FATHER1"), Some("MOTHER1"));
        // As Gramps Web returns a family without parents.
        known.set_parents("FAMILY2", Some(""), None);

        assert_eq!(
            plan_with(&input, &known).expect_err("the input should be refused"),
            [
                "attach[0]: children: \"FATHER1\" is the father of this family",
                "attach[0]: children: \"MOTHER1\" is the mother of this family",
            ]
        );
    }

    #[test]
    fn attach_cannot_target_a_record_of_the_same_call() {
        let problems = problems(&input(json!({
            "idempotency_key": KEY,
            "records": [
                {"ref": "child", "type": "person", "first_name": "Odile"},
                {"ref": "transcript", "type": "note", "text": "Born at home."},
            ],
            "attach": [
                {"to": handle(Kind::Person, "child"), "type": "person", "notes": ["@transcript"]},
            ],
        })));
        assert_eq!(
            problems,
            [
                "attach[0]: `to` is the record \"@child\" of this call: a record takes its \
              links in its own fields"
            ]
        );
    }

    /// The links are counted before any of them is resolved: nothing of an oversized call
    /// is looked up in the tree.
    #[test]
    fn the_links_of_a_call_are_capped() {
        let events: Vec<String> = (0..=MAX_LINKS).map(|n| format!("EVENT{n}")).collect();
        let draft_input = input(json!({
            "idempotency_key": KEY,
            "records": [{"ref": "busy", "type": "person", "events": events}],
        }));
        let draft = Draft::new(&draft_input);
        assert!(draft.references().is_empty());
        assert_eq!(
            draft.problems(),
            [
                "the call holds 501 links, the limit is 500: split the work into several \
              calls, each with its own idempotency_key"
            ]
        );

        let events: Vec<String> = (0..MAX_LINKS - 1).map(|n| format!("EVENT{n}")).collect();
        let at_the_limit = input(json!({
            "idempotency_key": KEY,
            "records": [{"ref": "busy", "type": "person", "events": events}],
            "attach": [{"to": "PERSON1", "type": "person", "notes": ["NOTE1"]}],
        }));
        let draft = Draft::new(&at_the_limit);
        assert!(draft.problems().is_empty(), "got: {:?}", draft.problems());
        assert_eq!(draft.references().len(), MAX_LINKS + 1);
    }

    /// A misspelt field of an event link is refused, and named: dropped, it would record a
    /// witness as the principal of the event.
    #[test]
    fn an_event_link_refuses_a_field_it_does_not_know() {
        let parse = |events: Value| {
            serde_json::from_value::<CreateRecordsInput>(json!({
                "idempotency_key": KEY,
                "records": [{"ref": "p", "type": "person", "events": events}],
            }))
        };
        let message = parse(json!([{"event": "@wedding", "rol": "Witness"}]))
            .expect_err("should be refused")
            .to_string();
        assert!(message.contains("unknown field `rol`"), "got: {message}");

        let message = parse(json!([{"role": "Witness"}]))
            .expect_err("should be refused")
            .to_string();
        assert!(message.contains("missing field `event`"), "got: {message}");

        let message = parse(json!([12]))
            .expect_err("should be refused")
            .to_string();
        assert!(message.contains("a link to an event"), "got: {message}");

        let parsed = parse(json!(["@birth", {"event": "@wedding", "role": "Witness"},
            {"event": "@burial"}, {"event": "@census", "role": null}]))
        .expect("the valid forms should parse");
        let events = parsed.records[0].events.as_ref().expect("some events");
        assert!(matches!(&events[0], EventLink::Plain(link) if link == "@birth"));
        assert!(matches!(&events[1],
            EventLink::WithRole { event, role: Some(role) } if event == "@wedding" && role == "Witness"));
        assert!(matches!(&events[2], EventLink::WithRole { role: None, .. }));
        assert!(matches!(&events[3], EventLink::WithRole { role: None, .. }));
    }
}
