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

//! `get_history`, `check_undo` and `undo_transaction`, end to end through MCP against a
//! real Gramps Web, then against a fake one for what the test instance cannot produce: an
//! API without the history endpoints, an undo that runs as a background task (the test
//! instance has no task queue), and an object that changes between the check and the undo.

#[path = "support/helpers.rs"]
mod common;
#[path = "support/mcp.rs"]
mod mcp;

use std::{
    sync::{Arc, Mutex},
    time::Duration,
};

use common::TestFixture;
use gramps_web_mcp_rs::{
    client::Error,
    config::Config,
    tools::history::{self, TASK_POLL_DELAYS},
};
use mcp::{expect_created_handle, expect_error_text, expect_ok, expect_success, McpHarness};
use serde_json::{json, Value};

async fn connect(fixture: &TestFixture) -> McpHarness {
    McpHarness::connect(&fixture.base_url, &fixture.username, common::TEST_PASS).await
}

/// The newest transaction of the tree, as `get_history` lists it.
async fn latest_transaction(harness: &McpHarness) -> Value {
    let history = expect_ok(harness.call("get_history", json!({"limit": 1})).await);
    history["transactions"][0].clone()
}

fn transaction_id(transaction: &Value) -> u64 {
    transaction["transaction_id"]
        .as_u64()
        .unwrap_or_else(|| panic!("no transaction_id in {transaction}"))
}

async fn first_name(harness: &McpHarness, handle: &str) -> String {
    let person = expect_ok(
        harness
            .call(
                "get_object",
                json!({"object_type": "person", "handle": handle, "keys": ["primary_name"]}),
            )
            .await,
    );
    person["primary_name"]["first_name"]
        .as_str()
        .unwrap_or_default()
        .to_string()
}

async fn rename(harness: &McpHarness, handle: &str, first_name: &str) -> u64 {
    expect_ok(
        harness
            .call(
                "update_person",
                json!({"handle": handle, "data": {"primary_name": {"first_name": first_name}}}),
            )
            .await,
    );
    transaction_id(&latest_transaction(harness).await)
}

/// (major, minor) of the Gramps Web API under test: the `user` filter only exists from 3.27.
async fn api_version(fixture: &TestFixture) -> (u64, u64) {
    let metadata: Value = fixture
        .client
        .get("/api/metadata/")
        .await
        .expect("metadata should be readable");
    let version = metadata["gramps_webapi"]["version"]
        .as_str()
        .expect("metadata should carry the API version");
    let mut parts = version.split('.').map(|p| p.parse::<u64>().unwrap_or(0));
    (parts.next().unwrap_or(0), parts.next().unwrap_or(0))
}

/// Adds a user with the given role to the fixture's tree. The fixture's own user is the
/// owner of its tree, which is enough to add users to it.
async fn add_tree_user(fixture: &TestFixture, name: &str, role: i32) {
    let http = reqwest::Client::new();
    let token = owner_token(fixture).await;
    let resp = http
        .post(format!("{}/api/users/{name}/", fixture.base_url))
        .bearer_auth(token)
        .json(&json!({
            "password": common::TEST_PASS,
            "email": format!("{name}@example.com"),
            "full_name": name,
            "role": role,
        }))
        .send()
        .await
        .expect("failed to add a user to the test tree");
    assert!(
        resp.status().is_success(),
        "adding a user to the test tree failed: {}",
        resp.text().await.unwrap_or_default()
    );
}

/// A token of the fixture's own user, for the calls the client under test has no method
/// for.
async fn owner_token(fixture: &TestFixture) -> String {
    let login: Value = reqwest::Client::new()
        .post(format!("{}/api/token/", fixture.base_url))
        .json(&json!({"username": fixture.username, "password": common::TEST_PASS}))
        .send()
        .await
        .expect("failed to log in as the tree owner")
        .json()
        .await
        .expect("failed to parse the tree owner's login response");
    login["access_token"]
        .as_str()
        .expect("no access_token in the tree owner's login response")
        .to_string()
}

/// Imports a GEDCOM file of one person through Gramps Web, as its import page does.
async fn import_gedcom(fixture: &TestFixture) {
    let gedcom = "0 HEAD\n1 SOUR example\n1 GEDC\n2 VERS 5.5.1\n2 FORM LINEAGE-LINKED\n\
                  1 CHAR UTF-8\n0 @I1@ INDI\n1 NAME Aldric /Vantongeren/\n1 SEX M\n0 TRLR\n";
    let resp = reqwest::Client::new()
        .post(format!("{}/api/importers/ged/file", fixture.base_url))
        .bearer_auth(owner_token(fixture).await)
        .body(gedcom)
        .send()
        .await
        .expect("failed to send the GEDCOM import");
    assert!(
        resp.status().is_success(),
        "the GEDCOM import failed: {}",
        resp.text().await.unwrap_or_default()
    );
}

/// How many transactions the tree's history holds.
async fn transaction_count(harness: &McpHarness) -> u64 {
    let history = expect_ok(harness.call("get_history", json!({"limit": 1})).await);
    history["total_count"]
        .as_u64()
        .unwrap_or_else(|| panic!("no total_count in {history}"))
}

/// The objects at `paths` (`people/<handle>`, `families/<handle>`) as Gramps Web stores
/// them, `None` for one that does not exist. `change`, the time of the last write, is
/// kept or not: an undo restores an object's data but stamps it anew.
async fn read_objects(
    fixture: &TestFixture,
    paths: &[String],
    keep_change: bool,
) -> Vec<Option<Value>> {
    let mut objects = Vec::new();
    for path in paths {
        let object = match fixture.client.get::<Value>(&format!("/api/{path}")).await {
            Ok(mut object) => {
                if !keep_change {
                    object
                        .as_object_mut()
                        .expect("an object should be a JSON object")
                        .remove("change");
                }
                Some(object)
            }
            Err(Error::NotFound(_)) => None,
            Err(e) => panic!("reading {path} failed: {e}"),
        };
        objects.push(object);
    }
    objects
}

/// Two records of one man, each the father of a family with the same mother, then merged
/// into one. Merging the people also merges the two families, and Gramps writes the
/// surviving person twice in that one transaction.
struct MergedFathers {
    survivor: String,
    /// The survivor, the duplicate, the mother and the two families.
    paths: Vec<String>,
    /// What `paths` held before the merge, without `change`.
    before: Vec<Option<Value>>,
    merge_id: u64,
}

async fn merge_duplicate_fathers(fixture: &TestFixture, harness: &McpHarness) -> MergedFathers {
    let mut people = Vec::new();
    for (first_name, gender) in [("Aldric", 1), ("Aldrick", 1), ("Isaure", 0)] {
        people.push(expect_created_handle(
            harness
                .call(
                    "create_person",
                    json!({"first_name": first_name, "surname": "Vantongeren", "gender": gender}),
                )
                .await,
        ));
    }
    let mut paths: Vec<String> = people.iter().map(|h| format!("people/{h}")).collect();
    for father in &people[..2] {
        let family = expect_created_handle(
            harness
                .call(
                    "create_family",
                    json!({"father_handle": father, "mother_handle": people[2]}),
                )
                .await,
        );
        paths.push(format!("families/{family}"));
    }
    let before = read_objects(fixture, &paths, false).await;
    assert!(before.iter().all(Option::is_some), "got: {before:?}");

    expect_success(
        harness
            .call(
                "merge_person",
                json!({"survivor_handle": people[0], "duplicate_handle": people[1]}),
            )
            .await,
    );
    let merge = latest_transaction(harness).await;
    assert_eq!(merge["description"], "Merge Person", "got: {merge}");
    let after = read_objects(fixture, &paths, false).await;
    assert_eq!(
        after.iter().filter(|o| o.is_none()).count(),
        2,
        "the duplicate and one family should be gone, got: {after:?}"
    );
    MergedFathers {
        survivor: people.swap_remove(0),
        paths,
        before,
        merge_id: transaction_id(&merge),
    }
}

// ── Against a real Gramps Web ──────────────────────────────────────────────

#[tokio::test]
async fn undo_removes_a_created_person() {
    let fixture = TestFixture::new().await;
    let harness = connect(&fixture).await;

    let handle = expect_created_handle(
        harness
            .call(
                "create_person",
                json!({"first_name": "Aldric", "surname": "Vantongeren", "gender": 1}),
            )
            .await,
    );

    let created = latest_transaction(&harness).await;
    let id = transaction_id(&created);
    assert_eq!(created["description"], "New Person", "got: {created}");
    assert_eq!(created["user"], fixture.username.as_str(), "got: {created}");
    assert!(
        created["time"].as_str().is_some_and(|t| t.ends_with('Z')),
        "time should be ISO 8601 UTC, got: {created}"
    );
    assert_eq!(
        created["objects"],
        json!([{"object_type": "person", "handle": handle, "change": "add"}])
    );

    // The detail of a creation is the new object, without its empty fields.
    let detail = expect_ok(
        harness
            .call("get_history", json!({"transaction_id": id, "detail": true}))
            .await,
    );
    assert_eq!(detail["description"], "New Person", "got: {detail}");
    let object = &detail["objects"][0];
    assert_eq!(object["change"], "add", "got: {detail}");
    assert_eq!(object["new"]["primary_name"]["first_name"], "Aldric");
    assert_eq!(object["gramps_id"], "I0000", "got: {detail}");
    assert!(
        object["new"].get("address_list").is_none()
            && object["new"]["primary_name"].get("date").is_none(),
        "empty fields should be left out, got: {object}"
    );

    let check = expect_ok(
        harness
            .call("check_undo", json!({"transaction_id": id}))
            .await,
    );
    assert_eq!(check["can_undo"], true, "got: {check}");
    assert_eq!(check["conflicts"], json!([]), "got: {check}");

    let undone = expect_ok(
        harness
            .call("undo_transaction", json!({"transaction_id": id}))
            .await,
    );
    assert_eq!(undone["status"], "done", "got: {undone}");
    assert_eq!(undone["undone_transaction_id"], id);
    assert_eq!(undone["objects"][0]["change"], "delete", "got: {undone}");
    assert_eq!(undone["objects"][0]["handle"], handle.as_str());

    let error = expect_error_text(
        harness
            .call(
                "get_object",
                json!({"object_type": "person", "handle": handle}),
            )
            .await,
    );
    assert!(error.contains("not found"), "got: {error}");

    // The undo is itself in the history, named after the transaction it took back.
    let undo = latest_transaction(&harness).await;
    assert_eq!(undo["description"], format!("Undo transaction {id}"));
    assert_eq!(undo["objects"][0]["change"], "delete", "got: {undo}");
}

#[tokio::test]
async fn undo_of_an_older_edit_is_refused_with_the_conflict() {
    let fixture = TestFixture::new().await;
    let harness = connect(&fixture).await;

    let handle = expect_created_handle(
        harness
            .call(
                "create_person",
                json!({"first_name": "Aldric", "surname": "Vantongeren"}),
            )
            .await,
    );
    let first_edit = rename(&harness, &handle, "Aldrich").await;
    let second_edit = rename(&harness, &handle, "Alaric").await;
    assert!(second_edit > first_edit);

    let check = expect_ok(
        harness
            .call("check_undo", json!({"transaction_id": first_edit}))
            .await,
    );
    assert_eq!(check["can_undo"], false, "got: {check}");
    assert_eq!(
        check["conflicts"][0]["object_type"], "person",
        "got: {check}"
    );
    assert_eq!(check["conflicts"][0]["handle"], handle.as_str());
    assert_eq!(check["conflicts"][0]["conflict"], "object_changed");

    let error = expect_error_text(
        harness
            .call("undo_transaction", json!({"transaction_id": first_edit}))
            .await,
    );
    assert!(
        error.contains(&format!("Transaction {first_edit} was not undone")),
        "got: {error}"
    );
    assert!(error.contains("nothing was written"), "got: {error}");
    assert!(
        error.contains(&format!("person {handle}")),
        "the conflicting object should be named, got: {error}"
    );
    assert!(error.contains("modified since"), "got: {error}");
    assert!(error.contains("get_history"), "got: {error}");
    assert_eq!(first_name(&harness, &handle).await, "Alaric");

    // Newest first works: the second edit, then the first.
    let undone = expect_ok(
        harness
            .call("undo_transaction", json!({"transaction_id": second_edit}))
            .await,
    );
    assert_eq!(
        undone["objects"][0]["fields"],
        json!([{"field": "primary_name.first_name", "old": "Alaric", "new": "Aldrich"}]),
        "got: {undone}"
    );
    assert_eq!(first_name(&harness, &handle).await, "Aldrich");

    expect_ok(
        harness
            .call("undo_transaction", json!({"transaction_id": first_edit}))
            .await,
    );
    assert_eq!(first_name(&harness, &handle).await, "Aldric");

    // An undone transaction cannot be undone twice.
    let error = expect_error_text(
        harness
            .call("undo_transaction", json!({"transaction_id": second_edit}))
            .await,
    );
    assert!(error.contains("was not undone"), "got: {error}");
}

#[tokio::test]
async fn detail_shows_only_the_changed_fields() {
    let fixture = TestFixture::new().await;
    let harness = connect(&fixture).await;

    let handle = expect_created_handle(
        harness
            .call(
                "create_person",
                json!({"first_name": "Bertille", "surname": "Quillfeather", "gender": 0}),
            )
            .await,
    );
    expect_ok(
        harness
            .call(
                "update_person",
                json!({"handle": handle, "data": {"gender": 2, "primary_name": {"call": "Tille"}}}),
            )
            .await,
    );
    let id = transaction_id(&latest_transaction(&harness).await);

    // Without `detail`: the transaction alone, no object data.
    let compact = expect_ok(
        harness
            .call("get_history", json!({"transaction_id": id}))
            .await,
    );
    assert_eq!(compact["description"], "Edit Person", "got: {compact}");
    assert_eq!(
        compact["objects"],
        json!([{"object_type": "person", "handle": handle, "change": "update"}])
    );

    let detail = expect_ok(
        harness
            .call("get_history", json!({"transaction_id": id, "detail": true}))
            .await,
    );
    let object = &detail["objects"][0];
    assert_eq!(object["gramps_id"], "I0000", "got: {detail}");
    let mut fields = object["fields"].as_array().cloned().unwrap_or_default();
    fields.sort_by_key(|f| f["field"].as_str().map(str::to_string));
    assert_eq!(
        fields,
        vec![
            json!({"field": "gender", "old": 0, "new": 2}),
            json!({"field": "primary_name.call", "old": "", "new": "Tille"}),
        ],
        "only the two changed fields should be listed, got: {detail}"
    );
}

#[tokio::test]
async fn object_history_and_filters() {
    let fixture = TestFixture::new().await;
    let harness = connect(&fixture).await;

    let handle = expect_created_handle(
        harness
            .call("create_person", json!({"first_name": "Aldric"}))
            .await,
    );
    let other = expect_created_handle(
        harness
            .call("create_person", json!({"first_name": "Bertille"}))
            .await,
    );
    let edit = rename(&harness, &handle, "Alaric").await;

    // One object's history: its creation and its edit, not the other person's.
    let object_history = expect_ok(
        harness
            .call(
                "get_history",
                json!({"object_type": "person", "handle": handle}),
            )
            .await,
    );
    assert_eq!(object_history["total_count"], 2, "got: {object_history}");
    assert_eq!(object_history["object_type"], "person");
    let changes = object_history["changes"].as_array().unwrap();
    assert_eq!(changes[0]["transaction_id"], edit, "newest first");
    assert_eq!(changes[0]["change"], "update");
    assert_eq!(changes[1]["change"], "add");
    assert_eq!(changes[0]["user"], fixture.username.as_str());

    let other_history = expect_ok(
        harness
            .call(
                "get_history",
                json!({"object_type": "person", "handle": other}),
            )
            .await,
    );
    assert_eq!(other_history["total_count"], 1, "got: {other_history}");

    // `limit` and `page` walk back through the tree's three transactions.
    let page1 = expect_ok(harness.call("get_history", json!({"limit": 2})).await);
    assert_eq!(page1["total_count"], 3, "got: {page1}");
    assert_eq!(page1["transactions"].as_array().unwrap().len(), 2);
    assert_eq!(page1["transactions"][0]["transaction_id"], edit);
    let page2 = expect_ok(
        harness
            .call("get_history", json!({"limit": 2, "page": 2}))
            .await,
    );
    assert_eq!(page2["transactions"].as_array().unwrap().len(), 1);
    assert_eq!(page2["transactions"][0]["description"], "New Person");

    // Time filters.
    let future = expect_ok(
        harness
            .call("get_history", json!({"after": "2999-01-01"}))
            .await,
    );
    assert_eq!(future["total_count"], 0, "got: {future}");
    let past = expect_ok(
        harness
            .call(
                "get_history",
                json!({"after": "2000-01-01T00:00:00Z", "before": "2999-01-01T00:00:00+02:00"}),
            )
            .await,
    );
    assert_eq!(past["total_count"], 3, "got: {past}");
    let before = expect_ok(
        harness
            .call(
                "get_history",
                json!({"object_type": "person", "handle": handle, "before": "2000-01-01"}),
            )
            .await,
    );
    assert_eq!(before["total_count"], 0, "got: {before}");
}

/// The `user` filter came with Gramps Web API 3.27. Before that the API rejects the
/// parameter, and the tool must say so rather than return an unfiltered list.
#[tokio::test]
async fn user_filter_works_or_says_it_is_not_supported() {
    let fixture = TestFixture::new().await;
    let harness = connect(&fixture).await;
    expect_created_handle(harness.call("create_person", json!({})).await);

    let mine = harness
        .call("get_history", json!({"user": fixture.username}))
        .await;
    let nobody = harness
        .call("get_history", json!({"user": "nobody-by-that-name"}))
        .await;
    let object = harness
        .call(
            "get_history",
            json!({"object_type": "person", "handle": "nosuchhandle", "user": fixture.username}),
        )
        .await;

    if api_version(&fixture).await >= (3, 27) {
        assert_eq!(expect_ok(mine)["total_count"], 1);
        assert_eq!(expect_ok(nobody)["total_count"], 0);
        assert_eq!(expect_ok(object)["total_count"], 0);
    } else {
        for result in [mine, nobody, object] {
            let error = expect_error_text(result);
            assert!(
                error.contains("not supported by this server") && error.contains("3.27"),
                "got: {error}"
            );
        }
    }
}

/// Gramps Web's own undo does not refuse to restore a deleted object over one that exists
/// again (it answers 200 and overwrites it): only the check sees it. This is why
/// `undo_transaction` checks first.
#[tokio::test]
async fn undo_of_a_deletion_is_refused_once_the_object_exists_again() {
    let fixture = TestFixture::new().await;
    let harness = connect(&fixture).await;

    let handle = expect_created_handle(
        harness
            .call("create_person", json!({"first_name": "Aldric"}))
            .await,
    );
    expect_success(
        harness
            .call(
                "delete_object",
                json!({"object_type": "person", "handle": handle}),
            )
            .await,
    );
    let deletion = transaction_id(&latest_transaction(&harness).await);

    // Undoing the deletion brings the person back, under the same handle.
    let restored = expect_ok(
        harness
            .call("undo_transaction", json!({"transaction_id": deletion}))
            .await,
    );
    assert_eq!(restored["objects"][0]["change"], "add", "got: {restored}");
    assert_eq!(first_name(&harness, &handle).await, "Aldric");

    let renamed = rename(&harness, &handle, "Alaric").await;

    let error = expect_error_text(
        harness
            .call("undo_transaction", json!({"transaction_id": deletion}))
            .await,
    );
    assert!(error.contains("was not undone"), "got: {error}");
    assert!(error.contains("already exists"), "got: {error}");
    assert_eq!(
        first_name(&harness, &handle).await,
        "Alaric",
        "the existing person must not be overwritten"
    );
    assert_eq!(
        transaction_id(&latest_transaction(&harness).await),
        renamed,
        "a refused undo must not add a transaction"
    );
}

/// A transaction that touches several objects is undone as a whole.
#[tokio::test]
async fn undo_of_a_family_also_restores_its_members() {
    let fixture = TestFixture::new().await;
    let harness = connect(&fixture).await;

    let father = expect_created_handle(
        harness
            .call("create_person", json!({"first_name": "Aldric"}))
            .await,
    );
    let family = expect_created_handle(
        harness
            .call("create_family", json!({"father_handle": father}))
            .await,
    );
    let created = latest_transaction(&harness).await;
    let objects = created["objects"].as_array().unwrap();
    assert_eq!(objects.len(), 2, "family and father, got: {created}");
    assert!(objects.contains(&json!({"object_type": "family", "handle": family, "change": "add"})));
    assert!(
        objects.contains(&json!({"object_type": "person", "handle": father, "change": "update"}))
    );

    let detail = expect_ok(
        harness
            .call(
                "get_history",
                json!({"transaction_id": transaction_id(&created), "detail": true}),
            )
            .await,
    );
    let person = detail["objects"]
        .as_array()
        .unwrap()
        .iter()
        .find(|o| o["object_type"] == "person")
        .expect("the father should be in the detail");
    assert_eq!(
        person["fields"],
        json!([{"field": "family_list", "removed": [], "added": [family]}]),
        "got: {detail}"
    );

    expect_ok(
        harness
            .call(
                "undo_transaction",
                json!({"transaction_id": transaction_id(&created)}),
            )
            .await,
    );
    let error = expect_error_text(
        harness
            .call(
                "get_object",
                json!({"object_type": "family", "handle": family}),
            )
            .await,
    );
    assert!(error.contains("not found"), "got: {error}");
    let person = expect_ok(
        harness
            .call(
                "get_object",
                json!({"object_type": "person", "handle": father, "strip": false}),
            )
            .await,
    );
    assert_eq!(person["family_list"], json!([]), "got: {person}");
}

/// A person merge that also merges two families writes the surviving person twice in one
/// transaction. Gramps Web's check then reports a conflict on the first of the two writes
/// even when nothing touched the person since; its undo does not. `check_undo` says it
/// cannot tell, and `undo_transaction` lets Gramps Web's own guard decide.
#[tokio::test]
async fn fresh_merge_that_wrote_a_person_twice_is_undone() {
    let fixture = TestFixture::new().await;
    let harness = connect(&fixture).await;
    let merged = merge_duplicate_fathers(&fixture, &harness).await;
    let id = merged.merge_id;

    let check = expect_ok(
        harness
            .call("check_undo", json!({"transaction_id": id}))
            .await,
    );
    assert_eq!(check["can_undo"], "unknown", "got: {check}");
    assert!(
        check["hint"].as_str().unwrap().contains("cannot tell"),
        "got: {check}"
    );
    let conflicts = check["conflicts"].as_array().unwrap();
    assert_eq!(conflicts.len(), 1, "got: {check}");
    assert_eq!(conflicts[0]["handle"], merged.survivor.as_str());
    assert_eq!(conflicts[0]["conflict"], "object_changed");

    let undone = expect_ok(
        harness
            .call("undo_transaction", json!({"transaction_id": id}))
            .await,
    );
    assert_eq!(undone["status"], "done", "got: {undone}");

    // Both people and both families are back as they were.
    assert_eq!(
        read_objects(&fixture, &merged.paths, false).await,
        merged.before
    );
    let newest = latest_transaction(&harness).await;
    assert_eq!(newest["description"], format!("Undo transaction {id}"));
}

/// The same merge, then the survivor edited: neither of the merge's two writes of him
/// matches him any more, which is a real conflict. Refused before anything is sent.
#[tokio::test]
async fn merge_that_wrote_a_person_twice_is_not_undone_once_he_was_edited() {
    let fixture = TestFixture::new().await;
    let harness = connect(&fixture).await;
    let merged = merge_duplicate_fathers(&fixture, &harness).await;
    rename(&harness, &merged.survivor, "Alaric").await;

    let objects = read_objects(&fixture, &merged.paths, true).await;
    let count = transaction_count(&harness).await;

    let check = expect_ok(
        harness
            .call("check_undo", json!({"transaction_id": merged.merge_id}))
            .await,
    );
    assert_eq!(check["can_undo"], false, "got: {check}");
    assert!(
        check["hint"].as_str().unwrap().contains("Only the latest"),
        "got: {check}"
    );

    let error = expect_error_text(
        harness
            .call(
                "undo_transaction",
                json!({"transaction_id": merged.merge_id}),
            )
            .await,
    );
    assert!(error.contains("nothing was written"), "got: {error}");
    assert!(error.contains(&merged.survivor), "got: {error}");
    assert!(error.contains("object_changed"), "got: {error}");

    assert_eq!(read_objects(&fixture, &merged.paths, true).await, objects);
    assert_eq!(transaction_count(&harness).await, count);
}

/// The same merge, then the survivor put back, by a later write, into the state the
/// first of the merge's two writes left him in. The check sees one write that matches and
/// one that does not, exactly as for a fresh merge: it cannot tell, the undo is sent, and
/// Gramps Web refuses it. By then it has already restored, inside its transaction, the
/// objects the merge wrote after him: all of it must be rolled back.
#[tokio::test]
async fn undo_the_check_cannot_judge_is_refused_by_gramps_web_and_writes_nothing() {
    let fixture = TestFixture::new().await;
    let harness = connect(&fixture).await;
    let merged = merge_duplicate_fathers(&fixture, &harness).await;
    let id = merged.merge_id;

    let raw: Value = fixture
        .client
        .get(&format!(
            "/api/transactions/history/?after_id={}&before_id={}&new=true",
            id - 1,
            id + 1
        ))
        .await
        .expect("the merge transaction should be readable");
    let writes: Vec<&Value> = raw[0]["changes"]
        .as_array()
        .expect("the merge transaction should list its changes")
        .iter()
        .filter(|c| c["obj_class"] == "Person" && c["obj_handle"] == merged.survivor.as_str())
        .collect();
    assert_eq!(writes.len(), 2, "the survivor is written twice, got: {raw}");
    let objects_written: Vec<&Value> = raw[0]["changes"]
        .as_array()
        .expect("the merge transaction should list its changes")
        .iter()
        .filter(|c| c["obj_class"] != "7")
        .collect();
    assert!(
        objects_written
            .last()
            .is_some_and(|c| c["obj_handle"] != merged.survivor.as_str()),
        "the merge should write other objects after the survivor, got: {raw}"
    );
    let _: Value = fixture
        .client
        .put(
            &format!("/api/people/{}", merged.survivor),
            &writes[0]["new_data"],
        )
        .await
        .expect("putting the survivor back to his first written state should succeed");

    let objects = read_objects(&fixture, &merged.paths, true).await;
    let count = transaction_count(&harness).await;

    let check = expect_ok(
        harness
            .call("check_undo", json!({"transaction_id": id}))
            .await,
    );
    assert_eq!(check["can_undo"], "unknown", "got: {check}");

    let error = expect_error_text(
        harness
            .call("undo_transaction", json!({"transaction_id": id}))
            .await,
    );
    assert!(
        error.contains("nothing was written") && error.contains("Gramps Web refused the undo"),
        "got: {error}"
    );
    assert!(error.contains(&merged.survivor), "got: {error}");

    assert_eq!(read_objects(&fixture, &merged.paths, true).await, objects);
    assert_eq!(transaction_count(&harness).await, count);
}

/// Gramps Web lists an import in the history but records none of its changes: undoing it
/// would write an empty transaction and report success.
#[tokio::test]
async fn transaction_without_recorded_changes_is_not_undone() {
    let fixture = TestFixture::new().await;
    let harness = connect(&fixture).await;
    import_gedcom(&fixture).await;

    let import = latest_transaction(&harness).await;
    assert_eq!(import["description"], "GEDCOM import", "got: {import}");
    assert_eq!(import["objects"], json!([]), "got: {import}");
    let id = transaction_id(&import);
    let count = transaction_count(&harness).await;

    let check = expect_ok(
        harness
            .call("check_undo", json!({"transaction_id": id}))
            .await,
    );
    assert_eq!(check["can_undo"], false, "got: {check}");
    assert_eq!(check["changes"], 0, "got: {check}");
    assert!(
        check["hint"]
            .as_str()
            .unwrap()
            .contains("recorded no changes"),
        "got: {check}"
    );

    let error = expect_error_text(
        harness
            .call("undo_transaction", json!({"transaction_id": id}))
            .await,
    );
    assert!(
        error.contains("was not undone") && error.contains("recorded no changes"),
        "got: {error}"
    );
    assert_eq!(transaction_count(&harness).await, count);
}

#[tokio::test]
async fn unknown_transaction_is_reported_as_not_found() {
    let fixture = TestFixture::new().await;
    let harness = connect(&fixture).await;

    for (tool, arguments) in [
        ("get_history", json!({"transaction_id": 999_999})),
        (
            "get_history",
            json!({"transaction_id": 999_999, "detail": true}),
        ),
        ("check_undo", json!({"transaction_id": 999_999})),
        ("undo_transaction", json!({"transaction_id": 999_999})),
    ] {
        let error = expect_error_text(harness.call(tool, arguments).await);
        assert!(
            error.contains("not found") && error.contains("999999"),
            "{tool} got: {error}"
        );
    }

    // Ids past what Gramps Web can look up (it answers 500 to them) are not sent.
    for id in [i64::MAX as u64 - 1, i64::MAX as u64, u64::MAX] {
        for tool in ["get_history", "check_undo", "undo_transaction"] {
            let error = expect_error_text(harness.call(tool, json!({"transaction_id": id})).await);
            assert!(
                error.contains("not found") && error.contains(&id.to_string()),
                "{tool} {id} got: {error}"
            );
        }
    }
}

/// A handle that is not one path segment must not reach Gramps Web: the route would not
/// match, and its 404 would be read as "this server has no history".
#[tokio::test]
async fn malformed_handle_is_a_validation_error() {
    let fixture = TestFixture::new().await;
    let harness = connect(&fixture).await;

    for handle in ["", "..", ".", "a/b", "../../people"] {
        let error = expect_error_text(
            harness
                .call(
                    "get_history",
                    json!({"object_type": "person", "handle": handle}),
                )
                .await,
        );
        assert!(
            error.contains("`handle`") && !error.contains("not supported"),
            "{handle:?} got: {error}"
        );
    }
    // A well-formed handle that names nothing is an empty history, not an error.
    let history = expect_ok(
        harness
            .call(
                "get_history",
                json!({"object_type": "person", "handle": "nosuchhandle"}),
            )
            .await,
    );
    assert_eq!(history["changes"], json!([]), "got: {history}");
}

/// Reading the history needs the Member role, undoing needs Editor: a refusal must name
/// the role rather than pass Gramps Web's bare "Forbidden" on.
#[tokio::test]
async fn refusals_name_the_role_that_is_missing() {
    let fixture = TestFixture::new().await;
    let owner = connect(&fixture).await;
    expect_created_handle(owner.call("create_person", json!({})).await);
    let id = transaction_id(&latest_transaction(&owner).await);

    let member = format!("{}m", fixture.username);
    let guest = format!("{}g", fixture.username);
    add_tree_user(&fixture, &member, 1).await;
    add_tree_user(&fixture, &guest, 0).await;

    let member = McpHarness::connect(&fixture.base_url, &member, common::TEST_PASS).await;
    let history = expect_ok(member.call("get_history", json!({})).await);
    assert_eq!(history["total_count"], 1, "got: {history}");
    let check = expect_ok(
        member
            .call("check_undo", json!({"transaction_id": id}))
            .await,
    );
    assert_eq!(check["can_undo"], true, "got: {check}");
    let error = expect_error_text(
        member
            .call("undo_transaction", json!({"transaction_id": id}))
            .await,
    );
    assert!(error.contains("Editor role"), "got: {error}");

    let guest = McpHarness::connect(&fixture.base_url, &guest, common::TEST_PASS).await;
    for (tool, arguments) in [
        ("get_history", json!({})),
        ("check_undo", json!({"transaction_id": id})),
        ("undo_transaction", json!({"transaction_id": id})),
    ] {
        let error = expect_error_text(guest.call(tool, arguments).await);
        assert!(error.contains("Member role"), "{tool} got: {error}");
    }

    // Nothing was undone by either of them.
    assert_eq!(transaction_id(&latest_transaction(&owner).await), id);
}

/// A sync token carries the permissions history and undo need, like a password login.
#[tokio::test]
async fn history_and_undo_work_with_a_sync_token() {
    let fixture = TestFixture::new().await;
    let sync_token = fixture.create_sync_token().await;
    let harness = McpHarness::new(Config {
        gramps_api_url: fixture.base_url.parse().expect("test URL should be valid"),
        gramps_username: None,
        gramps_password: None,
        gramps_sync_token: Some(sync_token.into()),
        ..mcp::test_config(false)
    })
    .await;

    let handle = expect_created_handle(harness.call("create_person", json!({})).await);
    let id = transaction_id(&latest_transaction(&harness).await);
    let undone = expect_ok(
        harness
            .call("undo_transaction", json!({"transaction_id": id}))
            .await,
    );
    assert_eq!(undone["objects"][0]["handle"], handle.as_str());
}

// ── Against a fake Gramps Web ──────────────────────────────────────────────

/// Serves `app` on a free local port, with the login route every client needs first.
async fn serve(app: axum::Router) -> String {
    async fn token() -> axum::Json<Value> {
        axum::Json(json!({"access_token": "faketoken"}))
    }
    let app = app.route("/api/token/", axum::routing::post(token));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("binding to an ephemeral local port should succeed");
    let addr = listener
        .local_addr()
        .expect("bound listener should have a local address");
    tokio::spawn(async move {
        axum::serve(listener, app)
            .await
            .expect("test server should serve without error");
    });
    format!("http://{addr}")
}

/// The check of a transaction that nothing stands in the way of undoing.
async fn can_undo() -> axum::Json<Value> {
    axum::Json(json!({
        "transaction_id": 7,
        "can_undo_without_force": true,
        "total_changes": 1,
        "conflicts_count": 0,
        "conflicts": [],
    }))
}

/// A Gramps Web older than the history endpoints answers them with a plain 404.
#[tokio::test]
async fn server_without_history_endpoints_is_reported_as_not_supported() {
    let base_url = serve(axum::Router::new()).await;
    let harness = McpHarness::new(Config {
        gramps_api_url: base_url.parse().unwrap(),
        ..mcp::test_config(false)
    })
    .await;

    for (tool, arguments) in [
        ("get_history", json!({})),
        (
            "get_history",
            json!({"object_type": "person", "handle": "p1"}),
        ),
        ("get_history", json!({"transaction_id": 7, "detail": true})),
        ("check_undo", json!({"transaction_id": 7})),
        ("undo_transaction", json!({"transaction_id": 7})),
    ] {
        let error = expect_error_text(harness.call(tool, arguments).await);
        assert!(
            error.starts_with("not supported by this server"),
            "{tool} got: {error}"
        );
    }
}

/// With a task queue Gramps Web answers the undo with 202 and a task: the tool follows the
/// task and reports its result. Also checks what is sent: no `force`, ever.
#[tokio::test]
async fn background_undo_is_followed_until_it_succeeds() {
    use axum::{
        extract::{RawQuery, State},
        http::StatusCode,
        routing::get,
        Json, Router,
    };

    #[derive(Clone, Default)]
    struct Seen {
        undo_queries: Arc<Mutex<Vec<String>>>,
        task_polls: Arc<Mutex<u32>>,
    }

    async fn undo(
        State(seen): State<Seen>,
        RawQuery(query): RawQuery,
    ) -> (StatusCode, Json<Value>) {
        seen.undo_queries
            .lock()
            .unwrap()
            .push(query.unwrap_or_default());
        (
            StatusCode::ACCEPTED,
            Json(json!({"task": {"href": "/api/tasks/task-1", "id": "task-1"}})),
        )
    }

    async fn task(State(seen): State<Seen>) -> Json<Value> {
        let mut polls = seen.task_polls.lock().unwrap();
        *polls += 1;
        if *polls == 1 {
            return Json(json!({"state": "STARTED", "result_object": null, "result": ""}));
        }
        Json(json!({
            "state": "SUCCESS",
            "result": "",
            "result_object": [{
                "_class": "Person",
                "handle": "p1",
                "type": "delete",
                "old": {"_class": "Person", "gramps_id": "I0007", "gender": 1, "note_list": []},
                "new": null,
            }],
        }))
    }

    let seen = Seen::default();
    let app = Router::new()
        .route("/api/transactions/history/7/undo", get(can_undo).post(undo))
        .route("/api/tasks/task-1", get(task))
        .with_state(seen.clone());
    let client = common::client_for_url(&serve(app).await, 1024);

    let delays = [Duration::from_millis(10); 3];
    let undone = history::undo_transaction(&client, 7, &delays)
        .await
        .expect("the background undo should be reported as done");
    assert_eq!(
        undone,
        json!({
            "undone_transaction_id": 7,
            "status": "done",
            "objects": [{
                "object_type": "person",
                "handle": "p1",
                "gramps_id": "I0007",
                "change": "delete",
                "old": {"gender": 1},
            }],
        })
    );
    assert_eq!(*seen.task_polls.lock().unwrap(), 2);

    let queries = seen.undo_queries.lock().unwrap();
    assert_eq!(
        queries.len(),
        1,
        "exactly one undo request, got: {queries:?}"
    );
    assert_eq!(queries[0], "message=Undo%20transaction%207");
    assert!(!queries[0].contains("force"));
}

#[tokio::test]
async fn background_undo_still_running_is_reported_as_pending() {
    use axum::{http::StatusCode, routing::get, Json, Router};

    async fn undo() -> (StatusCode, Json<Value>) {
        (
            StatusCode::ACCEPTED,
            Json(json!({"task": {"href": "/api/tasks/task-2", "id": "task-2"}})),
        )
    }
    async fn task() -> Json<Value> {
        Json(json!({"state": "PENDING", "result_object": null, "result": ""}))
    }

    let app = Router::new()
        .route("/api/transactions/history/7/undo", get(can_undo).post(undo))
        .route("/api/tasks/task-2", get(task));
    let client = common::client_for_url(&serve(app).await, 1024);

    let delays = [Duration::from_millis(10); 2];
    let result = history::undo_transaction(&client, 7, &delays)
        .await
        .expect("a pending undo is not an error");
    assert_eq!(result["status"], "pending", "got: {result}");
    assert_eq!(result["task_id"], "task-2");
    let note = result["note"].as_str().unwrap();
    assert!(
        note.contains("Do not call undo_transaction again") && note.contains("get_history"),
        "got: {note}"
    );

    // The schedule the tool really uses gives up after about 20 s.
    let total: Duration = TASK_POLL_DELAYS.iter().sum();
    assert!(
        (15..=30).contains(&total.as_secs()),
        "got: {total:?} over {} polls",
        TASK_POLL_DELAYS.len()
    );
}

#[tokio::test]
async fn background_undo_that_fails_is_an_error() {
    use axum::{http::StatusCode, routing::get, Json, Router};

    async fn undo() -> (StatusCode, Json<Value>) {
        (
            StatusCode::ACCEPTED,
            Json(json!({"task": {"href": "/api/tasks/task-3", "id": "task-3"}})),
        )
    }
    async fn task() -> Json<Value> {
        Json(json!({
            "state": "FAILURE",
            "result_object": {"error": {"code": 400, "message": "Object has changed"}},
            "result": "{\"error\": {\"code\": 400, \"message\": \"Object has changed\"}}",
        }))
    }

    let app = Router::new()
        .route("/api/transactions/history/7/undo", get(can_undo).post(undo))
        .route("/api/tasks/task-3", get(task));
    let client = common::client_for_url(&serve(app).await, 1024);

    let error = history::undo_transaction(&client, 7, &[Duration::from_millis(10)])
        .await
        .expect_err("a failed background undo must be an error");
    assert!(matches!(error, Error::Conflict(_)), "got: {error:?}");
    assert!(
        error.to_string().contains("nothing was written"),
        "got: {error}"
    );
}

/// An object can change between the check and the undo. Gramps Web then refuses the undo
/// itself: with 400 from API 3.26, with 500 before.
#[tokio::test]
async fn undo_refused_by_gramps_web_after_the_check_is_a_conflict() {
    use axum::{http::StatusCode, routing::get, Json, Router};

    async fn changed_400() -> (StatusCode, Json<Value>) {
        (
            StatusCode::BAD_REQUEST,
            Json(json!({"error": {"code": 400, "message": "Object has changed"}})),
        )
    }
    async fn changed_500() -> (StatusCode, Json<Value>) {
        (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({"error": {"code": 500, "message": "Object has changed"}})),
        )
    }

    let app = Router::new()
        .route(
            "/api/transactions/history/7/undo",
            get(can_undo).post(changed_400),
        )
        .route(
            "/api/transactions/history/8/undo",
            get(can_undo).post(changed_500),
        );
    let base_url = serve(app).await;
    let harness = McpHarness::new(Config {
        gramps_api_url: base_url.parse().unwrap(),
        ..mcp::test_config(false)
    })
    .await;

    for id in [7, 8] {
        let error = expect_error_text(
            harness
                .call("undo_transaction", json!({"transaction_id": id}))
                .await,
        );
        assert!(
            error.contains(&format!(
                "Transaction {id} was not undone, nothing was written"
            )),
            "got: {error}"
        );
        assert!(error.contains("check_undo"), "got: {error}");
    }
}

/// A failure that is not Gramps Web's own refusal (a proxy's 502, a 500 after the write)
/// leaves the outcome unknown: the error says so, and how to find out. A refusal in Gramps
/// Web's own words means nothing was written.
#[tokio::test]
async fn undo_that_fails_for_another_reason_says_what_is_known() {
    use axum::{http::StatusCode, routing::get, Json, Router};

    async fn broken() -> (StatusCode, &'static str) {
        (StatusCode::BAD_GATEWAY, "upstream went away")
    }
    async fn refused() -> (StatusCode, Json<Value>) {
        (
            StatusCode::UNPROCESSABLE_ENTITY,
            Json(json!({"error": {"code": 422, "message": "Unprocessable"}})),
        )
    }

    let app = Router::new()
        .route(
            "/api/transactions/history/7/undo",
            get(can_undo).post(broken),
        )
        .route(
            "/api/transactions/history/8/undo",
            get(can_undo).post(refused),
        );
    let base_url = serve(app).await;
    let harness = McpHarness::new(Config {
        gramps_api_url: base_url.parse().unwrap(),
        ..mcp::test_config(false)
    })
    .await;

    let error = expect_error_text(
        harness
            .call("undo_transaction", json!({"transaction_id": 7}))
            .await,
    );
    assert!(error.contains("502"), "got: {error}");
    assert!(error.contains("upstream went away"), "got: {error}");
    assert!(
        error.contains("not known whether transaction 7 was undone"),
        "got: {error}"
    );
    assert!(error.contains("get_history"), "got: {error}");
    assert!(!error.contains("nothing"), "got: {error}");

    let error = expect_error_text(
        harness
            .call("undo_transaction", json!({"transaction_id": 8}))
            .await,
    );
    assert!(error.contains("422"), "got: {error}");
    assert!(error.contains("nothing was written"), "got: {error}");
}
