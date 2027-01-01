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

//! The checks themselves: pure functions from an [`Index`] to findings. No HTTP here, so
//! each one is tested below against a broken tree and a sound one.
//!
//! The suggested fixes name the order of calls that Gramps Web accepts. That order
//! matters: `PUT /api/families/` rewrites the back-links of the people it names, and
//! refuses (400) or duplicates them when they are already out of step, while
//! `PUT /api/people/` stores `family_list`/`parent_family_list` as sent.

use std::collections::{BTreeMap, HashSet};

use serde::Serialize;

use super::model::{Base, EventType, Index, Kind, NOTE_TAGS};

#[derive(
    Clone,
    Copy,
    Debug,
    PartialEq,
    Eq,
    Hash,
    PartialOrd,
    Ord,
    Serialize,
    strum::EnumString,
    strum::IntoStaticStr,
)]
#[serde(rename_all = "snake_case")]
#[strum(serialize_all = "snake_case")]
pub enum Check {
    FamilyBacklinks,
    NotAFamily,
    MissingReference,
    SameFatherAndMother,
    ChildListedTwice,
    ChildIsParent,
    FamilyListedTwice,
    DuplicateFamilies,
    DuplicateEventRefs,
    BirthDeathIndex,
    DuplicateSources,
    DuplicateMedia,
    EmptyObjects,
    UnusedObjects,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Severity {
    /// The graph is inconsistent: a chart or a report can fail on it.
    Error,
    /// Consistent, but almost certainly a mistake.
    Warning,
    /// Leftovers.
    Info,
}

impl Check {
    /// Every check, most severe first: the order of a report.
    pub const ALL: [Check; 14] = [
        Check::FamilyBacklinks,
        Check::NotAFamily,
        Check::MissingReference,
        Check::SameFatherAndMother,
        Check::ChildListedTwice,
        Check::ChildIsParent,
        Check::FamilyListedTwice,
        Check::DuplicateFamilies,
        Check::DuplicateEventRefs,
        Check::BirthDeathIndex,
        Check::DuplicateSources,
        Check::DuplicateMedia,
        Check::EmptyObjects,
        Check::UnusedObjects,
    ];

    pub fn name(self) -> &'static str {
        self.into()
    }

    pub fn severity(self) -> Severity {
        match self {
            Self::FamilyBacklinks
            | Self::NotAFamily
            | Self::MissingReference
            | Self::SameFatherAndMother
            | Self::ChildListedTwice
            | Self::ChildIsParent => Severity::Error,
            Self::FamilyListedTwice
            | Self::DuplicateFamilies
            | Self::DuplicateEventRefs
            | Self::BirthDeathIndex
            | Self::DuplicateSources
            | Self::DuplicateMedia => Severity::Warning,
            Self::EmptyObjects | Self::UnusedObjects => Severity::Info,
        }
    }

    /// The object types a check must have read in full. "Nobody uses this event" or
    /// "this note does not exist" can only be said once every type that could prove the
    /// contrary was read.
    pub fn needs(self) -> &'static [Kind] {
        match self {
            Self::FamilyBacklinks
            | Self::NotAFamily
            | Self::SameFatherAndMother
            | Self::ChildListedTwice
            | Self::ChildIsParent
            | Self::FamilyListedTwice
            | Self::DuplicateFamilies => &[Kind::Person, Kind::Family],
            Self::DuplicateEventRefs | Self::BirthDeathIndex => &[Kind::Person, Kind::Event],
            Self::MissingReference | Self::EmptyObjects | Self::UnusedObjects => &Kind::ALL,
            Self::DuplicateSources => &[Kind::Source],
            Self::DuplicateMedia => &[Kind::Media],
        }
    }

    pub fn run(self, index: &Index) -> Vec<Finding> {
        match self {
            Self::FamilyBacklinks => family_backlinks(index),
            Self::NotAFamily => not_a_family(index),
            Self::MissingReference => missing_reference(index),
            Self::SameFatherAndMother => same_father_and_mother(index),
            Self::ChildListedTwice => child_listed_twice(index),
            Self::ChildIsParent => child_is_parent(index),
            Self::FamilyListedTwice => family_listed_twice(index),
            Self::DuplicateFamilies => duplicate_families(index),
            Self::DuplicateEventRefs => duplicate_event_refs(index),
            Self::BirthDeathIndex => birth_death_index(index),
            Self::EmptyObjects => empty_objects(index),
            Self::UnusedObjects => unused_objects(index),
            Self::DuplicateSources => duplicate_sources(index),
            Self::DuplicateMedia => duplicate_media(index),
        }
    }
}

/// An object a finding is about.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct ObjectRef {
    #[serde(rename = "type")]
    pub kind: &'static str,
    pub handle: String,
    /// Absent for tags, which have none.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub gramps_id: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct Finding {
    pub check: Check,
    pub severity: Severity,
    pub message: String,
    /// The existing objects involved. A handle that points to nothing is in `message`.
    pub objects: Vec<ObjectRef>,
    pub fix: String,
}

fn object(kind: Kind, base: &Base) -> ObjectRef {
    ObjectRef {
        kind: kind.name(),
        handle: base.handle.clone(),
        gramps_id: (!base.gramps_id.is_empty()).then(|| base.gramps_id.clone()),
    }
}

/// "person I0001", or "tag `handle`" for what has no Gramps ID.
fn label(kind: Kind, base: &Base) -> String {
    if base.gramps_id.is_empty() {
        format!("{} `{}`", kind.name(), base.handle)
    } else {
        format!("{} {}", kind.name(), base.gramps_id)
    }
}

fn finding(check: Check, message: String, objects: Vec<ObjectRef>, fix: String) -> Finding {
    Finding {
        check,
        severity: check.severity(),
        message,
        objects,
        fix,
    }
}

/// The distinct values of `items`, in first-seen order.
fn distinct(items: &[String]) -> Vec<&str> {
    let mut seen = HashSet::new();
    items
        .iter()
        .map(String::as_str)
        .filter(|item| seen.insert(*item))
        .collect()
}

/// The values that appear more than once in `items`, with how many times.
fn repeated(items: &[String]) -> Vec<(&str, usize)> {
    let mut counts: BTreeMap<&str, usize> = BTreeMap::new();
    for item in items {
        *counts.entry(item.as_str()).or_default() += 1;
    }
    distinct(items)
        .into_iter()
        .filter_map(|item| {
            let n = counts[item];
            (n > 1).then_some((item, n))
        })
        .collect()
}

/// A person lists a family that does not list them back, and the reverse, as parent or as
/// child. A link whose other end does not exist at all is left to `not_a_family` and
/// `missing_reference`.
fn family_backlinks(index: &Index) -> Vec<Finding> {
    let check = Check::FamilyBacklinks;
    let mut out = Vec::new();
    for person in &index.tree.people {
        let handle = person.base.handle.as_str();
        let who = label(Kind::Person, &person.base);
        for family_handle in distinct(&person.family_list) {
            let Some(family) = index.family(family_handle) else {
                continue;
            };
            if family.father.as_deref() != Some(handle) && family.mother.as_deref() != Some(handle)
            {
                let fam = label(Kind::Family, &family.base);
                out.push(finding(
                    check,
                    format!(
                        "{who} lists {fam} in family_list, but the family does not have them \
                         as father or mother"
                    ),
                    vec![
                        object(Kind::Person, &person.base),
                        object(Kind::Family, &family.base),
                    ],
                    "update_person: send family_list without this family. If the person is a \
                     parent of it, then update_family with father_handle or mother_handle: the \
                     server adds the back-link itself, and lists the family twice if it is \
                     still there."
                        .to_string(),
                ));
            }
        }
        for family_handle in distinct(&person.parent_family_list) {
            let Some(family) = index.family(family_handle) else {
                continue;
            };
            if !family.children.iter().any(|child| child == handle) {
                let fam = label(Kind::Family, &family.base);
                out.push(finding(
                    check,
                    format!(
                        "{who} lists {fam} in parent_family_list, but the family's \
                         child_ref_list does not include them"
                    ),
                    vec![
                        object(Kind::Person, &person.base),
                        object(Kind::Family, &family.base),
                    ],
                    "If the person is a child of this family: update_family, child_ref_list \
                     with them added. If not: update_person, parent_family_list without it."
                        .to_string(),
                ));
            }
        }
    }
    for family in &index.tree.families {
        let handle = &family.base.handle;
        let fam = label(Kind::Family, &family.base);
        let mut parents = Vec::new();
        for (role, parent) in [("father", &family.father), ("mother", &family.mother)] {
            if let Some(parent) = parent {
                // The same person in both slots is one missing back-link, not two.
                if !parents.iter().any(|(_, seen)| seen == &parent) {
                    parents.push((role, parent));
                }
            }
        }
        for (role, parent) in parents {
            let Some(person) = index.person(parent) else {
                continue;
            };
            if !person.family_list.contains(handle) {
                let who = label(Kind::Person, &person.base);
                out.push(finding(
                    check,
                    format!(
                        "{fam} has {who} as {role}, but the person's family_list does not \
                         include the family"
                    ),
                    vec![
                        object(Kind::Family, &family.base),
                        object(Kind::Person, &person.base),
                    ],
                    "update_person: send family_list with this family added. Do this first \
                     even to remove or replace that parent: update_family answers 400 when \
                     it takes out a parent whose family_list lacks the family (its other \
                     changes pass)."
                        .to_string(),
                ));
            }
        }
        for child in distinct(&family.children) {
            let Some(person) = index.person(child) else {
                continue;
            };
            if !person.parent_family_list.contains(handle) {
                let who = label(Kind::Person, &person.base);
                out.push(finding(
                    check,
                    format!(
                        "{fam} lists {who} as a child, but the person's parent_family_list \
                         does not include the family"
                    ),
                    vec![
                        object(Kind::Family, &family.base),
                        object(Kind::Person, &person.base),
                    ],
                    "If the person is a child of this family: update_person, \
                     parent_family_list with the family added. If not: update_family, \
                     child_ref_list without them."
                        .to_string(),
                ));
            }
        }
    }
    out
}

/// A handle in `family_list` or `parent_family_list` that is not a family.
fn not_a_family(index: &Index) -> Vec<Finding> {
    let mut out = Vec::new();
    for person in &index.tree.people {
        for (field, list) in [
            ("family_list", &person.family_list),
            ("parent_family_list", &person.parent_family_list),
        ] {
            for handle in distinct(list) {
                if index.family(handle).is_some() {
                    continue;
                }
                let who = label(Kind::Person, &person.base);
                if handle.is_empty() {
                    out.push(finding(
                        Check::NotAFamily,
                        format!("{who} has an empty handle (\"\") in {field}"),
                        vec![object(Kind::Person, &person.base)],
                        format!("update_person: send {field} without the empty entry."),
                    ));
                    continue;
                }
                let mut objects = vec![object(Kind::Person, &person.base)];
                // Only the types that were read can be recognised here.
                let what = match index
                    .kind_of(handle)
                    .and_then(|k| Some((k, index.get(k, handle)?)))
                {
                    Some((kind, base)) => {
                        objects.push(object(kind, base));
                        format!("it is {}", label(kind, base))
                    }
                    None => "no family has this handle".to_string(),
                };
                out.push(finding(
                    Check::NotAFamily,
                    format!("{who} has `{handle}` in {field}: {what}"),
                    objects,
                    format!("update_person: send {field} without this handle."),
                ));
            }
        }
    }
    out
}

/// A reference to an object that does not exist, in any field of any object. The family
/// links of a person are `not_a_family`'s.
fn missing_reference(index: &Index) -> Vec<Finding> {
    let mut out = Vec::new();
    for (kind, base) in index.tree.all() {
        let mut seen = HashSet::new();
        for r in &base.refs {
            if kind == Kind::Person && (r.field == "family_list" || r.field == "parent_family_list")
            {
                continue;
            }
            if index.exists(r.target, &r.handle) || !seen.insert((r.target, &r.handle, &r.field)) {
                continue;
            }
            let who = label(kind, base);
            let top = r.field.split('.').next().unwrap_or(&r.field);
            let (message, fix) = if r.handle.is_empty() {
                let entry = if top == r.field {
                    format!("send {top} without the empty entry")
                } else {
                    format!("send {top} with the empty entry taken out of {}", r.field)
                };
                (
                    format!("{who} has an empty handle (\"\") in {}", r.field),
                    format!("update_{}: {entry}.", kind.name()),
                )
            } else if r.field == NOTE_TAGS {
                (
                    format!(
                        "{who} links to {} `{}` in its text, which does not exist",
                        r.target.name(),
                        r.handle
                    ),
                    broken_link_fix(r.target),
                )
            } else {
                (
                    format!(
                        "{who} references {} `{}` in {}, which does not exist",
                        r.target.name(),
                        r.handle,
                        r.field
                    ),
                    format!(
                        "update_{}: send {top} without this handle, or with the handle of \
                         the {} that was meant.",
                        kind.name(),
                        r.target.name()
                    ),
                )
            };
            out.push(finding(
                Check::MissingReference,
                message,
                vec![object(kind, base)],
                fix,
            ));
        }
        let mut seen = HashSet::new();
        for (target, id) in &base.id_links {
            if index.id_exists(*target, id) || !seen.insert((target, id)) {
                continue;
            }
            out.push(finding(
                Check::MissingReference,
                format!(
                    "{} links to {} {id} (by Gramps ID) in its text, which does not exist",
                    label(kind, base),
                    target.name()
                ),
                vec![object(kind, base)],
                broken_link_fix(*target),
            ));
        }
    }
    out
}

/// A link is a styled-text tag of the note; `update_note` replaces the list of tags whole.
fn broken_link_fix(target: Kind) -> String {
    format!(
        "update_note: send text.tags (the whole list, read it with get_object) without \
         this link tag, or with its value pointing to the {} that was meant.",
        target.name()
    )
}

fn same_father_and_mother(index: &Index) -> Vec<Finding> {
    let mut out = Vec::new();
    for family in &index.tree.families {
        let (Some(father), Some(mother)) = (&family.father, &family.mother) else {
            continue;
        };
        if father != mother {
            continue;
        }
        let mut objects = vec![object(Kind::Family, &family.base)];
        let who = match index.person(father) {
            Some(person) => {
                objects.push(object(Kind::Person, &person.base));
                label(Kind::Person, &person.base)
            }
            None => format!("`{father}`"),
        };
        out.push(finding(
            Check::SameFatherAndMother,
            format!(
                "{} has {who} as both father and mother",
                label(Kind::Family, &family.base)
            ),
            objects,
            "update_family: clear or replace father_handle or mother_handle. The server may \
             then drop the family from the person's family_list: run check_integrity on the \
             family again."
                .to_string(),
        ));
    }
    out
}

fn child_listed_twice(index: &Index) -> Vec<Finding> {
    let mut out = Vec::new();
    for family in &index.tree.families {
        for (child, times) in repeated(&family.children) {
            let mut objects = vec![object(Kind::Family, &family.base)];
            let who = match index.person(child) {
                Some(person) => {
                    objects.push(object(Kind::Person, &person.base));
                    label(Kind::Person, &person.base)
                }
                None => format!("`{child}`"),
            };
            out.push(finding(
                Check::ChildListedTwice,
                format!(
                    "{} lists {who} {times} times in child_ref_list",
                    label(Kind::Family, &family.base)
                ),
                objects,
                "update_family: send child_ref_list with one entry for this child.".to_string(),
            ));
        }
    }
    out
}

fn child_is_parent(index: &Index) -> Vec<Finding> {
    let mut out = Vec::new();
    for family in &index.tree.families {
        for child in distinct(&family.children) {
            let role = if family.father.as_deref() == Some(child) {
                "father"
            } else if family.mother.as_deref() == Some(child) {
                "mother"
            } else {
                continue;
            };
            let mut objects = vec![object(Kind::Family, &family.base)];
            let who = match index.person(child) {
                Some(person) => {
                    objects.push(object(Kind::Person, &person.base));
                    label(Kind::Person, &person.base)
                }
                None => format!("`{child}`"),
            };
            out.push(finding(
                Check::ChildIsParent,
                format!(
                    "{} has {who} as {role} and as a child",
                    label(Kind::Family, &family.base)
                ),
                objects,
                "update_family: send child_ref_list without them, or free the parent slot."
                    .to_string(),
            ));
        }
    }
    out
}

/// The same family twice in a person's `family_list` or `parent_family_list`. Not a state
/// one writes on purpose: `update_family` produces it when it names as parent a person
/// who already lists the family.
fn family_listed_twice(index: &Index) -> Vec<Finding> {
    let mut out = Vec::new();
    for person in &index.tree.people {
        for (field, list) in [
            ("family_list", &person.family_list),
            ("parent_family_list", &person.parent_family_list),
        ] {
            for (handle, times) in repeated(list) {
                // An empty handle is `not_a_family`'s, once.
                if handle.is_empty() {
                    continue;
                }
                let mut objects = vec![object(Kind::Person, &person.base)];
                let fam = match index.family(handle) {
                    Some(family) => {
                        objects.push(object(Kind::Family, &family.base));
                        label(Kind::Family, &family.base)
                    }
                    None => format!("`{handle}`"),
                };
                out.push(finding(
                    Check::FamilyListedTwice,
                    format!(
                        "{} lists {fam} {times} times in {field}",
                        label(Kind::Person, &person.base)
                    ),
                    objects,
                    format!("update_person: send {field} with this family once."),
                ));
            }
        }
    }
    out
}

/// Groups of two or more items sharing a key, in first-seen order. Items without a key
/// are left out.
fn groups<'a, T, K: Ord + Clone>(
    items: impl IntoIterator<Item = &'a T>,
    key: impl Fn(&T) -> Option<K>,
) -> Vec<Vec<&'a T>> {
    let mut by_key: BTreeMap<K, Vec<&T>> = BTreeMap::new();
    let mut order = Vec::new();
    for item in items {
        let Some(key) = key(item) else {
            continue;
        };
        let group = by_key.entry(key.clone()).or_default();
        if group.is_empty() {
            order.push(key);
        }
        group.push(item);
    }
    order
        .into_iter()
        .filter_map(|key| by_key.remove(&key))
        .filter(|group| group.len() > 1)
        .collect()
}

/// Two families with the same two parents, whichever is father and mother. Families with
/// one known parent are not compared: the other parent may differ.
fn duplicate_families(index: &Index) -> Vec<Finding> {
    let couples = groups(&index.tree.families, |family| {
        let (father, mother) = (family.father.as_ref()?, family.mother.as_ref()?);
        match father.cmp(mother) {
            std::cmp::Ordering::Less => Some((father.clone(), mother.clone())),
            std::cmp::Ordering::Greater => Some((mother.clone(), father.clone())),
            std::cmp::Ordering::Equal => None,
        }
    });
    let mut out = Vec::new();
    for group in couples {
        let mut objects: Vec<ObjectRef> = group
            .iter()
            .map(|family| object(Kind::Family, &family.base))
            .collect();
        let mut parents = Vec::new();
        for parent in [&group[0].father, &group[0].mother].into_iter().flatten() {
            match index.person(parent) {
                Some(person) => {
                    objects.push(object(Kind::Person, &person.base));
                    parents.push(label(Kind::Person, &person.base));
                }
                None => parents.push(format!("`{parent}`")),
            }
        }
        let families: Vec<String> = group
            .iter()
            .map(|family| label(Kind::Family, &family.base))
            .collect();
        // merge_family merges the fathers of the two families when they differ: on a
        // couple entered in both orders that is merging the spouses, and the server
        // refuses (409). Such families have to be put in the same order first.
        let first = group[0];
        let swapped: Vec<String> = group
            .iter()
            .filter(|family| family.father != first.father)
            .map(|family| label(Kind::Family, &family.base))
            .collect();
        let (order, fix) = if swapped.is_empty() {
            (
                "",
                "Compare their children and events, then merge_family (survivor_handle, \
                 duplicate_handle)."
                    .to_string(),
            )
        } else {
            (
                ", not in the same order",
                format!(
                    "merge_family refuses these as they are (409: it would merge the two \
                     spouses). First put them in the same order: update_family on {} with \
                     data {{\"father_handle\": \"{}\", \"mother_handle\": \"{}\"}}, both \
                     in one call, as in {}. Then compare their children and events, and \
                     merge_family (survivor_handle, duplicate_handle).",
                    swapped.join(" and on "),
                    first.father.as_deref().unwrap_or_default(),
                    first.mother.as_deref().unwrap_or_default(),
                    label(Kind::Family, &first.base)
                ),
            )
        };
        out.push(finding(
            Check::DuplicateFamilies,
            format!(
                "{} families have the same two parents ({}){order}: {}",
                group.len(),
                parents.join(" and "),
                families.join(", ")
            ),
            objects,
            fix,
        ));
    }
    out
}

/// The same event attached twice to one person.
fn duplicate_event_refs(index: &Index) -> Vec<Finding> {
    let mut out = Vec::new();
    for person in &index.tree.people {
        let handles: Vec<String> = person.event_refs.iter().map(|e| e.handle.clone()).collect();
        for (handle, times) in repeated(&handles) {
            let mut objects = vec![object(Kind::Person, &person.base)];
            let what = match index.event(handle) {
                Some(event) => {
                    objects.push(object(Kind::Event, &event.base));
                    label(Kind::Event, &event.base)
                }
                None => format!("event `{handle}`"),
            };
            out.push(finding(
                Check::DuplicateEventRefs,
                format!(
                    "{} has {what} {times} times in event_ref_list",
                    label(Kind::Person, &person.base)
                ),
                objects,
                "update_person: send event_ref_list with one entry for this event, then check \
                 birth_ref_index and death_ref_index, which are positions in that list."
                    .to_string(),
            ));
        }
    }
    out
}

/// A primary Birth or Death event while `birth_ref_index`/`death_ref_index` is -1: the
/// event is there, but the person shows no birth or death.
fn birth_death_index(index: &Index) -> Vec<Finding> {
    let mut out = Vec::new();
    for person in &index.tree.people {
        for (field, wanted, current) in [
            ("birth_ref_index", EventType::Birth, person.birth_ref_index),
            ("death_ref_index", EventType::Death, person.death_ref_index),
        ] {
            if current != -1 {
                continue;
            }
            let found = person.event_refs.iter().enumerate().find_map(|(i, r)| {
                let event = index.event(&r.handle)?;
                (r.primary && event.event_type == wanted).then_some((i, event))
            });
            let Some((position, event)) = found else {
                continue;
            };
            let name = if wanted == EventType::Birth {
                "Birth"
            } else {
                "Death"
            };
            out.push(finding(
                Check::BirthDeathIndex,
                format!(
                    "{} has a primary {name} event ({}, position {position} in \
                     event_ref_list) but {field} is -1",
                    label(Kind::Person, &person.base),
                    label(Kind::Event, &event.base)
                ),
                vec![
                    object(Kind::Person, &person.base),
                    object(Kind::Event, &event.base),
                ],
                format!("update_person with data {{\"{field}\": {position}}}."),
            ));
        }
    }
    out
}

/// People, families, places, sources, repositories and notes with nothing in them and no
/// link in either direction. Events, citations and media in that state are reported by
/// `unused_objects`, which covers them whether they are empty or not.
fn empty_objects(index: &Index) -> Vec<Finding> {
    let mut out = Vec::new();
    for kind in [
        Kind::Person,
        Kind::Family,
        Kind::Place,
        Kind::Source,
        Kind::Repository,
        Kind::Note,
    ] {
        for base in index.tree.bases(kind) {
            if base.has_content || base.has_links() || index.is_referenced(kind, &base.handle) {
                continue;
            }
            let lacks = match kind {
                Kind::Person => "no name",
                Kind::Family => "no parent, no child",
                Kind::Place => "no name",
                Kind::Source => "no title",
                Kind::Repository => "no name",
                _ => "no text",
            };
            out.push(finding(
                Check::EmptyObjects,
                format!(
                    "{} is empty: {lacks}, no other content, and nothing links to or from it",
                    label(kind, base)
                ),
                vec![object(kind, base)],
                format!(
                    "delete_object (object_type \"{}\") if it is a leftover; otherwise fill \
                     it in.",
                    kind.name()
                ),
            ));
        }
    }
    out
}

/// Events, citations and media nothing refers to.
fn unused_objects(index: &Index) -> Vec<Finding> {
    let mut out = Vec::new();
    for (kind, attach) in [
        (Kind::Event, "event_ref_list of a person or family"),
        (Kind::Citation, "citation_list of what it supports"),
        (Kind::Media, "media_list of what it shows"),
    ] {
        for base in index.tree.bases(kind) {
            if index.is_referenced(kind, &base.handle) {
                continue;
            }
            let empty = if !base.has_content && !base.has_links() {
                ", and it is empty"
            } else {
                ""
            };
            out.push(finding(
                Check::UnusedObjects,
                format!("{} is not used by any object{empty}", label(kind, base)),
                vec![object(kind, base)],
                format!(
                    "Add it to the {attach}, or delete_object (object_type \"{}\").",
                    kind.name()
                ),
            ));
        }
    }
    out
}

/// Case and spacing do not make two titles different.
fn normalized(text: &str) -> String {
    text.split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .to_lowercase()
}

/// Two sources with the same title and author. Untitled sources are not compared.
fn duplicate_sources(index: &Index) -> Vec<Finding> {
    groups(&index.tree.sources, |source| {
        let title = normalized(&source.title);
        (!title.is_empty()).then(|| (title, normalized(&source.author)))
    })
    .into_iter()
    .map(|group| {
        let ids: Vec<String> = group
            .iter()
            .map(|source| label(Kind::Source, &source.base))
            .collect();
        let author = match group[0].author.trim() {
            "" => "no author".to_string(),
            author => format!("author \"{author}\""),
        };
        finding(
            Check::DuplicateSources,
            format!(
                "{} sources have the title \"{}\" and {author}: {}",
                group.len(),
                group[0].title.trim(),
                ids.join(", ")
            ),
            group
                .iter()
                .map(|source| object(Kind::Source, &source.base))
                .collect(),
            "If they are the same source: merge_source (survivor_handle, duplicate_handle); \
             its citations follow."
                .to_string(),
        )
    })
    .collect()
}

/// Two media objects with the same checksum: the same file, stored twice.
fn duplicate_media(index: &Index) -> Vec<Finding> {
    groups(&index.tree.media, |media| {
        (!media.checksum.is_empty()).then(|| media.checksum.clone())
    })
    .into_iter()
    .map(|group| {
        let ids: Vec<String> = group
            .iter()
            .map(|media| label(Kind::Media, &media.base))
            .collect();
        finding(
            Check::DuplicateMedia,
            format!(
                "{} media objects hold the same file (checksum {}): {}",
                group.len(),
                group[0].checksum,
                ids.join(", ")
            ),
            group
                .iter()
                .map(|media| object(Kind::Media, &media.base))
                .collect(),
            "merge_media (survivor_handle, duplicate_handle): what used the duplicate then \
             uses the survivor."
                .to_string(),
        )
    })
    .collect()
}

#[cfg(test)]
mod tests {
    use super::super::model::Tree;
    use super::*;
    use serde_json::{json, Value};

    /// A tree from rows shaped like the query endpoints' (`{"people": [...], ...}`),
    /// with every type marked as read.
    fn tree(rows: Value) -> Tree {
        let mut tree = Tree::default();
        for kind in Kind::ALL {
            if let Some(items) = rows[kind.endpoint()].as_array() {
                tree.add_rows(kind, items);
            }
            tree.mark_loaded(kind);
        }
        tree
    }

    fn run(check: Check, rows: Value) -> Vec<Finding> {
        let tree = tree(rows);
        check.run(&Index::new(&tree))
    }

    fn ids(finding: &Finding) -> Vec<&str> {
        finding
            .objects
            .iter()
            .map(|o| o.gramps_id.as_deref().unwrap_or(""))
            .collect()
    }

    const PRIMARY: i64 = 1;

    /// A sound three-generation tree using every object type: every check must stay
    /// silent on it.
    fn sound() -> Value {
        json!({
            "people": [
                {"handle": "p1", "gramps_id": "I0001", "family_list": ["f1"],
                 "primary_name": {"first_name": "Anselm", "citation_list": ["c1"]},
                 "event_ref_list": [{"ref": "e1", "role": {"value": PRIMARY}},
                                    {"ref": "e2", "role": {"value": PRIMARY}}],
                 "birth_ref_index": 0, "death_ref_index": 1,
                 "media_list": [{"ref": "m1"}], "note_list": ["n1"], "tag_list": ["t1"]},
                {"handle": "p2", "gramps_id": "I0002", "family_list": ["f1"],
                 "primary_name": {"first_name": "Bertha"}},
                {"handle": "p3", "gramps_id": "I0003", "parent_family_list": ["f1"],
                 "family_list": ["f2"], "primary_name": {"first_name": "Cuthbert"},
                 "event_ref_list": [{"ref": "e3", "role": {"value": 5}}]},
                {"handle": "p4", "gramps_id": "I0004", "parent_family_list": ["f2"],
                 "primary_name": {"first_name": "Dorothea"}},
            ],
            "families": [
                {"handle": "f1", "gramps_id": "F0001", "father_handle": "p1",
                 "mother_handle": "p2", "child_ref_list": [{"ref": "p3"}],
                 "event_ref_list": [{"ref": "e3"}]},
                {"handle": "f2", "gramps_id": "F0002", "father_handle": "p3",
                 "mother_handle": null, "child_ref_list": [{"ref": "p4"}]},
            ],
            "events": [
                {"handle": "e1", "gramps_id": "E0001", "type": {"value": 12}, "place": "pl1",
                 "citation_list": ["c1"]},
                {"handle": "e2", "gramps_id": "E0002", "type": {"value": 13}},
                {"handle": "e3", "gramps_id": "E0003", "type": {"value": 1}},
            ],
            "places": [
                {"handle": "pl1", "gramps_id": "P0001", "name": {"value": "Thornwick"},
                 "placeref_list": [{"ref": "pl2"}]},
                {"handle": "pl2", "gramps_id": "P0002", "name": {"value": "Eastmarch"}},
            ],
            "citations": [
                {"handle": "c1", "gramps_id": "C0001", "source_handle": "s1", "page": "f. 12"},
            ],
            "sources": [
                {"handle": "s1", "gramps_id": "S0001", "title": "Thornwick parish register",
                 "author": "Parish of Thornwick", "reporef_list": [{"ref": "r1"}]},
                {"handle": "s2", "gramps_id": "S0002", "title": "Thornwick parish register",
                 "author": "Diocese of Eastmarch"},
            ],
            "repositories": [
                {"handle": "r1", "gramps_id": "R0001", "name": "Eastmarch archive"},
            ],
            "media": [
                {"handle": "m1", "gramps_id": "O0001", "path": "a.jpg", "checksum": "aa11"},
            ],
            "notes": [
                {"handle": "n1", "gramps_id": "N0001", "text": {"string": "Baptism entry"}},
            ],
            "tags": [
                {"handle": "t1", "name": "to check"},
            ],
        })
    }

    #[test]
    fn a_sound_tree_has_no_findings() {
        let tree = tree(sound());
        let index = Index::new(&tree);
        for check in Check::ALL {
            let findings = check.run(&index);
            assert!(findings.is_empty(), "{check:?} reported {findings:#?}");
        }
    }

    #[test]
    fn check_names_round_trip() {
        for check in Check::ALL {
            assert_eq!(check.name().parse::<Check>().unwrap(), check);
        }
        assert_eq!(Check::NotAFamily.name(), "not_a_family");
        assert!("no_such_check".parse::<Check>().is_err());
    }

    #[test]
    fn family_backlinks_reports_a_person_whose_family_does_not_list_them() {
        let findings = run(
            Check::FamilyBacklinks,
            json!({
                "people": [
                    {"handle": "p1", "gramps_id": "I0001", "family_list": ["f1"]},
                    {"handle": "p2", "gramps_id": "I0002", "parent_family_list": ["f1"]},
                ],
                "families": [{"handle": "f1", "gramps_id": "F0001"}],
            }),
        );
        assert_eq!(findings.len(), 2, "{findings:#?}");
        assert_eq!(ids(&findings[0]), vec!["I0001", "F0001"]);
        assert!(findings[0].message.contains("family_list"));
        assert_eq!(findings[0].severity, Severity::Error);
        assert_eq!(ids(&findings[1]), vec!["I0002", "F0001"]);
        assert!(findings[1].message.contains("parent_family_list"));
    }

    #[test]
    fn family_backlinks_reports_a_family_whose_people_do_not_list_it() {
        let findings = run(
            Check::FamilyBacklinks,
            json!({
                "people": [
                    {"handle": "p1", "gramps_id": "I0001"},
                    {"handle": "p2", "gramps_id": "I0002", "family_list": ["f1"]},
                    {"handle": "p3", "gramps_id": "I0003"},
                ],
                "families": [{"handle": "f1", "gramps_id": "F0001", "father_handle": "p1",
                              "mother_handle": "p2", "child_ref_list": [{"ref": "p3"}]}],
            }),
        );
        assert_eq!(findings.len(), 2, "{findings:#?}");
        assert_eq!(ids(&findings[0]), vec!["F0001", "I0001"]);
        assert!(findings[0].message.contains("as father"));
        assert!(findings[0].fix.contains("update_person"));
        assert_eq!(ids(&findings[1]), vec!["F0001", "I0003"]);
        assert!(findings[1].message.contains("as a child"));
    }

    #[test]
    fn family_backlinks_leaves_missing_ends_to_the_other_checks() {
        let findings = run(
            Check::FamilyBacklinks,
            json!({
                "people": [{"handle": "p1", "gramps_id": "I0001", "family_list": ["gone"]}],
                "families": [{"handle": "f1", "gramps_id": "F0001", "father_handle": "gone",
                              "child_ref_list": [{"ref": "gone"}]}],
            }),
        );
        assert!(findings.is_empty(), "{findings:#?}");
    }

    #[test]
    fn not_a_family_reports_unknown_and_wrong_type_handles() {
        let findings = run(
            Check::NotAFamily,
            json!({
                "people": [{"handle": "p1", "gramps_id": "I0001", "family_list": ["gone", "e1"],
                            "parent_family_list": ["gone"]}],
                "events": [{"handle": "e1", "gramps_id": "E0001"}],
            }),
        );
        assert_eq!(findings.len(), 3, "{findings:#?}");
        assert!(findings[0].message.contains("`gone` in family_list"));
        assert!(findings[0].message.contains("no family has this handle"));
        assert_eq!(ids(&findings[1]), vec!["I0001", "E0001"]);
        assert!(findings[1].message.contains("it is event E0001"));
        assert!(findings[2].message.contains("parent_family_list"));
    }

    #[test]
    fn an_empty_handle_in_a_list_is_reported_once_per_field() {
        // Gramps Web stores `family_list: [""]` as sent.
        let rows = json!({
            "people": [{"handle": "p1", "gramps_id": "I0001",
                        "family_list": ["", "f1", ""], "parent_family_list": [""],
                        "citation_list": ["", ""], "note_list": [""], "tag_list": [""],
                        "primary_name": {"first_name": "Anselm", "citation_list": [""]}}],
            "families": [{"handle": "f1", "gramps_id": "F0001", "father_handle": "p1",
                          "mother_handle": "", "note_list": [""]}],
            "events": [{"handle": "e1", "gramps_id": "E0001", "place": ""}],
        });

        let findings = run(Check::NotAFamily, rows.clone());
        let messages: Vec<&str> = findings.iter().map(|f| f.message.as_str()).collect();
        assert_eq!(
            messages,
            vec![
                "person I0001 has an empty handle (\"\") in family_list",
                "person I0001 has an empty handle (\"\") in parent_family_list",
            ]
        );
        assert_eq!(
            findings[0].fix,
            "update_person: send family_list without the empty entry."
        );

        let findings = run(Check::MissingReference, rows.clone());
        let messages: Vec<&str> = findings.iter().map(|f| f.message.as_str()).collect();
        assert_eq!(findings.len(), 5, "{messages:#?}");
        for expected in [
            "person I0001 has an empty handle (\"\") in citation_list",
            "person I0001 has an empty handle (\"\") in note_list",
            "person I0001 has an empty handle (\"\") in tag_list",
            "person I0001 has an empty handle (\"\") in primary_name.citation_list",
            "family F0001 has an empty handle (\"\") in note_list",
        ] {
            assert!(
                messages.contains(&expected),
                "missing {expected:?} in {messages:#?}"
            );
        }
        let nested = findings
            .iter()
            .find(|f| f.message.ends_with("primary_name.citation_list"))
            .unwrap();
        assert_eq!(
            nested.fix,
            "update_person: send primary_name with the empty entry taken out of \
             primary_name.citation_list."
        );

        // The other family checks do not trip on it.
        for check in [Check::FamilyBacklinks, Check::FamilyListedTwice] {
            let findings = run(check, rows.clone());
            assert!(findings.is_empty(), "{check:?}: {findings:#?}");
        }
    }

    #[test]
    fn a_link_in_a_note_is_a_use_and_can_dangle() {
        let link = |value: &str| json!({"name": {"value": 8}, "value": value, "ranges": [[0, 1]]});
        let rows = json!({
            "events": [
                {"handle": "e1", "gramps_id": "E0001", "description": "Baptism"},
                {"handle": "e2", "gramps_id": "E0002", "description": "Burial"},
                {"handle": "e3", "gramps_id": "E0003", "description": "Census"},
            ],
            "notes": [
                {"handle": "n1", "gramps_id": "N0001", "text.tags": [
                    link("gramps://Event/handle/e1"),
                    link("gramps://Event/gramps_id/E0002"),
                    link("gramps://Event/handle/gone"),
                    link("gramps://Place/gramps_id/P0404"),
                    link("https://example.com/register"),
                ]},
            ],
        });

        // Only the event no note links to is unused.
        let unused = run(Check::UnusedObjects, rows.clone());
        assert_eq!(unused.len(), 1, "{unused:#?}");
        assert_eq!(ids(&unused[0]), vec!["E0003"]);

        let missing = run(Check::MissingReference, rows);
        let messages: Vec<&str> = missing.iter().map(|f| f.message.as_str()).collect();
        assert_eq!(
            messages,
            vec![
                "note N0001 links to event `gone` in its text, which does not exist",
                "note N0001 links to place P0404 (by Gramps ID) in its text, which does not exist",
            ]
        );
        assert!(missing[0].fix.starts_with("update_note: send text.tags"));
        assert!(missing[1].fix.contains("the place that was meant"));
    }

    #[test]
    fn missing_reference_reports_each_dangling_handle_once() {
        let findings = run(
            Check::MissingReference,
            json!({
                "people": [{"handle": "p1", "gramps_id": "I0001",
                            "family_list": ["gone-family"],
                            "citation_list": ["gone-citation", "gone-citation"],
                            "primary_name": {"note_list": ["gone-note"]},
                            "event_ref_list": [{"ref": "gone-event"}]}],
                "families": [{"handle": "f1", "gramps_id": "F0001", "father_handle": "gone-person",
                              "child_ref_list": [{"ref": "gone-child"}]}],
                "events": [{"handle": "e1", "gramps_id": "E0001", "place": "gone-place"}],
                "citations": [{"handle": "c1", "gramps_id": "C0001", "source_handle": "gone-source"}],
            }),
        );
        let messages: Vec<&str> = findings.iter().map(|f| f.message.as_str()).collect();
        assert_eq!(findings.len(), 7, "{messages:#?}");
        for expected in [
            "person I0001 references citation `gone-citation` in citation_list",
            "person I0001 references note `gone-note` in primary_name.note_list",
            "person I0001 references event `gone-event` in event_ref_list",
            "family F0001 references person `gone-person` in father_handle",
            "family F0001 references person `gone-child` in child_ref_list",
            "event E0001 references place `gone-place` in place",
            "citation C0001 references source `gone-source` in source_handle",
        ] {
            assert!(
                messages.iter().any(|m| m.starts_with(expected)),
                "missing {expected:?} in {messages:#?}"
            );
        }
        // The family links of a person belong to `not_a_family`.
        assert!(!messages.iter().any(|m| m.contains("gone-family")));
        let name_note = findings
            .iter()
            .find(|f| f.message.contains("gone-note"))
            .unwrap();
        assert!(name_note
            .fix
            .starts_with("update_person: send primary_name "));
    }

    #[test]
    fn missing_reference_does_not_confuse_types() {
        // `n1` exists, but as a note: a citation_list entry needs a citation.
        let findings = run(
            Check::MissingReference,
            json!({
                "people": [{"handle": "p1", "gramps_id": "I0001", "citation_list": ["n1"]}],
                "notes": [{"handle": "n1", "gramps_id": "N0001"}],
            }),
        );
        assert_eq!(findings.len(), 1, "{findings:#?}");
    }

    #[test]
    fn same_father_and_mother_is_reported() {
        let findings = run(
            Check::SameFatherAndMother,
            json!({
                "people": [{"handle": "p1", "gramps_id": "I0001", "family_list": ["f1"]}],
                "families": [
                    {"handle": "f1", "gramps_id": "F0001", "father_handle": "p1", "mother_handle": "p1"},
                    {"handle": "f2", "gramps_id": "F0002", "father_handle": "p1"},
                ],
            }),
        );
        assert_eq!(findings.len(), 1, "{findings:#?}");
        assert_eq!(ids(&findings[0]), vec!["F0001", "I0001"]);
    }

    #[test]
    fn child_listed_twice_is_reported_once_per_child() {
        let findings = run(
            Check::ChildListedTwice,
            json!({
                "people": [{"handle": "p1", "gramps_id": "I0001"}, {"handle": "p2", "gramps_id": "I0002"}],
                "families": [{"handle": "f1", "gramps_id": "F0001",
                              "child_ref_list": [{"ref": "p1"}, {"ref": "p2"}, {"ref": "p1"}, {"ref": "p1"}]}],
            }),
        );
        assert_eq!(findings.len(), 1, "{findings:#?}");
        assert!(findings[0].message.contains("person I0001 3 times"));
    }

    #[test]
    fn child_is_parent_is_reported() {
        let findings = run(
            Check::ChildIsParent,
            json!({
                "people": [{"handle": "p1", "gramps_id": "I0001"}, {"handle": "p2", "gramps_id": "I0002"}],
                "families": [{"handle": "f1", "gramps_id": "F0001", "father_handle": "p2",
                              "mother_handle": "p1",
                              "child_ref_list": [{"ref": "p1"}]}],
            }),
        );
        assert_eq!(findings.len(), 1, "{findings:#?}");
        assert!(findings[0]
            .message
            .contains("person I0001 as mother and as a child"));
    }

    #[test]
    fn family_listed_twice_is_reported() {
        let findings = run(
            Check::FamilyListedTwice,
            json!({
                "people": [{"handle": "p1", "gramps_id": "I0001", "family_list": ["f1", "f1"],
                            "parent_family_list": ["f2", "f2", "f2"]}],
                "families": [{"handle": "f1", "gramps_id": "F0001", "father_handle": "p1"}],
            }),
        );
        assert_eq!(findings.len(), 2, "{findings:#?}");
        assert!(findings[0]
            .message
            .contains("family F0001 2 times in family_list"));
        assert!(findings[1]
            .message
            .contains("`f2` 3 times in parent_family_list"));
        assert_eq!(findings[0].severity, Severity::Warning);
    }

    #[test]
    fn duplicate_families_groups_couples_in_either_order() {
        let findings = run(
            Check::DuplicateFamilies,
            json!({
                "people": [{"handle": "p1", "gramps_id": "I0001"}, {"handle": "p2", "gramps_id": "I0002"},
                           {"handle": "p3", "gramps_id": "I0003"}],
                "families": [
                    {"handle": "f1", "gramps_id": "F0001", "father_handle": "p1", "mother_handle": "p2"},
                    {"handle": "f2", "gramps_id": "F0002", "father_handle": "p2", "mother_handle": "p1"},
                    {"handle": "f3", "gramps_id": "F0003", "father_handle": "p1", "mother_handle": "p3"},
                    // One known parent twice is two families with an unknown partner.
                    {"handle": "f4", "gramps_id": "F0004", "father_handle": "p3"},
                    {"handle": "f5", "gramps_id": "F0005", "father_handle": "p3"},
                ],
            }),
        );
        assert_eq!(findings.len(), 1, "{findings:#?}");
        assert_eq!(ids(&findings[0]), vec!["F0001", "F0002", "I0001", "I0002"]);
        // In two orders: merge_family alone is refused, the fix says what to do first.
        assert!(findings[0].message.contains("not in the same order"));
        assert!(
            findings[0].fix.contains(
                "update_family on family F0002 with data \
                 {\"father_handle\": \"p1\", \"mother_handle\": \"p2\"}"
            ),
            "{}",
            findings[0].fix
        );
        assert!(findings[0].fix.contains("409"));
        assert!(findings[0]
            .fix
            .ends_with("merge_family (survivor_handle, duplicate_handle)."));
    }

    #[test]
    fn duplicate_families_in_the_same_order_are_merged_directly() {
        let findings = run(
            Check::DuplicateFamilies,
            json!({
                "people": [{"handle": "p1", "gramps_id": "I0001"}, {"handle": "p2", "gramps_id": "I0002"}],
                "families": [
                    {"handle": "f1", "gramps_id": "F0001", "father_handle": "p1", "mother_handle": "p2"},
                    {"handle": "f2", "gramps_id": "F0002", "father_handle": "p1", "mother_handle": "p2"},
                ],
            }),
        );
        assert_eq!(findings.len(), 1, "{findings:#?}");
        assert!(!findings[0].message.contains("order"));
        assert_eq!(
            findings[0].fix,
            "Compare their children and events, then merge_family (survivor_handle, \
             duplicate_handle)."
        );
    }

    #[test]
    fn duplicate_event_refs_is_reported() {
        let findings = run(
            Check::DuplicateEventRefs,
            json!({
                "people": [{"handle": "p1", "gramps_id": "I0001",
                            "event_ref_list": [{"ref": "e1"}, {"ref": "e2"}, {"ref": "e1"}]}],
                "events": [{"handle": "e1", "gramps_id": "E0001"}, {"handle": "e2", "gramps_id": "E0002"}],
            }),
        );
        assert_eq!(findings.len(), 1, "{findings:#?}");
        assert_eq!(ids(&findings[0]), vec!["I0001", "E0001"]);
        assert!(findings[0].message.contains("2 times"));
    }

    #[test]
    fn birth_death_index_reports_primary_events_the_person_does_not_point_to() {
        let findings = run(
            Check::BirthDeathIndex,
            json!({
                "people": [
                    {"handle": "p1", "gramps_id": "I0001", "birth_ref_index": -1, "death_ref_index": -1,
                     "event_ref_list": [{"ref": "e3", "role": {"value": PRIMARY}},
                                        {"ref": "e1", "role": {"value": PRIMARY}},
                                        {"ref": "e2", "role": {"value": PRIMARY}}]},
                    // A witness at someone else's birth has no birth of their own here.
                    {"handle": "p2", "gramps_id": "I0002", "birth_ref_index": -1,
                     "event_ref_list": [{"ref": "e1", "role": {"value": 5}}]},
                    // Already pointing to its birth.
                    {"handle": "p3", "gramps_id": "I0003", "birth_ref_index": 0,
                     "event_ref_list": [{"ref": "e1", "role": {"value": PRIMARY}}]},
                ],
                "events": [
                    {"handle": "e1", "gramps_id": "E0001", "type": {"value": 12}},
                    {"handle": "e2", "gramps_id": "E0002", "type": {"value": 13}},
                    {"handle": "e3", "gramps_id": "E0003", "type": {"value": 15}},
                ],
            }),
        );
        assert_eq!(findings.len(), 2, "{findings:#?}");
        assert_eq!(ids(&findings[0]), vec!["I0001", "E0001"]);
        assert!(findings[0].fix.contains("{\"birth_ref_index\": 1}"));
        assert_eq!(ids(&findings[1]), vec!["I0001", "E0002"]);
        assert!(findings[1].fix.contains("{\"death_ref_index\": 2}"));
    }

    #[test]
    fn empty_objects_reports_records_with_nothing_in_or_around_them() {
        let findings = run(
            Check::EmptyObjects,
            json!({
                "people": [
                    {"handle": "p1", "gramps_id": "I0001"},
                    // No name, but a note: not empty.
                    {"handle": "p2", "gramps_id": "I0002", "note_list": ["n2"]},
                ],
                "families": [{"handle": "f1", "gramps_id": "F0001"}],
                "places": [
                    {"handle": "pl1", "gramps_id": "P0001", "name": {"value": ""}},
                    // No name, but an event happens there: not empty.
                    {"handle": "pl2", "gramps_id": "P0002"},
                ],
                "events": [{"handle": "e1", "gramps_id": "E0001", "place": "pl2"}],
                "sources": [{"handle": "s1", "gramps_id": "S0001", "title": ""}],
                "repositories": [{"handle": "r1", "gramps_id": "R0001"}],
                "notes": [
                    {"handle": "n1", "gramps_id": "N0001", "text": {"string": ""}},
                    {"handle": "n2", "gramps_id": "N0002", "text": {"string": ""}},
                ],
            }),
        );
        let reported: Vec<&str> = findings.iter().flat_map(ids).collect();
        assert_eq!(
            reported,
            vec!["I0001", "F0001", "P0001", "S0001", "R0001", "N0001"],
            "{findings:#?}"
        );
        assert!(findings.iter().all(|f| f.severity == Severity::Info));
    }

    #[test]
    fn unused_objects_reports_events_citations_and_media_nobody_uses() {
        let findings = run(
            Check::UnusedObjects,
            json!({
                "people": [{"handle": "p1", "gramps_id": "I0001", "event_ref_list": [{"ref": "e1"}],
                            "citation_list": ["c1"], "media_list": [{"ref": "m1"}]}],
                "events": [
                    {"handle": "e1", "gramps_id": "E0001"},
                    {"handle": "e2", "gramps_id": "E0002", "description": "Baptism"},
                    {"handle": "e3", "gramps_id": "E0003"},
                ],
                "citations": [
                    {"handle": "c1", "gramps_id": "C0001", "source_handle": "s1"},
                    {"handle": "c2", "gramps_id": "C0002", "source_handle": "s1"},
                ],
                "sources": [{"handle": "s1", "gramps_id": "S0001", "title": "Register"}],
                "media": [
                    {"handle": "m1", "gramps_id": "O0001", "path": "a.jpg"},
                    {"handle": "m2", "gramps_id": "O0002", "path": "b.jpg"},
                ],
            }),
        );
        let reported: Vec<&str> = findings.iter().flat_map(ids).collect();
        assert_eq!(
            reported,
            vec!["E0002", "E0003", "C0002", "O0002"],
            "{findings:#?}"
        );
        assert!(!findings[0].message.contains("it is empty"));
        assert!(findings[1].message.contains("it is empty"));
    }

    #[test]
    fn duplicate_sources_compares_title_and_author() {
        let findings = run(
            Check::DuplicateSources,
            json!({
                "sources": [
                    {"handle": "s1", "gramps_id": "S0001", "title": "Thornwick parish register",
                     "author": "Parish of Thornwick"},
                    {"handle": "s2", "gramps_id": "S0002", "title": "thornwick  Parish register ",
                     "author": "Parish of Thornwick"},
                    {"handle": "s3", "gramps_id": "S0003", "title": "Thornwick parish register",
                     "author": "Diocese of Eastmarch"},
                    // Untitled sources are empty, not duplicates of each other.
                    {"handle": "s4", "gramps_id": "S0004", "title": ""},
                    {"handle": "s5", "gramps_id": "S0005", "title": ""},
                ],
            }),
        );
        assert_eq!(findings.len(), 1, "{findings:#?}");
        assert_eq!(ids(&findings[0]), vec!["S0001", "S0002"]);
        assert!(findings[0].fix.contains("merge_source"));
    }

    #[test]
    fn duplicate_media_compares_checksums() {
        let findings = run(
            Check::DuplicateMedia,
            json!({
                "media": [
                    {"handle": "m1", "gramps_id": "O0001", "checksum": "aa11"},
                    {"handle": "m2", "gramps_id": "O0002", "checksum": "bb22"},
                    {"handle": "m3", "gramps_id": "O0003", "checksum": "aa11"},
                    {"handle": "m4", "gramps_id": "O0004", "checksum": ""},
                    {"handle": "m5", "gramps_id": "O0005", "checksum": ""},
                ],
            }),
        );
        assert_eq!(findings.len(), 1, "{findings:#?}");
        assert_eq!(ids(&findings[0]), vec!["O0001", "O0003"]);
    }
}
