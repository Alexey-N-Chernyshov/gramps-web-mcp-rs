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

#[path = "support/helpers.rs"]
mod common;
#[path = "support/mcp.rs"]
mod mcp;

use common::TestFixture;
use mcp::{expect_created_handle, expect_error_text, expect_ok, expect_success, McpHarness};
use serde_json::json;

/// Create → read → update → delete → confirm gone, for a person. (`create_and_get_person_round_trip`
/// and `person_lifecycle` used to test this as two separate tests; one scenario, one test.)
#[tokio::test]
async fn person_round_trip() {
    let fixture = TestFixture::new().await;
    let harness =
        McpHarness::connect(&fixture.base_url, &fixture.username, common::TEST_PASS).await;

    let handle = expect_created_handle(
        harness
            .call(
                "create_person",
                json!({"first_name": "Ivan", "surname": "Petrov", "gender": 1}),
            )
            .await,
    );

    let person = expect_ok(
        harness
            .call(
                "get_object",
                json!({"object_type": "person", "handle": handle}),
            )
            .await,
    );
    assert_eq!(person["handle"].as_str(), Some(handle.as_str()));
    assert_eq!(person["primary_name"]["first_name"].as_str(), Some("Ivan"));

    // primary_name is a nested object: `data` is a JSON Merge Patch (RFC 7396), so a
    // partial patch here merges into the existing primary_name field-by-field instead of
    // replacing it wholesale.
    expect_ok(
        harness
            .call(
                "update_person",
                json!({"handle": handle, "data": {"primary_name": {"first_name": "Petr"}}}),
            )
            .await,
    );
    let updated = expect_ok(
        harness
            .call(
                "get_object",
                json!({"object_type": "person", "handle": handle}),
            )
            .await,
    );
    assert_eq!(updated["primary_name"]["first_name"].as_str(), Some("Petr"));
    assert_eq!(
        updated["primary_name"]["surname_list"][0]["surname"].as_str(),
        Some("Petrov"),
        "surname must survive the update, not be wiped out by the merge patch"
    );
    assert_eq!(
        updated["primary_name"]["type"].as_str(),
        Some("Birth Name"),
        "name type must survive the update, not be wiped out by the merge patch"
    );

    expect_success(
        harness
            .call(
                "delete_object",
                json!({"object_type": "person", "handle": handle}),
            )
            .await,
    );
    let error = expect_error_text(
        harness
            .call(
                "get_object",
                json!({"object_type": "person", "handle": handle}),
            )
            .await,
    );
    assert!(error.contains("not found"), "got: {error}");
}

#[tokio::test]
async fn family_with_parents() {
    let fixture = TestFixture::new().await;
    let harness =
        McpHarness::connect(&fixture.base_url, &fixture.username, common::TEST_PASS).await;

    let father = expect_created_handle(harness.call("create_person", json!({"gender": 1})).await);
    let mother = expect_created_handle(harness.call("create_person", json!({"gender": 2})).await);

    let family_handle = expect_created_handle(
        harness
            .call(
                "create_family",
                json!({"father_handle": father, "mother_handle": mother}),
            )
            .await,
    );

    let family = expect_ok(
        harness
            .call(
                "get_object",
                json!({"object_type": "family", "handle": family_handle}),
            )
            .await,
    );
    assert_eq!(family["father_handle"].as_str(), Some(father.as_str()));
    assert_eq!(family["mother_handle"].as_str(), Some(mother.as_str()));

    let new_mother =
        expect_created_handle(harness.call("create_person", json!({"gender": 2})).await);
    expect_ok(
        harness
            .call(
                "update_family",
                json!({"handle": family_handle, "data": {"mother_handle": new_mother}}),
            )
            .await,
    );
    let updated = expect_ok(
        harness
            .call(
                "get_object",
                json!({"object_type": "family", "handle": family_handle}),
            )
            .await,
    );
    assert_eq!(
        updated["mother_handle"].as_str(),
        Some(new_mother.as_str()),
        "mother_handle should be updated"
    );
}

#[tokio::test]
async fn family_with_child() {
    let fixture = TestFixture::new().await;
    let harness =
        McpHarness::connect(&fixture.base_url, &fixture.username, common::TEST_PASS).await;

    let child = expect_created_handle(harness.call("create_person", json!({})).await);
    let family_handle = expect_created_handle(harness.call("create_family", json!({})).await);

    // Children given at creation go through create_family's `child_handles` (see
    // `family_optional_fields_round_trip`); added later, they go through update_family.
    expect_ok(
        harness
            .call(
                "update_family",
                json!({
                    "handle": family_handle,
                    "data": {"child_ref_list": [{"ref": child}]},
                }),
            )
            .await,
    );

    let family = expect_ok(
        harness
            .call(
                "get_object",
                json!({"object_type": "family", "handle": family_handle}),
            )
            .await,
    );
    let children = family["child_ref_list"].as_array().unwrap();
    assert_eq!(children.len(), 1);
    assert_eq!(children[0]["ref"].as_str(), Some(child.as_str()));
}

#[tokio::test]
async fn person_timeline() {
    let fixture = TestFixture::new().await;
    let harness =
        McpHarness::connect(&fixture.base_url, &fixture.username, common::TEST_PASS).await;

    let handle = expect_created_handle(harness.call("create_person", json!({})).await);

    let timeline = expect_ok(
        harness
            .call("get_person_timeline", json!({"handle": handle}))
            .await,
    );
    assert!(timeline.is_array(), "timeline should be an array");
}

#[tokio::test]
async fn family_timeline() {
    let fixture = TestFixture::new().await;
    let harness =
        McpHarness::connect(&fixture.base_url, &fixture.username, common::TEST_PASS).await;

    let family_handle = expect_created_handle(harness.call("create_family", json!({})).await);

    let timeline = expect_ok(
        harness
            .call("get_family_timeline", json!({"handle": family_handle}))
            .await,
    );
    assert!(timeline.is_array(), "timeline should be an array");
}

#[tokio::test]
async fn relations_between_parent_and_child() {
    let fixture = TestFixture::new().await;
    let harness =
        McpHarness::connect(&fixture.base_url, &fixture.username, common::TEST_PASS).await;

    let father = expect_created_handle(harness.call("create_person", json!({"gender": 1})).await);
    let child = expect_created_handle(harness.call("create_person", json!({})).await);

    // Attach the child the same way `family_with_child` does.
    let family_handle = expect_created_handle(
        harness
            .call("create_family", json!({"father_handle": father}))
            .await,
    );
    expect_ok(
        harness
            .call(
                "update_family",
                json!({
                    "handle": family_handle,
                    "data": {"child_ref_list": [{"ref": child}]},
                }),
            )
            .await,
    );

    expect_ok(
        harness
            .call(
                "get_relations",
                json!({"handle1": father, "handle2": child}),
            )
            .await,
    );
}

#[tokio::test]
async fn partial_update_preserves_unspecified_person_fields() {
    let fixture = TestFixture::new().await;
    let harness =
        McpHarness::connect(&fixture.base_url, &fixture.username, common::TEST_PASS).await;

    let note_handle = expect_created_handle(
        harness
            .call("create_note", json!({"text": "A research note"}))
            .await,
    );
    let source_handle = expect_created_handle(
        harness
            .call("create_source", json!({"title": "Census 1900"}))
            .await,
    );
    let citation_handle = expect_created_handle(
        harness
            .call(
                "create_citation",
                json!({"source_handle": source_handle, "page": "p. 12"}),
            )
            .await,
    );
    let event_handle = expect_created_handle(
        harness
            .call("create_event", json!({"event_type": "Birth"}))
            .await,
    );

    let handle = expect_created_handle(harness.call("create_person", json!({"gender": 1})).await);
    // create_person only takes first_name/surname/gender — set the richer lists via
    // update_person, same mechanism the partial update below is about to exercise.
    expect_ok(
        harness
            .call(
                "update_person",
                json!({
                    "handle": handle,
                    "data": {
                        "note_list": [note_handle],
                        "citation_list": [citation_handle],
                        "event_ref_list": [{"ref": event_handle, "role": "Primary"}],
                    },
                }),
            )
            .await,
    );

    // A partial update touching only `gender` must leave the other lists untouched.
    expect_ok(
        harness
            .call(
                "update_person",
                json!({"handle": handle, "data": {"gender": 2}}),
            )
            .await,
    );

    let updated = expect_ok(
        harness
            .call(
                "get_object",
                json!({"object_type": "person", "handle": handle}),
            )
            .await,
    );
    assert_eq!(updated["gender"].as_i64(), Some(2));
    assert_eq!(
        updated["note_list"].as_array().unwrap(),
        &vec![json!(note_handle)]
    );
    assert_eq!(
        updated["citation_list"].as_array().unwrap(),
        &vec![json!(citation_handle)]
    );
    let event_refs = updated["event_ref_list"].as_array().unwrap();
    assert_eq!(event_refs.len(), 1);
    assert_eq!(event_refs[0]["ref"].as_str(), Some(event_handle.as_str()));
}

#[tokio::test]
async fn partial_update_replaces_list_when_included_in_data() {
    let fixture = TestFixture::new().await;
    let harness =
        McpHarness::connect(&fixture.base_url, &fixture.username, common::TEST_PASS).await;

    let note1 = expect_created_handle(
        harness
            .call("create_note", json!({"text": "First note"}))
            .await,
    );
    let note2 = expect_created_handle(
        harness
            .call("create_note", json!({"text": "Second note"}))
            .await,
    );

    let handle = expect_created_handle(harness.call("create_person", json!({})).await);
    expect_ok(
        harness
            .call(
                "update_person",
                json!({"handle": handle, "data": {"note_list": [note1]}}),
            )
            .await,
    );

    expect_ok(
        harness
            .call(
                "update_person",
                json!({"handle": handle, "data": {"note_list": [note2]}}),
            )
            .await,
    );

    let updated = expect_ok(
        harness
            .call(
                "get_object",
                json!({"object_type": "person", "handle": handle}),
            )
            .await,
    );
    assert_eq!(
        updated["note_list"].as_array().unwrap(),
        &vec![json!(note2)],
        "note_list should be replaced wholesale, not merged with the old one"
    );
}

#[tokio::test]
async fn update_person_merge_patch_preserves_other_nested_fields() {
    let fixture = TestFixture::new().await;
    let harness =
        McpHarness::connect(&fixture.base_url, &fixture.username, common::TEST_PASS).await;

    let handle = expect_created_handle(
        harness
            .call(
                "create_person",
                json!({"first_name": "Original", "surname": "Smith"}),
            )
            .await,
    );
    // primary_name now has filled subfields (first_name, surname_list, type) but
    // create_person doesn't expose nick/call — add those with a minimal merge patch
    // (RFC 7396): it merges into the existing primary_name field-by-field, so there's no
    // need to read the object first and round-trip its other subfields back.
    expect_ok(
        harness
            .call(
                "update_person",
                json!({"handle": handle, "data": {"primary_name": {"nick": "", "call": ""}}}),
            )
            .await,
    );

    // Read with the tools' default (strip=true): strip recurses into nested objects, so
    // the empty primary_name.nick/call subfields are dropped here, not just empty
    // top-level fields.
    let stripped = expect_ok(
        harness
            .call(
                "get_object",
                json!({"object_type": "person", "handle": handle}),
            )
            .await,
    );
    let primary_name = &stripped["primary_name"];
    assert!(
        primary_name.get("nick").is_none() && primary_name.get("call").is_none(),
        "sanity check: strip should have dropped the empty nick/call subfields, got {primary_name}"
    );

    // Patch just first_name — a merge patch, so this must not disturb nick/call even
    // though the stripped read above never saw them.
    expect_ok(
        harness
            .call(
                "update_person",
                json!({"handle": handle, "data": {"primary_name": {"first_name": "Updated"}}}),
            )
            .await,
    );

    // Read back the full object (strip=false) to see exactly what landed.
    let full = expect_ok(
        harness
            .call(
                "get_object",
                json!({"object_type": "person", "handle": handle, "strip": false}),
            )
            .await,
    );
    let full_name = &full["primary_name"];
    assert_eq!(
        full_name["first_name"].as_str(),
        Some("Updated"),
        "got {full_name}"
    );
    assert_eq!(
        full_name["surname_list"][0]["surname"].as_str(),
        Some("Smith"),
        "surname_list should survive the round trip, got {full_name}"
    );
    assert_eq!(
        full_name["type"].as_str(),
        Some("Birth Name"),
        "got {full_name}"
    );
    assert_eq!(
        full_name["nick"].as_str(),
        Some(""),
        "nick should still be present and empty, not dropped by the round trip, got {full_name}"
    );
    assert_eq!(
        full_name["call"].as_str(),
        Some(""),
        "call should still be present and empty, not dropped by the round trip, got {full_name}"
    );
}

/// `update_person` with a `data.handle` that doesn't match the `handle` argument is already
/// confirmed to be *rejected* with a clear error in `mcp_server_tests.rs`
/// (`update_person_rejects_mismatched_handle_in_data`) — that doesn't need a real Gramps Web.
/// What does need one is confirming the rejected write didn't partially apply, which is what
/// this test is for.
#[tokio::test]
async fn update_person_rejects_mismatched_handle_without_writing() {
    let fixture = TestFixture::new().await;
    let harness =
        McpHarness::connect(&fixture.base_url, &fixture.username, common::TEST_PASS).await;

    let handle = expect_created_handle(harness.call("create_person", json!({"gender": 1})).await);

    expect_error_text(
        harness
            .call(
                "update_person",
                json!({"handle": handle, "data": {"handle": "some-other-handle", "gender": 2}}),
            )
            .await,
    );

    let unchanged = expect_ok(
        harness
            .call(
                "get_object",
                json!({"object_type": "person", "handle": handle}),
            )
            .await,
    );
    assert_eq!(
        unchanged["gender"].as_i64(),
        Some(1),
        "object must be left untouched when the write is rejected"
    );
}

/// Reads an object back whole (empty fields included) with its `profile` summary.
async fn read_full(harness: &McpHarness, object_type: &str, handle: &str) -> serde_json::Value {
    expect_ok(
        harness
            .call(
                "get_object",
                json!({
                    "object_type": object_type,
                    "handle": handle,
                    "strip": false,
                    "profile": ["self"],
                }),
            )
            .await,
    )
}

/// Without `birth_ref_index`/`death_ref_index`, which Gramps Web leaves at -1 on creation,
/// a person's profile shows no birth or death whatever its events. `create_person` sets
/// them from the first primary Birth and Death.
#[tokio::test]
async fn person_created_with_events_shows_birth_and_death_in_profile() {
    let fixture = TestFixture::new().await;
    let harness =
        McpHarness::connect(&fixture.base_url, &fixture.username, common::TEST_PASS).await;

    let mut events = Vec::new();
    for (event_type, date) in [
        ("Baptism", [4, 5, 1850]),
        ("Birth", [3, 5, 1850]),
        ("Death", [1, 1, 1900]),
    ] {
        events.push(expect_created_handle(
            harness
                .call(
                    "create_event",
                    json!({"event_type": event_type, "date": date}),
                )
                .await,
        ));
    }

    let person = expect_created_handle(
        harness
            .call(
                "create_person",
                json!({
                    "first_name": "Marie",
                    "surname": "Durand",
                    // The baptism comes first: the birth is found by type, not by position.
                    "events": [
                        {"handle": events[0]},
                        {"handle": events[1]},
                        {"handle": events[2], "role": "Primary"},
                    ],
                }),
            )
            .await,
    );

    let person = read_full(&harness, "person", &person).await;
    assert_eq!(person["birth_ref_index"], json!(1));
    assert_eq!(person["death_ref_index"], json!(2));
    assert_eq!(person["profile"]["birth"]["type"], json!("Birth"));
    assert_eq!(person["profile"]["birth"]["date"], json!("1850-05-03"));
    assert_eq!(person["profile"]["death"]["type"], json!("Death"));
    assert_eq!(person["profile"]["death"]["date"], json!("1900-01-01"));
    let refs = person["event_ref_list"].as_array().unwrap();
    assert_eq!(refs.len(), 3);
    for (event_ref, handle) in refs.iter().zip(&events) {
        assert_eq!(event_ref["ref"].as_str(), Some(handle.as_str()));
        assert_eq!(event_ref["role"], json!("Primary"));
    }
}

#[tokio::test]
async fn person_optional_fields_round_trip() {
    let fixture = TestFixture::new().await;
    let harness =
        McpHarness::connect(&fixture.base_url, &fixture.username, common::TEST_PASS).await;

    let source = expect_created_handle(
        harness
            .call("create_source", json!({"title": "Parish register"}))
            .await,
    );
    let citation = expect_created_handle(
        harness
            .call("create_citation", json!({"source_handle": source}))
            .await,
    );
    let note = expect_created_handle(
        harness
            .call("create_note", json!({"text": "Signed with a cross"}))
            .await,
    );
    let tag = expect_created_handle(
        harness
            .call("create_tag", json!({"name": "to check"}))
            .await,
    );
    let media = expect_created_handle(
        harness
            .call("create_media", json!({"path": "/scans/register.jpg"}))
            .await,
    );
    let wedding = expect_created_handle(
        harness
            .call("create_event", json!({"event_type": "Marriage"}))
            .await,
    );

    let person = expect_created_handle(
        harness
            .call(
                "create_person",
                json!({
                    "first_name": "Louise",
                    "surname": "La Tour",
                    "surname_prefix": "de",
                    "gender": 0,
                    "alternate_names": [
                        {"surname": "Delatour"},
                        {"first_name": "Louise", "surname": "Marchand", "name_type": "Married Name"},
                    ],
                    // Not her own event: she was a witness, so it is neither birth nor death.
                    "events": [{"handle": wedding, "role": "Witness"}],
                    "citation_handles": [citation],
                    "note_handles": [note],
                    "media_handles": [media],
                    "tag_handles": [tag],
                }),
            )
            .await,
    );

    let person = read_full(&harness, "person", &person).await;
    let surname = &person["primary_name"]["surname_list"][0];
    assert_eq!(surname["surname"], json!("La Tour"));
    assert_eq!(surname["prefix"], json!("de"));
    assert_eq!(person["primary_name"]["type"], json!("Birth Name"));
    assert_eq!(person["profile"]["name_surname"], json!("de La Tour"));

    let alternates = person["alternate_names"].as_array().unwrap();
    assert_eq!(alternates.len(), 2);
    assert_eq!(
        alternates[0]["surname_list"][0]["surname"],
        json!("Delatour")
    );
    assert_eq!(alternates[0]["type"], json!("Also Known As"));
    assert_eq!(alternates[1]["first_name"], json!("Louise"));
    assert_eq!(
        alternates[1]["surname_list"][0]["surname"],
        json!("Marchand")
    );
    assert_eq!(alternates[1]["type"], json!("Married Name"));

    assert_eq!(
        person["event_ref_list"][0]["ref"].as_str(),
        Some(wedding.as_str())
    );
    assert_eq!(person["event_ref_list"][0]["role"], json!("Witness"));
    assert_eq!(person["birth_ref_index"], json!(-1));
    assert_eq!(person["death_ref_index"], json!(-1));
    assert_eq!(person["citation_list"], json!([citation]));
    assert_eq!(person["note_list"], json!([note]));
    assert_eq!(
        person["media_list"][0]["ref"].as_str(),
        Some(media.as_str())
    );
    assert_eq!(person["tag_list"], json!([tag]));
}

/// The events are looked up before the person is written, so a handle that names no event
/// (here a Gramps ID, an easy mistake) is caught instead of stored as a dangling reference.
#[tokio::test]
async fn person_with_an_unknown_event_is_not_created() {
    let fixture = TestFixture::new().await;
    let harness =
        McpHarness::connect(&fixture.base_url, &fixture.username, common::TEST_PASS).await;

    let birth = expect_created_handle(
        harness
            .call("create_event", json!({"event_type": "Birth"}))
            .await,
    );
    let error = expect_error_text(
        harness
            .call(
                "create_person",
                json!({
                    "first_name": "Marie",
                    "events": [{"handle": birth}, {"handle": "E0000"}],
                }),
            )
            .await,
    );
    assert!(error.contains("E0000"), "got: {error}");
    assert!(!error.contains(&birth), "only the unknown handle: {error}");
    assert!(error.contains("Nothing was created"), "got: {error}");

    let people = expect_ok(
        harness
            .call("list_objects", json!({"object_type": "person"}))
            .await,
    );
    assert_eq!(people, json!([]), "no person should have been written");
}

#[tokio::test]
async fn family_optional_fields_round_trip() {
    let fixture = TestFixture::new().await;
    let harness =
        McpHarness::connect(&fixture.base_url, &fixture.username, common::TEST_PASS).await;

    let mut people = Vec::new();
    for first_name in ["Jean", "Marie", "Paul", "Anne"] {
        people.push(expect_created_handle(
            harness
                .call(
                    "create_person",
                    json!({"first_name": first_name, "surname": "Durand"}),
                )
                .await,
        ));
    }
    let wedding = expect_created_handle(
        harness
            .call(
                "create_event",
                json!({"event_type": "Marriage", "date": [12, 2, 1849]}),
            )
            .await,
    );
    let source = expect_created_handle(
        harness
            .call("create_source", json!({"title": "Civil register"}))
            .await,
    );
    let citation = expect_created_handle(
        harness
            .call("create_citation", json!({"source_handle": source}))
            .await,
    );

    let family = expect_created_handle(
        harness
            .call(
                "create_family",
                json!({
                    "father_handle": people[0],
                    "mother_handle": people[1],
                    "relationship_type": "Married",
                    "child_handles": [people[2], people[3]],
                    "events": [{"handle": wedding}],
                    "citation_handles": [citation],
                }),
            )
            .await,
    );

    let read = read_full(&harness, "family", &family).await;
    assert_eq!(read["type"], json!("Married"));
    assert_eq!(read["father_handle"].as_str(), Some(people[0].as_str()));
    assert_eq!(read["mother_handle"].as_str(), Some(people[1].as_str()));
    let children: Vec<&str> = read["child_ref_list"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|child| child["ref"].as_str())
        .collect();
    assert_eq!(children, [people[2].as_str(), people[3].as_str()]);
    assert_eq!(
        read["event_ref_list"][0]["ref"].as_str(),
        Some(wedding.as_str())
    );
    assert_eq!(read["event_ref_list"][0]["role"], json!("Family"));
    assert_eq!(read["citation_list"], json!([citation]));
    assert_eq!(read["profile"]["marriage"]["date"], json!("1849-02-12"));

    // Gramps Web links the people back to the family in the same transaction.
    let father = read_full(&harness, "person", &people[0]).await;
    assert_eq!(father["family_list"], json!([family]));
    let child = read_full(&harness, "person", &people[3]).await;
    assert_eq!(child["parent_family_list"], json!([family]));

    // Left out, the relationship type is Gramps' default.
    let bare = expect_created_handle(harness.call("create_family", json!({})).await);
    let bare = read_full(&harness, "family", &bare).await;
    assert_eq!(bare["type"], json!("Unknown"));
}

/// Gramps Web accepts the same person as father and mother; the tool does not.
#[tokio::test]
async fn family_with_one_person_in_two_places_is_not_created() {
    let fixture = TestFixture::new().await;
    let harness =
        McpHarness::connect(&fixture.base_url, &fixture.username, common::TEST_PASS).await;

    let person = expect_created_handle(
        harness
            .call("create_person", json!({"first_name": "Jean"}))
            .await,
    );

    let error = expect_error_text(
        harness
            .call(
                "create_family",
                json!({"father_handle": person, "mother_handle": person}),
            )
            .await,
    );
    assert!(error.contains("as father and as mother"), "got: {error}");
    assert!(error.contains("Nothing was created"), "got: {error}");

    let error = expect_error_text(
        harness
            .call(
                "create_family",
                json!({"father_handle": person, "child_handles": [person]}),
            )
            .await,
    );
    assert!(error.contains("as father and as child"), "got: {error}");

    let families = expect_ok(
        harness
            .call("list_objects", json!({"object_type": "family"}))
            .await,
    );
    assert_eq!(families, json!([]), "no family should have been written");
}

/// A Gramps ID passed for a handle is the usual way to name an event that does not exist.
/// Gramps Web stores the link, and API 3.23 then answers 500 when that family, or the list
/// of families, is read with a profile.
#[tokio::test]
async fn family_with_an_unknown_event_is_not_created() {
    let fixture = TestFixture::new().await;
    let harness =
        McpHarness::connect(&fixture.base_url, &fixture.username, common::TEST_PASS).await;

    let marriage = expect_created_handle(
        harness
            .call("create_event", json!({"event_type": "Marriage"}))
            .await,
    );
    let gramps_id = read_full(&harness, "event", &marriage).await["gramps_id"]
        .as_str()
        .expect("the event has a Gramps ID")
        .to_string();

    let error = expect_error_text(
        harness
            .call(
                "create_family",
                json!({"events": [{"handle": marriage}, {"handle": gramps_id}]}),
            )
            .await,
    );
    assert!(
        error.contains(&format!("no event has the handle {gramps_id}")),
        "got: {error}"
    );
    assert!(
        !error.contains(&marriage),
        "only the unknown handle: {error}"
    );
    assert!(error.contains("Nothing was created"), "got: {error}");

    let families = expect_ok(
        harness
            .call("list_objects", json!({"object_type": "family"}))
            .await,
    );
    assert_eq!(families, json!([]), "no family should have been written");
}

/// Gramps compares roles letter for letter: stored as written, "primary" would be a custom
/// role, and the birth would not be the person's own.
#[tokio::test]
async fn event_role_is_stored_in_gramps_spelling_whatever_its_case() {
    let fixture = TestFixture::new().await;
    let harness =
        McpHarness::connect(&fixture.base_url, &fixture.username, common::TEST_PASS).await;

    let birth = expect_created_handle(
        harness
            .call(
                "create_event",
                json!({"event_type": "Birth", "date": [3, 5, 1850]}),
            )
            .await,
    );
    let baptism = expect_created_handle(
        harness
            .call("create_event", json!({"event_type": "Baptism"}))
            .await,
    );

    let person = expect_created_handle(
        harness
            .call(
                "create_person",
                json!({
                    "first_name": "Marie",
                    "events": [
                        {"handle": baptism, "role": "GODPARENT"},
                        {"handle": birth, "role": "primary"},
                    ],
                }),
            )
            .await,
    );
    let person = read_full(&harness, "person", &person).await;
    assert_eq!(person["event_ref_list"][0]["role"], json!("Godparent"));
    assert_eq!(person["event_ref_list"][1]["role"], json!("Primary"));
    assert_eq!(person["birth_ref_index"], json!(1));
    assert_eq!(person["profile"]["birth"]["date"], json!("1850-05-03"));

    let family = expect_created_handle(
        harness
            .call(
                "create_family",
                json!({"events": [{"handle": baptism, "role": "witness"}]}),
            )
            .await,
    );
    let family = read_full(&harness, "family", &family).await;
    assert_eq!(family["event_ref_list"][0]["role"], json!("Witness"));
}
