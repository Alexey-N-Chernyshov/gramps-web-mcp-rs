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

//! `add_link` / `remove_link` against a real Gramps Web, through MCP.
//!
//! The list edits themselves are unit-tested in `src/tools/link.rs`. What only a real
//! server can show is here: that the people of a family follow a change made on the
//! family, what Gramps Web accepts that the tools must refuse first, and what happens to a
//! link added while the same object is written by another call or from elsewhere.
//!
//! Gramps Web only guards a PUT from gramps-web-api 3.26 on (see [`guards_writes`]). On an
//! older server the tools write unconditionally, and what a writer outside this server
//! slips in between a read and a write is lost; the two tests about such a writer assert
//! that outcome there instead.

#[path = "support/helpers.rs"]
mod common;
#[path = "support/mcp.rs"]
mod mcp;
#[path = "support/proxy.rs"]
mod proxy;

use std::sync::Arc;

use common::TestFixture;
use gramps_web_mcp_rs::tools::{
    get,
    link::{LinkType, LINKS},
};
use mcp::{expect_created_handle, expect_error_text, expect_ok, McpHarness};
use serde_json::{json, Value};

/// Whether this Gramps Web sends, on a plain GET, an ETag that its PUT accepts as
/// `If-Match`: gramps-web-api 3.26 and later.
async fn guards_writes(fixture: &TestFixture) -> bool {
    let metadata = get::get_tree_info(&fixture.client)
        .await
        .expect("failed to read the tree's metadata");
    let version = metadata["gramps_webapi"]["version"]
        .as_str()
        .expect("no gramps_webapi.version in the metadata");
    let mut numbers = version.split('.').map(|n| n.parse::<u32>().unwrap_or(0));
    (numbers.next(), numbers.next()) >= (Some(3), Some(26))
}

async fn connect(fixture: &TestFixture) -> McpHarness {
    McpHarness::connect(&fixture.base_url, &fixture.username, common::TEST_PASS).await
}

async fn create(harness: &McpHarness, tool: &str, arguments: Value) -> String {
    expect_created_handle(harness.call(tool, arguments).await)
}

async fn create_person(harness: &McpHarness, first_name: &str) -> String {
    create(
        harness,
        "create_person",
        json!({"first_name": first_name, "surname": "Marchetti"}),
    )
    .await
}

async fn create_citation(harness: &McpHarness, page: &str) -> String {
    let source = create(
        harness,
        "create_source",
        json!({"title": "Parish register"}),
    )
    .await;
    create(
        harness,
        "create_citation",
        json!({"source_handle": source, "page": page}),
    )
    .await
}

/// A tiny file Gramps Web takes for a PNG; `n` makes each one different.
async fn create_media(harness: &McpHarness, n: u8) -> String {
    use base64::Engine as _;
    let bytes = [0x89, 0x50, 0x4E, 0x47, 0x0D, 0x0A, 0x1A, 0x0A, n];
    let data = base64::engine::general_purpose::STANDARD.encode(bytes);
    create(
        harness,
        "create_media",
        json!({"data_base64": data, "mime": "image/png"}),
    )
    .await
}

/// The whole object, empty fields included.
async fn read(harness: &McpHarness, object_type: &str, handle: &str) -> Value {
    expect_ok(
        harness
            .call(
                "get_object",
                json!({"object_type": object_type, "handle": handle, "strip": false}),
            )
            .await,
    )
}

fn link_arguments(object_type: &str, handle: &str, link_type: &str, target: &str) -> Value {
    json!({
        "object_type": object_type,
        "handle": handle,
        "link_type": link_type,
        "target_handle": target,
    })
}

async fn add_link(
    harness: &McpHarness,
    object_type: &str,
    handle: &str,
    link_type: &str,
    target: &str,
) -> Value {
    let arguments = link_arguments(object_type, handle, link_type, target);
    expect_ok(harness.call("add_link", arguments).await)
}

async fn add_link_with(
    harness: &McpHarness,
    object_type: &str,
    handle: &str,
    link_type: &str,
    target: &str,
    options: Value,
) -> Value {
    let mut arguments = link_arguments(object_type, handle, link_type, target);
    arguments["options"] = options;
    expect_ok(harness.call("add_link", arguments).await)
}

async fn add_link_error(
    harness: &McpHarness,
    object_type: &str,
    handle: &str,
    link_type: &str,
    target: &str,
) -> String {
    let arguments = link_arguments(object_type, handle, link_type, target);
    expect_error_text(harness.call("add_link", arguments).await)
}

async fn remove_link(
    harness: &McpHarness,
    object_type: &str,
    handle: &str,
    link_type: &str,
    target: &str,
) -> Value {
    let arguments = link_arguments(object_type, handle, link_type, target);
    expect_ok(harness.call("remove_link", arguments).await)
}

/// The handles a list of references points to, in order.
fn refs(list: &Value) -> Vec<&str> {
    list.as_array()
        .expect("expected a list of references")
        .iter()
        .map(|entry| entry["ref"].as_str().expect("a reference without `ref`"))
        .collect()
}

/// Overwrites one field of a person behind the tools' back, the way a client that sends a
/// person's lists itself would.
async fn overwrite_person_field(fixture: &TestFixture, handle: &str, field: &str, value: Value) {
    let path = format!("/api/people/{handle}");
    let mut person: Value = fixture
        .client
        .get(&path)
        .await
        .expect("failed to read the person");
    person[field] = value;
    fixture
        .client
        .put::<_, Value>(&path, &person)
        .await
        .expect("failed to overwrite the person");
}

// ── Acceptance: a list keeps its other entries ─────────────────────────────

#[tokio::test]
async fn adding_a_second_citation_keeps_the_first_and_adding_it_again_changes_nothing() {
    let fixture = TestFixture::new().await;
    let harness = connect(&fixture).await;
    let person = create_person(&harness, "Odile").await;
    let first = create_citation(&harness, "f. 12").await;
    let second = create_citation(&harness, "f. 13").await;

    let result = add_link(&harness, "person", &person, "citation", &first).await;
    assert_eq!(result, json!({"status": "added", "count": 1}));
    let result = add_link(&harness, "person", &person, "citation", &second).await;
    assert_eq!(result, json!({"status": "added", "count": 2}));

    let after_two = read(&harness, "person", &person).await;
    assert_eq!(after_two["citation_list"], json!([first, second]));

    let result = add_link(&harness, "person", &person, "citation", &second).await;
    assert_eq!(result, json!({"status": "already_present", "count": 2}));
    assert_eq!(
        read(&harness, "person", &person).await,
        after_two,
        "adding a link that is there must not write the object"
    );

    let result = remove_link(&harness, "person", &person, "citation", &first).await;
    assert_eq!(result, json!({"status": "removed", "count": 1}));
    let result = remove_link(&harness, "person", &person, "citation", &first).await;
    assert_eq!(result, json!({"status": "not_present", "count": 1}));
    let after_removal = read(&harness, "person", &person).await;
    assert_eq!(after_removal["citation_list"], json!([second]));
}

#[tokio::test]
async fn notes_and_tags_are_linked_and_the_rest_of_the_object_is_untouched() {
    let fixture = TestFixture::new().await;
    let harness = connect(&fixture).await;
    let event = create(
        &harness,
        "create_event",
        json!({"event_type": "Baptism", "description": "Font of the old church"}),
    )
    .await;
    let note = create(&harness, "create_note", json!({"text": "Godfather absent"})).await;
    let tag = create(&harness, "create_tag", json!({"name": "To check"})).await;
    let before = read(&harness, "event", &event).await;

    add_link(&harness, "event", &event, "note", &note).await;
    add_link(&harness, "event", &event, "tag", &tag).await;
    add_link(&harness, "note", &note, "tag", &tag).await;

    let mut expected = before;
    expected["note_list"] = json!([note]);
    expected["tag_list"] = json!([tag]);
    let mut after = read(&harness, "event", &event).await;
    // The time of the last change is the one field a write must move.
    after["change"] = expected["change"].clone();
    assert_eq!(after, expected);
    assert_eq!(
        read(&harness, "note", &note).await["tag_list"],
        json!([tag])
    );
}

// ── Acceptance: a child appears and disappears on both sides ───────────────

#[tokio::test]
async fn adding_then_removing_a_child_updates_the_family_and_the_person() {
    let fixture = TestFixture::new().await;
    let harness = connect(&fixture).await;
    let family = create(&harness, "create_family", json!({})).await;
    let child = create_person(&harness, "Lucie").await;
    let sibling = create_person(&harness, "Basile").await;
    add_link(&harness, "family", &family, "child", &sibling).await;

    let result = add_link_with(
        &harness,
        "family",
        &family,
        "child",
        &child,
        json!({"father_relation": "Adopted"}),
    )
    .await;
    assert_eq!(result["status"], "added");
    assert_eq!(result["both_sides"], true);
    assert_eq!((&result["index"], &result["count"]), (&json!(1), &json!(2)));

    let children = read(&harness, "family", &family).await["child_ref_list"].clone();
    assert_eq!(refs(&children), [sibling.as_str(), child.as_str()]);
    assert_eq!(children[1]["frel"], "Adopted");
    assert_eq!(children[1]["mrel"], "Birth");
    assert_eq!(
        read(&harness, "person", &child).await["parent_family_list"],
        json!([family])
    );

    let result = add_link(&harness, "family", &family, "child", &child).await;
    assert_eq!(result["status"], "already_present");
    assert_eq!(result["both_sides"], true);
    assert_eq!(result["entry"]["frel"], "Adopted");
    assert_eq!(
        refs(&read(&harness, "family", &family).await["child_ref_list"]).len(),
        2,
        "a child must never be listed twice"
    );

    let result = remove_link(&harness, "family", &family, "child", &child).await;
    assert_eq!(
        result,
        json!({"status": "removed", "count": 1, "both_sides": true})
    );
    assert_eq!(
        refs(&read(&harness, "family", &family).await["child_ref_list"]),
        [sibling.as_str()]
    );
    assert_eq!(
        read(&harness, "person", &child).await["parent_family_list"],
        json!([])
    );
    assert_eq!(
        read(&harness, "person", &sibling).await["parent_family_list"],
        json!([family]),
        "the other child must stay"
    );

    let result = remove_link(&harness, "family", &family, "child", &child).await;
    assert_eq!(result["status"], "not_present");
}

#[tokio::test]
async fn parents_are_set_in_an_empty_slot_and_removed_only_by_their_own_handle() {
    let fixture = TestFixture::new().await;
    let harness = connect(&fixture).await;
    let family = create(&harness, "create_family", json!({})).await;
    let father = create_person(&harness, "Anselme").await;
    let mother = create_person(&harness, "Odile").await;
    let other = create_person(&harness, "Basile").await;
    let child = create_person(&harness, "Lucie").await;

    let result = add_link(&harness, "family", &family, "father", &father).await;
    assert_eq!(result, json!({"status": "added", "both_sides": true}));
    let result = add_link(&harness, "family", &family, "mother", &mother).await;
    assert_eq!(result, json!({"status": "added", "both_sides": true}));
    add_link(&harness, "family", &family, "child", &child).await;
    for parent in [&father, &mother] {
        assert_eq!(
            read(&harness, "person", parent).await["family_list"],
            json!([family])
        );
    }
    let result = add_link(&harness, "family", &family, "father", &father).await;
    assert_eq!(
        result,
        json!({"status": "already_present", "both_sides": true})
    );

    // Gramps Web would take each of these.
    let error = add_link_error(&harness, "family", &family, "father", &other).await;
    assert!(
        error.contains(&format!("the father of this family is \"{father}\"")),
        "got: {error}"
    );
    let error = add_link_error(&harness, "family", &family, "child", &mother).await;
    assert!(
        error.contains("a parent cannot also be a child"),
        "got: {error}"
    );

    let result = remove_link(&harness, "family", &family, "father", &other).await;
    assert_eq!(result["status"], "not_present");
    assert!(
        result["note"].as_str().is_some_and(|n| n.contains(&father)),
        "got: {result}"
    );

    let result = remove_link(&harness, "family", &family, "father", &father).await;
    assert_eq!(result, json!({"status": "removed", "both_sides": true}));
    assert_eq!(
        read(&harness, "person", &father).await["family_list"],
        json!([])
    );

    // The slot is free again, but not for the mother or a child of the family.
    let error = add_link_error(&harness, "family", &family, "father", &mother).await;
    assert!(
        error.contains("the same person cannot be both parents"),
        "got: {error}"
    );
    let error = add_link_error(&harness, "family", &family, "father", &child).await;
    assert!(
        error.contains("a child cannot also be a parent"),
        "got: {error}"
    );

    let after = read(&harness, "family", &family).await;
    assert_eq!(after["father_handle"], "");
    assert_eq!(after["mother_handle"], mother.as_str());
    assert_eq!(refs(&after["child_ref_list"]), [child.as_str()]);
    assert_eq!(
        read(&harness, "person", &mother).await["family_list"],
        json!([family]),
        "a refused call must not touch the people"
    );
}

// ── Acceptance: media position and rect ────────────────────────────────────

#[tokio::test]
async fn media_added_first_becomes_the_first_and_existing_rects_are_kept() {
    let fixture = TestFixture::new().await;
    let harness = connect(&fixture).await;
    let person = create_person(&harness, "Odile").await;
    let group_photo = create_media(&harness, 1).await;
    let document = create_media(&harness, 2).await;
    let portrait = create_media(&harness, 3).await;

    let result = add_link_with(
        &harness,
        "person",
        &person,
        "media",
        &group_photo,
        json!({"rect": [10, 20, 30, 40]}),
    )
    .await;
    assert_eq!(
        (&result["status"], &result["index"]),
        (&json!("added"), &json!(0))
    );
    let result = add_link(&harness, "person", &person, "media", &document).await;
    assert_eq!(result["index"], 1, "media goes last by default");

    let result = add_link_with(
        &harness,
        "person",
        &person,
        "media",
        &portrait,
        json!({"position": "first", "rect": [5, 5, 95, 95]}),
    )
    .await;
    assert_eq!(result["status"], "added");
    assert_eq!((&result["index"], &result["count"]), (&json!(0), &json!(3)));

    let media = read(&harness, "person", &person).await["media_list"].clone();
    assert_eq!(
        refs(&media),
        [portrait.as_str(), group_photo.as_str(), document.as_str()]
    );
    assert_eq!(media[0]["rect"], json!([5, 5, 95, 95]));
    assert_eq!(media[1]["rect"], json!([10, 20, 30, 40]));
    assert_eq!(media[2]["rect"], json!([]));

    let result = remove_link(&harness, "person", &person, "media", &portrait).await;
    assert_eq!(result, json!({"status": "removed", "count": 2}));
    let media = read(&harness, "person", &person).await["media_list"].clone();
    assert_eq!(refs(&media), [group_photo.as_str(), document.as_str()]);
    assert_eq!(media[0]["rect"], json!([10, 20, 30, 40]));
}

// ── Events ─────────────────────────────────────────────────────────────────

#[tokio::test]
async fn an_event_gets_the_default_role_of_the_object_it_is_linked_to() {
    let fixture = TestFixture::new().await;
    let harness = connect(&fixture).await;
    let person = create_person(&harness, "Odile").await;
    let family = create(&harness, "create_family", json!({})).await;
    let birth = create(&harness, "create_event", json!({"event_type": "Birth"})).await;
    let death = create(&harness, "create_event", json!({"event_type": "Death"})).await;
    let marriage = create(&harness, "create_event", json!({"event_type": "Marriage"})).await;

    add_link(&harness, "person", &person, "event", &birth).await;
    add_link(&harness, "person", &person, "event", &death).await;
    add_link_with(
        &harness,
        "person",
        &person,
        "event",
        &marriage,
        json!({"role": "Witness"}),
    )
    .await;
    add_link(&harness, "family", &family, "event", &marriage).await;

    let after = read(&harness, "person", &person).await;
    let roles: Vec<&Value> = after["event_ref_list"]
        .as_array()
        .unwrap()
        .iter()
        .map(|event| &event["role"])
        .collect();
    assert_eq!(roles, ["Primary", "Primary", "Witness"]);

    // Adding it again without a role asks for none: the role that is there is not held
    // against the default.
    let result = add_link(&harness, "person", &person, "event", &marriage).await;
    assert_eq!(result["status"], "already_present");
    assert_eq!(result["entry"]["role"], "Witness");
    assert_eq!(result.get("note"), None, "got: {result}");
    let result = add_link_with(
        &harness,
        "person",
        &person,
        "event",
        &marriage,
        json!({"role": "Primary"}),
    )
    .await;
    let note = result["note"].as_str().unwrap();
    assert!(note.contains("different role"), "got: {note}");
    assert_eq!(
        (&after["birth_ref_index"], &after["death_ref_index"]),
        (&json!(0), &json!(1))
    );
    // Gramps Web's own default for a family is "Primary" too.
    assert_eq!(
        read(&harness, "family", &family).await["event_ref_list"][0]["role"],
        "Family"
    );

    // Taking the birth away moves the death up: Gramps Web recomputes both indexes.
    let result = remove_link(&harness, "person", &person, "event", &birth).await;
    assert_eq!(result, json!({"status": "removed", "count": 2}));
    let after = read(&harness, "person", &person).await;
    assert_eq!(
        refs(&after["event_ref_list"]),
        [death.as_str(), marriage.as_str()]
    );
    assert_eq!(
        (&after["birth_ref_index"], &after["death_ref_index"]),
        (&json!(-1), &json!(0))
    );
}

// ── What is refused before anything is written ─────────────────────────────

#[tokio::test]
async fn the_target_must_exist_and_be_of_the_type_the_link_points_to() {
    let fixture = TestFixture::new().await;
    let harness = connect(&fixture).await;
    let person = create_person(&harness, "Odile").await;
    let family = create(&harness, "create_family", json!({})).await;
    let note = create(&harness, "create_note", json!({"text": "Not a citation"})).await;
    let before = read(&harness, "person", &person).await;

    // Gramps Web stores any string in a handle list.
    for (link_type, target, expected) in [
        ("citation", note.as_str(), "no citation with that handle"),
        ("citation", "nope", "no citation with that handle"),
        ("tag", note.as_str(), "no tag with that handle"),
        ("event", note.as_str(), "no event with that handle"),
        ("media", "nope", "no media with that handle"),
    ] {
        let error = add_link_error(&harness, "person", &person, link_type, target).await;
        assert!(error.contains(expected), "{link_type}: got: {error}");
        assert!(error.contains("`target_handle`"), "got: {error}");
        assert!(error.contains("Nothing was written"), "got: {error}");
    }
    assert_eq!(read(&harness, "person", &person).await, before);

    let error = add_link_error(&harness, "family", &family, "child", &note).await;
    assert!(error.contains("no person with that handle"), "got: {error}");

    let error = add_link_error(&harness, "person", "nope", "note", &note).await;
    assert!(
        error.contains("`handle` \"nope\": no person with that handle"),
        "got: {error}"
    );

    // Removing does not need the target: a link to something deleted must come off.
    let result = remove_link(&harness, "person", &person, "citation", "nope").await;
    assert_eq!(result, json!({"status": "not_present", "count": 0}));
}

/// `/api/tags/.` is the list of tags once the URL is normalised, and answers 200; a
/// backslash is read as a slash, so `..\people\<handle>` under `/api/notes/` is the
/// person. Neither may get as far as a request.
#[tokio::test]
async fn what_is_not_a_handle_never_reaches_gramps_web() {
    let fixture = TestFixture::new().await;
    let harness = connect(&fixture).await;
    let person = create_person(&harness, "Odile").await;
    let family = create(&harness, "create_family", json!({})).await;
    let tag = create(&harness, "create_tag", json!({"name": "Checked"})).await;
    let before = read(&harness, "person", &person).await;

    for link_type in ["tag", "citation", "note", "media", "event"] {
        for target in [".", "..", "./", "%2E"] {
            let error = add_link_error(&harness, "person", &person, link_type, target).await;
            assert!(
                error.contains("`target_handle` is not a handle"),
                "{link_type} {target}: got: {error}"
            );
        }
    }
    let error = add_link_error(&harness, "family", &family, "child", ".").await;
    assert!(error.contains("is not a handle"), "got: {error}");

    let sideways = format!("..\\people\\{person}");
    for tool in ["add_link", "remove_link"] {
        let arguments = link_arguments("note", &sideways, "tag", &tag);
        let error = expect_error_text(harness.call(tool, arguments).await);
        assert!(
            error.contains("`handle` is not a handle"),
            "{tool}: got: {error}"
        );
        let arguments = link_arguments("person", &person, "tag", ".");
        let error = expect_error_text(harness.call(tool, arguments).await);
        assert!(error.contains("is not a handle"), "{tool}: got: {error}");
    }

    assert_eq!(read(&harness, "person", &person).await, before);
    assert_eq!(
        read(&harness, "family", &family).await["child_ref_list"],
        json!([])
    );
}

#[tokio::test]
async fn a_link_the_object_type_cannot_carry_is_refused_with_what_is_valid() {
    let fixture = TestFixture::new().await;
    let harness = connect(&fixture).await;
    let person = create_person(&harness, "Odile").await;
    let source = create(
        &harness,
        "create_source",
        json!({"title": "Parish register"}),
    )
    .await;
    let tag = create(&harness, "create_tag", json!({"name": "To check"})).await;

    let error = add_link_error(&harness, "source", &source, "citation", "any").await;
    assert!(
        error.contains("On a source: note, tag, media."),
        "got: {error}"
    );
    assert!(
        error.contains("A citation link goes on: person, family, event, place, media."),
        "got: {error}"
    );

    // A family is linked from the family, never from the person.
    let error = add_link_error(&harness, "person", &person, "child", &person).await;
    assert!(
        error.contains("A child link goes on: family."),
        "got: {error}"
    );
    let arguments = link_arguments("person", &person, "father", &person);
    let error = expect_error_text(harness.call("remove_link", arguments).await);
    assert!(
        error.contains("A father link goes on: family."),
        "got: {error}"
    );

    let error = add_link_error(&harness, "tag", &tag, "note", "any").await;
    assert!(error.contains("A tag carries no links."), "got: {error}");

    let mut arguments = link_arguments("person", &person, "tag", &tag);
    arguments["options"] = json!({"role": "Witness"});
    let error = expect_error_text(harness.call("add_link", arguments.clone()).await);
    assert!(
        error.contains("`role` belongs to link_type \"event\""),
        "got: {error}"
    );
    arguments["options"] = json!({"rol": "Witness"});
    let error = expect_error_text(harness.call("add_link", arguments.clone()).await);
    assert!(error.contains("unknown field `rol`"), "got: {error}");
    arguments["options"] = Value::Null;
    arguments["link_type"] = json!("spouse");
    let error = expect_error_text(harness.call("add_link", arguments).await);
    assert!(
        error.contains("unknown variant `spouse`") && error.contains("`father`"),
        "got: {error}"
    );

    assert_eq!(
        read(&harness, "person", &person).await["tag_list"],
        json!([])
    );
}

// ── The table of links against the real object model ───────────────────────

#[tokio::test]
async fn the_table_of_links_matches_the_fields_gramps_web_returns() {
    let fixture = TestFixture::new().await;
    let harness = connect(&fixture).await;
    let source = create(
        &harness,
        "create_source",
        json!({"title": "Parish register"}),
    )
    .await;
    let objects = [
        ("people", create_person(&harness, "Odile").await),
        (
            "families",
            create(&harness, "create_family", json!({})).await,
        ),
        (
            "events",
            create(&harness, "create_event", json!({"event_type": "Birth"})).await,
        ),
        (
            "places",
            create(&harness, "create_place", json!({"title": "Saint-Aubin"})).await,
        ),
        (
            "citations",
            create(
                &harness,
                "create_citation",
                json!({"source_handle": source}),
            )
            .await,
        ),
        ("sources", source),
        ("media", create_media(&harness, 1).await),
        (
            "notes",
            create(&harness, "create_note", json!({"text": "A note"})).await,
        ),
        (
            "repositories",
            create(&harness, "create_repository", json!({"name": "Archives"})).await,
        ),
        (
            "tags",
            create(&harness, "create_tag", json!({"name": "To check"})).await,
        ),
    ];
    assert_eq!(objects.len(), LINKS.len());

    for (endpoint, handle) in objects {
        let object: Value = fixture
            .client
            .get(&format!("/api/{endpoint}/{handle}"))
            .await
            .expect("failed to read the object");
        let (_, _, carried) = LINKS
            .iter()
            .find(|(e, _, _)| *e == endpoint)
            .expect("an object type missing from the table");
        for link_type in LinkType::ALL {
            let key = link_type.field().key();
            assert_eq!(
                carried.contains(&link_type),
                object.get(key).is_some(),
                "{endpoint}: the table and Gramps Web disagree about `{key}`"
            );
        }
    }
}

// ── update_person and the two family lists ─────────────────────────────────

#[tokio::test]
async fn update_person_refuses_to_change_the_family_lists() {
    let fixture = TestFixture::new().await;
    let harness = connect(&fixture).await;
    let father = create_person(&harness, "Anselme").await;
    let family = create(&harness, "create_family", json!({"father_handle": father})).await;
    let other_family = create(&harness, "create_family", json!({})).await;

    for data in [
        json!({"family_list": []}),
        json!({"family_list": [family, other_family]}),
        json!({"gender": 1, "parent_family_list": [other_family]}),
    ] {
        let error = expect_error_text(
            harness
                .call("update_person", json!({"handle": father, "data": data}))
                .await,
        );
        assert!(error.contains("add_link"), "got: {error}");
        assert!(error.contains("Nothing was written"), "got: {error}");
    }
    let after = read(&harness, "person", &father).await;
    assert_eq!(after["family_list"], json!([family]));
    assert_eq!(after["parent_family_list"], json!([]));
    assert_eq!(after["gender"], 2);

    // A whole person sent back as read is still taken.
    let mut whole = after.clone();
    whole["gender"] = json!(1);
    expect_ok(
        harness
            .call("update_person", json!({"handle": father, "data": whole}))
            .await,
    );
    let after = read(&harness, "person", &father).await;
    assert_eq!(after["gender"], 1);
    assert_eq!(after["family_list"], json!([family]));

    // The same families in another order: the person's own business, and no link breaks.
    add_link(&harness, "family", &other_family, "father", &father).await;
    assert_eq!(
        read(&harness, "person", &father).await["family_list"],
        json!([family, other_family])
    );
    let reordered = json!({"family_list": [other_family, family]});
    expect_ok(
        harness
            .call(
                "update_person",
                json!({"handle": father, "data": reordered}),
            )
            .await,
    );
    assert_eq!(
        read(&harness, "person", &father).await["family_list"],
        json!([other_family, family])
    );
    for data in [
        json!({"family_list": [family, family]}),
        json!({"family_list": [other_family]}),
    ] {
        let error = expect_error_text(
            harness
                .call("update_person", json!({"handle": father, "data": data}))
                .await,
        );
        assert!(error.contains("can only be reordered"), "got: {error}");
    }
    // Still whole on both sides.
    for family in [&family, &other_family] {
        let result = add_link(&harness, "family", family, "father", &father).await;
        assert_eq!(
            result,
            json!({"status": "already_present", "both_sides": true})
        );
    }
}

// ── A link that exists on one side only ────────────────────────────────────

#[tokio::test]
async fn a_parent_link_broken_on_the_person_is_reported_not_hidden() {
    let fixture = TestFixture::new().await;
    let harness = connect(&fixture).await;
    let father = create_person(&harness, "Anselme").await;
    let family = create(&harness, "create_family", json!({"father_handle": father})).await;
    // What Gramps Web accepts on a person: the family goes on naming the father.
    overwrite_person_field(&fixture, &father, "family_list", json!([])).await;

    let error = add_link_error(&harness, "family", &family, "father", &father).await;
    assert!(error.starts_with("broken link:"), "got: {error}");
    assert!(
        error.contains("the person's family_list does not contain the family"),
        "got: {error}"
    );
    assert!(error.contains("wrote nothing"), "got: {error}");

    // Gramps Web cannot clear the slot in that state (it answers 400).
    let arguments = link_arguments("family", &family, "father", &father);
    let error = expect_error_text(harness.call("remove_link", arguments).await);
    assert!(error.starts_with("broken link:"), "got: {error}");
    assert!(error.contains("nothing was written"), "got: {error}");
    assert!(error.contains("Check and Repair"), "got: {error}");
    assert_eq!(
        read(&harness, "family", &family).await["father_handle"],
        father.as_str()
    );
}

#[tokio::test]
async fn a_child_link_broken_on_the_person_is_reported_and_rebuilt_from_the_family() {
    let fixture = TestFixture::new().await;
    let harness = connect(&fixture).await;
    let family = create(&harness, "create_family", json!({})).await;
    let child = create_person(&harness, "Lucie").await;
    add_link(&harness, "family", &family, "child", &child).await;
    overwrite_person_field(&fixture, &child, "parent_family_list", json!([])).await;

    let error = add_link_error(&harness, "family", &family, "child", &child).await;
    assert!(error.starts_with("broken link:"), "got: {error}");
    assert!(
        error.contains("the person's parent_family_list does not contain the family"),
        "got: {error}"
    );

    // The repair the error describes.
    let result = remove_link(&harness, "family", &family, "child", &child).await;
    assert_eq!(result["status"], "removed");
    assert_eq!(result["both_sides"], true);
    let result = add_link(&harness, "family", &family, "child", &child).await;
    assert_eq!(result["status"], "added");
    assert_eq!(result["both_sides"], true);
    assert_eq!(
        read(&harness, "person", &child).await["parent_family_list"],
        json!([family])
    );
}

/// The other direction: the person names a family that does not name them.
#[tokio::test]
async fn a_family_the_person_lists_but_that_does_not_list_them_is_reported() {
    let fixture = TestFixture::new().await;
    let harness = connect(&fixture).await;
    let family = create(&harness, "create_family", json!({})).await;
    let person = create_person(&harness, "Basile").await;
    overwrite_person_field(&fixture, &person, "family_list", json!([family])).await;

    let arguments = link_arguments("family", &family, "father", &person);
    let error = expect_error_text(harness.call("remove_link", arguments).await);
    assert!(error.starts_with("broken link:"), "got: {error}");
    assert!(
        error.contains("but the family does not have the person as a parent"),
        "got: {error}"
    );
    assert!(error.contains("wrote nothing"), "got: {error}");

    // Setting the father now makes Gramps Web list the family a second time on the
    // person: written, and said.
    let error = add_link_error(&harness, "family", &family, "father", &person).await;
    assert!(error.starts_with("broken link:"), "got: {error}");
    assert!(error.contains("(written)"), "got: {error}");
    assert!(error.contains("2 time(s)"), "got: {error}");
    assert_eq!(
        read(&harness, "family", &family).await["father_handle"],
        person.as_str()
    );
}

// ── Acceptance: two writers on one object ──────────────────────────────────

/// Really at the same time, several rounds. Gramps Web would accept both PUTs built from
/// the same read and keep the second only; the calls go one after the other inside the
/// server, so both links are there on every version.
#[tokio::test]
async fn two_simultaneous_add_links_on_one_person_keep_both_links() {
    let fixture = TestFixture::new().await;
    let one = connect(&fixture).await;
    let two = connect(&fixture).await;
    let first = create(&one, "create_tag", json!({"name": "First"})).await;
    let second = create(&one, "create_tag", json!({"name": "Second"})).await;

    for round in 0..10 {
        let person = create_person(&one, "Odile").await;
        let (a, b) = tokio::join!(
            one.call("add_link", link_arguments("person", &person, "tag", &first)),
            two.call(
                "add_link",
                link_arguments("person", &person, "tag", &second)
            ),
        );
        for result in [expect_ok(a), expect_ok(b)] {
            assert_eq!(result["status"], "added", "round {round}: got: {result}");
        }

        let after = read(&one, "person", &person).await;
        let mut tags: Vec<&str> = after["tag_list"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(Value::as_str)
            .collect();
        tags.sort_unstable();
        let mut both = [first.as_str(), second.as_str()];
        both.sort_unstable();
        assert_eq!(tags, both, "round {round}: a link was lost");
    }
}

/// The same on a family, where each write also changes a person.
#[tokio::test]
async fn two_simultaneous_children_on_one_family_are_there_on_both_sides() {
    let fixture = TestFixture::new().await;
    let one = connect(&fixture).await;
    let two = connect(&fixture).await;

    for round in 0..5 {
        let family = create(&one, "create_family", json!({})).await;
        let first = create_person(&one, "Basile").await;
        let second = create_person(&one, "Lucie").await;
        let (a, b) = tokio::join!(
            one.call(
                "add_link",
                link_arguments("family", &family, "child", &first)
            ),
            two.call(
                "add_link",
                link_arguments("family", &family, "child", &second)
            ),
        );
        for result in [expect_ok(a), expect_ok(b)] {
            assert_eq!(result["status"], "added", "round {round}: got: {result}");
            assert_eq!(result["both_sides"], true, "round {round}: got: {result}");
        }

        let children = read(&one, "family", &family).await["child_ref_list"].clone();
        let mut children = refs(&children);
        children.sort_unstable();
        let mut both = [first.as_str(), second.as_str()];
        both.sort_unstable();
        assert_eq!(children, both, "round {round}: a child was lost");
        for child in [&first, &second] {
            assert_eq!(
                read(&one, "person", child).await["parent_family_list"],
                json!([family]),
                "round {round}"
            );
        }
    }
}

type Write = std::pin::Pin<Box<dyn std::future::Future<Output = ()> + Send>>;

/// A session whose first read of `path` is followed, before it gets the answer, by `other`
/// writing the same object (see `proxy::interleave`). `other` stands for a writer outside
/// this server, so it goes through `tool`, an `update_*`: an `add_link` would wait for the
/// call it interrupts.
async fn connect_with_a_write_slipped_in(
    fixture: &TestFixture,
    path: String,
    other: &Arc<McpHarness>,
    tool: &'static str,
    arguments: Value,
) -> McpHarness {
    let other = other.clone();
    let write = move |n: usize| -> Write {
        let (other, arguments) = (other.clone(), arguments.clone());
        Box::pin(async move {
            if n == 1 {
                expect_ok(other.call(tool, arguments).await);
            }
        })
    };
    let proxy = proxy::interleave(&fixture.base_url, path, write).await;
    McpHarness::connect(&proxy, &fixture.username, common::TEST_PASS).await
}

/// A writer outside this server, at one exact point: its link lands between this call's
/// read and its write.
#[tokio::test]
async fn a_link_added_between_the_read_and_the_write_is_kept() {
    let fixture = TestFixture::new().await;
    let other = Arc::new(connect(&fixture).await);
    let person = create_person(&other, "Odile").await;
    let theirs = create(&other, "create_tag", json!({"name": "Theirs"})).await;
    let ours = create(&other, "create_tag", json!({"name": "Ours"})).await;

    let harness = connect_with_a_write_slipped_in(
        &fixture,
        format!("/api/people/{person}"),
        &other,
        "update_person",
        json!({"handle": person, "data": {"tag_list": [theirs]}}),
    )
    .await;
    let result = add_link(&harness, "person", &person, "tag", &ours).await;
    assert_eq!(result["status"], "added");

    let tags = read(&other, "person", &person).await["tag_list"].clone();
    if guards_writes(&fixture).await {
        assert_eq!(result["count"], 2);
        assert_eq!(tags, json!([theirs, ours]), "the other link was lost");
    } else {
        assert_eq!(tags, json!([ours]));
    }
}

#[tokio::test]
async fn a_child_added_between_the_read_and_the_write_is_kept_on_both_sides() {
    let fixture = TestFixture::new().await;
    let other = Arc::new(connect(&fixture).await);
    let family = create(&other, "create_family", json!({})).await;
    let theirs = create_person(&other, "Basile").await;
    let ours = create_person(&other, "Lucie").await;

    let harness = connect_with_a_write_slipped_in(
        &fixture,
        format!("/api/families/{family}"),
        &other,
        "update_family",
        json!({"handle": family, "data": {"child_ref_list": [{"ref": theirs}]}}),
    )
    .await;
    let result = add_link(&harness, "family", &family, "child", &ours).await;
    assert_eq!(result["status"], "added");
    assert_eq!(result["both_sides"], true);

    let children = read(&other, "family", &family).await["child_ref_list"].clone();
    assert_eq!(
        read(&other, "person", &ours).await["parent_family_list"],
        json!([family])
    );
    let their_families = read(&other, "person", &theirs).await["parent_family_list"].clone();
    if guards_writes(&fixture).await {
        assert_eq!(refs(&children), [theirs.as_str(), ours.as_str()]);
        assert_eq!(their_families, json!([family]));
    } else {
        // Overwritten on the family, and Gramps Web took the family off that child too:
        // lost, but not broken.
        assert_eq!(refs(&children), [ours.as_str()]);
        assert_eq!(their_families, json!([]));
    }
}
