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

//! `check_integrity` end to end. Each check's own logic is unit-tested in
//! `src/tools/integrity/checks.rs`; here the broken states are the ones a real Gramps Web
//! stores when asked to (most of them: it accepts a lot), so the tests also prove the tool
//! reads what the query endpoints really return. The few states the API refuses to create,
//! and the servers that lack an endpoint or queue their verification, are played by a mock
//! at the end of the file.
//!
//! The broken states are written with plain REST calls through the fixture's client
//! rather than through `update_*`: the point is the state, not how the tools reach it.

#[path = "support/helpers.rs"]
mod common;
#[path = "support/mcp.rs"]
mod mcp;

use common::TestFixture;
use gramps_web_mcp_rs::client::GrampsClient;
use mcp::{expect_created_handle, expect_error_text, expect_ok, McpHarness};
use serde_json::{json, Value};

const ALL_CHECKS: [&str; 14] = [
    "family_backlinks",
    "not_a_family",
    "missing_reference",
    "same_father_and_mother",
    "child_listed_twice",
    "child_is_parent",
    "family_listed_twice",
    "duplicate_families",
    "duplicate_event_refs",
    "birth_death_index",
    "duplicate_sources",
    "duplicate_media",
    "empty_objects",
    "unused_objects",
];

/// `POST /api/{endpoint}/` and the handle of the object it created. The answer lists
/// every object the transaction touched; the new one is the `add` of the right class.
async fn add(client: &GrampsClient, endpoint: &str, body: Value) -> String {
    let class = match endpoint {
        "people" => "Person",
        "families" => "Family",
        "events" => "Event",
        "places" => "Place",
        "citations" => "Citation",
        "sources" => "Source",
        "repositories" => "Repository",
        "notes" => "Note",
        other => panic!("no class known for {other}"),
    };
    let created: Value = client
        .post(&format!("/api/{endpoint}/"), &body)
        .await
        .unwrap_or_else(|e| panic!("POST /api/{endpoint}/ failed: {e}"));
    created
        .as_array()
        .and_then(|items| {
            items
                .iter()
                .find(|item| item["_class"] == class && item["type"] == "add")
        })
        .and_then(|item| item["handle"].as_str())
        .unwrap_or_else(|| panic!("no new {class} in {created}"))
        .to_string()
}

async fn add_person(client: &GrampsClient, first_name: &str) -> String {
    add(
        client,
        "people",
        json!({"primary_name": {"first_name": first_name,
                                 "surname_list": [{"surname": "Quillfeather"}]}}),
    )
    .await
}

async fn get(client: &GrampsClient, endpoint: &str, handle: &str) -> Value {
    client
        .get(&format!("/api/{endpoint}/{handle}"))
        .await
        .unwrap_or_else(|e| panic!("GET /api/{endpoint}/{handle} failed: {e}"))
}

/// Overwrites top-level fields of an object: `PUT` of the object as read, with `fields`
/// replaced. The server stores what it is sent, which is how the states below get in.
async fn set(client: &GrampsClient, endpoint: &str, handle: &str, fields: Value) {
    let mut object = get(client, endpoint, handle).await;
    for (key, value) in fields.as_object().expect("fields should be an object") {
        object[key] = value.clone();
    }
    client
        .put::<_, Value>(&format!("/api/{endpoint}/{handle}"), &object)
        .await
        .unwrap_or_else(|e| panic!("PUT /api/{endpoint}/{handle} failed: {e}"));
}

async fn gramps_id(client: &GrampsClient, endpoint: &str, handle: &str) -> String {
    get(client, endpoint, handle).await["gramps_id"]
        .as_str()
        .expect("gramps_id missing")
        .to_string()
}

fn count(report: &Value, check: &str) -> u64 {
    report["counts"][check]
        .as_u64()
        .unwrap_or_else(|| panic!("no count for {check} in {report:#}"))
}

/// The findings of one check, as (message, gramps ids of its objects).
fn findings<'a>(report: &'a Value, check: &str) -> Vec<(&'a str, Vec<&'a str>)> {
    report["findings"]
        .as_array()
        .expect("findings should be a list")
        .iter()
        .filter(|f| f["check"] == check)
        .map(|f| {
            let ids = f["objects"]
                .as_array()
                .expect("objects should be a list")
                .iter()
                .map(|o| o["gramps_id"].as_str().unwrap_or(""))
                .collect();
            (f["message"].as_str().unwrap_or(""), ids)
        })
        .collect()
}

fn assert_counts(report: &Value, expected: &[(&str, u64)]) {
    for check in ALL_CHECKS {
        let want = expected
            .iter()
            .find(|(name, _)| *name == check)
            .map_or(0, |(_, n)| *n);
        assert_eq!(
            count(report, check),
            want,
            "unexpected count for {check} in {report:#}"
        );
    }
}

fn base64_of(bytes: &[u8]) -> String {
    use base64::Engine as _;
    base64::engine::general_purpose::STANDARD.encode(bytes)
}

async fn fixture_and_harness() -> (TestFixture, McpHarness) {
    let fixture = TestFixture::new().await;
    let harness =
        McpHarness::connect(&fixture.base_url, &fixture.username, common::TEST_PASS).await;
    (fixture, harness)
}

// ── A sound tree ───────────────────────────────────────────────────────────

/// A small tree using every object type, built with this server's own tools: nothing in
/// it may be reported. Guards against false positives on rows as the server stores them.
#[tokio::test]
async fn clean_tree_returns_zero_findings() {
    let (_fixture, harness) = fixture_and_harness().await;
    let create = |tool: &'static str, args: Value| {
        let harness = &harness;
        async move { expect_created_handle(harness.call(tool, args).await) }
    };
    let update = |tool: &'static str, handle: &str, data: Value| {
        let harness = &harness;
        let args = json!({"handle": handle, "data": data});
        async move {
            expect_ok(harness.call(tool, args).await);
        }
    };

    let father = create(
        "create_person",
        json!({"first_name": "Anselm", "surname": "Quillfeather", "gender": 1}),
    )
    .await;
    let mother = create(
        "create_person",
        json!({"first_name": "Bertha", "surname": "Quillfeather", "gender": 0}),
    )
    .await;
    let child = create(
        "create_person",
        json!({"first_name": "Cuthbert", "surname": "Quillfeather", "gender": 1}),
    )
    .await;
    let family = create(
        "create_family",
        json!({"father_handle": father, "mother_handle": mother}),
    )
    .await;
    update(
        "update_family",
        &family,
        json!({"child_ref_list": [{"ref": child}]}),
    )
    .await;

    let county = create("create_place", json!({"title": "Eastmarch"})).await;
    let parish = create("create_place", json!({"title": "Thornwick"})).await;
    update(
        "update_place",
        &parish,
        json!({"placeref_list": [{"ref": county}]}),
    )
    .await;
    let repository = create("create_repository", json!({"name": "Eastmarch archive"})).await;
    let source = create(
        "create_source",
        json!({"title": "Thornwick parish register", "author": "Parish of Thornwick"}),
    )
    .await;
    update(
        "update_source",
        &source,
        json!({"reporef_list": [{"ref": repository}]}),
    )
    .await;
    let citation = create(
        "create_citation",
        json!({"source_handle": source, "page": "f. 12"}),
    )
    .await;
    let birth = create(
        "create_event",
        json!({"event_type": "Birth", "date": [7, 11, 1867], "place_handle": parish}),
    )
    .await;
    update("update_event", &birth, json!({"citation_list": [citation]})).await;
    let note = create("create_note", json!({"text": "Baptised the same day."})).await;
    let tag = create("create_tag", json!({"name": "to check"})).await;
    let media = create(
        "create_media",
        json!({"data_base64": base64_of(b"register page"), "mime": "text/plain"}),
    )
    .await;
    update(
        "update_person",
        &child,
        json!({
            "event_ref_list": [{"ref": birth, "role": "Primary"}],
            "note_list": [note],
            "tag_list": [tag],
            "media_list": [{"ref": media}],
        }),
    )
    .await;

    let report = expect_ok(harness.call("check_integrity", json!({})).await);
    assert_eq!(report["total"], 0, "a sound tree was reported: {report:#}");
    assert_eq!(report["findings"], json!([]));
    assert_counts(&report, &[]);
    assert!(report.get("skipped").is_none(), "{report:#}");
    assert_eq!(report["scope"]["whole_tree"], true);
    assert_eq!(
        report["scanned"],
        json!({"people": 3, "families": 1, "events": 1, "places": 2, "citations": 1,
               "sources": 1, "repositories": 1, "media": 1, "notes": 1, "tags": 1})
    );
    // One page per type, plus the query for empty notes.
    assert_eq!(report["requests"], 11);
}

// ── Broken states a real Gramps Web stores ─────────────────────────────────

#[tokio::test]
async fn one_sided_family_links_are_reported() {
    let (fixture, harness) = fixture_and_harness().await;
    let client = &fixture.client;

    let father = add_person(client, "Anselm").await;
    let mother = add_person(client, "Bertha").await;
    let child = add_person(client, "Cuthbert").await;
    let stranger = add_person(client, "Dorothea").await;
    let family = add(
        client,
        "families",
        json!({"father_handle": father, "mother_handle": mother,
               "child_ref_list": [{"ref": child}]}),
    )
    .await;
    let event = add(
        client,
        "events",
        json!({"type": "Baptism", "description": "x"}),
    )
    .await;

    // A person lists the family as parent and as child; the family knows nothing of it.
    set(
        client,
        "people",
        &stranger,
        json!({"family_list": [family], "parent_family_list": [family]}),
    )
    .await;
    // The family lists a father and a child who no longer list it.
    set(client, "people", &father, json!({"family_list": []})).await;
    set(client, "people", &child, json!({"parent_family_list": []})).await;
    // Handles that are not families: unknown ones, and an event's.
    set(
        client,
        "people",
        &mother,
        json!({"family_list": [family, "nosuchfamily0001", event],
               "parent_family_list": ["nosuchfamily0002"]}),
    )
    .await;

    let report = expect_ok(harness.call("check_integrity", json!({})).await);
    let f = gramps_id(client, "families", &family).await;
    let stranger_id = gramps_id(client, "people", &stranger).await;
    let father_id = gramps_id(client, "people", &father).await;
    let child_id = gramps_id(client, "people", &child).await;
    let mother_id = gramps_id(client, "people", &mother).await;
    let event_id = gramps_id(client, "events", &event).await;

    let backlinks = findings(&report, "family_backlinks");
    assert_eq!(backlinks.len(), 4, "{report:#}");
    for (who, needle) in [
        (&stranger_id, "in family_list"),
        (&stranger_id, "in parent_family_list"),
        (&father_id, "as father"),
        (&child_id, "as a child"),
    ] {
        assert!(
            backlinks
                .iter()
                .any(|(message, ids)| message.contains(needle)
                    && ids.contains(&who.as_str())
                    && ids.contains(&f.as_str())),
            "no back-link finding `{needle}` for {who} in {report:#}"
        );
    }

    let not_families = findings(&report, "not_a_family");
    assert_eq!(not_families.len(), 3, "{report:#}");
    assert!(not_families
        .iter()
        .all(|(_, ids)| ids.contains(&mother_id.as_str())));
    assert!(not_families
        .iter()
        .any(|(message, _)| message.contains("`nosuchfamily0001` in family_list")));
    assert!(not_families
        .iter()
        .any(|(message, _)| message.contains("`nosuchfamily0002` in parent_family_list")));
    assert!(
        not_families.iter().any(|(message, ids)| message
            .contains(&format!("it is event {event_id}"))
            && ids.contains(&event_id.as_str())),
        "{report:#}"
    );

    // A `family_list` entry does not make the event used: it is not a link to an event.
    assert_counts(
        &report,
        &[
            ("family_backlinks", 4),
            ("not_a_family", 3),
            ("unused_objects", 1),
        ],
    );
    let first = &report["findings"][0];
    assert_eq!(first["severity"], "error");
    assert!(first["fix"].as_str().is_some_and(|fix| !fix.is_empty()));
    assert!(first["objects"][0]["handle"].as_str().is_some());
}

#[tokio::test]
async fn impossible_family_members_are_reported() {
    let (fixture, harness) = fixture_and_harness().await;
    let client = &fixture.client;

    // Each state on people of its own, so that the counts say exactly one of each.
    let both = add_person(client, "Anselm").await;
    let both_family = add(
        client,
        "families",
        json!({"father_handle": both, "mother_handle": both}),
    )
    .await;

    let twice_father = add_person(client, "Bertram").await;
    let twice_child = add_person(client, "Cuthbert").await;
    let twice_family = add(
        client,
        "families",
        json!({"father_handle": twice_father,
               "child_ref_list": [{"ref": twice_child}, {"ref": twice_child}]}),
    )
    .await;

    let own_child = add_person(client, "Dunstan").await;
    let own_family = add(
        client,
        "families",
        json!({"father_handle": own_child, "child_ref_list": [{"ref": own_child}]}),
    )
    .await;

    let husband = add_person(client, "Edmund").await;
    let wife = add_person(client, "Fenella").await;
    let mut couple_families = Vec::new();
    for _ in 0..2 {
        couple_families.push(
            add(
                client,
                "families",
                json!({"father_handle": husband, "mother_handle": wife}),
            )
            .await,
        );
    }

    let listed = add_person(client, "Godric").await;
    let listed_family = add(client, "families", json!({"father_handle": listed})).await;
    set(
        client,
        "people",
        &listed,
        json!({"family_list": [listed_family, listed_family]}),
    )
    .await;

    let report = expect_ok(harness.call("check_integrity", json!({})).await);
    assert_counts(
        &report,
        &[
            ("same_father_and_mother", 1),
            ("child_listed_twice", 1),
            ("child_is_parent", 1),
            ("family_listed_twice", 1),
            ("duplicate_families", 1),
        ],
    );

    let ids_of = |check: &str| findings(&report, check)[0].1.join(" ");
    let fam = |handle: String| async move { gramps_id(client, "families", &handle).await };
    assert!(ids_of("same_father_and_mother").contains(&fam(both_family).await));
    assert!(ids_of("child_listed_twice").contains(&fam(twice_family).await));
    assert!(ids_of("child_is_parent").contains(&fam(own_family).await));
    assert!(ids_of("family_listed_twice").contains(&fam(listed_family).await));
    let duplicates = ids_of("duplicate_families");
    for family in couple_families {
        assert!(duplicates.contains(&fam(family).await), "{report:#}");
    }
    assert!(duplicates.contains(&gramps_id(client, "people", &husband).await));
    assert!(duplicates.contains(&gramps_id(client, "people", &wife).await));
    assert!(findings(&report, "duplicate_families")[0]
        .0
        .starts_with("2 families have the same two parents"));
}

#[tokio::test]
async fn event_reference_problems_are_reported() {
    let (fixture, harness) = fixture_and_harness().await;
    let client = &fixture.client;

    let baptism = add(
        client,
        "events",
        json!({"type": "Baptism", "description": "x"}),
    )
    .await;
    let birth = add(
        client,
        "events",
        json!({"type": "Birth", "description": "x"}),
    )
    .await;
    let death = add(
        client,
        "events",
        json!({"type": "Death", "description": "x"}),
    )
    .await;

    // The same event twice on one person.
    let twice = add_person(client, "Anselm").await;
    set(
        client,
        "people",
        &twice,
        json!({"event_ref_list": [{"ref": baptism, "role": "Primary"},
                                  {"ref": baptism, "role": "Primary"}]}),
    )
    .await;

    // Created with its events in one POST, a person keeps birth_ref_index and
    // death_ref_index at -1 (a later PUT would set them).
    let unindexed = add(
        client,
        "people",
        json!({"primary_name": {"first_name": "Bertha"},
               "event_ref_list": [{"ref": baptism, "role": "Primary"},
                                  {"ref": birth, "role": "Primary"},
                                  {"ref": death, "role": "Primary"}]}),
    )
    .await;
    // A witness at the same birth has no birth of their own to point to.
    add(
        client,
        "people",
        json!({"primary_name": {"first_name": "Cuthbert"},
               "event_ref_list": [{"ref": birth, "role": "Witness"}]}),
    )
    .await;

    let report = expect_ok(harness.call("check_integrity", json!({})).await);
    assert_counts(
        &report,
        &[("duplicate_event_refs", 1), ("birth_death_index", 2)],
    );

    let twice_id = gramps_id(client, "people", &twice).await;
    let baptism_id = gramps_id(client, "events", &baptism).await;
    let duplicate = &findings(&report, "duplicate_event_refs")[0];
    assert_eq!(duplicate.1, vec![twice_id.as_str(), baptism_id.as_str()]);

    let unindexed_id = gramps_id(client, "people", &unindexed).await;
    let fixes: Vec<&str> = report["findings"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|f| f["check"] == "birth_death_index")
        .map(|f| {
            assert_eq!(f["objects"][0]["gramps_id"], unindexed_id.as_str());
            assert_eq!(f["severity"], "warning");
            f["fix"].as_str().unwrap()
        })
        .collect();
    assert!(fixes[0].contains(r#"{"birth_ref_index": 1}"#), "{fixes:?}");
    assert!(fixes[1].contains(r#"{"death_ref_index": 2}"#), "{fixes:?}");

    // The suggested fix is one the server accepts, and it clears the finding.
    expect_ok(
        harness
            .call(
                "update_person",
                json!({"handle": unindexed, "data": {"birth_ref_index": 1, "death_ref_index": 2}}),
            )
            .await,
    );
    let report = expect_ok(
        harness
            .call("check_integrity", json!({"checks": ["birth_death_index"]}))
            .await,
    );
    assert_eq!(report["total"], 0, "{report:#}");
}

#[tokio::test]
async fn references_to_missing_objects_are_reported() {
    let (fixture, harness) = fixture_and_harness().await;
    let client = &fixture.client;

    // In one POST: a later PUT of a person whose event is missing is refused (500).
    let person = add(
        client,
        "people",
        json!({
            "primary_name": {"first_name": "Anselm", "citation_list": ["nosuchcitation02"]},
            "event_ref_list": [{"ref": "nosuchevent0001", "role": "Primary"}],
            "citation_list": ["nosuchcitation01"],
            "note_list": ["nosuchnote0001"],
            "tag_list": ["nosuchtag0001"],
            "media_list": [{"ref": "nosuchmedia0001"}],
            "person_ref_list": [{"ref": "nosuchperson001", "rel": "Godfather"}],
        }),
    )
    .await;
    let other = add_person(client, "Bertha").await;
    let family = add(client, "families", json!({"father_handle": other})).await;
    set(
        client,
        "families",
        &family,
        json!({"event_ref_list": [{"ref": "nosuchevent0002", "role": "Family"}]}),
    )
    .await;
    let event = add(
        client,
        "events",
        json!({"type": "Baptism", "description": "x"}),
    )
    .await;
    set(
        client,
        "events",
        &event,
        json!({"place": "nosuchplace0001"}),
    )
    .await;
    set(
        client,
        "people",
        &other,
        json!({"event_ref_list": [{"ref": event, "role": "Primary"}]}),
    )
    .await;
    let place = add(client, "places", json!({"name": {"value": "Thornwick"}})).await;
    set(
        client,
        "places",
        &place,
        json!({"placeref_list": [{"ref": "nosuchplace0002"}]}),
    )
    .await;
    let source = add(
        client,
        "sources",
        json!({"title": "Thornwick parish register"}),
    )
    .await;
    set(
        client,
        "sources",
        &source,
        json!({"reporef_list": [{"ref": "nosuchrepo0001"}]}),
    )
    .await;
    add(
        client,
        "citations",
        json!({"source_handle": "nosuchsource001", "page": "f. 12"}),
    )
    .await;

    let report = expect_ok(
        harness
            .call(
                "check_integrity",
                json!({"checks": ["missing_reference"], "limit": 100}),
            )
            .await,
    );
    let missing = findings(&report, "missing_reference");
    let person_id = gramps_id(client, "people", &person).await;
    for (kind, handle, field) in [
        ("event", "nosuchevent0001", "event_ref_list"),
        ("citation", "nosuchcitation01", "citation_list"),
        ("citation", "nosuchcitation02", "primary_name.citation_list"),
        ("note", "nosuchnote0001", "note_list"),
        ("tag", "nosuchtag0001", "tag_list"),
        ("media", "nosuchmedia0001", "media_list"),
        ("person", "nosuchperson001", "person_ref_list"),
    ] {
        let expected = format!(
            "person {person_id} references {kind} `{handle}` in {field}, which does not exist"
        );
        assert!(
            missing.iter().any(|(message, _)| *message == expected),
            "missing `{expected}` in {report:#}"
        );
    }
    for needle in [
        "references event `nosuchevent0002` in event_ref_list",
        "references place `nosuchplace0001` in place",
        "references place `nosuchplace0002` in placeref_list",
        "references repository `nosuchrepo0001` in reporef_list",
        "references source `nosuchsource001` in source_handle",
    ] {
        assert!(
            missing.iter().any(|(message, _)| message.contains(needle)),
            "missing `{needle}` in {report:#}"
        );
    }
    assert_eq!(count(&report, "missing_reference"), 12, "{report:#}");
    // Only the requested check ran, but it needs every type to tell what exists.
    assert_eq!(report["counts"].as_object().map(|m| m.len()), Some(1));
    assert_eq!(report["scanned"].as_object().map(|m| m.len()), Some(10));
}

#[tokio::test]
async fn leftovers_and_duplicates_are_reported() {
    let (fixture, harness) = fixture_and_harness().await;
    let client = &fixture.client;

    // Records with nothing in them and nothing around them.
    let mut empty = Vec::new();
    for endpoint in [
        "people",
        "families",
        "places",
        "sources",
        "repositories",
        "notes",
    ] {
        let handle = add(client, endpoint, json!({})).await;
        empty.push(gramps_id(client, endpoint, &handle).await);
    }
    // A filled note and an empty one that is attached: neither is a leftover.
    let attached_note = add(client, "notes", json!({})).await;
    let filled_note = add(
        client,
        "notes",
        json!({"text": {"string": "Baptism entry"}}),
    )
    .await;
    let person = add_person(client, "Anselm").await;
    set(
        client,
        "people",
        &person,
        json!({"note_list": [attached_note, filled_note]}),
    )
    .await;

    // Events, citations and media nobody uses.
    let mut unused = Vec::new();
    let empty_event = add(client, "events", json!({})).await;
    unused.push(gramps_id(client, "events", &empty_event).await);
    let event = add(
        client,
        "events",
        json!({"type": "Baptism", "description": "x"}),
    )
    .await;
    unused.push(gramps_id(client, "events", &event).await);

    // Two sources with the same title and author, and one that differs by its author.
    let mut twins = Vec::new();
    for title in ["Thornwick parish register", "Thornwick  parish REGISTER"] {
        let handle = add(
            client,
            "sources",
            json!({"title": title, "author": "Parish of Thornwick"}),
        )
        .await;
        twins.push(handle);
    }
    let other_author = add(
        client,
        "sources",
        json!({"title": "Thornwick parish register", "author": "Diocese of Eastmarch"}),
    )
    .await;
    let citation = add(
        client,
        "citations",
        json!({"source_handle": other_author, "page": "f. 12"}),
    )
    .await;
    unused.push(gramps_id(client, "citations", &citation).await);

    // The same file uploaded twice, plus a different one.
    let mut copies = Vec::new();
    for bytes in [
        &b"one register page"[..],
        b"one register page",
        b"another page",
    ] {
        let created: Value = client
            .post_bytes("/api/media/", bytes.to_vec(), "text/plain")
            .await
            .expect("media upload should succeed");
        let handle = created[0]["handle"]
            .as_str()
            .expect("media handle")
            .to_string();
        let id = gramps_id(client, "media", &handle).await;
        unused.push(id.clone());
        copies.push(id);
    }

    let report = expect_ok(harness.call("check_integrity", json!({"limit": 100})).await);
    assert_counts(
        &report,
        &[
            ("empty_objects", 6),
            ("unused_objects", 6),
            ("duplicate_sources", 1),
            ("duplicate_media", 1),
        ],
    );

    let reported = |check: &str| -> Vec<String> {
        findings(&report, check)
            .iter()
            .flat_map(|(_, ids)| ids.iter().map(|id| id.to_string()))
            .collect()
    };
    let mut empty_reported = reported("empty_objects");
    empty_reported.sort();
    empty.sort();
    assert_eq!(empty_reported, empty, "{report:#}");

    let mut unused_reported = reported("unused_objects");
    unused_reported.sort();
    unused.sort();
    assert_eq!(unused_reported, unused, "{report:#}");
    let empty_event_id = gramps_id(client, "events", &empty_event).await;
    assert!(findings(&report, "unused_objects")
        .iter()
        .any(|(message, ids)| ids == &vec![empty_event_id.as_str()]
            && message.ends_with("and it is empty")));

    let mut twin_ids = Vec::new();
    for handle in &twins {
        twin_ids.push(gramps_id(client, "sources", handle).await);
    }
    assert_eq!(reported("duplicate_sources"), twin_ids, "{report:#}");
    assert_eq!(
        reported("duplicate_media"),
        copies[..2].to_vec(),
        "{report:#}"
    );
    for finding in report["findings"].as_array().unwrap() {
        let severity = match finding["check"].as_str().unwrap() {
            "empty_objects" | "unused_objects" => "info",
            _ => "warning",
        };
        assert_eq!(finding["severity"], severity, "{finding:#}");
    }
}

// ── Scope, limit, arguments ────────────────────────────────────────────────

/// Gramps Web stores an empty string sent in a list of handles, and `update_person` can
/// send one. It is not "no entry": the list holds a handle that points to nothing.
#[tokio::test]
async fn empty_handles_in_lists_are_reported_and_the_fix_clears_them() {
    let (fixture, harness) = fixture_and_harness().await;
    let client = &fixture.client;

    let person = add_person(client, "Anselm").await;
    let other = add_person(client, "Bertha").await;
    let event = add(
        client,
        "events",
        json!({"type": "Baptism", "description": "x"}),
    )
    .await;
    // Through the tool, as a model told to "send an empty value" would.
    let text = mcp::expect_success(
        harness
            .call(
                "update_person",
                json!({"handle": person, "data": {
                    "family_list": [""], "parent_family_list": [""], "citation_list": [""],
                    "note_list": [""], "tag_list": [""],
                    "event_ref_list": [{"ref": event, "role": "Primary"}]}}),
            )
            .await,
    );
    assert!(!text.is_empty());
    let stored = get(client, "people", &person).await;
    for field in [
        "family_list",
        "parent_family_list",
        "citation_list",
        "note_list",
        "tag_list",
    ] {
        assert_eq!(stored[field], json!([""]), "{field} as stored");
    }
    // On a family and on an event too; in a single-valued field "" only means "none".
    let family = add(client, "families", json!({"father_handle": other})).await;
    set(
        client,
        "families",
        &family,
        json!({"note_list": [""], "mother_handle": ""}),
    )
    .await;
    set(
        client,
        "events",
        &event,
        json!({"citation_list": [""], "place": ""}),
    )
    .await;

    let report = expect_ok(harness.call("check_integrity", json!({})).await);
    assert_counts(&report, &[("not_a_family", 2), ("missing_reference", 5)]);
    let id = gramps_id(client, "people", &person).await;
    let messages: Vec<&str> = report["findings"]
        .as_array()
        .unwrap()
        .iter()
        .map(|f| f["message"].as_str().unwrap())
        .collect();
    for field in [
        "family_list",
        "parent_family_list",
        "citation_list",
        "note_list",
        "tag_list",
    ] {
        let expected = format!("person {id} has an empty handle (\"\") in {field}");
        assert!(messages.contains(&expected.as_str()), "{messages:#?}");
    }
    let fix = report["findings"]
        .as_array()
        .unwrap()
        .iter()
        .find(|f| {
            f["message"].as_str().unwrap().ends_with("in note_list")
                && f["objects"][0]["handle"] == person.as_str()
        })
        .map(|f| f["fix"].as_str().unwrap())
        .unwrap();
    assert_eq!(
        fix,
        "update_person: send note_list without the empty entry."
    );

    // The fixes as suggested leave nothing behind.
    for (tool, handle, data) in [
        (
            "update_person",
            &person,
            json!({"family_list": [], "parent_family_list": [], "citation_list": [],
                   "note_list": [], "tag_list": []}),
        ),
        ("update_family", &family, json!({"note_list": []})),
        ("update_event", &event, json!({"citation_list": []})),
    ] {
        mcp::expect_success(
            harness
                .call(tool, json!({"handle": handle, "data": data}))
                .await,
        );
    }
    let report = expect_ok(harness.call("check_integrity", json!({})).await);
    assert_eq!(report["total"], 0, "{report:#}");
}

/// The same couple entered once as father and mother and once the other way round.
/// `merge_family` alone is refused (it would merge the two spouses); the suggested fix,
/// applied as written with this server's tools, ends in one sound family.
#[tokio::test]
async fn a_couple_entered_in_both_orders_is_put_in_order_then_merged() {
    let (fixture, harness) = fixture_and_harness().await;
    let client = &fixture.client;

    let kaspar = add_person(client, "Kaspar").await;
    let ludmila = add_person(client, "Ludmila").await;
    let first_child = add_person(client, "Cuthbert").await;
    let second_child = add_person(client, "Dorothea").await;
    let kept = add(
        client,
        "families",
        json!({"father_handle": kaspar, "mother_handle": ludmila,
               "child_ref_list": [{"ref": first_child}]}),
    )
    .await;
    let swapped = add(
        client,
        "families",
        json!({"father_handle": ludmila, "mother_handle": kaspar,
               "child_ref_list": [{"ref": second_child}]}),
    )
    .await;

    let report = expect_ok(harness.call("check_integrity", json!({})).await);
    assert_counts(&report, &[("duplicate_families", 1)]);
    let finding = &report["findings"][0];
    assert!(finding["message"]
        .as_str()
        .unwrap()
        .contains("not in the same order"));
    let swapped_id = gramps_id(client, "families", &swapped).await;
    let fix = finding["fix"].as_str().unwrap();
    assert!(
        fix.contains(&format!(
            "update_family on family {swapped_id} with data \
             {{\"father_handle\": \"{kaspar}\", \"mother_handle\": \"{ludmila}\"}}"
        )),
        "{fix}"
    );

    // What the fix warns about: the merge is refused as the families stand.
    let merge = json!({"survivor_handle": kept, "duplicate_handle": swapped});
    let refused = expect_error_text(harness.call("merge_family", merge.clone()).await);
    assert!(refused.contains("409"), "{refused}");
    assert!(refused.contains("Spouses cannot be merged"), "{refused}");

    // The fix, step by step.
    mcp::expect_success(
        harness
            .call(
                "update_family",
                json!({"handle": swapped,
                       "data": {"father_handle": kaspar, "mother_handle": ludmila}}),
            )
            .await,
    );
    let between = expect_ok(harness.call("check_integrity", json!({})).await);
    assert_counts(&between, &[("duplicate_families", 1)]);
    assert!(!between["findings"][0]["message"]
        .as_str()
        .unwrap()
        .contains("order"));
    mcp::expect_success(harness.call("merge_family", merge).await);

    let after = expect_ok(harness.call("check_integrity", json!({})).await);
    assert_eq!(after["total"], 0, "{after:#}");
    assert_eq!(after["scanned"]["families"], 1);
    let family = get(client, "families", &kept).await;
    assert_eq!(family["father_handle"], kaspar.as_str());
    assert_eq!(family["mother_handle"], ludmila.as_str());
    assert_eq!(family["child_ref_list"].as_array().map(Vec::len), Some(2));
    for parent in [&kaspar, &ludmila] {
        assert_eq!(
            get(client, "people", parent).await["family_list"],
            json!([kept])
        );
    }
}

/// A link in the text of a note (`gramps://Event/handle/...`) is a use of its target:
/// Gramps Web lists the note in the target's backlinks. The target must not be offered
/// for deletion as unused, and a link to what no longer exists is a dangling reference.
#[tokio::test]
async fn an_object_linked_from_a_note_is_used_and_a_dead_link_is_reported() {
    let (fixture, harness) = fixture_and_harness().await;
    let client = &fixture.client;

    let mut events = Vec::new();
    for description in ["by handle", "by Gramps ID", "not linked", "to be deleted"] {
        events.push(
            add(
                client,
                "events",
                json!({"type": "Baptism", "description": description}),
            )
            .await,
        );
    }
    let by_id = gramps_id(client, "events", &events[1]).await;
    let link = |value: String, range: [u32; 2]| {
        json!({"_class": "StyledTextTag", "ranges": [range], "value": value,
               "name": {"_class": "StyledTextTagType", "value": 8, "string": ""}})
    };
    let note = add(
        client,
        "notes",
        json!({"text": {"_class": "StyledText", "string": "first second third fourth", "tags": [
            link(format!("gramps://Event/handle/{}", events[0]), [0, 5]),
            link(format!("gramps://Event/gramps_id/{by_id}"), [6, 12]),
            link(format!("gramps://Event/handle/{}", events[3]), [13, 18]),
            link("https://example.com/register".to_string(), [19, 25]),
        ]}}),
    )
    .await;
    // The server agrees that the note uses the event.
    let with_backlinks = get(client, "events", &format!("{}?backlinks=1", events[0])).await;
    assert_eq!(with_backlinks["backlinks"]["note"], json!([note]));

    let report = expect_ok(harness.call("check_integrity", json!({})).await);
    assert_counts(&report, &[("unused_objects", 1)]);
    assert_eq!(
        report["findings"][0]["objects"][0]["handle"],
        events[2].as_str()
    );

    // Deleting a linked event leaves the link in the note.
    mcp::expect_success(
        harness
            .call(
                "delete_object",
                json!({"object_type": "event", "handle": events[3]}),
            )
            .await,
    );
    let report = expect_ok(harness.call("check_integrity", json!({})).await);
    assert_counts(&report, &[("missing_reference", 1), ("unused_objects", 1)]);
    let dead = &report["findings"][0];
    let note_id = gramps_id(client, "notes", &note).await;
    assert_eq!(
        dead["message"],
        format!(
            "note {note_id} links to event `{}` in its text, which does not exist",
            events[3]
        )
    );
    assert!(dead["fix"]
        .as_str()
        .unwrap()
        .starts_with("update_note: send text.tags"));

    // The fix: the list of tags, whole, without the dead link.
    let tags: Vec<Value> = get(client, "notes", &note).await["text"]["tags"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|tag| !tag["value"].as_str().unwrap_or("").ends_with(&events[3]))
        .cloned()
        .collect();
    assert_eq!(tags.len(), 3);
    mcp::expect_success(
        harness
            .call(
                "update_note",
                json!({"handle": note, "data": {"text": {"tags": tags}}}),
            )
            .await,
    );
    let report = expect_ok(harness.call("check_integrity", json!({})).await);
    assert_counts(&report, &[("unused_objects", 1)]);
    assert_eq!(
        get(client, "notes", &note).await["text"]["string"],
        "first second third fourth"
    );
}

#[tokio::test]
async fn scope_and_limit_narrow_the_report_not_the_counts() {
    let (fixture, harness) = fixture_and_harness().await;
    let client = &fixture.client;

    let mut early = Vec::new();
    for name in ["Anselm", "Bertha", "Cuthbert"] {
        let handle = add_person(client, name).await;
        set(
            client,
            "people",
            &handle,
            json!({"family_list": [format!("nosuchfamily{name}")]}),
        )
        .await;
        early.push(handle);
    }
    // `change` counts seconds: make sure the next write is later than the ones above.
    tokio::time::sleep(std::time::Duration::from_millis(2100)).await;
    let late = add_person(client, "Dorothea").await;
    set(
        client,
        "people",
        &late,
        json!({"family_list": ["nosuchfamilyDorothea"],
               "citation_list": ["nosuchcitation01"]}),
    )
    .await;
    let late_change = get(client, "people", &late).await["change"]
        .as_i64()
        .expect("change missing");

    let whole = expect_ok(harness.call("check_integrity", json!({})).await);
    assert_counts(&whole, &[("not_a_family", 4), ("missing_reference", 1)]);

    // A limit cuts the list, says so, and leaves the counts alone.
    let cut = expect_ok(harness.call("check_integrity", json!({"limit": 2})).await);
    assert_counts(&cut, &[("not_a_family", 4), ("missing_reference", 1)]);
    assert_eq!((&cut["total"], &cut["returned"]), (&json!(5), &json!(2)));
    assert_eq!(cut["truncated"], json!(["not_a_family"]));
    assert_eq!(cut["findings"].as_array().map(Vec::len), Some(2));
    assert_eq!(cut["findings"][0]["check"], "not_a_family");
    assert_eq!(cut["findings"][1]["check"], "missing_reference");
    assert!(cut["notes"][0].as_str().unwrap().contains("`limit` (2)"));

    let none = expect_ok(harness.call("check_integrity", json!({"limit": 0})).await);
    assert_eq!((&none["total"], &none["returned"]), (&json!(5), &json!(0)));

    // `handles`: only what involves these objects.
    let by_handle = expect_ok(
        harness
            .call(
                "check_integrity",
                json!({"handles": [early[1], "nosuchhandle0001"]}),
            )
            .await,
    );
    assert_counts(&by_handle, &[("not_a_family", 1)]);
    assert_eq!(by_handle["scope"]["whole_tree"], false);
    assert_eq!(by_handle["scope"]["objects"], 1);
    assert_eq!(
        by_handle["scope"]["handles_not_read"],
        json!(["nosuchhandle0001"])
    );
    assert_eq!(
        by_handle["findings"][0]["objects"][0]["handle"],
        early[1].as_str()
    );
    // The four findings on the other people are counted, and the report says so.
    assert_eq!(
        by_handle["outside_scope"],
        json!({"not_a_family": 3, "missing_reference": 1})
    );
    assert!(by_handle["notes"][0]
        .as_str()
        .unwrap()
        .starts_with("4 more finding(s) are on objects outside the scope"));
    assert!(whole.get("outside_scope").is_none(), "{whole:#}");

    // A scope that selects nothing must not read as a sound tree.
    for args in [
        json!({"changed_since": "2100-01-01"}),
        json!({"handles": ["nosuchhandle0001"]}),
    ] {
        let nothing = expect_ok(harness.call("check_integrity", args.clone()).await);
        assert_eq!(nothing["total"], 0, "{args}: {nothing:#}");
        assert_eq!(
            nothing["outside_scope"],
            json!({"not_a_family": 4, "missing_reference": 1}),
            "{args}: {nothing:#}"
        );
        assert!(nothing["notes"][0]
            .as_str()
            .unwrap()
            .contains("do not mean the tree is sound"));
    }

    // `changed_since`, as seconds and as text: only the person written last.
    let iso = chrono::DateTime::from_timestamp(late_change, 0)
        .expect("valid timestamp")
        .to_rfc3339();
    for since in [json!(late_change), json!(iso)] {
        let recent = expect_ok(
            harness
                .call("check_integrity", json!({"changed_since": since}))
                .await,
        );
        assert_counts(&recent, &[("not_a_family", 1), ("missing_reference", 1)]);
        assert_eq!(recent["scope"]["changed_since"], late_change);
        for finding in recent["findings"].as_array().unwrap() {
            assert_eq!(finding["objects"][0]["handle"], late.as_str());
        }
    }
}

#[tokio::test]
async fn bad_arguments_are_rejected_before_any_scan() {
    // Nothing listens at this address: reaching the network would fail differently.
    let harness = McpHarness::new(mcp::test_config(true)).await;
    for (args, needle) in [
        (json!({"checks": ["no_such_check"]}), "family_backlinks"),
        (json!({"changed_since": "yesterday"}), "ISO 8601"),
        (json!({"limit": 5000}), "at most 1000"),
        (json!({"handles": []}), "`handles` is empty"),
        (json!({"checks": []}), "nothing to do"),
        (
            json!({"verify_task_id": "task-1", "changed_since": "2026-03-01"}),
            "cannot be used with `verify_task_id`",
        ),
    ] {
        let error = expect_error_text(harness.call("check_integrity", args.clone()).await);
        assert!(error.contains(needle), "{args}: {error}");
        assert!(
            !error.contains("could not finish reading"),
            "{args} reached the network: {error}"
        );
    }
}

// ── Gramps Web's own verification ──────────────────────────────────────────

#[tokio::test]
async fn verify_adds_gramps_web_checks_next_to_the_integrity_checks() {
    let (fixture, harness) = fixture_and_harness().await;
    let client = &fixture.client;

    // Nothing structurally wrong, but a couple sharing a surname and people of unknown
    // gender, which Gramps Web's verification warns about.
    let husband = add_person(client, "Anselm").await;
    let wife = add_person(client, "Bertha").await;
    let family = add(
        client,
        "families",
        json!({"father_handle": husband, "mother_handle": wife}),
    )
    .await;

    let report = expect_ok(
        harness
            .call("check_integrity", json!({"verify": true}))
            .await,
    );
    assert_eq!(report["total"], 0, "{report:#}");
    let verify = &report["verify"];
    assert_eq!(verify["status"], "done", "{report:#}");
    let items = verify["findings"].as_array().expect("verify findings");
    assert_eq!(verify["total"], items.len());
    assert!(
        items
            .iter()
            .any(|item| item["object"]["handle"] == family.as_str()
                && item["object"]["type"] == "family"),
        "{report:#}"
    );
    for item in items {
        assert!(item["message"].as_str().is_some_and(|m| !m.is_empty()));
        assert!(item["severity"] == "warning" || item["severity"] == "error");
    }
    // One page per type, the empty-notes query, and the verification itself.
    assert_eq!(report["requests"], 12);

    // Verification alone, restricted to one object: no scan at all.
    let only = expect_ok(
        harness
            .call(
                "check_integrity",
                json!({"checks": [], "verify": true, "handles": [family]}),
            )
            .await,
    );
    assert_eq!(only["requests"], 1);
    assert_eq!(only["scanned"], json!({}));
    let items = only["verify"]["findings"]
        .as_array()
        .expect("verify findings");
    assert!(!items.is_empty(), "{only:#}");
    assert!(items
        .iter()
        .all(|item| item["object"]["handle"] == family.as_str()));
}

/// Gramps Web 26.10 (API 3.23) answers 500 to a verification of a tree with a broken
/// family link; later versions cope. Either way the structural findings must come back.
#[tokio::test]
async fn verify_failing_on_a_damaged_tree_does_not_cost_the_findings() {
    let (fixture, harness) = fixture_and_harness().await;
    let client = &fixture.client;

    let person = add_person(client, "Anselm").await;
    let event = add(
        client,
        "events",
        json!({"type": "Baptism", "description": "x"}),
    )
    .await;
    set(client, "people", &person, json!({"family_list": [event]})).await;

    let report = expect_ok(
        harness
            .call("check_integrity", json!({"verify": true}))
            .await,
    );
    assert_eq!(count(&report, "not_a_family"), 1, "{report:#}");
    let verify = &report["verify"];
    match verify["status"].as_str() {
        Some("done") => assert!(verify["total"].as_u64().is_some()),
        Some("failed") => {
            let note = verify["note"].as_str().unwrap_or_default();
            assert!(note.contains("broken references"), "{report:#}");
        }
        other => panic!("unexpected verify status {other:?} in {report:#}"),
    }
}

// ── What a real Gramps Web will not do: a mock ─────────────────────────────

/// A stand-in for Gramps Web's query, verify and task endpoints, for the states the real
/// API refuses to store (a family naming a person who does not exist is a 422) and the
/// servers the test instances are not (no query endpoint, a task queue).
mod fake {
    use std::{
        collections::{HashMap, VecDeque},
        sync::{Arc, Mutex},
    };

    use axum::{
        extract::{Path, State},
        http::StatusCode,
        routing::{get, post},
        Json, Router,
    };
    use serde_json::{json, Value};

    #[derive(Default)]
    pub struct Fake {
        /// Rows per endpoint (`people`, `families`, ...), served sorted by handle.
        pub rows: HashMap<&'static str, Vec<Value>>,
        /// Endpoints without a query route (404), as on a server that predates them.
        pub missing: Vec<&'static str>,
        /// Endpoints whose query fails (500).
        pub failing: Vec<&'static str>,
        /// Endpoints whose query is refused (422), as for a column the server lacks.
        pub rejecting: Vec<&'static str>,
        /// Endpoints that refuse any page cursor (422), as Gramps Web does when the row
        /// the cursor names was deleted between two pages.
        pub stale_cursor: Vec<&'static str>,
        /// Endpoints that always answer with the same `next_after`.
        pub stuck_cursor: Vec<&'static str>,
        /// What `POST /api/trees/-/verify` answers; `None` for a server without it.
        pub verify: Option<(u16, Value)>,
        /// What `GET /api/tasks/{id}` answers, in order; the last one repeats.
        pub task: Mutex<VecDeque<Value>>,
        /// Every query body received, with its endpoint.
        pub queries: Mutex<Vec<(String, Value)>>,
    }

    type Shared = State<Arc<Fake>>;

    async fn token() -> Json<Value> {
        Json(json!({"access_token": "faketoken"}))
    }

    async fn query(
        State(fake): Shared,
        Path(endpoint): Path<String>,
        Json(body): Json<Value>,
    ) -> (StatusCode, Json<Value>) {
        fake.queries
            .lock()
            .unwrap()
            .push((endpoint.clone(), body.clone()));
        if fake.missing.contains(&endpoint.as_str()) {
            return (StatusCode::NOT_FOUND, Json(json!({"code": 404})));
        }
        if fake.failing.contains(&endpoint.as_str()) {
            return (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(json!({"error": {"code": 500, "message": "database is locked"}})),
            );
        }
        if fake.rejecting.contains(&endpoint.as_str()) {
            return (
                StatusCode::UNPROCESSABLE_ENTITY,
                Json(json!({"error": {"code": 422, "message": "invalid select entry 'checksum'"}})),
            );
        }
        if fake.stale_cursor.contains(&endpoint.as_str()) && body["after"].is_string() {
            return (
                StatusCode::UNPROCESSABLE_ENTITY,
                Json(json!({"error": {"code": 422, "message": "Invalid 'after' cursor"}})),
            );
        }
        if fake.stuck_cursor.contains(&endpoint.as_str()) {
            return (
                StatusCode::OK,
                Json(json!({"items": [], "next_after": "stuck"})),
            );
        }
        let mut rows = fake
            .rows
            .get(endpoint.as_str())
            .cloned()
            .unwrap_or_default();
        rows.sort_by_key(|row| row["handle"].as_str().unwrap_or_default().to_string());
        if body["where_expr"] == r#"text.string == """# {
            rows.retain(|row| row["text"]["string"] == "");
        }
        if let Some(after) = body["after"].as_str() {
            rows.retain(|row| row["handle"].as_str().unwrap_or_default() > after);
        }
        let limit = body["limit"].as_u64().unwrap_or(50) as usize;
        let more = rows.len() > limit;
        rows.truncate(limit);
        let next_after = match rows.last() {
            Some(last) if more => last["handle"].clone(),
            _ => Value::Null,
        };
        (
            StatusCode::OK,
            Json(json!({"items": rows, "next_after": next_after})),
        )
    }

    async fn verify(State(fake): Shared) -> (StatusCode, Json<Value>) {
        match &fake.verify {
            Some((status, body)) => (StatusCode::from_u16(*status).unwrap(), Json(body.clone())),
            None => (StatusCode::NOT_FOUND, Json(json!({"code": 404}))),
        }
    }

    async fn task(State(fake): Shared, Path(_id): Path<String>) -> Json<Value> {
        let mut answers = fake.task.lock().unwrap();
        let answer = if answers.len() > 1 {
            answers.pop_front().unwrap()
        } else {
            answers
                .front()
                .cloned()
                .unwrap_or(json!({"state": "PENDING"}))
        };
        Json(answer)
    }

    /// Serves `fake` on a free local port; returns its base URL.
    pub async fn serve(fake: Arc<Fake>) -> String {
        let app = Router::new()
            .route("/api/token/", post(token))
            .route("/api/{endpoint}/query/", post(query))
            .route("/api/trees/-/verify", post(verify))
            .route("/api/tasks/{id}", get(task))
            .with_state(fake);
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });
        format!("http://{addr}")
    }
}

use fake::Fake;
use gramps_web_mcp_rs::tools::integrity::{self, verify::Wait};
use std::{collections::VecDeque, sync::Arc, time::Duration};

async fn harness_for(fake: &Arc<Fake>) -> (McpHarness, String) {
    let base_url = fake::serve(fake.clone()).await;
    let harness = McpHarness::connect(&base_url, "svc", "pw").await;
    (harness, base_url)
}

fn verify_item(handle: &str) -> Value {
    json!({
        "message": "Unknown gender", "name": "Quillfeather, Anselm",
        "object_handle": handle, "object_id": "I0001", "object_type": "Person",
        "rule_id": 8, "rule_params": [], "severity": "warning",
    })
}

/// Gramps Web answers 422 to a family whose father or child does not exist, so this
/// state cannot be built on a real server; an import or an older version can leave it.
/// Also the only test with more than one page of rows: the cursor has to be followed.
#[tokio::test]
async fn a_family_naming_missing_people_is_reported_and_pages_are_followed() {
    let people: Vec<Value> = (0..2500)
        .map(|i| {
            json!({"handle": format!("p{i:04}"), "gramps_id": format!("I{i:04}"),
                   "primary_name": {"first_name": "Anselm"}})
        })
        .collect();
    let fake = Arc::new(Fake {
        rows: [
            ("people", people),
            (
                "families",
                vec![json!({"handle": "f1", "gramps_id": "F0001",
                            "father_handle": "gone-father",
                            "child_ref_list": [{"ref": "gone-child"}]})],
            ),
        ]
        .into(),
        ..Fake::default()
    });
    let (harness, _) = harness_for(&fake).await;

    let report = expect_ok(harness.call("check_integrity", json!({})).await);
    assert_counts(&report, &[("missing_reference", 2)]);
    let missing = findings(&report, "missing_reference");
    for expected in [
        "family F0001 references person `gone-father` in father_handle, which does not exist",
        "family F0001 references person `gone-child` in child_ref_list, which does not exist",
    ] {
        assert!(
            missing.iter().any(|(message, _)| *message == expected),
            "missing `{expected}` in {report:#}"
        );
    }
    assert_eq!(report["scanned"]["people"], 2500);
    // Three pages of people, one page for each other type, and the empty-notes query.
    assert_eq!(report["requests"], 13);

    let queries = fake.queries.lock().unwrap();
    let people_pages: Vec<&Value> = queries
        .iter()
        .filter(|(endpoint, _)| endpoint == "people")
        .map(|(_, body)| body)
        .collect();
    let cursors: Vec<&Value> = people_pages.iter().map(|body| &body["after"]).collect();
    assert_eq!(
        cursors,
        vec![&Value::Null, &json!("p0999"), &json!("p1999")]
    );
    for body in people_pages {
        assert_eq!(body["limit"], 1000);
        let select = body["select"].as_array().expect("select should be sent");
        for column in ["handle", "gramps_id", "family_list", "parent_family_list"] {
            assert!(
                select.contains(&json!(column)),
                "{column} not in {select:?}"
            );
        }
    }
    // Note text is never selected: empty notes come from a filtered query.
    assert!(queries
        .iter()
        .filter(|(endpoint, _)| endpoint == "notes")
        .all(|(_, body)| !body["select"].as_array().unwrap().contains(&json!("text"))));
}

#[tokio::test]
async fn checks_degrade_when_the_server_lacks_an_endpoint() {
    let fake = Arc::new(Fake {
        rows: [(
            "people",
            vec![
                json!({"handle": "p1", "gramps_id": "I0001", "family_list": ["gone"],
                        "primary_name": {"first_name": "Anselm"}}),
            ],
        )]
        .into(),
        missing: vec!["notes"],
        ..Fake::default()
    });
    let (harness, _) = harness_for(&fake).await;

    let report = expect_ok(
        harness
            .call("check_integrity", json!({"verify": true}))
            .await,
    );
    // What does not need notes ran.
    assert_eq!(count(&report, "not_a_family"), 1, "{report:#}");
    assert_eq!(count(&report, "duplicate_sources"), 0);
    // What does is named, with the reason, and has no count.
    for check in ["missing_reference", "empty_objects", "unused_objects"] {
        let reason = report["skipped"][check].as_str().unwrap_or_default();
        assert_eq!(
            reason, "not supported by this server: no POST /api/notes/query/",
            "{report:#}"
        );
        assert!(report["counts"].get(check).is_none(), "{report:#}");
    }
    assert!(report["scanned"].get("notes").is_none(), "{report:#}");
    // No verify endpoint either.
    assert_eq!(report["verify"]["status"], "skipped");
    assert_eq!(
        report["verify"]["note"],
        "not supported by this server: no POST /api/trees/-/verify"
    );
}

#[tokio::test]
async fn a_failed_read_is_an_error_that_says_nothing_was_changed() {
    let fake = Arc::new(Fake {
        failing: vec!["events"],
        ..Fake::default()
    });
    let (harness, _) = harness_for(&fake).await;

    let error = expect_error_text(harness.call("check_integrity", json!({})).await);
    assert!(
        error.contains("could not finish reading the tree"),
        "{error}"
    );
    assert!(error.contains("database is locked"), "{error}");
    assert!(error.contains("Nothing was changed"), "{error}");
    assert!(error.contains("no findings are reported"), "{error}");
}

/// A query the server refuses (422, a column it does not know) costs the checks that
/// need that type, not the others.
#[tokio::test]
async fn a_rejected_query_skips_the_checks_that_need_it() {
    let fake = Arc::new(Fake {
        rows: [(
            "people",
            vec![
                json!({"handle": "p1", "gramps_id": "I0001", "family_list": ["gone"],
                        "primary_name": {"first_name": "Anselm"}}),
            ],
        )]
        .into(),
        rejecting: vec!["media"],
        ..Fake::default()
    });
    let (harness, _) = harness_for(&fake).await;

    let report = expect_ok(harness.call("check_integrity", json!({})).await);
    assert_eq!(count(&report, "not_a_family"), 1, "{report:#}");
    for check in [
        "missing_reference",
        "duplicate_media",
        "empty_objects",
        "unused_objects",
    ] {
        let reason = report["skipped"][check].as_str().unwrap_or_default();
        assert!(
            reason.starts_with(
                "not supported by this server: POST /api/media/query/ rejects the query"
            ),
            "{check}: {report:#}"
        );
        assert!(
            reason.contains("invalid select entry 'checksum'"),
            "{reason}"
        );
    }
    assert!(report["scanned"].get("media").is_none(), "{report:#}");
}

/// Someone deletes the row a page cursor names while the scan is between two pages:
/// Gramps Web then refuses the cursor. That is not a server without the endpoint.
#[tokio::test]
async fn a_cursor_refused_between_two_pages_says_the_tree_changed() {
    let people: Vec<Value> = (0..1500)
        .map(|i| json!({"handle": format!("p{i:04}"), "gramps_id": format!("I{i:04}")}))
        .collect();
    let fake = Arc::new(Fake {
        rows: [("people", people)].into(),
        stale_cursor: vec!["people"],
        ..Fake::default()
    });
    let (harness, _) = harness_for(&fake).await;

    let report = expect_ok(
        harness
            .call("check_integrity", json!({"checks": ["not_a_family"]}))
            .await,
    );
    let reason = report["skipped"]["not_a_family"]
        .as_str()
        .unwrap_or_default();
    assert!(
        reason.starts_with("the tree changed while people was being read"),
        "{report:#}"
    );
    assert!(reason.contains("Invalid 'after' cursor"), "{reason}");
    assert!(reason.ends_with("run check_integrity again"), "{reason}");
    assert!(!reason.contains("not supported"), "{reason}");
    // The first page is not kept: no check runs on part of a type.
    assert!(report["scanned"].get("people").is_none(), "{report:#}");
    assert!(report["counts"].get("not_a_family").is_none(), "{report:#}");
}

/// A server that keeps answering with the same cursor must not be asked forever.
#[tokio::test]
async fn a_cursor_that_does_not_advance_stops_the_scan_with_an_error() {
    let fake = Arc::new(Fake {
        stuck_cursor: vec!["families"],
        ..Fake::default()
    });
    let (harness, _) = harness_for(&fake).await;

    let error = expect_error_text(harness.call("check_integrity", json!({})).await);
    assert!(
        error.contains("POST /api/families/query/ returned the same `next_after` twice"),
        "{error}"
    );
    assert!(error.contains("Nothing was changed"), "{error}");
    // Two pages of families were asked for, not more.
    let asked = fake
        .queries
        .lock()
        .unwrap()
        .iter()
        .filter(|(endpoint, _)| endpoint == "families")
        .count();
    assert_eq!(asked, 2);
}

/// The bound on the rows of one type (500,000 in the tool), reached here with a lower
/// one: the type is given up, its rows are dropped, the reason is recorded.
#[tokio::test]
async fn a_type_with_too_many_rows_is_given_up_not_half_read() {
    use integrity::model::Kind;

    let people: Vec<Value> = (0..2500)
        .map(|i| json!({"handle": format!("p{i:04}"), "gramps_id": format!("I{i:04}")}))
        .collect();
    let fake = Arc::new(Fake {
        rows: [
            ("people", people),
            (
                "families",
                vec![json!({"handle": "f1", "gramps_id": "F0001"})],
            ),
        ]
        .into(),
        ..Fake::default()
    });
    let base_url = fake::serve(fake.clone()).await;
    let client = common::client_for_url(&base_url, 1024);

    let kinds = [Kind::Person, Kind::Family];
    let scan = integrity::fetch::scan_bounded(&client, &kinds, false, 2000)
        .await
        .expect("the scan itself should not fail");
    assert_eq!(
        scan.unread.get(&Kind::Person).map(String::as_str),
        Some("the scan of people was stopped after 2000 rows")
    );
    assert!(!scan.tree.is_loaded(Kind::Person));
    assert_eq!(scan.tree.count(Kind::Person), 0);
    // The other types are still read, and the third page of people was never asked for.
    assert!(scan.tree.is_loaded(Kind::Family));
    assert_eq!(scan.tree.count(Kind::Family), 1);
    assert_eq!(scan.requests, 3);

    // Under the bound the same tree is read in full.
    let scan = integrity::fetch::scan_bounded(&client, &kinds, false, 2500)
        .await
        .expect("the scan itself should not fail");
    assert!(scan.unread.is_empty(), "{:?}", scan.unread);
    assert_eq!(scan.tree.count(Kind::Person), 2500);
    assert_eq!(integrity::fetch::MAX_ROWS, 500_000);
}

#[tokio::test]
async fn a_queued_verification_is_polled_until_it_is_done() {
    let fake = Arc::new(Fake {
        verify: Some((
            202,
            json!({"task": {"href": "/api/tasks/task-1", "id": "task-1"}}),
        )),
        task: VecDeque::from([
            json!({"state": "PENDING"}),
            json!({"state": "STARTED"}),
            json!({"state": "SUCCESS", "result_object": [verify_item("p1")]}),
        ])
        .into(),
        ..Fake::default()
    });
    let client = common::client_for_url(&fake::serve(fake.clone()).await, 1024);

    let report = integrity::check_integrity(
        &client,
        integrity::Options {
            checks: Some(&[]),
            verify: true,
            verify_wait: Wait {
                interval: Duration::from_millis(10),
                max: Duration::from_secs(5),
            },
            ..Default::default()
        },
    )
    .await
    .expect("check_integrity should succeed");
    let verify = report.verify.expect("verify report");
    assert_eq!(verify.status, "done");
    assert_eq!(verify.total, Some(1));
    assert_eq!(verify.findings[0].message, "Unknown gender");
    // The start, then three looks at the task.
    assert_eq!(report.requests, 4);
}

#[tokio::test]
async fn a_verification_still_running_returns_its_task_id_which_can_be_picked_up() {
    let fake = Arc::new(Fake {
        verify: Some((
            202,
            json!({"task": {"href": "/api/tasks/task-1", "id": "task-1"}}),
        )),
        ..Fake::default()
    });
    let (harness, base_url) = harness_for(&fake).await;
    let client = common::client_for_url(&base_url, 1024);

    // The task never leaves PENDING within the wait: the id comes back instead.
    let report = integrity::check_integrity(
        &client,
        integrity::Options {
            checks: Some(&[]),
            verify: true,
            verify_wait: Wait {
                interval: Duration::from_millis(10),
                max: Duration::from_millis(50),
            },
            ..Default::default()
        },
    )
    .await
    .expect("check_integrity should succeed");
    let verify = report.verify.expect("verify report");
    assert_eq!(verify.status, "running");
    assert_eq!(verify.task_id.as_deref(), Some("task-1"));
    assert!(verify.note.unwrap_or_default().contains("verify_task_id"));

    // Later the task is done: `verify_task_id` fetches the result, and scans nothing.
    *fake.task.lock().unwrap() =
        VecDeque::from([json!({"state": "SUCCESS", "result_object": [verify_item("p1")]})]);
    let report = expect_ok(
        harness
            .call("check_integrity", json!({"verify_task_id": "task-1"}))
            .await,
    );
    assert_eq!(report["verify"]["status"], "done");
    assert_eq!(report["verify"]["findings"][0]["object"]["handle"], "p1");
    assert_eq!(report["requests"], 1);

    // `handles` narrows a fetched result too, and says what it left out.
    let scoped = expect_ok(
        harness
            .call(
                "check_integrity",
                json!({"verify_task_id": "task-1", "handles": ["p2"]}),
            )
            .await,
    );
    assert_eq!(scoped["scope"]["whole_tree"], false);
    assert_eq!(scoped["verify"]["total"], 0);
    assert_eq!(scoped["verify"]["outside_scope"], 1);
    // `changed_since` would need a scan: refused, not ignored.
    let error = expect_error_text(
        harness
            .call(
                "check_integrity",
                json!({"verify_task_id": "task-1", "changed_since": 0}),
            )
            .await,
    );
    assert!(
        error.contains("cannot be used with `verify_task_id`"),
        "{error}"
    );
    assert!(fake.queries.lock().unwrap().is_empty());
}

// ── Measurement ────────────────────────────────────────────────────────────

/// Not a regression test: builds a sound tree of 5,000 people (about 23,500 objects, in
/// bulk through `POST /api/objects/`) and prints how long `check_integrity` takes on it
/// and how many requests it makes.
///
///     cargo test --test integrity_tests scan_time -- --ignored --nocapture
#[tokio::test]
#[ignore = "a measurement on a 5,000-people tree, run by hand"]
async fn scan_time_for_five_thousand_people() {
    const PEOPLE: usize = 5000;
    // Objects per bulk request. 500 people take 13 to 30 s on a busy test server, and the
    // server's worker is killed at 30 s (the request then fails with a 500).
    const BULK: usize = 250;
    let (fixture, harness) = fixture_and_harness().await;
    let client = &fixture.client;

    let date = |year: usize| json!({"_class": "Date", "dateval": [0, 0, year, false]});
    let role = |name: &str| json!({"_class": "EventRoleType", "string": name});
    let mut objects: Vec<Value> = Vec::new();
    objects.push(json!({"_class": "Tag", "handle": "tag0", "name": "bulk"}));
    for i in 0..5 {
        objects.push(json!({"_class": "Repository", "handle": format!("repo{i}"),
            "gramps_id": format!("R{i:04}"), "name": format!("Archive {i}")}));
    }
    for i in 0..25 {
        objects.push(json!({"_class": "Source", "handle": format!("source{i}"),
            "gramps_id": format!("S{i:04}"), "title": format!("Register {i}"),
            "reporef_list": [{"_class": "RepoRef", "ref": format!("repo{}", i % 5)}]}));
    }
    for i in 0..200 {
        objects.push(json!({"_class": "Place", "handle": format!("place{i}"),
            "gramps_id": format!("P{i:04}"),
            "name": {"_class": "PlaceName", "value": format!("Parish {i}")}}));
    }
    for i in 0..50 {
        objects.push(json!({"_class": "Media", "handle": format!("media{i}"),
            "gramps_id": format!("O{i:04}"), "path": format!("page{i}.jpg"),
            "mime": "image/jpeg", "checksum": format!("{i:032x}"), "desc": "Register page"}));
    }
    for i in 0..PEOPLE / 10 {
        objects.push(json!({"_class": "Note", "handle": format!("note{i}"),
            "gramps_id": format!("N{i:04}"),
            "text": {"_class": "StyledText", "string": "Transcribed entry.", "tags": []}}));
    }
    let mut event = |handle: String, kind: &str, year: usize, n: usize| {
        objects.push(
            json!({"_class": "Citation", "handle": format!("c-{handle}"),
            "gramps_id": format!("C{handle}"), "source_handle": format!("source{}", n % 25),
            "page": format!("f. {n}")}),
        );
        objects.push(
            json!({"_class": "Event", "handle": handle, "gramps_id": format!("E{handle}"),
            "type": {"_class": "EventType", "string": kind}, "date": date(year),
            "place": format!("place{}", n % 200), "citation_list": [format!("c-{handle}")]}),
        );
    };
    for i in 0..PEOPLE {
        event(format!("birth{i}"), "Birth", 1700 + i % 200, i);
        if i % 5 < 2 {
            event(format!("death{i}"), "Death", 1760 + i % 200, i);
        }
    }
    for i in 0..PEOPLE / 4 {
        event(format!("marriage{i}"), "Marriage", 1720 + i % 200, i);
    }
    for i in 0..PEOPLE {
        let mut events = vec![json!({"_class": "EventRef", "ref": format!("birth{i}"),
                                     "role": role("Primary")})];
        let has_death = i % 5 < 2;
        if has_death {
            events.push(json!({"_class": "EventRef", "ref": format!("death{i}"),
                               "role": role("Primary")}));
        }
        objects.push(json!({
            "_class": "Person", "handle": format!("person{i}"), "gramps_id": format!("I{i:05}"),
            "gender": i % 2,
            "primary_name": {"_class": "Name", "first_name": format!("Anselm {i}"),
                "surname_list": [{"_class": "Surname", "surname": "Quillfeather"}]},
            "event_ref_list": events,
            "birth_ref_index": 0, "death_ref_index": if has_death { 1 } else { -1 },
            "note_list": if i % 10 == 0 { json!([format!("note{}", i / 10)]) } else { json!([]) },
            "media_list": if i < 50 { json!([{"_class": "MediaRef", "ref": format!("media{i}")}]) }
                          else { json!([]) },
            "tag_list": if i == 0 { json!(["tag0"]) } else { json!([]) },
        }));
    }
    // Families last and without the people's own lists: the server writes the back-links.
    for i in 0..PEOPLE / 4 {
        objects.push(json!({
            "_class": "Family", "handle": format!("family{i}"), "gramps_id": format!("F{i:05}"),
            "father_handle": format!("person{}", 4 * i),
            "mother_handle": format!("person{}", 4 * i + 1),
            "child_ref_list": [{"_class": "ChildRef", "ref": format!("person{}", 4 * i + 2)},
                               {"_class": "ChildRef", "ref": format!("person{}", 4 * i + 3)}],
            "event_ref_list": [{"_class": "EventRef", "ref": format!("marriage{i}"),
                                "role": role("Family")}],
        }));
    }

    let total = objects.len();
    let started = std::time::Instant::now();
    let mut posts = 0;
    for chunk in objects.chunks(BULK) {
        let chunk_started = std::time::Instant::now();
        let result = client.post::<_, Value>("/api/objects/", &chunk).await;
        posts += 1;
        result.unwrap_or_else(|e| {
            panic!(
                "bulk creation failed at request {posts} ({} objects from a {}, {:.1} s): {e}",
                chunk.len(),
                chunk[0]["_class"],
                chunk_started.elapsed().as_secs_f64()
            )
        });
    }
    println!(
        "built {total} objects in {posts} POST /api/objects/ requests, {:.1} s",
        started.elapsed().as_secs_f64()
    );

    for (label, args) in [
        ("all checks", json!({})),
        ("all checks", json!({})),
        ("all checks", json!({})),
        (
            "family checks only",
            json!({"checks": ["family_backlinks", "not_a_family"]}),
        ),
        (
            "changed_since far in the future",
            json!({"changed_since": "2100-01-01"}),
        ),
    ] {
        let started = std::time::Instant::now();
        let report = expect_ok(harness.call("check_integrity", args).await);
        println!(
            "{label}: {:.2} s, {} requests, {} findings, scanned {}",
            started.elapsed().as_secs_f64(),
            report["requests"],
            report["total"],
            report["scanned"]
        );
        assert_eq!(report["total"], 0, "{:#}", report["findings"]);
        assert!(report.get("skipped").is_none(), "{report:#}");
    }
    assert_eq!(
        expect_ok(harness.call("check_integrity", json!({})).await)["scanned"]["people"],
        PEOPLE
    );

    let started = std::time::Instant::now();
    let report = expect_ok(
        harness
            .call(
                "check_integrity",
                json!({"checks": [], "verify": true, "limit": 5}),
            )
            .await,
    );
    println!(
        "verify only: {:.2} s, status {}, {} findings",
        started.elapsed().as_secs_f64(),
        report["verify"]["status"],
        report["verify"]["total"]
    );
}
