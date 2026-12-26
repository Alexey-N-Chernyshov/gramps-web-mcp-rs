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

//! Optimistic concurrency of the `update_*` tools against a real Gramps Web: what happens
//! when another writer changes the object between an update's read and its write.
//!
//! The other writer is a second MCP session on the same tree. The session under test goes
//! through `support/proxy.rs`, which runs the other writer's call right after Gramps Web
//! answered the update's read — every time at the same point, without sleeping.
//!
//! Gramps Web only guards a PUT from gramps-web-api 3.26 on (see [`guards_writes`]). On an
//! older server the tools write unconditionally, as they always did, and these tests assert
//! that outcome instead: the other writer's change is overwritten. The fallback itself (no
//! ETag, or one PUT would refuse) is tested without a server in `src/tools/update.rs`.

#[path = "support/helpers.rs"]
mod common;
#[path = "support/mcp.rs"]
mod mcp;
#[path = "support/proxy.rs"]
mod proxy;

use std::{
    future::Future,
    pin::Pin,
    sync::{
        atomic::{AtomicUsize, Ordering},
        Arc,
    },
};

use common::TestFixture;
use gramps_web_mcp_rs::tools::get;
use mcp::{expect_created_handle, expect_error_text, expect_ok, McpHarness};
use serde_json::{json, Value};

/// Whether this Gramps Web sends, on a plain GET, an ETag that its PUT accepts as
/// `If-Match`: gramps-web-api 3.26 and later. Before that the ETag is a hash of the
/// response body, which PUT refuses whatever the state of the object.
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

type Write = Pin<Box<dyn Future<Output = ()> + Send>>;

/// A session whose every read of `path` is followed by `write(n)` before it gets the
/// answer (see `proxy::interleave`).
async fn connect_interleaved<F>(fixture: &TestFixture, path: String, write: F) -> McpHarness
where
    F: Fn(usize) -> Write + Send + Sync + 'static,
{
    let proxy = proxy::interleave(&fixture.base_url, path, write).await;
    McpHarness::connect(&proxy, &fixture.username, common::TEST_PASS).await
}

/// A `write` for [`connect_interleaved`]: after the first read only, `other` calls `tool`.
fn writes_once(
    other: &Arc<McpHarness>,
    tool: &'static str,
    arguments: Value,
) -> impl Fn(usize) -> Write + Send + Sync + 'static {
    let other = other.clone();
    move |n| {
        let (other, arguments) = (other.clone(), arguments.clone());
        Box::pin(async move {
            if n == 1 {
                expect_ok(other.call(tool, arguments).await);
            }
        })
    }
}

async fn create_person(harness: &McpHarness) -> String {
    expect_created_handle(
        harness
            .call(
                "create_person",
                json!({"first_name": "Odile", "surname": "Marchetti", "gender": 1}),
            )
            .await,
    )
}

async fn create_tag(harness: &McpHarness, name: &str) -> String {
    expect_created_handle(harness.call("create_tag", json!({"name": name})).await)
}

async fn get_object(harness: &McpHarness, object_type: &str, handle: &str) -> Value {
    expect_ok(
        harness
            .call(
                "get_object",
                json!({"object_type": object_type, "handle": handle}),
            )
            .await,
    )
}

/// The API facts the feature stands on, checked on whichever Gramps Web the suite runs
/// against: where the ETag of a plain GET can be sent back, PUT accepts it while the object
/// is unchanged and answers 412 once it is not; where the client withholds it, the server
/// would indeed have refused it.
#[tokio::test]
async fn put_accepts_the_etag_of_a_plain_get_until_the_object_changes() {
    let fixture = TestFixture::new().await;
    let handle = create_person(&connect(&fixture).await).await;
    let path = format!("/api/people/{handle}");

    let (person, etag): (Value, _) = fixture
        .client
        .get_with_etag(&path)
        .await
        .expect("failed to read the person");
    assert_eq!(
        etag.is_some(),
        guards_writes(&fixture).await,
        "get_with_etag must return an ETag from gramps-web-api 3.26 on, and none before"
    );

    let Some(etag) = etag else {
        // Before 3.26: the server's own ETag, sent straight back, is refused although
        // nothing changed. Withholding it is what keeps updates working there.
        let http = reqwest::Client::new();
        let login: Value = http
            .post(format!("{}/api/token/", fixture.base_url))
            .json(&json!({"username": fixture.username, "password": common::TEST_PASS}))
            .send()
            .await
            .expect("failed to log in")
            .json()
            .await
            .expect("failed to parse the login response");
        let token = login["access_token"].as_str().expect("no access_token");
        let url = format!("{}{path}", fixture.base_url);
        let read = http
            .get(&url)
            .bearer_auth(token)
            .send()
            .await
            .expect("failed to read the person");
        let raw_etag = read.headers()["etag"].clone();
        let refused = http
            .put(&url)
            .bearer_auth(token)
            .header("If-Match", raw_etag)
            .json(&person)
            .send()
            .await
            .expect("failed to send the PUT");
        assert_eq!(refused.status(), 412);
        return;
    };

    let mut changed = person.clone();
    changed["gender"] = json!(0);
    fixture
        .client
        .put_if_match::<_, Value>(&path, &changed, Some(&etag))
        .await
        .expect("a PUT with the ETag just read should be accepted");

    let err = fixture
        .client
        .put_if_match::<_, Value>(&path, &person, Some(&etag))
        .await
        .expect_err("a PUT with a stale ETag should be refused");
    assert!(err.is_precondition_failed(), "got: {err:?}");

    let (current, new_etag): (Value, _) = fixture
        .client
        .get_with_etag(&path)
        .await
        .expect("failed to read the person again");
    assert_eq!(current["gender"], 0, "the refused PUT must not be written");
    assert_ne!(new_etag, Some(etag));
}

#[tokio::test]
async fn concurrent_write_to_another_field_survives_update() {
    let fixture = TestFixture::new().await;
    let other = Arc::new(connect(&fixture).await);
    let handle = create_person(&other).await;

    let harness = connect_interleaved(
        &fixture,
        format!("/api/people/{handle}"),
        writes_once(
            &other,
            "update_person",
            json!({"handle": handle, "data": {"gender": 0}}),
        ),
    )
    .await;
    expect_ok(
        harness
            .call(
                "update_person",
                json!({"handle": handle, "data": {"primary_name": {"first_name": "Lucie"}}}),
            )
            .await,
    );

    let person = get_object(&other, "person", &handle).await;
    assert_eq!(person["primary_name"]["first_name"], "Lucie");
    if guards_writes(&fixture).await {
        assert_eq!(person["gender"], 0, "the other writer's change was lost");
    } else {
        assert_eq!(person["gender"], 1);
    }
}

#[tokio::test]
async fn concurrent_write_to_the_patched_list_is_a_conflict() {
    let fixture = TestFixture::new().await;
    let other = Arc::new(connect(&fixture).await);
    let handle = create_person(&other).await;
    let first = create_tag(&other, "First").await;
    let second = create_tag(&other, "Second").await;
    let third = create_tag(&other, "Third").await;
    expect_ok(
        other
            .call(
                "update_person",
                json!({"handle": handle, "data": {"tag_list": [first]}}),
            )
            .await,
    );

    let harness = connect_interleaved(
        &fixture,
        format!("/api/people/{handle}"),
        writes_once(
            &other,
            "update_person",
            json!({"handle": handle, "data": {"tag_list": [second]}}),
        ),
    )
    .await;
    // Built from the list as it was: the first tag, plus a third.
    let result = harness
        .call(
            "update_person",
            json!({"handle": handle, "data": {"tag_list": [first, third]}}),
        )
        .await;

    let person = get_object(&other, "person", &handle).await;
    if guards_writes(&fixture).await {
        let message = expect_error_text(result);
        assert!(message.starts_with("conflict: "), "got: {message}");
        assert!(message.contains("Nothing was written"), "got: {message}");
        assert!(
            message.contains(&json!({"tag_list": [second]}).to_string()),
            "the error should carry the current list, got: {message}"
        );
        assert_eq!(
            person["tag_list"],
            json!([second]),
            "the list was overwritten"
        );
    } else {
        expect_ok(result);
        assert_eq!(person["tag_list"], json!([first, third]));
    }
}

/// A list in the patch only stops the retry when that list itself changed.
#[tokio::test]
async fn concurrent_write_elsewhere_survives_an_update_of_a_list() {
    let fixture = TestFixture::new().await;
    let other = Arc::new(connect(&fixture).await);
    let handle = create_person(&other).await;
    let tag = create_tag(&other, "First").await;

    let harness = connect_interleaved(
        &fixture,
        format!("/api/people/{handle}"),
        writes_once(
            &other,
            "update_person",
            json!({"handle": handle, "data": {"gender": 0}}),
        ),
    )
    .await;
    expect_ok(
        harness
            .call(
                "update_person",
                json!({"handle": handle, "data": {"tag_list": [tag]}}),
            )
            .await,
    );

    let person = get_object(&other, "person", &handle).await;
    assert_eq!(person["tag_list"], json!([tag]));
    if guards_writes(&fixture).await {
        assert_eq!(person["gender"], 0, "the other writer's change was lost");
    } else {
        assert_eq!(person["gender"], 1);
    }
}

#[tokio::test]
async fn update_refused_three_times_in_a_row_fails_with_a_conflict() {
    let fixture = TestFixture::new().await;
    let other = Arc::new(connect(&fixture).await);
    let handle = create_person(&other).await;

    // The other writer changes the person after every read of the session under test.
    let reads = Arc::new(AtomicUsize::new(0));
    let (writer, target, counter) = (other.clone(), handle.clone(), reads.clone());
    let harness = connect_interleaved(&fixture, format!("/api/people/{handle}"), move |n| {
        let (writer, target, counter) = (writer.clone(), target.clone(), counter.clone());
        Box::pin(async move {
            counter.store(n, Ordering::SeqCst);
            expect_ok(
                writer
                    .call(
                        "update_person",
                        // 0, 1, 0 on a person created with 1: a real change every time.
                        json!({"handle": target, "data": {"gender": (n + 1) % 2}}),
                    )
                    .await,
            );
        })
    })
    .await;
    let result = harness
        .call(
            "update_person",
            json!({"handle": handle, "data": {"primary_name": {"first_name": "Lucie"}}}),
        )
        .await;

    let person = get_object(&other, "person", &handle).await;
    if guards_writes(&fixture).await {
        let message = expect_error_text(result);
        assert!(message.starts_with("conflict: "), "got: {message}");
        assert!(message.contains("3 attempts"), "got: {message}");
        assert!(message.contains("Nothing was written"), "got: {message}");
        assert_eq!(reads.load(Ordering::SeqCst), 3, "expected exactly 3 reads");
        assert_eq!(person["primary_name"]["first_name"], "Odile");
    } else {
        expect_ok(result);
        assert_eq!(reads.load(Ordering::SeqCst), 1);
        assert_eq!(person["primary_name"]["first_name"], "Lucie");
    }
}

/// `update_media` goes through the same path: metadata updates still work, guarded.
#[tokio::test]
async fn concurrent_write_to_another_field_survives_update_media() {
    // Long enough for the media object to exceed Flask-Compress's 500-byte threshold: a
    // short one comes back uncompressed, with an ETag that has no encoding suffix.
    const DESCRIPTION: &str = "Parish register of baptisms, marriages and burials, 1742 to \
        1761, photographed from the microfilm copy, with the yearly tables at the end of each \
        volume and the loose sheets found between the pages";
    let page = format!("{DESCRIPTION}, page 12");

    let fixture = TestFixture::new().await;
    let other = Arc::new(connect(&fixture).await);
    let handle = expect_created_handle(
        other
            .call(
                "create_media",
                json!({
                    "path": "/photos/register.jpg",
                    "description": DESCRIPTION,
                    "mime": "image/jpeg",
                }),
            )
            .await,
    );

    let harness = connect_interleaved(
        &fixture,
        format!("/api/media/{handle}"),
        writes_once(
            &other,
            "update_media",
            json!({"handle": handle, "data": {"desc": page}}),
        ),
    )
    .await;
    expect_ok(
        harness
            .call(
                "update_media",
                json!({"handle": handle, "data": {"path": "/photos/register-012.jpg"}}),
            )
            .await,
    );

    let media = get_object(&other, "media", &handle).await;
    assert_eq!(media["path"], "/photos/register-012.jpg");
    if guards_writes(&fixture).await {
        assert_eq!(media["desc"], page.as_str());
    } else {
        assert_eq!(media["desc"], DESCRIPTION);
    }
}
