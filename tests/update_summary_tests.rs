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

//! What `update_*` tools send back: the `"summary"` response (the default) and the `"full"`
//! one, through a real MCP client. Most tests run against a real Gramps Web, since the
//! summary is built from the transaction Gramps Web answers a PUT with; the two at the end
//! use a fake one, to count requests and to pin the `"full"` text to the byte.

#[path = "support/helpers.rs"]
mod common;
#[path = "support/mcp.rs"]
mod mcp;

use common::TestFixture;
use mcp::{expect_created_handle, expect_ok, expect_success, test_config, McpHarness};
use serde_json::{json, Value};

async fn connect(fixture: &TestFixture) -> McpHarness {
    McpHarness::connect(&fixture.base_url, &fixture.username, common::TEST_PASS).await
}

async fn create(harness: &McpHarness, tool: &str, arguments: Value) -> String {
    expect_created_handle(harness.call(tool, arguments).await)
}

async fn update(harness: &McpHarness, tool: &str, handle: &str, data: Value) -> Value {
    expect_ok(
        harness
            .call(tool, json!({"handle": handle, "data": data}))
            .await,
    )
}

async fn get(harness: &McpHarness, object_type: &str, handle: &str) -> Value {
    expect_ok(
        harness
            .call(
                "get_object",
                json!({"object_type": object_type, "handle": handle, "strip": false}),
            )
            .await,
    )
}

/// The object as `get_object` prints it when nothing else is asked: empty members left out.
/// This is what a caller has in hand when it sends a list back.
async fn get_as_printed(harness: &McpHarness, object_type: &str, handle: &str) -> Value {
    expect_ok(
        harness
            .call(
                "get_object",
                json!({"object_type": object_type, "handle": handle}),
            )
            .await,
    )
}

/// How many entries the tree's history holds: one per transaction, so one per PUT.
async fn history_len(fixture: &TestFixture) -> usize {
    let history: Value = fixture
        .client
        .get("/api/transactions/history/?page=1&pagesize=100")
        .await
        .expect("the transaction history should be readable");
    history
        .as_array()
        .expect("history should be an array")
        .len()
}

#[tokio::test]
async fn renaming_a_person_reports_only_that_field() {
    let fixture = TestFixture::new().await;
    let harness = connect(&fixture).await;
    let handle = create(
        &harness,
        "create_person",
        json!({"first_name": "Odile", "surname": "Marchetti", "gender": 0}),
    )
    .await;
    let gramps_id = get(&harness, "person", &handle).await["gramps_id"].clone();

    let summary = update(
        &harness,
        "update_person",
        &handle,
        json!({"primary_name": {"first_name": "Odette"}}),
    )
    .await;

    assert_eq!(
        summary,
        json!({
            "object_type": "person",
            "handle": handle,
            "gramps_id": gramps_id,
            "status": "updated",
            "changed": {
                "primary_name.first_name": {"old": "Odile", "new": "Odette"},
            },
        })
    );
}

/// A surname sits in a list, which a merge patch replaces whole: the summary still names
/// the one field that differs, not the list.
#[tokio::test]
async fn correcting_a_surname_reports_one_field_of_the_list() {
    let fixture = TestFixture::new().await;
    let harness = connect(&fixture).await;
    let handle = create(
        &harness,
        "create_person",
        json!({"first_name": "Odile", "surname": "Marcheti"}),
    )
    .await;
    let mut surnames = get(&harness, "person", &handle).await["primary_name"]["surname_list"]
        .as_array()
        .expect("surname_list should be an array")
        .clone();
    surnames[0]["surname"] = json!("Marchetti");

    let summary = update(
        &harness,
        "update_person",
        &handle,
        json!({"primary_name": {"surname_list": surnames}}),
    )
    .await;

    assert_eq!(
        summary["changed"],
        json!({
            "primary_name.surname_list[0].surname": {"old": "Marcheti", "new": "Marchetti"},
        })
    );
}

#[tokio::test]
async fn adding_a_citation_shows_one_added_handle() {
    let fixture = TestFixture::new().await;
    let harness = connect(&fixture).await;
    let person = create(&harness, "create_person", json!({"first_name": "Basile"})).await;
    let source = create(
        &harness,
        "create_source",
        json!({"title": "Parish register"}),
    )
    .await;
    let mut citations = Vec::new();
    for page in ["f. 12", "f. 13"] {
        citations.push(
            create(
                &harness,
                "create_citation",
                json!({"source_handle": source, "page": page}),
            )
            .await,
        );
    }

    let first = update(
        &harness,
        "update_person",
        &person,
        json!({"citation_list": [citations[0]]}),
    )
    .await;
    assert_eq!(
        first["changed"],
        json!({"citation_list": {"added": [citations[0]]}})
    );
    assert_eq!(first.get("also_touched"), None, "got: {first}");

    // The list is sent whole again; only the handle that is new to it is reported.
    let second = update(
        &harness,
        "update_person",
        &person,
        json!({"citation_list": citations}),
    )
    .await;
    assert_eq!(
        second["changed"],
        json!({"citation_list": {"added": [citations[1]]}})
    );

    let third = update(
        &harness,
        "update_person",
        &person,
        json!({"citation_list": [citations[1]]}),
    )
    .await;
    assert_eq!(
        third["changed"],
        json!({"citation_list": {"removed": [citations[0]]}})
    );
}

#[tokio::test]
async fn identical_update_writes_nothing_and_says_no_change() {
    let fixture = TestFixture::new().await;
    let harness = connect(&fixture).await;
    let handle = create(
        &harness,
        "create_person",
        json!({"first_name": "Colette", "surname": "Marchetti", "gender": 0}),
    )
    .await;
    let before = get(&harness, "person", &handle).await;
    let history = history_len(&fixture).await;
    // Gramps stamps `change` to the second: let one go by, so a write would show.
    tokio::time::sleep(std::time::Duration::from_millis(1100)).await;

    let summary = update(
        &harness,
        "update_person",
        &handle,
        json!({"gender": 0, "primary_name": {"first_name": "Colette"}}),
    )
    .await;

    assert_eq!(
        summary,
        json!({
            "object_type": "person",
            "handle": handle,
            "gramps_id": before["gramps_id"],
            "status": "no change",
        })
    );
    assert_eq!(
        history_len(&fixture).await,
        history,
        "an update that changes nothing must not add a transaction to the history"
    );
    assert_eq!(get(&harness, "person", &handle).await, before);

    // The full response has no transaction to show either.
    let full = expect_ok(
        harness
            .call(
                "update_person",
                json!({"handle": handle, "data": {"gender": 0}, "response": "full"}),
            )
            .await,
    );
    assert_eq!(full, json!([]));
    assert_eq!(history_len(&fixture).await, history);
}

/// A patch that may be no change in effect, but is not known to be, is written all the
/// same. Removing a field that is not empty: the server puts its default back, which here
/// is the value it had, and the summary says the field is as it was. `1.0` for `1`: Gramps
/// Web really stores the float, so that one is a change, and is reported as one.
#[tokio::test]
async fn patch_equal_in_effect_only_is_written_and_reported_as_stored() {
    let fixture = TestFixture::new().await;
    let harness = connect(&fixture).await;
    let handle = create(
        &harness,
        "create_person",
        json!({"first_name": "Anselme", "gender": 1}),
    )
    .await;
    let history = history_len(&fixture).await;

    let summary = update(&harness, "update_person", &handle, json!({"private": null})).await;

    assert_eq!(summary["status"], "updated", "got: {summary}");
    assert_eq!(summary["changed"], json!({}), "got: {summary}");
    assert_eq!(summary["unchanged"], json!(["private"]));
    assert_eq!(history_len(&fixture).await, history + 1);
    assert_eq!(get(&harness, "person", &handle).await["private"], false);

    let summary = update(&harness, "update_person", &handle, json!({"gender": 1.0})).await;

    assert_eq!(
        summary["changed"],
        json!({"gender": {"old": 1, "new": 1.0}}),
        "got: {summary}"
    );
    assert_eq!(summary.get("unchanged"), None, "got: {summary}");
    assert_eq!(history_len(&fixture).await, history + 2);
    assert!(get(&harness, "person", &handle).await["gender"].is_f64());
}

/// A person with one event reference per event type given, and the handles of the events.
async fn person_with_events(harness: &McpHarness, event_types: &[&str]) -> (String, Vec<String>) {
    let person = create(harness, "create_person", json!({"first_name": "Odile"})).await;
    let mut events = Vec::new();
    for event_type in event_types {
        events.push(create(harness, "create_event", json!({"event_type": event_type})).await);
    }
    let refs: Vec<Value> = events
        .iter()
        .map(|event| json!({"ref": event, "role": "Primary"}))
        .collect();
    update(
        harness,
        "update_person",
        &person,
        json!({"event_ref_list": refs}),
    )
    .await;
    (person, events)
}

/// The way to add to a list: read it with `get_object`, append, send it whole. The records
/// read that way lack the empty members the update's own read has; they are the same
/// records all the same.
#[tokio::test]
async fn event_refs_read_with_get_object_and_one_appended_show_one_added() {
    let fixture = TestFixture::new().await;
    let harness = connect(&fixture).await;
    let (person, _) = person_with_events(&harness, &["Census", "Residence"]).await;
    let third = create(
        &harness,
        "create_event",
        json!({"event_type": "Occupation"}),
    )
    .await;

    let mut refs = get_as_printed(&harness, "person", &person).await["event_ref_list"]
        .as_array()
        .expect("event_ref_list should be an array")
        .clone();
    assert_eq!(refs.len(), 2);
    assert_eq!(
        refs[0].get("attribute_list"),
        None,
        "get_object should leave empty members out: {}",
        refs[0]
    );
    let added = json!({"ref": third, "role": "Witness"});
    refs.push(added.clone());

    let summary = update(
        &harness,
        "update_person",
        &person,
        json!({"event_ref_list": refs}),
    )
    .await;

    assert_eq!(
        summary["changed"],
        json!({"event_ref_list": {"added": [added]}}),
        "got: {summary}"
    );
    assert_eq!(summary.get("unchanged"), None, "got: {summary}");
}

#[tokio::test]
async fn children_read_with_get_object_and_one_removed_show_one_removed() {
    let fixture = TestFixture::new().await;
    let harness = connect(&fixture).await;
    let family = create(&harness, "create_family", json!({})).await;
    let mut children = Vec::new();
    for first_name in ["Basile", "Colette", "Anselme"] {
        children.push(create(&harness, "create_person", json!({"first_name": first_name})).await);
    }
    let refs: Vec<Value> = children.iter().map(|child| json!({"ref": child})).collect();
    update(
        &harness,
        "update_family",
        &family,
        json!({"child_ref_list": refs}),
    )
    .await;

    let mut refs = get_as_printed(&harness, "family", &family).await["child_ref_list"]
        .as_array()
        .expect("child_ref_list should be an array")
        .clone();
    assert_eq!(refs.len(), 3);
    assert_eq!(refs[0].get("note_list"), None, "got: {}", refs[0]);
    let removed = refs.remove(0);

    let summary = update(
        &harness,
        "update_family",
        &family,
        json!({"child_ref_list": refs}),
    )
    .await;

    assert_eq!(
        summary["changed"],
        json!({"child_ref_list": {"removed": [removed]}}),
        "got: {summary}"
    );
    assert_eq!(summary.get("unchanged"), None, "got: {summary}");
    let touched: Vec<&Value> = summary["also_touched"]
        .as_array()
        .expect("the child removed should be listed")
        .iter()
        .map(|person| &person["handle"])
        .collect();
    assert_eq!(touched, [&json!(children[0])]);
}

/// A surname corrected in the list as `get_object` printed it: one field, and nothing said
/// about the empty members that list does not carry.
#[tokio::test]
async fn surname_corrected_in_the_list_as_printed_reports_one_field() {
    let fixture = TestFixture::new().await;
    let harness = connect(&fixture).await;
    let handle = create(
        &harness,
        "create_person",
        json!({"first_name": "Odile", "surname": "Marcheti"}),
    )
    .await;
    let mut surnames = get_as_printed(&harness, "person", &handle).await["primary_name"]
        ["surname_list"]
        .as_array()
        .expect("surname_list should be an array")
        .clone();
    assert_eq!(surnames[0].get("prefix"), None, "got: {}", surnames[0]);
    surnames[0]["surname"] = json!("Marchetti");

    let summary = update(
        &harness,
        "update_person",
        &handle,
        json!({"primary_name": {"surname_list": surnames}}),
    )
    .await;

    assert_eq!(
        summary["changed"],
        json!({
            "primary_name.surname_list[0].surname": {"old": "Marcheti", "new": "Marchetti"},
        }),
        "got: {summary}"
    );
    assert_eq!(summary.get("unchanged"), None, "got: {summary}");
}

/// Lists sent back exactly as `get_object` printed them change nothing, and nothing is
/// written: the members they lack are empty, and the server would put them back empty.
#[tokio::test]
async fn lists_sent_back_as_printed_write_nothing() {
    let fixture = TestFixture::new().await;
    let harness = connect(&fixture).await;
    let (person, _) = person_with_events(&harness, &["Census", "Residence"]).await;
    let printed = get_as_printed(&harness, "person", &person).await;
    let before = get(&harness, "person", &person).await;
    assert_ne!(
        printed["event_ref_list"], before["event_ref_list"],
        "the list as printed should be shorter than the list in full"
    );
    let history = history_len(&fixture).await;
    tokio::time::sleep(std::time::Duration::from_millis(1100)).await;

    let summary = update(
        &harness,
        "update_person",
        &person,
        json!({
            "event_ref_list": printed["event_ref_list"],
            "primary_name": {"surname_list": printed["primary_name"]["surname_list"]},
        }),
    )
    .await;

    assert_eq!(summary["status"], "no change", "got: {summary}");
    assert_eq!(summary.get("changed"), None, "got: {summary}");
    assert_eq!(summary.get("unchanged"), None, "got: {summary}");
    assert_eq!(history_len(&fixture).await, history);
    assert_eq!(get(&harness, "person", &person).await, before);
}

/// The date form the `data` argument documents, `"text": null` included, for a date the
/// event already has: nothing to write. The flag at the end of `dateval` is another
/// matter: Gramps Web stores `0` and `false` as they are sent, so `0` for a stored `false`
/// is written, once.
#[tokio::test]
async fn date_sent_again_in_the_documented_form_writes_nothing() {
    let fixture = TestFixture::new().await;
    let harness = connect(&fixture).await;
    let event = create(
        &harness,
        "create_event",
        json!({"event_type": "Census", "date": [3, 4, 1867]}),
    )
    .await;
    let dateval = get(&harness, "event", &event).await["date"]["dateval"].clone();
    let history = history_len(&fixture).await;

    let summary = update(
        &harness,
        "update_event",
        &event,
        json!({"date": {"dateval": dateval, "text": null}}),
    )
    .await;
    assert_eq!(summary["status"], "no change", "got: {summary}");
    assert_eq!(history_len(&fixture).await, history);

    let documented = json!({"date": {"dateval": [3, 4, 1867, 0], "text": null}});
    let first = update(&harness, "update_event", &event, documented.clone()).await;
    assert_eq!(
        first["changed"],
        json!({"date.dateval": {"old": [3, 4, 1867, false], "new": [3, 4, 1867, 0]}}),
        "got: {first}"
    );
    assert_eq!(first.get("unchanged"), None, "got: {first}");
    assert_eq!(history_len(&fixture).await, history + 1);

    let second = update(&harness, "update_event", &event, documented).await;
    assert_eq!(second["status"], "no change", "got: {second}");
    assert_eq!(history_len(&fixture).await, history + 1);
}

/// Where the empty value read is not what the server stores for a member left out, the
/// update is written: a tag's colour, emptied and then removed, comes back at its default.
#[tokio::test]
async fn member_whose_default_is_not_empty_is_written_when_left_out() {
    let fixture = TestFixture::new().await;
    let harness = connect(&fixture).await;
    let tag = create(&harness, "create_tag", json!({"name": "to check"})).await;
    update(&harness, "update_tag", &tag, json!({"color": ""})).await;
    assert_eq!(get(&harness, "tag", &tag).await["color"], "");
    let history = history_len(&fixture).await;

    let summary = update(&harness, "update_tag", &tag, json!({"color": null})).await;

    assert_eq!(summary["status"], "updated", "got: {summary}");
    assert_eq!(history_len(&fixture).await, history + 1);
    let color = get(&harness, "tag", &tag).await["color"].clone();
    assert_ne!(color, "", "the server should have put its default colour");
    assert_eq!(
        summary["changed"],
        json!({"color": {"old": "", "new": color}}),
        "got: {summary}"
    );
}

#[tokio::test]
async fn family_update_lists_the_people_the_server_updated_with_it() {
    let fixture = TestFixture::new().await;
    let harness = connect(&fixture).await;
    let father = create(&harness, "create_person", json!({"gender": 1})).await;
    let child = create(&harness, "create_person", json!({"first_name": "Basile"})).await;
    let family = create(&harness, "create_family", json!({"father_handle": father})).await;
    let child_id = get(&harness, "person", &child).await["gramps_id"].clone();

    let summary = update(
        &harness,
        "update_family",
        &family,
        json!({"child_ref_list": [{"ref": child}]}),
    )
    .await;

    assert_eq!(summary["object_type"], "family");
    assert_eq!(
        summary["changed"],
        json!({"child_ref_list": {"added": [{"ref": child}]}})
    );
    assert_eq!(
        summary["also_touched"],
        json!([{
            "object_type": "person",
            "handle": child,
            "gramps_id": child_id,
            "action": "update",
            "fields": ["parent_family_list"],
        }])
    );
}

/// Gramps Web points `birth_ref_index` at a primary birth event it is given: a field of
/// the person nobody sent, taken from the transaction.
#[tokio::test]
async fn field_changed_by_the_server_itself_is_reported() {
    let fixture = TestFixture::new().await;
    let harness = connect(&fixture).await;
    let person = create(&harness, "create_person", json!({"first_name": "Odile"})).await;
    let birth = create(
        &harness,
        "create_event",
        json!({"event_type": "Birth", "date": [3, 4, 1867]}),
    )
    .await;

    let summary = update(
        &harness,
        "update_person",
        &person,
        json!({"event_ref_list": [{"ref": birth, "role": "Primary"}]}),
    )
    .await;

    assert_eq!(
        summary["changed"],
        json!({
            "event_ref_list": {"added": [{"ref": birth, "role": "Primary"}]},
            "birth_ref_index": {"old": -1, "new": 0},
        })
    );
}

#[tokio::test]
async fn correction_in_a_long_note_shows_the_text_around_it() {
    let fixture = TestFixture::new().await;
    let harness = connect(&fixture).await;
    let filler = "The register is damaged on this page. ".repeat(20);
    let text = format!("{filler}Witness: Anselme Marcheti, cooper. {filler}");
    let note = create(&harness, "create_note", json!({"text": text})).await;

    let summary = update(
        &harness,
        "update_note",
        &note,
        json!({"text": {"string": text.replace("Marcheti", "Marchetti")}}),
    )
    .await;

    let change = &summary["changed"]["text.string"];
    let (old, new) = (
        change["old"].as_str().expect("old should be text"),
        change["new"].as_str().expect("new should be text"),
    );
    assert!(old.contains("Witness: Anselme Marcheti, cooper."), "{old}");
    assert!(new.contains("Witness: Anselme Marchetti, cooper."), "{new}");
    assert!(old.starts_with('…') && new.starts_with('…'), "{old}");
    let chars = text.chars().count();
    assert!(old.ends_with(&format!("… [{chars} chars]")), "{old}");
    assert!(new.ends_with(&format!("… [{} chars]", chars + 1)), "{new}");
    assert!(new.chars().count() < 150, "{new}");
    assert_eq!(summary["changed"].as_object().map(|c| c.len()), Some(1));
}

/// A person as a transcribed record leaves it: two events, two citations, a note, parents
/// and a family of their own.
async fn typical_person(harness: &McpHarness) -> String {
    let person = create(
        harness,
        "create_person",
        json!({"first_name": "Odile", "surname": "Marchetti", "gender": 0}),
    )
    .await;
    let spouse = create(harness, "create_person", json!({"gender": 1})).await;
    let parents = create(harness, "create_family", json!({})).await;
    update(
        harness,
        "update_family",
        &parents,
        json!({"child_ref_list": [{"ref": person}]}),
    )
    .await;
    create(
        harness,
        "create_family",
        json!({"father_handle": spouse, "mother_handle": person}),
    )
    .await;

    let place = create(harness, "create_place", json!({"title": "Example Parish"})).await;
    let mut events = Vec::new();
    for (event_type, date) in [("Birth", [3, 4, 1867]), ("Death", [21, 11, 1931])] {
        let event = create(
            harness,
            "create_event",
            json!({"event_type": event_type, "date": date, "place_handle": place}),
        )
        .await;
        events.push(json!({"ref": event, "role": "Primary"}));
    }
    let source = create(
        harness,
        "create_source",
        json!({"title": "Parish register"}),
    )
    .await;
    let mut citations = Vec::new();
    for page in ["f. 12", "f. 87"] {
        citations.push(
            create(
                harness,
                "create_citation",
                json!({"source_handle": source, "page": page}),
            )
            .await,
        );
    }
    let note = create(
        harness,
        "create_note",
        json!({"text": "Baptised the day after her birth."}),
    )
    .await;
    update(
        harness,
        "update_person",
        &person,
        json!({"event_ref_list": events, "citation_list": citations, "note_list": [note]}),
    )
    .await;
    person
}

/// The same one-word change, answered both ways. The sizes are what the pull request that
/// introduced the summary quotes; the assertion only guards the order of magnitude.
#[tokio::test]
async fn summary_of_a_typical_person_update_is_a_fraction_of_the_full_response() {
    let fixture = TestFixture::new().await;
    let harness = connect(&fixture).await;
    let person = typical_person(&harness).await;

    let summary = expect_success(
        harness
            .call(
                "update_person",
                json!({"handle": person, "data": {"primary_name": {"first_name": "Odette"}}}),
            )
            .await,
    );
    let full = expect_success(
        harness
            .call(
                "update_person",
                json!({
                    "handle": person,
                    "data": {"primary_name": {"first_name": "Odile"}},
                    "response": "full",
                }),
            )
            .await,
    );

    let transaction: Value = serde_json::from_str(&full).expect("full should be JSON");
    assert_eq!(transaction[0]["_class"], "Person");
    assert_eq!(transaction[0]["type"], "update");
    assert_eq!(
        transaction[0]["old"]["primary_name"]["first_name"],
        "Odette"
    );
    assert_eq!(transaction[0]["new"]["primary_name"]["first_name"], "Odile");

    println!(
        "typical person update: full {} chars, summary {} chars",
        full.chars().count(),
        summary.chars().count()
    );
    assert!(
        summary.chars().count() * 10 < full.chars().count(),
        "summary:\n{summary}"
    );
}

// ── Against a fake Gramps Web ──────────────────────────────────────────────

/// What the fake below received and what it answers a PUT with.
#[derive(Clone)]
struct Fake {
    puts: std::sync::Arc<std::sync::atomic::AtomicUsize>,
    /// The PUT response body, sent as is.
    transaction: &'static str,
}

/// Serves one person, `H1`, and counts the PUTs it gets. Returns the harness to call tools
/// through and that counter.
async fn fake_gramps(
    transaction: &'static str,
) -> (McpHarness, std::sync::Arc<std::sync::atomic::AtomicUsize>) {
    use axum::{
        extract::State,
        http::header::CONTENT_TYPE,
        routing::{get, post},
        Json, Router,
    };
    use std::sync::atomic::Ordering;

    async fn token() -> Json<Value> {
        Json(json!({"access_token": "faketoken"}))
    }
    async fn get_person() -> Json<Value> {
        Json(json!({"handle": "H1", "gramps_id": "I0001", "gender": 1, "tag_list": []}))
    }
    async fn put_person(
        State(fake): State<Fake>,
    ) -> ([(http::HeaderName, &'static str); 1], &'static str) {
        fake.puts.fetch_add(1, Ordering::SeqCst);
        ([(CONTENT_TYPE, "application/json")], fake.transaction)
    }

    let fake = Fake {
        puts: Default::default(),
        transaction,
    };
    let puts = fake.puts.clone();
    let app = Router::new()
        .route("/api/token/", post(token))
        .route("/api/people/H1", get(get_person).put(put_person))
        .with_state(fake);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });

    let config = gramps_web_mcp_rs::config::Config {
        gramps_api_url: format!("http://{addr}")
            .parse()
            .expect("fake server address should be a valid URL"),
        ..test_config(false)
    };
    (McpHarness::new(config).await, puts)
}

#[tokio::test]
async fn identical_update_sends_no_put() {
    use std::sync::atomic::Ordering;

    let (harness, puts) = fake_gramps("[]").await;

    for response in ["summary", "full"] {
        expect_ok(
            harness
                .call(
                    "update_person",
                    json!({
                        "handle": "H1",
                        "data": {"handle": "H1", "gender": 1, "tag_list": []},
                        "response": response,
                    }),
                )
                .await,
        );
    }
    assert_eq!(puts.load(Ordering::SeqCst), 0);

    // `1.0` is not `1` as JSON (nor to Gramps Web, which stores the float): written.
    expect_ok(
        harness
            .call(
                "update_person",
                json!({"handle": "H1", "data": {"gender": 1.0}}),
            )
            .await,
    );
    assert_eq!(puts.load(Ordering::SeqCst), 1);
}

/// `response: "full"` is the output `update_*` had before the summary existed: Gramps Web's
/// transaction, parsed and pretty-printed. The expected text is spelled out so that any
/// change to that output, however small, fails here.
#[tokio::test]
async fn full_response_is_the_transaction_as_it_was_always_printed() {
    let (harness, _) = fake_gramps(
        r#"[{"type": "update", "handle": "H1", "_class": "Person",
            "old": {"handle": "H1", "gramps_id": "I0001", "gender": 1, "tag_list": []},
            "new": {"handle": "H1", "gramps_id": "I0001", "gender": 0, "tag_list": []}}]"#,
    )
    .await;

    let full = expect_success(
        harness
            .call(
                "update_person",
                json!({"handle": "H1", "data": {"gender": 0}, "response": "full"}),
            )
            .await,
    );

    assert_eq!(
        full,
        r#"[
  {
    "_class": "Person",
    "handle": "H1",
    "new": {
      "gender": 0,
      "gramps_id": "I0001",
      "handle": "H1",
      "tag_list": []
    },
    "old": {
      "gender": 1,
      "gramps_id": "I0001",
      "handle": "H1",
      "tag_list": []
    },
    "type": "update"
  }
]"#
    );
}
