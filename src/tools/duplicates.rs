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

//! `find_duplicates`: looks for people (or couples) already in the tree that resemble the one
//! about to be created. Read-only. The comparison itself lives in [`matching`]; this file
//! only fetches what it needs and shapes the answer.
//!
//! People are never fetched whole: one `POST /api/people/query/` per 1000 people with a
//! narrow `select`, then one `POST /api/families/query/` for the families of the shortlist.

pub mod matching;

use std::collections::{HashMap, HashSet};

use serde_json::{json, Value};

use crate::{
    client::{Error, GrampsClient, Result},
    tools::query,
};
use matching::{
    fold, listed_score, score_partner, score_person, score_relative, DateInfo, Given, NameForm,
    Person, Query, Relative, Scored, Surname, MIN_SCORE, RELATIVE_AGREES,
};

/// At most this many people are compared; past it the answer says it is incomplete.
pub const MAX_PEOPLE: usize = 20_000;
/// Largest page the query endpoints accept.
const PAGE_SIZE: usize = 1000;
const DEFAULT_LIMIT: usize = 10;
const MAX_LIMIT: usize = 50;
const DEFAULT_TOLERANCE: u32 = 5;
/// How many of the best name/date matches get their parents and spouses resolved when the
/// request names a relative (or a place) that can still change the ranking.
pub const SHORTLIST: usize = 200;
/// Family handles per `handle in [...]` query.
const HANDLES_PER_QUERY: usize = 500;
/// In couple mode, a partner under other first names is only a hint next to a partner who
/// scores at least this.
const PARTNER_SUPPORT: i32 = 40;

const PERSON_COLUMNS: &[&str] = &[
    "handle",
    "gramps_id",
    "primary_name.first_name",
    "primary_name.surname_list",
    "alternate_names",
    "gender",
    "family_list",
    "parent_family_list",
    "birth.date.sortval",
    "birth.date.dateval",
    "birth.date.modifier",
    "birth.date.quality",
    "death.date.sortval",
    "death.date.dateval",
    "death.date.modifier",
    "death.date.quality",
];

const FAMILY_COLUMNS: &[&str] = &[
    "handle",
    "gramps_id",
    "father_handle",
    "mother_handle",
    "child_ref_list",
];

const PLACE_COLUMNS: &[&str] = &["handle", "birth.place.name.value", "death.place.name.value"];

const NOTE: &str = "Hints only, never proof: read both records before merging anything. \
Nothing was written.";

/// The `find_duplicates` arguments, as plain values (the schema type lives in
/// `server/params.rs`).
#[derive(Debug, Default, Clone)]
pub struct Request {
    /// `false`: candidate mode (a person). `true`: couple mode (a family).
    pub couple: bool,
    pub surname: Option<String>,
    pub first_name: Option<String>,
    pub gender: Option<i32>,
    pub birth: Option<String>,
    pub death: Option<String>,
    pub tolerance_years: Option<u32>,
    pub place: Option<String>,
    pub father: Option<String>,
    pub mother: Option<String>,
    pub spouse: Option<String>,
    pub limit: Option<u32>,
}

/// The bounds of one call. They are arguments so that a test can reach each of them on a
/// tree of a handful of people.
#[derive(Debug, Clone, Copy)]
pub struct Limits {
    /// At most this many people are compared.
    pub max_people: usize,
    /// People read per request.
    pub page_size: usize,
    /// How many of the best name and date matches get their parents and spouses resolved.
    pub shortlist: usize,
}

impl Default for Limits {
    fn default() -> Self {
        Self {
            max_people: MAX_PEOPLE,
            page_size: PAGE_SIZE,
            shortlist: SHORTLIST,
        }
    }
}

pub async fn find_duplicates(client: &GrampsClient, request: Request) -> Result<Value> {
    find_duplicates_within(client, request, Limits::default()).await
}

/// [`find_duplicates`] within the given [`Limits`].
pub async fn find_duplicates_within(
    client: &GrampsClient,
    request: Request,
    limits: Limits,
) -> Result<Value> {
    if request.couple {
        find_couples(client, &request, limits).await
    } else {
        find_candidates(client, &request, limits).await
    }
}

/// The text of a failed call: what was (not) compared, and what to do next. A plain
/// `Error::to_string()` would leave the model free to read a failure as "no duplicate".
pub fn explain(error: &Error) -> String {
    const NOT_COMPARED: &str = "Nothing was compared, so this is not a \"no duplicate\" \
answer, and nothing was written.";
    let too_old = "find_duplicates reads the tree through POST /api/people/query/ and \
/api/families/query/, which need Gramps Web API 3.23 or newer: on this server, look for \
duplicates with `search` or `list_objects` instead.";
    match error {
        Error::Validation(_) => error.to_string(),
        Error::NotFound(path) if path.contains("/query") => {
            format!("{path} does not exist on this Gramps Web server. {too_old} {NOT_COMPARED}")
        }
        Error::Api { status: 422, body } => {
            format!("Gramps Web rejected the query (422): {body}. {too_old} {NOT_COMPARED}")
        }
        other => format!(
            "find_duplicates could not read the tree: {other}. {NOT_COMPARED} Retry, or look \
for duplicates with `search` in the meantime."
        ),
    }
}

/// The people that were compared, and how to find one of them again.
struct Tree {
    people: Vec<Person>,
    by_handle: HashMap<String, usize>,
    by_gramps_id: HashMap<String, usize>,
    /// `false` when the cap was reached before the last person.
    complete: bool,
}

impl Tree {
    fn person(&self, handle: &str) -> Option<&Person> {
        self.by_handle.get(handle).map(|&i| &self.people[i])
    }

    /// A person by handle or by Gramps ID.
    fn find(&self, key: &str) -> Option<&Person> {
        self.person(key)
            .or_else(|| self.by_gramps_id.get(key).map(|&i| &self.people[i]))
    }
}

struct Family {
    handle: String,
    gramps_id: String,
    father: Option<String>,
    mother: Option<String>,
    children: usize,
}

fn columns(names: &[&str]) -> Option<Vec<String>> {
    Some(names.iter().map(|s| s.to_string()).collect())
}

fn strings(value: &Value) -> Vec<String> {
    value
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .map(str::to_string)
        .collect()
}

fn items(page: &Value) -> Result<&Vec<Value>> {
    page["items"]
        .as_array()
        .ok_or_else(|| Error::Parse("query response has no `items` array".to_string()))
}

/// A name of a person: the primary one, or an alternate one when `primary` is given.
fn name_form(first_name: &Value, surname_list: &Value, primary: Option<&NameForm>) -> NameForm {
    let surnames: Vec<String> = surname_list
        .as_array()
        .into_iter()
        .flatten()
        .map(|s| {
            let prefix = s["prefix"].as_str().unwrap_or("");
            let surname = s["surname"].as_str().unwrap_or("");
            format!("{prefix} {surname}").trim().to_string()
        })
        .filter(|s| !s.is_empty())
        .collect();
    let first_name = first_name.as_str().unwrap_or("");
    match primary {
        Some(primary) => NameForm::alternate(first_name, &surnames, primary),
        None => NameForm::new(first_name, &surnames, false),
    }
}

/// `event` is "birth" or "death". The columns are null when the person has no such event,
/// which includes a birth event that is not flagged as the birth (`birth_ref_index` -1).
fn date_from_row(row: &Value, event: &str) -> Option<DateInfo> {
    let field = |name: &str| row.get(format!("{event}.date.{name}"));
    let number = |name: &str| field(name).and_then(Value::as_i64);
    // `dateval` is [day, month, year, ...]: a 0 means that part is unknown.
    let known = |part: usize| {
        field("dateval")
            .and_then(|v| v.get(part))
            .and_then(Value::as_i64)
            .is_none_or(|n| n != 0)
    };
    DateInfo::from_gramps(
        number("sortval")?,
        known(0),
        known(1),
        number("modifier").unwrap_or(0),
        number("quality").unwrap_or(0),
    )
}

/// One row of the people query (see [`PERSON_COLUMNS`]) as a [`Person`].
fn person_from_row(row: &Value) -> Option<Person> {
    let primary = name_form(
        &row["primary_name.first_name"],
        &row["primary_name.surname_list"],
        None,
    );
    let alternates = row["alternate_names"].as_array().into_iter().flatten();
    let alternates: Vec<NameForm> = alternates
        .map(|n| name_form(&n["first_name"], &n["surname_list"], Some(&primary)))
        .collect();
    let mut names = vec![primary];
    names.extend(alternates);
    Some(Person {
        handle: row["handle"].as_str()?.to_string(),
        gramps_id: row["gramps_id"].as_str().unwrap_or("").to_string(),
        names,
        gender: row["gender"].as_i64().unwrap_or(2),
        birth: date_from_row(row, "birth"),
        death: date_from_row(row, "death"),
        family_list: strings(&row["family_list"]),
        parent_family_list: strings(&row["parent_family_list"]),
    })
}

/// Reads every person of the tree, `limits.page_size` at a time, up to `limits.max_people`.
async fn scan_people(client: &GrampsClient, limits: Limits) -> Result<Tree> {
    let max_people = limits.max_people;
    let mut people: Vec<Person> = Vec::new();
    let mut after: Option<String> = None;
    let complete = loop {
        let limit = (max_people - people.len()).clamp(1, limits.page_size.max(1)) as u32;
        let page = query::query_object(
            client,
            "people",
            columns(PERSON_COLUMNS),
            None,
            None,
            Some(limit),
            after.take(),
            None,
        )
        .await?;
        people.extend(items(&page)?.iter().filter_map(person_from_row));
        // The server only hands out a cursor when more rows follow.
        match page["next_after"].as_str() {
            None => break true,
            Some(_) if people.len() >= max_people => break false,
            Some(cursor) => after = Some(cursor.to_string()),
        }
    };
    let index = |key: fn(&Person) -> &String| {
        people
            .iter()
            .enumerate()
            .map(|(i, p)| (key(p).clone(), i))
            .collect::<HashMap<_, _>>()
    };
    Ok(Tree {
        by_handle: index(|p| &p.handle),
        by_gramps_id: index(|p| &p.gramps_id),
        people,
        complete,
    })
}

/// `handle in [...]` for handles that came from the server. One that could break out of the
/// quoted string is left out rather than escaped: Gramps handles never contain such
/// characters.
fn handle_filter(handles: &[String]) -> Option<String> {
    let quoted: Vec<String> = handles
        .iter()
        .filter(|h| !h.contains(['"', '\\']))
        .map(|h| format!("\"{h}\""))
        .collect();
    (!quoted.is_empty()).then(|| format!("handle in [{}]", quoted.join(", ")))
}

async fn fetch_families(
    client: &GrampsClient,
    handles: &[String],
) -> Result<HashMap<String, Family>> {
    let mut families = HashMap::new();
    for chunk in handles.chunks(HANDLES_PER_QUERY) {
        let Some(filter) = handle_filter(chunk) else {
            continue;
        };
        let page = query::query_object(
            client,
            "families",
            columns(FAMILY_COLUMNS),
            Some(filter),
            None,
            Some(PAGE_SIZE as u32),
            None,
            None,
        )
        .await?;
        for row in items(&page)? {
            let text = |key: &str| {
                row[key]
                    .as_str()
                    .filter(|s| !s.is_empty())
                    .map(String::from)
            };
            let Some(handle) = text("handle") else {
                continue;
            };
            families.insert(
                handle.clone(),
                Family {
                    handle,
                    gramps_id: text("gramps_id").unwrap_or_default(),
                    father: text("father_handle"),
                    mother: text("mother_handle"),
                    children: row["child_ref_list"].as_array().map_or(0, Vec::len),
                },
            );
        }
    }
    Ok(families)
}

/// Birth and death place names of a few people, by person handle.
async fn fetch_places(
    client: &GrampsClient,
    handles: &[String],
) -> Result<HashMap<String, Vec<(&'static str, String)>>> {
    let mut places = HashMap::new();
    for chunk in handles.chunks(HANDLES_PER_QUERY) {
        let Some(filter) = handle_filter(chunk) else {
            continue;
        };
        let page = query::query_object(
            client,
            "people",
            columns(PLACE_COLUMNS),
            Some(filter),
            None,
            Some(PAGE_SIZE as u32),
            None,
            None,
        )
        .await?;
        for row in items(&page)? {
            let Some(handle) = row["handle"].as_str() else {
                continue;
            };
            let named: Vec<(&'static str, String)> = ["birth", "death"]
                .into_iter()
                .filter_map(|event| {
                    let name = row[format!("{event}.place.name.value")].as_str()?;
                    (!name.is_empty()).then(|| (event, name.to_string()))
                })
                .collect();
            places.insert(handle.to_string(), named);
        }
    }
    Ok(places)
}

/// Whether two place names share all the words of the shorter one ("Saint-Aubret" and
/// "Saint Aubret le Vieux").
fn same_place(a: &str, b: &str) -> bool {
    let (a, b) = (fold(a), fold(b));
    let a: HashSet<&str> = a.split_whitespace().collect();
    let b: HashSet<&str> = b.split_whitespace().collect();
    !a.is_empty() && !b.is_empty() && (a.is_subset(&b) || b.is_subset(&a))
}

/// A person given by Gramps ID or handle while the scan stopped at the cap: look that one
/// person up directly.
async fn lookup_person(client: &GrampsClient, key: &str) -> Result<Option<Person>> {
    let page = query::query_object(
        client,
        "people",
        columns(PERSON_COLUMNS),
        Some(format!("handle == \"{key}\" or gramps_id == \"{key}\"")),
        None,
        Some(1),
        None,
        None,
    )
    .await?;
    Ok(items(&page)?.first().and_then(person_from_row))
}

/// Whether a `father`/`mother`/`spouse` argument is written like a handle or a Gramps ID
/// rather than like a name: one word with a digit in it.
fn like_an_id(text: &str) -> bool {
    text.chars().any(|c| c.is_ascii_digit())
        && text
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-')
}

/// Turns a `father`/`mother`/`spouse` argument into a [`Relative`]: a person of the tree
/// when the text is a handle or a Gramps ID, a name otherwise. A text written like an ID
/// that names nobody is an error, not a surname.
async fn resolve_relative(
    client: &GrampsClient,
    tree: &Tree,
    role: &str,
    text: &str,
    tolerance: i32,
) -> Result<Relative> {
    let text = text.trim();
    let known = |person: &Person| Relative::Known {
        handle: person.handle.clone(),
        query: Query::from_person(person, tolerance),
    };
    if let Some(person) = tree.find(text) {
        return Ok(known(person));
    }
    if like_an_id(text) {
        // The scan may have stopped at the cap before reaching that person.
        if !tree.complete {
            if let Some(person) = lookup_person(client, text).await? {
                return Ok(known(&person));
            }
        }
        return Err(Error::Validation(format!(
            "`{role}`: no person with handle or Gramps ID {text:?} in the tree. Nothing was \
compared. Pass an existing handle or Gramps ID, or a name."
        )));
    }
    let query = Query::from_name(text, tolerance);
    if !query.has_name() {
        return Err(Error::Validation(format!(
            "`{role}`: {text:?} is neither a person of the tree (handle or Gramps ID) nor a name"
        )));
    }
    Ok(Relative::Named(query))
}

fn tolerance_of(request: &Request) -> i32 {
    request
        .tolerance_years
        .unwrap_or(DEFAULT_TOLERANCE)
        .min(100) as i32
}

fn limit_of(request: &Request) -> usize {
    request
        .limit
        .map_or(DEFAULT_LIMIT, |n| (n as usize).clamp(1, MAX_LIMIT))
}

fn parse_date(name: &str, text: Option<&String>) -> Result<Option<DateInfo>> {
    text.map(|t| DateInfo::parse(t).map_err(|e| Error::Validation(format!("`{name}`: {e}"))))
        .transpose()
}

/// Handle, Gramps ID, name and dates of a person, for the answer. Empty fields are left out.
fn describe(person: &Person) -> Value {
    let mut out = json!({
        "handle": person.handle,
        "gramps_id": person.gramps_id,
        "name": person.display_name(),
    });
    let alternates: Vec<&str> = person
        .names
        .iter()
        .filter(|n| n.alternate && !n.display.is_empty())
        .map(|n| n.display.as_str())
        .collect();
    if !alternates.is_empty() {
        out["alternate_names"] = json!(alternates);
    }
    for (key, date) in [("birth", &person.birth), ("death", &person.death)] {
        if let Some(date) = date {
            out[key] = json!(date.display());
        }
    }
    out
}

/// The common head of both answers: how much was compared, and whether that was everything.
fn report(mode: &str, tree: &Tree, max_people: usize) -> Value {
    let mut out = json!({
        "mode": mode,
        "people_compared": tree.people.len(),
        "complete": tree.complete,
    });
    if !tree.complete {
        out["warning"] = json!(format!(
            "Only the first {max_people} people of the tree were compared (cap reached). A \
duplicate may exist among the others: this answer cannot rule one out. Check with `search` \
or `query_object` as well."
        ));
    }
    out
}

fn by_score_then_id(a: &(i32, &str), b: &(i32, &str)) -> std::cmp::Ordering {
    b.0.cmp(&a.0).then_with(|| a.1.cmp(b.1))
}

/// Says that the list was cut to `limit`, when it was.
fn truncation(out: &mut Value, what: &str, matches: usize, limit: usize) {
    out["matches"] = json!(matches);
    if matches > limit {
        out["truncated"] = json!(format!(
            "{matches} {what} matched; only the {limit} best are listed. Raise `limit` (at \
most {MAX_LIMIT}) or add a date, a parent or a spouse to tell them apart."
        ));
    }
}

/// The parents and spouses of a person, among the families that were fetched.
struct Kin<'a> {
    fathers: Vec<&'a Person>,
    mothers: Vec<&'a Person>,
    spouses: Vec<&'a Person>,
}

impl<'a> Kin<'a> {
    fn of(person: &Person, families: &HashMap<String, Family>, tree: &'a Tree) -> Self {
        let parents = |pick: fn(&Family) -> &Option<String>| -> Vec<&'a Person> {
            person
                .parent_family_list
                .iter()
                .filter_map(|f| families.get(f))
                .filter_map(|f| pick(f).as_deref())
                .filter_map(|h| tree.person(h))
                .collect()
        };
        let spouses = person
            .family_list
            .iter()
            .filter_map(|f| families.get(f))
            .filter_map(|f| match (f.father.as_deref(), f.mother.as_deref()) {
                (Some(h), other) if h == person.handle => other,
                (other, Some(h)) if h == person.handle => other,
                _ => None,
            })
            .filter_map(|h| tree.person(h))
            .collect();
        Self {
            fathers: parents(|f| &f.father),
            mothers: parents(|f| &f.mother),
            spouses,
        }
    }

    fn in_role(&self, role: &str) -> &[&'a Person] {
        match role {
            "father" => &self.fathers,
            "mother" => &self.mothers,
            _ => &self.spouses,
        }
    }
}

/// A person of the tree and how they compare with the query.
type Hit<'a> = (&'a Person, Scored);

fn family_handles<'a>(people: impl Iterator<Item = &'a Person>) -> Vec<String> {
    let mut handles: Vec<String> = people
        .flat_map(|p| p.parent_family_list.iter().chain(&p.family_list))
        .cloned()
        .collect();
    handles.sort();
    handles.dedup();
    handles
}

async fn find_candidates(
    client: &GrampsClient,
    request: &Request,
    limits: Limits,
) -> Result<Value> {
    let tolerance = tolerance_of(request);
    let limit = limit_of(request);
    let query = Query {
        surname: request.surname.as_deref().and_then(Surname::parse),
        given: Given::parse(request.first_name.as_deref().unwrap_or("")),
        gender: request.gender.map(i64::from).filter(|g| matches!(g, 0 | 1)),
        birth: parse_date("birth", request.birth.as_ref())?,
        death: parse_date("death", request.death.as_ref())?,
        tolerance,
        says: "record says",
        lone_word: None,
    };
    if !query.has_name() {
        return Err(Error::Validation(
            "candidate mode needs `surname` and/or `first_name`. To look for a couple, pass \
`mode: \"couple\"` with `father` and `mother`."
                .to_string(),
        ));
    }

    let tree = scan_people(client, limits).await?;

    let mut relatives: Vec<(&str, Relative)> = Vec::new();
    for (role, text) in [
        ("father", &request.father),
        ("mother", &request.mother),
        ("spouse", &request.spouse),
    ] {
        if let Some(text) = text {
            relatives.push((
                role,
                resolve_relative(client, &tree, role, text, tolerance).await?,
            ));
        }
    }
    // A parent or spouse given by handle cannot be the person looked for.
    let given_relatives: HashSet<&str> = relatives.iter().filter_map(|(_, r)| r.handle()).collect();

    let by_score = |(p, a): &Hit, (q, b): &Hit| {
        by_score_then_id(
            &(a.score, p.gramps_id.as_str()),
            &(b.score, q.gramps_id.as_str()),
        )
    };
    // People whose name matches, and people of that surname under other first names: the
    // latter are only listed on other evidence (see `listed_score`), and counted otherwise.
    let (mut pool, mut others): (Vec<Hit>, Vec<Hit>) = tree
        .people
        .iter()
        .filter(|p| !given_relatives.contains(p.handle.as_str()))
        .filter_map(|p| score_person(&query, p).map(|s| (p, s)))
        .partition(|(_, s)| !s.first_names_differ);
    pool.sort_by(by_score);
    others.sort_by(by_score);
    let name_matches = pool.len();
    let other_first_names = others.len();

    // Relatives and places can lift a candidate, so they are resolved for a wider shortlist
    // than the answer; without them the ranking is already final.
    let reranks = !relatives.is_empty() || request.place.is_some();
    let shortlist = limits.shortlist.max(limit);
    if reranks {
        pool.truncate(shortlist);
        others.retain(|(_, s)| !s.gender_differs);
        others.truncate(shortlist);
    } else {
        pool.retain(|(_, s)| s.score >= MIN_SCORE);
        others.retain(|(_, s)| listed_score(s, s.score, false, false).is_some());
    }
    pool.extend(others);

    let mut families = HashMap::new();
    let mut places = HashMap::new();
    if reranks {
        let handles = family_handles(pool.iter().map(|(p, _)| *p));
        families = fetch_families(client, &handles).await?;
        if request.place.is_some() {
            let handles: Vec<String> = pool.iter().map(|(p, _)| p.handle.clone()).collect();
            places = fetch_places(client, &handles).await?;
        }
    }

    let mut ranked: Vec<(i32, &Person, Scored)> = Vec::with_capacity(pool.len());
    for (person, mut scored) in pool {
        let kin = Kin::of(person, &families, &tree);
        let mut score = scored.score;
        let (mut parent_agrees, mut spouse_agrees) = (false, false);
        for (role, wanted) in &relatives {
            if let Some((points, reason)) = score_relative(role, wanted, kin.in_role(role)) {
                score += points;
                scored.reasons.push(reason);
                if points >= RELATIVE_AGREES {
                    match *role {
                        "spouse" => spouse_agrees = true,
                        _ => parent_agrees = true,
                    }
                }
            }
        }
        if let Some(wanted) = &request.place {
            let named = places.get(&person.handle).map_or(&[][..], Vec::as_slice);
            if let Some((event, name)) = named.iter().find(|(_, name)| same_place(wanted, name)) {
                score += 6;
                scored
                    .reasons
                    .push(format!("{event} place matches ({name})"));
            }
        }
        if let Some(score) = listed_score(&scored, score, parent_agrees, spouse_agrees) {
            ranked.push((score, person, scored));
        }
    }
    ranked.sort_by(|(a, p, _), (b, q, _)| {
        by_score_then_id(&(*a, p.gramps_id.as_str()), &(*b, q.gramps_id.as_str()))
    });
    let matches = ranked.len();
    let unlisted_first_names =
        other_first_names - ranked.iter().filter(|r| r.2.first_names_differ).count();
    ranked.truncate(limit);

    // Without relatives to compare, the families are only read for the people listed.
    if !reranks {
        let handles = family_handles(ranked.iter().map(|(_, p, _)| *p));
        families = fetch_families(client, &handles).await?;
    }

    let mut candidates: Vec<Value> = Vec::with_capacity(ranked.len());
    for (score, person, scored) in ranked {
        let kin = Kin::of(person, &families, &tree);
        let mut entry = describe(person);
        let named = places.get(&person.handle).map_or(&[][..], Vec::as_slice);
        for (event, name) in named {
            entry[format!("{event}_place")] = json!(name);
        }
        let with_role = |role: &str, people: &[&Person]| -> Vec<Value> {
            people
                .iter()
                .map(|p| {
                    let mut out = describe(p);
                    out["role"] = json!(role);
                    out
                })
                .collect()
        };
        let parents = [
            with_role("father", &kin.fathers),
            with_role("mother", &kin.mothers),
        ]
        .concat();
        if !parents.is_empty() {
            entry["parents"] = json!(parents);
        }
        if !kin.spouses.is_empty() {
            entry["spouses"] = json!(kin.spouses.iter().map(|p| describe(p)).collect::<Vec<_>>());
        }
        entry["score"] = json!(score);
        entry["reasons"] = json!(scored.reasons);
        candidates.push(entry);
    }

    let mut out = report("candidate", &tree, limits.max_people);
    if reranks && name_matches > shortlist {
        out["shortlist_warning"] = json!(format!(
            "{name_matches} people match by name; only the {shortlist} best by name and dates \
were compared with the parents, spouse and place given. Add a birth year or a fuller name to \
narrow it down."
        ));
    }
    truncation(&mut out, "people", matches, limit);
    if unlisted_first_names > 0 {
        out["same_surname_other_first_name"] = json!(unlisted_first_names);
        out["hint"] = json!(format!(
            "{unlisted_first_names} more people have this surname (or a close spelling) under \
first names that do not match {:?}; they are not listed. A translated first name or a nickname \
is not recognised: if the tree may hold this person under another first name, call again \
without `first_name`.",
            query.given.display
        ));
    }
    out["candidates"] = json!(candidates);
    out["note"] = json!(NOTE);
    Ok(out)
}

async fn find_couples(client: &GrampsClient, request: &Request, limits: Limits) -> Result<Value> {
    let tolerance = tolerance_of(request);
    let limit = limit_of(request);
    let (Some(father), Some(mother)) = (&request.father, &request.mother) else {
        return Err(Error::Validation(
            "couple mode needs both `father` and `mother`, each a handle, a Gramps ID or a \
name. To look for one person, use `mode: \"candidate\"`."
                .to_string(),
        ));
    };

    let tree = scan_people(client, limits).await?;
    let father = resolve_relative(client, &tree, "father", father, tolerance).await?;
    let mother = resolve_relative(client, &tree, "mother", mother, tolerance).await?;

    // Everyone who could stand on each side: the person given, a namesake, or someone of
    // the same surname under other first names (only kept next to a partner who matches).
    let side = |role: &str, wanted: &Relative| -> HashMap<&str, Scored> {
        tree.people
            .iter()
            .filter_map(|p| score_partner(role, wanted, p).map(|s| (p.handle.as_str(), s)))
            .collect()
    };
    let fathers = side("father", &father);
    let mothers = side("mother", &mother);
    let families_of = |side: &HashMap<&str, Scored>| -> HashSet<&String> {
        side.keys()
            .filter_map(|h| tree.person(h))
            .flat_map(|p| &p.family_list)
            .collect()
    };
    let mut shared: Vec<String> = families_of(&fathers)
        .intersection(&families_of(&mothers))
        .map(|h| h.to_string())
        .collect();
    shared.sort();
    let families = fetch_families(client, &shared).await?;

    let mut found: Vec<(i32, &Family, Value)> = Vec::new();
    for family in families.values() {
        // Each partner is compared on their own side: the father given with the family's
        // father, the mother given with its mother.
        let partner = |handle: &Option<String>, side: &HashMap<&str, Scored>| {
            let person = tree.person(handle.as_deref()?)?;
            Some((person, side.get(person.handle.as_str())?.clone()))
        };
        let (Some((his, he)), Some((hers, she))) = (
            partner(&family.father, &fathers),
            partner(&family.mother, &mothers),
        ) else {
            continue;
        };
        // Other first names on one side are a hint only when the other side is a real match.
        let unsupported = |one: &Scored, other: &Scored| {
            one.first_names_differ && (other.first_names_differ || other.score < PARTNER_SUPPORT)
        };
        if unsupported(&he, &she) || unsupported(&she, &he) {
            continue;
        }
        let score = (he.score + she.score) / 2;
        if score < MIN_SCORE {
            continue;
        }
        let reasons = [he.reasons, she.reasons].concat();
        let entry = json!({
            "handle": family.handle,
            "gramps_id": family.gramps_id,
            "father": describe(his),
            "mother": describe(hers),
            "children": family.children,
            "score": score,
            "reasons": reasons,
        });
        found.push((score, family, entry));
    }
    found.sort_by(|(a, f, _), (b, g, _)| {
        by_score_then_id(&(*a, f.gramps_id.as_str()), &(*b, g.gramps_id.as_str()))
    });
    let matches = found.len();
    found.truncate(limit);

    let mut out = report("couple", &tree, limits.max_people);
    truncation(&mut out, "families", matches, limit);
    out["families"] = json!(found.into_iter().map(|f| f.2).collect::<Vec<_>>());
    out["note"] = json!(NOTE);
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_query_row_becomes_a_person() {
        let row = json!({
            "handle": "h1",
            "gramps_id": "I0001",
            "primary_name.first_name": "Jean Joseph",
            "primary_name.surname_list": [{"prefix": "de", "surname": "Launoy"}],
            "alternate_names": [
                {"first_name": "Joseph", "surname_list": [{"prefix": "", "surname": "Delaunoy"}]}
            ],
            "gender": 1,
            "family_list": ["f1"],
            "parent_family_list": ["f0"],
            "birth.date.sortval": 2_396_394,
            "birth.date.dateval": [0, 0, 1849, false],
            "birth.date.modifier": 0,
            "birth.date.quality": 1,
            "death.date.sortval": null,
            "death.date.dateval": null,
            "death.date.modifier": null,
            "death.date.quality": null,
        });
        let person = person_from_row(&row).unwrap();
        assert_eq!(person.handle, "h1");
        assert_eq!(person.display_name(), "Jean Joseph de Launoy");
        assert_eq!(person.names.len(), 2);
        assert!(person.names[1].alternate);
        assert_eq!(person.gender, 1);
        assert_eq!(person.family_list, vec!["f1"]);
        assert_eq!(person.parent_family_list, vec!["f0"]);
        assert_eq!(person.birth.unwrap().display(), "estimated 1849");
        assert_eq!(person.death, None);
        assert_eq!(
            describe(&person_from_row(&row).unwrap()),
            json!({
                "handle": "h1",
                "gramps_id": "I0001",
                "name": "Jean Joseph de Launoy",
                "alternate_names": ["Joseph Delaunoy"],
                "birth": "estimated 1849",
            })
        );
    }

    #[test]
    fn an_alternate_name_of_a_row_takes_the_primary_first_name() {
        let row = json!({
            "handle": "h1",
            "primary_name.first_name": "Ursule",
            "primary_name.surname_list": [{"prefix": "", "surname": "Pralong"}],
            "alternate_names": [
                {"first_name": "", "surname_list": [{"prefix": "", "surname": "Vernay"}]},
                {"first_name": "", "surname_list": []},
            ],
        });
        let person = person_from_row(&row).unwrap();
        assert_eq!(person.names[1].given, person.names[0].given);
        assert_eq!(person.names[1].display, "Vernay");
        // What is listed is what the tree holds, and an empty name is not listed.
        assert_eq!(describe(&person)["alternate_names"], json!(["Vernay"]));
    }

    #[test]
    fn ids_are_told_from_names() {
        for id in ["I0001", "F12", "d00000000000000000000000000d0001", "I-12_b"] {
            assert!(like_an_id(id), "{id}");
        }
        for name in [
            "Dorval",
            "Jean Dorval",
            "Dorval, Jean",
            "Louis 14",
            "d'Aubrécourt",
            "",
        ] {
            assert!(!like_an_id(name), "{name}");
        }
    }

    #[test]
    fn a_row_with_nothing_but_a_handle_still_parses() {
        let person = person_from_row(&json!({"handle": "h1"})).unwrap();
        assert_eq!(person.display_name(), "");
        assert_eq!(person.gender, 2);
        assert_eq!(person.birth, None);
        assert_eq!(person_from_row(&json!({"gramps_id": "I0001"})), None);
    }

    #[test]
    fn a_text_only_date_is_no_date() {
        let row = json!({
            "handle": "h1",
            "birth.date.sortval": 0,
            "birth.date.dateval": [0, 0, 0, false],
            "birth.date.modifier": 6,
            "birth.date.quality": 0,
        });
        assert_eq!(person_from_row(&row).unwrap().birth, None);
    }

    #[test]
    fn handle_filter_quotes_handles_and_drops_unsafe_ones() {
        let handles = ["a1".to_string(), "b\"2".to_string(), "c3".to_string()];
        assert_eq!(
            handle_filter(&handles).as_deref(),
            Some(r#"handle in ["a1", "c3"]"#)
        );
        assert_eq!(handle_filter(&[]), None);
    }

    #[test]
    fn places_match_on_shared_words() {
        assert!(same_place("Saint-Aubret", "saint aubret"));
        assert!(same_place("Saint-Aubret", "Saint-Aubret-le-Vieux"));
        assert!(!same_place("Saint-Aubret", "Saint-Vaubrel"));
        assert!(!same_place("", "Saint-Aubret"));
    }

    #[test]
    fn limits_and_tolerance_have_defaults_and_bounds() {
        let mut request = Request::default();
        assert_eq!((limit_of(&request), tolerance_of(&request)), (10, 5));
        request.limit = Some(0);
        request.tolerance_years = Some(0);
        assert_eq!((limit_of(&request), tolerance_of(&request)), (1, 0));
        request.limit = Some(500);
        request.tolerance_years = Some(500);
        assert_eq!((limit_of(&request), tolerance_of(&request)), (50, 100));
    }

    #[test]
    fn errors_say_that_nothing_was_compared() {
        let missing = explain(&Error::NotFound("/api/people/query/".to_string()));
        assert!(missing.contains("3.23"), "{missing}");
        assert!(
            missing.contains("not a \"no duplicate\" answer"),
            "{missing}"
        );
        assert!(missing.contains("nothing was written"), "{missing}");

        let rejected = explain(&Error::Api {
            status: 422,
            body: "invalid select entry".to_string(),
        });
        assert!(rejected.contains("invalid select entry"), "{rejected}");
        assert!(rejected.contains("3.23"), "{rejected}");

        let down = explain(&Error::Api {
            status: 500,
            body: "boom".to_string(),
        });
        assert!(down.contains("boom") && down.contains("Retry"), "{down}");
        assert!(down.contains("not a \"no duplicate\" answer"), "{down}");

        let input = explain(&Error::Validation("`birth`: bad".to_string()));
        assert_eq!(input, "invalid input: `birth`: bad");
    }
}
