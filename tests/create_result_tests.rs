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

//! What every `create_*` tool replies: the sentence it has always returned, then the same
//! record as JSON, with the Gramps ID read from the create response itself.

#[path = "support/helpers.rs"]
mod common;
#[path = "support/mcp.rs"]
mod mcp;

use base64::Engine as _;
use common::TestFixture;
use mcp::{expect_created, expect_ok, McpHarness};
use serde_json::json;

#[tokio::test]
async fn every_create_tool_returns_handle_gramps_id_and_object_type() {
    let fixture = TestFixture::new().await;
    let harness =
        McpHarness::connect(&fixture.base_url, &fixture.username, common::TEST_PASS).await;

    // A file of its own, so that Gramps Web stores a real media object for `data_base64`.
    let png = [b"\x89PNG\r\n\x1a\n".as_slice(), b"create result test"].concat();
    let png = base64::engine::general_purpose::STANDARD.encode(png);

    let (_, source) = expect_created(
        harness
            .call("create_source", json!({"title": "Parish register"}))
            .await,
    );
    let source_handle = source["handle"].as_str().unwrap().to_string();
    let (_, child) = expect_created(
        harness
            .call("create_person", json!({"first_name": "Paul"}))
            .await,
    );
    let child_handle = child["handle"].as_str().unwrap().to_string();

    for (tool, object_type, args) in [
        ("create_person", "person", json!({"first_name": "Marie"})),
        // With a child, the response also holds the modified child: the family is the one
        // reported.
        (
            "create_family",
            "family",
            json!({"child_handles": [child_handle]}),
        ),
        ("create_event", "event", json!({"event_type": "Birth"})),
        ("create_place", "place", json!({"title": "Rouen"})),
        (
            "create_source",
            "source",
            json!({"title": "Civil register"}),
        ),
        (
            "create_citation",
            "citation",
            json!({"source_handle": source_handle}),
        ),
        (
            "create_repository",
            "repository",
            json!({"name": "Departmental archives"}),
        ),
        ("create_note", "note", json!({"text": "To check"})),
        (
            "create_media",
            "media",
            json!({"path": "/scans/register.jpg"}),
        ),
        ("create_media", "media", json!({"data_base64": png})),
        ("create_tag", "tag", json!({"name": "to check"})),
    ] {
        let (sentence, created) = expect_created(harness.call(tool, args).await);
        let handle = created["handle"]
            .as_str()
            .unwrap_or_else(|| panic!("{tool}: no handle in {created}"));
        assert_eq!(
            sentence,
            format!("Created {object_type} with handle: {handle}"),
            "{tool}: the first block is the sentence, unchanged"
        );
        assert_eq!(created["object_type"], json!(object_type), "{tool}");
        assert_eq!(
            created.as_object().map(|o| o.len()),
            Some(3),
            "{tool}: handle, gramps_id and object_type only: {created}"
        );

        let read = expect_ok(
            harness
                .call(
                    "get_object",
                    json!({"object_type": object_type, "handle": handle}),
                )
                .await,
        );
        if object_type == "tag" {
            // Tags have no Gramps ID.
            assert_eq!(created["gramps_id"], json!(null), "{tool}");
        } else {
            assert!(
                created["gramps_id"]
                    .as_str()
                    .is_some_and(|id| !id.is_empty()),
                "{tool}: no gramps_id in {created}"
            );
            assert_eq!(created["gramps_id"], read["gramps_id"], "{tool}");
        }
    }
}
