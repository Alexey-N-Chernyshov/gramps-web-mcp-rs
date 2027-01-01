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

//! `create_records`: several linked objects created in one Gramps Web transaction, in a
//! way that is safe to repeat.
//!
//! Everything is decided first, without writing ([`plan`]): the input is validated as a
//! whole, each object gets a handle derived from the caller's idempotency key, and the
//! objects are put in the order Gramps Web needs. This module is the thin part that talks
//! to the server:
//!
//! 1. look up the handles the input refers to, a request per object type;
//! 2. send every object in one `POST /api/objects/`, which Gramps Web commits as one
//!    transaction, or not at all;
//! 3. if that request fails in any way, look the derived handles up to learn what happened:
//!    a 500 does not mean nothing was written, since Gramps Web answers it for work it
//!    does after the commit (search index, a proxy timing out);
//! 4. add the `attach` links to objects that were already in the tree, one object at a
//!    time, through [`update::read_modify_write`].
//!
//! The same call made again finds its objects by their handles and creates nothing twice.
//! Step 4 is outside the transaction of step 2: it can stop halfway, and the same call
//! made again finishes it.

mod input;
mod plan;

use std::{
    collections::{BTreeMap, BTreeSet, HashMap},
    time::Duration,
};

use serde::Serialize;
use serde_json::Value;

pub use input::{AttachInput, CreateRecordsInput, EventLink, Kind, RecordInput};
pub use plan::{
    derive_handle, AttachLink, Difference, Draft, Known, Plan, PlannedAttach, PlannedRecord,
    Reference, MAX_ATTACH, MAX_LINKS, MAX_RECORDS,
};

use crate::{
    client::{Error, GrampsClient, Result},
    tools::{
        get,
        update::{self, Edit},
    },
};

/// Handles per lookup request. They travel in the query string, and gunicorn, which serves
/// Gramps Web, refuses a request line over 4094 bytes: 60 handles of at most 50 characters
/// stay well under it.
const LOOKUP_CHUNK: usize = 60;

/// How long to wait before looking a second time when only some of the objects were found:
/// the per-type lookups are separate requests, so a transaction committed between two of
/// them looks like that for a moment.
const SECOND_LOOK_PAUSE: Duration = Duration::from_millis(500);

/// The outcome of a call, as the tool returns it.
#[derive(Debug, Serialize)]
pub struct Report {
    pub status: Status,
    /// What was written, what was not, and what to do next.
    pub message: String,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub problems: Vec<String>,
    /// The error Gramps Web or the network answered with, when there was one.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub records: Vec<RecordReport>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub differences: Vec<RecordDifference>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub attach: Vec<AttachReport>,
    /// With `dry_run`: what the call would send.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub plan: Option<Plan>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Status {
    /// Every record is in the tree as described and every link is attached.
    Ok,
    /// Nothing was written: the report carries the plan.
    DryRun,
    /// The input was refused. Nothing was written.
    Invalid,
    /// The call failed and none of its objects exists. Nothing was written, unless the
    /// server is still working on a request it was given up on.
    NotCreated,
    /// Some of the objects exist and others do not. Nothing was written by this call.
    Conflict,
    /// The objects exist but do not hold what the call describes. Nothing was overwritten.
    Different,
    /// The creation failed and the tree could not be read afterwards.
    Unknown,
    /// The records are in the tree; some `attach` entries failed, or could not be checked.
    AttachIncomplete,
}

#[derive(Debug, Serialize)]
pub struct RecordReport {
    #[serde(rename = "ref")]
    pub reference: String,
    #[serde(rename = "type")]
    pub kind: Kind,
    pub handle: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub gramps_id: Option<String>,
    pub status: RecordStatus,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum RecordStatus {
    /// Created by this call.
    Created,
    /// Created by an earlier call with the same idempotency key, as described.
    AlreadyRecorded,
    /// In the tree, in a call that did not succeed.
    Present,
    /// Not in the tree.
    Missing,
    /// With `dry_run`: not in the tree, the call would create it.
    WouldCreate,
    /// Not known: the tree could not be read.
    Unknown,
}

/// One field of one record that the tree holds differently.
#[derive(Debug, Serialize)]
pub struct RecordDifference {
    #[serde(rename = "ref")]
    pub reference: String,
    #[serde(rename = "type")]
    pub kind: Kind,
    pub handle: String,
    #[serde(flatten)]
    pub difference: Difference,
}

#[derive(Debug, Serialize)]
pub struct AttachReport {
    pub to: String,
    #[serde(rename = "type")]
    pub kind: Kind,
    pub status: AttachStatus,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub added: Vec<AttachLink>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub already_present: Vec<AttachLink>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum AttachStatus {
    /// At least one link was added. With an `error`: Gramps Web answered the write with
    /// that error, and the object, read again, holds the links.
    Added,
    /// The object already held every link.
    AlreadyPresent,
    /// The write failed and the object, read again, does not hold the links.
    Failed,
    /// The write failed and the object could not be read again: its links may or may not
    /// be there.
    Unknown,
}

impl Report {
    fn new(status: Status, message: String) -> Self {
        Self {
            status,
            message,
            problems: Vec::new(),
            error: None,
            records: Vec::new(),
            differences: Vec::new(),
            attach: Vec::new(),
            plan: None,
        }
    }

    /// Whether the call did not do all it was asked: the tool result is then an error.
    pub fn is_error(&self) -> bool {
        !matches!(self.status, Status::Ok | Status::DryRun)
    }

    fn invalid(problems: Vec<String>) -> Self {
        let count = problems.len();
        let mut report = Self::new(
            Status::Invalid,
            format!(
                "The input has {count} problem{}. Nothing was written. Fix {} and call again.",
                if count == 1 { "" } else { "s" },
                if count == 1 { "it" } else { "them" },
            ),
        );
        report.problems = problems;
        report
    }

    /// The handles the input refers to could not be looked up.
    fn references_unchecked(error: &Error) -> Self {
        let mut report = Self::new(
            Status::NotCreated,
            "The handles this call refers to could not be looked up in the tree. Nothing was \
             written. Call again with the same idempotency_key."
                .to_string(),
        );
        report.error = Some(error.to_string());
        report
    }
}

/// Creates the records of `input` and attaches its links, or reports why not. Never
/// fails as such: whatever happens, the [`Report`] says what is in the tree.
pub async fn create_records(client: &GrampsClient, input: &CreateRecordsInput) -> Report {
    let draft = Draft::new(input);
    let known = match lookup_references(client, draft.references()).await {
        Ok(known) => known,
        Err(error) if draft.problems().is_empty() => return Report::references_unchecked(&error),
        Err(error) => {
            let mut problems = draft.problems().to_vec();
            problems.push(format!(
                "the handles of the tree this call refers to could not be checked: {error}"
            ));
            return Report::invalid(problems);
        }
    };
    let plan = match draft.finish(&known) {
        Ok(plan) => plan,
        Err(problems) => return Report::invalid(problems),
    };

    if input.dry_run.unwrap_or(false) {
        return dry_run(client, plan).await;
    }

    let (records, how) = if plan.records.is_empty() {
        (Vec::new(), Recorded::Before)
    } else {
        match create(client, &plan).await {
            Ok(done) => done,
            Err(report) => return *report,
        }
    };
    let attach = attach(client, &plan).await;
    finished(records, how, attach)
}

/// Looks up the handles the input refers to as already in the tree: one request per object
/// type (more only past [`LOOKUP_CHUNK`] handles of a type), returning the handle of each
/// object found and, with it, the type of an event and the parents of a family.
async fn lookup_references(client: &GrampsClient, references: &[Reference]) -> Result<Known> {
    let mut wanted: BTreeMap<Kind, BTreeSet<&str>> = BTreeMap::new();
    for reference in references {
        wanted
            .entry(reference.kind)
            .or_default()
            .insert(&reference.handle);
    }

    let mut known = Known::default();
    for (kind, handles) in wanted {
        let handles: Vec<String> = handles.into_iter().map(str::to_string).collect();
        let keys: &[&str] = match kind {
            Kind::Event => &["handle", "type"],
            Kind::Family => &["handle", "father_handle", "mother_handle"],
            _ => &["handle"],
        };
        let keys: Vec<String> = keys.iter().map(|key| key.to_string()).collect();
        for object in fetch(client, kind, &handles, Some(&keys)).await? {
            let Some(handle) = object["handle"].as_str() else {
                continue;
            };
            let event_type = object["type"].as_str().map(str::to_string);
            known.insert(kind, handle, event_type);
            if kind == Kind::Family {
                known.set_parents(
                    handle,
                    object["father_handle"].as_str(),
                    object["mother_handle"].as_str(),
                );
            }
        }
    }
    Ok(known)
}

/// `GET /api/{type}/?handles=...`: the objects of type `kind` among `handles` that exist
/// (Gramps Web skips the others), whole or cut down to `keys`.
async fn fetch(
    client: &GrampsClient,
    kind: Kind,
    handles: &[String],
    keys: Option<&[String]>,
) -> Result<Vec<Value>> {
    let mut objects = Vec::new();
    for chunk in handles.chunks(LOOKUP_CHUNK) {
        let found = get::get_object_collection(
            client,
            kind.endpoint(),
            get::CollectionQuery {
                handles: Some(chunk),
                ..Default::default()
            },
            // Empty fields included: an object is compared as it is stored.
            get::ReadOptions {
                keys,
                strip: Some(false),
                profile: None,
            },
        )
        .await?;
        match found {
            Value::Array(found) => objects.extend(found),
            other => {
                return Err(Error::Parse(format!(
                    "expected GET /api/{}/?handles=... to return a JSON array, got: {other}",
                    kind.endpoint()
                )))
            }
        }
    }
    Ok(objects)
}

/// The objects of `plan` that the tree holds, whole, by type and handle.
type Stored = HashMap<(Kind, String), Value>;

/// Looks up the derived handles of `plan`: a request per object type.
async fn fetch_planned(client: &GrampsClient, plan: &Plan) -> Result<Stored> {
    let mut wanted: BTreeMap<Kind, Vec<String>> = BTreeMap::new();
    for record in &plan.records {
        wanted
            .entry(record.kind)
            .or_default()
            .push(record.handle.clone());
    }
    let mut stored = Stored::new();
    for (kind, handles) in wanted {
        for object in fetch(client, kind, &handles, None).await? {
            if let Some(handle) = object["handle"].as_str().map(str::to_string) {
                stored.insert((kind, handle), object);
            }
        }
    }
    Ok(stored)
}

/// How much of a plan the tree holds.
enum Presence {
    None,
    Some,
    All,
}

fn presence(plan: &Plan, stored: &Stored) -> Presence {
    match stored.len() {
        0 => Presence::None,
        found if found == plan.records.len() => Presence::All,
        _ => Presence::Some,
    }
}

/// Looks the objects of `plan` up to tell whether they exist. When only some do, looks
/// once more after a pause (see [`SECOND_LOOK_PAUSE`]).
async fn inspect(client: &GrampsClient, plan: &Plan) -> Result<(Presence, Stored)> {
    let stored = fetch_planned(client, plan).await?;
    if !matches!(presence(plan, &stored), Presence::Some) {
        return Ok((presence(plan, &stored), stored));
    }
    tokio::time::sleep(SECOND_LOOK_PAUSE).await;
    let stored = fetch_planned(client, plan).await?;
    Ok((presence(plan, &stored), stored))
}

/// One line of the report per planned record: `status` for those the tree holds, with
/// their Gramps ID, [`RecordStatus::Missing`] for the others.
fn record_reports(plan: &Plan, stored: &Stored, status: RecordStatus) -> Vec<RecordReport> {
    plan.records
        .iter()
        .map(|record| {
            let found = stored.get(&(record.kind, record.handle.clone()));
            RecordReport {
                reference: record.reference.clone(),
                kind: record.kind,
                handle: record.handle.clone(),
                gramps_id: found
                    .and_then(|object| object["gramps_id"].as_str())
                    .map(str::to_string),
                status: if found.is_some() {
                    status
                } else {
                    RecordStatus::Missing
                },
            }
        })
        .collect()
}

/// `records` with the same status for all.
fn with_status(records: Vec<RecordReport>, status: RecordStatus) -> Vec<RecordReport> {
    records
        .into_iter()
        .map(|record| RecordReport { status, ..record })
        .collect()
}

/// Every field of the stored objects that is not what `plan` would create.
fn all_differences(plan: &Plan, stored: &Stored) -> Vec<RecordDifference> {
    plan.records
        .iter()
        .flat_map(|record| {
            let found = stored.get(&(record.kind, record.handle.clone()));
            found
                .map(|object| plan.differences(record, object))
                .unwrap_or_default()
                .into_iter()
                .map(|difference| RecordDifference {
                    reference: record.reference.clone(),
                    kind: record.kind,
                    handle: record.handle.clone(),
                    difference,
                })
        })
        .collect()
}

fn count(records: usize) -> String {
    format!("{records} object{}", if records == 1 { "" } else { "s" })
}

/// The report for objects that all exist: already recorded when they hold what the plan
/// describes, different otherwise.
fn existing(plan: &Plan, stored: &Stored) -> std::result::Result<Vec<RecordReport>, Box<Report>> {
    let differences = all_differences(plan, stored);
    if differences.is_empty() {
        return Ok(record_reports(plan, stored, RecordStatus::AlreadyRecorded));
    }
    let mut report = Report::new(
        Status::Different,
        format!(
            "This idempotency_key was already used: all {} exist, but not as this call \
             describes them (see `differences`: `expected` is this call, `found` is the \
             tree). Nothing was overwritten and `attach` was not applied. To change these \
             objects use the update_* tools; to record something else use another \
             idempotency_key.",
            count(plan.records.len())
        ),
    );
    report.records = record_reports(plan, stored, RecordStatus::Present);
    report.differences = differences;
    Err(Box::new(report))
}

fn conflict(plan: &Plan, stored: &Stored) -> Report {
    let mut report = Report::new(
        Status::Conflict,
        format!(
            "{} of the {} this call creates already exist and the others do not: this \
             idempotency_key was used before with other records. Nothing was written by \
             this call and `attach` was not applied. Read the objects marked `present`, \
             then either call again with the records of the first call, or record the rest \
             under another idempotency_key (linking to the existing ones by handle).",
            stored.len(),
            count(plan.records.len())
        ),
    );
    report.records = record_reports(plan, stored, RecordStatus::Present);
    report
}

/// How the records of a successful call came to be in the tree.
enum Recorded {
    /// Gramps Web answered the creation.
    Now,
    /// Gramps Web refused the creation because they were there.
    Before,
    /// The creation failed with this error, and they are there all the same.
    Despite(String),
}

/// Sends the objects of `plan` in one request. Returns the report line of each record and
/// how they were recorded, or the report of the failure.
async fn create(
    client: &GrampsClient,
    plan: &Plan,
) -> std::result::Result<(Vec<RecordReport>, Recorded), Box<Report>> {
    let objects: Vec<&Value> = plan.records.iter().map(|record| &record.object).collect();
    let post_error = match client.post::<_, Value>("/api/objects/", &objects).await {
        Ok(transaction) => return Ok((created(plan, &transaction), Recorded::Now)),
        Err(error) => error,
    };
    tracing::debug!("POST /api/objects/ failed ({post_error}), looking the objects up");

    // Whatever the failure, the tree decides: an "already exists" (400) may be this very
    // call made a second time, and a 5xx or a broken connection may follow a commit.
    let (presence, stored) = match inspect(client, plan).await {
        Ok(found) => found,
        Err(lookup_error) => {
            let mut report = Report::new(
                Status::Unknown,
                format!(
                    "Gramps Web answered the creation with an error, and the tree could not \
                     be read afterwards ({lookup_error}): it is not known whether the {} \
                     were created. Call again with the same idempotency_key: it finds out, \
                     and creates nothing twice.",
                    count(plan.records.len())
                ),
            );
            report.error = Some(post_error.to_string());
            report.records = with_status(
                record_reports(plan, &Stored::new(), RecordStatus::Present),
                RecordStatus::Unknown,
            );
            return Err(Box::new(report));
        }
    };
    match presence {
        Presence::All => {
            // "Already exists" is the expected answer to a call made again; anything else
            // is a failure that came after the commit.
            let how = match &post_error {
                Error::Api { status: 400, .. } => Recorded::Before,
                other => Recorded::Despite(other.to_string()),
            };
            existing(plan, &stored).map(|records| (records, how))
        }
        Presence::Some => {
            let mut report = conflict(plan, &stored);
            report.error = Some(post_error.to_string());
            Err(Box::new(report))
        }
        Presence::None => {
            let objects = count(plan.records.len());
            let has_family = plan.records.iter().any(|r| r.kind == Kind::Family);
            let message = match &post_error {
                Error::Api { status: 403, .. } if has_family => format!(
                    "Gramps Web refused the creation and none of the {objects} exists: \
                     nothing was written. Creating a family also edits its members: the \
                     account needs the Editor role, not only Contributor."
                ),
                Error::Api {
                    status: 400..=499, ..
                } => format!(
                    "Gramps Web refused the creation and none of the {objects} exists: \
                     nothing was written. Fix what the error names, then call again with \
                     the same idempotency_key."
                ),
                // A timeout in front of Gramps Web answers while it is still working: the
                // objects may yet appear, and the same call then finds them.
                _ => format!(
                    "The creation failed and none of the {objects} exists: nothing was \
                     written, unless Gramps Web is still working on the request. Either \
                     way it is safe to call again with the same idempotency_key: nothing \
                     is created twice."
                ),
            };
            let mut report = Report::new(Status::NotCreated, message);
            report.error = Some(post_error.to_string());
            report.records = record_reports(plan, &stored, RecordStatus::Present);
            Err(Box::new(report))
        }
    }
}

/// The report lines for a creation Gramps Web answered: the Gramps ID of each record is
/// read from the transaction it returns.
fn created(plan: &Plan, transaction: &Value) -> Vec<RecordReport> {
    let mut gramps_ids: HashMap<(&str, &str), &str> = HashMap::new();
    for change in transaction.as_array().into_iter().flatten() {
        if let (Some("add"), Some(class), Some(handle), Some(gramps_id)) = (
            change["type"].as_str(),
            change["_class"].as_str(),
            change["handle"].as_str(),
            change["new"]["gramps_id"].as_str(),
        ) {
            gramps_ids.insert((class, handle), gramps_id);
        }
    }
    plan.records
        .iter()
        .map(|record| RecordReport {
            reference: record.reference.clone(),
            kind: record.kind,
            handle: record.handle.clone(),
            gramps_id: gramps_ids
                .get(&(record.kind.class(), record.handle.as_str()))
                .map(|gramps_id| gramps_id.to_string()),
            status: RecordStatus::Created,
        })
        .collect()
}

/// Adds the links of each attach entry to its object: read, add what is missing, write
/// back with `If-Match`, starting over if someone else wrote in between. An entry that
/// fails does not stop the others.
///
/// As for the creation, an error is not taken to mean that nothing was written: after
/// one, the object is read again and the entry reported as the tree has it.
async fn attach(client: &GrampsClient, plan: &Plan) -> Vec<AttachReport> {
    let mut reports = Vec::with_capacity(plan.attach.len());
    for entry in &plan.attach {
        let mut applied = None;
        let result =
            update::read_modify_write(client, entry.kind.endpoint(), &entry.to, |object| {
                let outcome = entry.apply(object).map_err(Error::Parse)?;
                let edit = if outcome.added.is_empty() {
                    Edit::Skip
                } else {
                    Edit::Write
                };
                applied = Some(outcome);
                Ok(edit)
            })
            .await;
        let mut report = AttachReport {
            to: entry.to.clone(),
            kind: entry.kind,
            status: AttachStatus::Failed,
            added: Vec::new(),
            already_present: Vec::new(),
            error: None,
        };
        match (result, applied) {
            (Ok(_), Some(applied)) => {
                report.status = if applied.added.is_empty() {
                    AttachStatus::AlreadyPresent
                } else {
                    AttachStatus::Added
                };
                report.added = applied.added;
                report.already_present = applied.already_present;
            }
            (Ok(_), None) => {
                report.error = Some("the object was not read".to_string());
            }
            (Err(error), applied) => {
                tracing::debug!("attach to {} failed ({error}), reading it again", entry.to);
                match held_links(client, entry).await {
                    // Every link is there. Those the first read did not find were
                    // written by this call, whatever the answer to the write was.
                    Ok(now) if now.added.is_empty() => match applied {
                        Some(before) if !before.added.is_empty() => {
                            report.status = AttachStatus::Added;
                            report.added = before.added;
                            report.already_present = before.already_present;
                            report.error = Some(error.to_string());
                        }
                        _ => {
                            report.status = AttachStatus::AlreadyPresent;
                            report.already_present = now.already_present;
                        }
                    },
                    Ok(now) => {
                        report.already_present = now.already_present;
                        report.error = Some(error.to_string());
                    }
                    Err(read_error) => {
                        report.status = AttachStatus::Unknown;
                        report.error = Some(format!(
                            "{error}; and the object could not be read again: {read_error}"
                        ));
                    }
                }
            }
        }
        reports.push(report);
    }
    reports
}

/// Reads the object of an attach entry and tells which of its links it holds
/// (`already_present`) and which it lacks (`added`: what applying the entry would add).
/// Nothing is written.
async fn held_links(client: &GrampsClient, entry: &PlannedAttach) -> Result<plan::Applied> {
    let path = format!("/api/{}/{}", entry.kind.endpoint(), entry.to);
    let mut object: Value = client.get(&path).await?;
    entry.apply(&mut object).map_err(Error::Parse)
}

/// The report of a call whose records are in the tree.
fn finished(records: Vec<RecordReport>, how: Recorded, attach: Vec<AttachReport>) -> Report {
    let created = !records.is_empty();
    let mut message = match (records.len(), how) {
        (0, _) => String::new(),
        (records, Recorded::Now) => format!("Created {} in one transaction.", count(records)),
        (records, Recorded::Before) => format!(
            "Already recorded: all {} exist as described, nothing was created again.",
            count(records)
        ),
        (records, Recorded::Despite(error)) => format!(
            "Recorded: Gramps Web answered the creation with an error ({error}), but all {} \
             exist as described. Nothing was created twice.",
            count(records)
        ),
    };

    let with_status =
        |status: AttachStatus| attach.iter().filter(|entry| entry.status == status).count();
    let added = with_status(AttachStatus::Added);
    let failed = with_status(AttachStatus::Failed);
    let unknown = with_status(AttachStatus::Unknown);
    if !attach.is_empty() {
        if !message.is_empty() {
            message.push(' ');
        }
        message.push_str(&format!(
            "Attach: links added to {added} of {}, {} already held theirs, {failed} failed.",
            count(attach.len()),
            with_status(AttachStatus::AlreadyPresent),
        ));
        let despite = attach
            .iter()
            .filter(|entry| entry.status == AttachStatus::Added && entry.error.is_some())
            .count();
        if despite > 0 {
            message.push_str(&format!(
                " Gramps Web answered {despite} of these writes with an error, but the links \
                 are there."
            ));
        }
        if failed > 0 {
            message.push_str(
                " The failed entries were read again and do not hold their links: they were \
                 not written.",
            );
        }
        if unknown > 0 {
            message.push_str(&format!(
                " {} could not be read again after the error: whether its links were \
                 written is not known.",
                count(unknown)
            ));
        }
    }
    if failed + unknown > 0 {
        if created {
            message.push_str(" The records are in the tree.");
        }
        message.push_str(
            " Call again with the same idempotency_key to finish: it adds the links that are \
             missing, nothing is created or attached twice.",
        );
    }

    let status = if failed + unknown > 0 {
        Status::AttachIncomplete
    } else {
        Status::Ok
    };
    let mut report = Report::new(status, message);
    report.records = records;
    report.attach = attach;
    report
}

/// `dry_run`: the plan, and what the tree already holds of it. Nothing is written.
async fn dry_run(client: &GrampsClient, plan: Plan) -> Report {
    let (found, stored) = if plan.records.is_empty() {
        (Presence::None, Stored::new())
    } else {
        match fetch_planned(client, &plan).await {
            Ok(stored) => (presence(&plan, &stored), stored),
            Err(error) => return Report::references_unchecked(&error),
        }
    };

    let mut report = Report::new(Status::DryRun, String::new());
    let outcome = match found {
        Presence::None if plan.records.is_empty() => "only attach its links".to_string(),
        Presence::None => {
            report.records = with_status(
                record_reports(&plan, &stored, RecordStatus::Present),
                RecordStatus::WouldCreate,
            );
            format!("create {}", count(plan.records.len()))
        }
        Presence::Some => {
            report.records = record_reports(&plan, &stored, RecordStatus::Present);
            "fail with a conflict: some of its objects already exist and others do not".to_string()
        }
        Presence::All => match existing(&plan, &stored) {
            Ok(records) => {
                report.records = records;
                "create nothing: its objects are already recorded as described".to_string()
            }
            Err(different) => {
                let different = *different;
                report.records = different.records;
                report.differences = different.differences;
                "fail: its objects exist but not as described (see `differences`)".to_string()
            }
        },
    };
    report.message = format!(
        "Dry run: the input is valid and nothing was written. The same call without \
         dry_run would {outcome}."
    );
    report.plan = Some(plan);
    report
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    fn plan() -> Plan {
        let input: CreateRecordsInput = serde_json::from_value(json!({
            "idempotency_key": "register-12/image-45/baptism-7",
            "records": [
                {"ref": "child", "type": "person", "first_name": "Odile", "surname": "Marchetti"},
                {"ref": "parents", "type": "family", "children": ["@child"]},
            ],
        }))
        .expect("the test input should parse");
        Draft::new(&input)
            .finish(&Known::default())
            .expect("the test input should be valid")
    }

    #[test]
    fn created_reads_the_gramps_ids_of_the_added_objects() {
        let plan = plan();
        let (child, parents) = (&plan.records[0].handle, &plan.records[1].handle);
        // A family rewrites its members: the transaction also lists the child as updated.
        let transaction = json!([
            {"_class": "Person", "handle": child, "type": "add", "old": null,
             "new": {"gramps_id": "I0042"}},
            {"_class": "Person", "handle": child, "type": "update",
             "old": {"gramps_id": "I0042"}, "new": {"gramps_id": "I0042"}},
            {"_class": "Family", "handle": parents, "type": "add", "old": null,
             "new": {"gramps_id": "F0007"}},
        ]);

        let records = created(&plan, &transaction);
        let summary: Vec<_> = records
            .iter()
            .map(|r| (r.reference.as_str(), r.gramps_id.as_deref(), r.status))
            .collect();
        assert_eq!(
            summary,
            [
                ("child", Some("I0042"), RecordStatus::Created),
                ("parents", Some("F0007"), RecordStatus::Created),
            ]
        );
    }

    #[test]
    fn created_copes_with_an_answer_it_cannot_read() {
        let records = created(&plan(), &json!({"unexpected": true}));
        assert_eq!(records.len(), 2);
        assert!(records.iter().all(|record| record.gramps_id.is_none()));
    }

    #[test]
    fn presence_counts_the_planned_objects_found() {
        let plan = plan();
        let mut stored = Stored::new();
        assert!(matches!(presence(&plan, &stored), Presence::None));
        stored.insert(
            (Kind::Person, plan.records[0].handle.clone()),
            json!({"gramps_id": "I0042"}),
        );
        assert!(matches!(presence(&plan, &stored), Presence::Some));
        stored.insert((Kind::Family, plan.records[1].handle.clone()), json!({}));
        assert!(matches!(presence(&plan, &stored), Presence::All));

        let records = record_reports(&plan, &stored, RecordStatus::Present);
        assert_eq!(records[0].gramps_id.as_deref(), Some("I0042"));
        assert_eq!(records[1].gramps_id, None);
    }

    #[test]
    fn a_report_serializes_without_its_empty_parts() {
        let report = finished(created(&plan(), &json!([])), Recorded::Now, Vec::new());
        assert!(!report.is_error());
        let value = serde_json::to_value(&report).expect("the report should serialize");
        assert_eq!(value["status"], "ok");
        assert_eq!(value["message"], "Created 2 objects in one transaction.");
        assert_eq!(value["records"][0]["ref"], "child");
        assert_eq!(value["records"][0]["type"], "person");
        assert_eq!(value["records"][0]["status"], "created");
        for absent in ["problems", "error", "differences", "attach", "plan"] {
            assert!(value.get(absent).is_none(), "`{absent}` should be left out");
        }
    }

    fn attach_report(to: &str, status: AttachStatus, error: Option<&str>) -> AttachReport {
        AttachReport {
            to: to.to_string(),
            kind: Kind::Person,
            status,
            added: match status {
                AttachStatus::Added => vec![AttachLink::Note {
                    note: "NOTE1".to_string(),
                }],
                _ => Vec::new(),
            },
            already_present: Vec::new(),
            error: error.map(str::to_string),
        }
    }

    #[test]
    fn a_failed_attach_makes_the_report_an_error_that_says_what_to_do() {
        let attach = vec![
            attach_report("PERSON1", AttachStatus::Added, None),
            attach_report(
                "PERSON2",
                AttachStatus::Failed,
                Some("API error 500: database is locked"),
            ),
        ];
        let report = finished(Vec::new(), Recorded::Before, attach);
        assert_eq!(report.status, Status::AttachIncomplete);
        assert!(report.is_error());
        assert_eq!(
            report.message,
            "Attach: links added to 1 of 2 objects, 0 already held theirs, 1 failed. The \
             failed entries were read again and do not hold their links: they were not \
             written. Call again with the same idempotency_key to finish: it adds the links \
             that are missing, nothing is created or attached twice."
        );
    }

    /// An error after the write went through is not a failure, and a failure that could
    /// not be checked is not called "not written".
    #[test]
    fn the_report_tells_a_write_that_went_through_from_one_it_could_not_check() {
        let despite = vec![attach_report(
            "PERSON1",
            AttachStatus::Added,
            Some("API error 500: search index"),
        )];
        let report = finished(Vec::new(), Recorded::Before, despite);
        assert_eq!(report.status, Status::Ok);
        assert_eq!(
            report.message,
            "Attach: links added to 1 of 1 object, 0 already held theirs, 0 failed. Gramps \
             Web answered 1 of these writes with an error, but the links are there."
        );

        let unknown = vec![
            attach_report("PERSON1", AttachStatus::AlreadyPresent, None),
            attach_report("PERSON2", AttachStatus::Unknown, Some("API error 502")),
        ];
        let report = finished(created(&plan(), &json!([])), Recorded::Now, unknown);
        assert_eq!(report.status, Status::AttachIncomplete);
        assert_eq!(
            report.message,
            "Created 2 objects in one transaction. Attach: links added to 0 of 2 objects, 1 \
             already held theirs, 0 failed. 1 object could not be read again after the \
             error: whether its links were written is not known. The records are in the \
             tree. Call again with the same idempotency_key to finish: it adds the links \
             that are missing, nothing is created or attached twice."
        );
    }

    #[test]
    fn invalid_reports_count_their_problems() {
        let report = Report::invalid(vec!["`idempotency_key` is empty".to_string()]);
        assert!(report.is_error());
        assert_eq!(
            report.message,
            "The input has 1 problem. Nothing was written. Fix it and call again."
        );
    }
}
