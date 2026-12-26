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

#[tokio::test]
async fn event_round_trip() {
    let fixture = TestFixture::new().await;
    let harness =
        McpHarness::connect(&fixture.base_url, &fixture.username, common::TEST_PASS).await;

    let handle = expect_created_handle(
        harness
            .call(
                "create_event",
                json!({"event_type": "Birth", "description": "Test birth event"}),
            )
            .await,
    );

    let event = expect_ok(
        harness
            .call(
                "get_object",
                json!({"object_type": "event", "handle": handle}),
            )
            .await,
    );
    assert_eq!(event["description"].as_str(), Some("Test birth event"));
    assert!(!event["type"].is_null());

    expect_ok(
        harness
            .call(
                "update_event",
                json!({"handle": handle, "data": {"description": "Updated description"}}),
            )
            .await,
    );
    let updated = expect_ok(
        harness
            .call(
                "get_object",
                json!({"object_type": "event", "handle": handle}),
            )
            .await,
    );
    assert_eq!(updated["description"].as_str(), Some("Updated description"));

    expect_success(
        harness
            .call(
                "delete_object",
                json!({"object_type": "event", "handle": handle}),
            )
            .await,
    );
    let error = expect_error_text(
        harness
            .call(
                "get_object",
                json!({"object_type": "event", "handle": handle}),
            )
            .await,
    );
    assert!(error.contains("not found"), "got: {error}");
}

#[tokio::test]
async fn place_round_trip() {
    let fixture = TestFixture::new().await;
    let harness =
        McpHarness::connect(&fixture.base_url, &fixture.username, common::TEST_PASS).await;

    let handle = expect_created_handle(
        harness
            .call("create_place", json!({"title": "Moscow"}))
            .await,
    );

    let place = expect_ok(
        harness
            .call(
                "get_object",
                json!({"object_type": "place", "handle": handle}),
            )
            .await,
    );
    assert_eq!(place["title"].as_str(), Some("Moscow"));

    expect_ok(
        harness
            .call(
                "update_place",
                json!({"handle": handle, "data": {"title": "Saint Petersburg"}}),
            )
            .await,
    );
    let updated = expect_ok(
        harness
            .call(
                "get_object",
                json!({"object_type": "place", "handle": handle}),
            )
            .await,
    );
    assert_eq!(updated["title"].as_str(), Some("Saint Petersburg"));

    expect_success(
        harness
            .call(
                "delete_object",
                json!({"object_type": "place", "handle": handle}),
            )
            .await,
    );
    let error = expect_error_text(
        harness
            .call(
                "get_object",
                json!({"object_type": "place", "handle": handle}),
            )
            .await,
    );
    assert!(error.contains("not found"), "got: {error}");
}

#[tokio::test]
async fn event_span_between_two_events() {
    let fixture = TestFixture::new().await;
    let harness =
        McpHarness::connect(&fixture.base_url, &fixture.username, common::TEST_PASS).await;

    let handle1 = expect_created_handle(
        harness
            .call("create_event", json!({"event_type": "Birth"}))
            .await,
    );
    let handle2 = expect_created_handle(
        harness
            .call("create_event", json!({"event_type": "Death"}))
            .await,
    );

    expect_ok(
        harness
            .call(
                "get_event_span",
                json!({"handle1": handle1, "handle2": handle2}),
            )
            .await,
    );
}

/// Creates an event with `args` and reads it back whole, with its `profile` summary (the
/// date as Gramps displays it).
async fn create_and_read_event(harness: &McpHarness, args: serde_json::Value) -> serde_json::Value {
    let handle = expect_created_handle(harness.call("create_event", args).await);
    expect_ok(
        harness
            .call(
                "get_object",
                json!({
                    "object_type": "event",
                    "handle": handle,
                    "strip": false,
                    "profile": ["self"],
                }),
            )
            .await,
    )
}

#[tokio::test]
async fn event_dates_round_trip() {
    let fixture = TestFixture::new().await;
    let harness =
        McpHarness::connect(&fixture.base_url, &fixture.username, common::TEST_PASS).await;

    // "About 1850, estimated".
    let event = create_and_read_event(
        &harness,
        json!({
            "event_type": "Birth",
            "date": {"year": 1850, "modifier": "about", "quality": "estimated"},
        }),
    )
    .await;
    assert_eq!(event["date"]["dateval"], json!([0, 0, 1850, false]));
    assert_eq!(event["date"]["modifier"], json!(3));
    assert_eq!(event["date"]["quality"], json!(1));
    assert_eq!(event["date"]["calendar"], json!(0));
    assert_eq!(event["profile"]["date"], json!("estimated about 1850"));

    // "Between 1848 and 1852": a range holds two dates, so eight values.
    let event = create_and_read_event(
        &harness,
        json!({
            "event_type": "Birth",
            "date": {"year": 1848, "modifier": "range", "end_year": 1852},
        }),
    )
    .await;
    assert_eq!(
        event["date"]["dateval"],
        json!([0, 0, 1848, false, 0, 0, 1852, false])
    );
    assert_eq!(event["date"]["modifier"], json!(4));
    assert_eq!(event["profile"]["date"], json!("between 1848 and 1852"));

    // A span with full dates on both ends.
    let event = create_and_read_event(
        &harness,
        json!({
            "event_type": "Residence",
            "date": {
                "day": 1, "month": 2, "year": 1848, "modifier": "span",
                "end_day": 3, "end_month": 4, "end_year": 1852,
            },
        }),
    )
    .await;
    assert_eq!(
        event["date"]["dateval"],
        json!([1, 2, 1848, false, 3, 4, 1852, false])
    );
    assert_eq!(event["date"]["modifier"], json!(5));
    assert_eq!(
        event["profile"]["date"],
        json!("from 1848-02-01 to 1852-04-03")
    );

    // The remaining single-date modifiers and the other quality.
    for (modifier, code, shown) in [
        ("before", 1, "calculated before 1848-03"),
        ("after", 2, "calculated after 1848-03"),
        ("from", 7, "calculated from 1848-03"),
        ("to", 8, "calculated to 1848-03"),
    ] {
        let event = create_and_read_event(
            &harness,
            json!({
                "event_type": "Death",
                "date": {"month": 3, "year": 1848, "modifier": modifier, "quality": "calculated"},
            }),
        )
        .await;
        assert_eq!(event["date"]["dateval"], json!([0, 3, 1848, false]));
        assert_eq!(event["date"]["modifier"], json!(code), "{modifier}");
        assert_eq!(event["date"]["quality"], json!(2), "{modifier}");
        assert_eq!(event["profile"]["date"], json!(shown), "{modifier}");
    }
}

/// `update_*` takes the raw Gramps date, as the server instructions describe it.
#[tokio::test]
async fn event_date_is_changed_to_a_range_by_update() {
    let fixture = TestFixture::new().await;
    let harness =
        McpHarness::connect(&fixture.base_url, &fixture.username, common::TEST_PASS).await;

    let handle = expect_created_handle(
        harness
            .call(
                "create_event",
                json!({"event_type": "Birth", "date": [0, 0, 1850]}),
            )
            .await,
    );
    expect_ok(
        harness
            .call(
                "update_event",
                json!({
                    "handle": handle,
                    "data": {"date": {
                        "dateval": [0, 0, 1848, false, 0, 0, 1852, false],
                        "modifier": 4,
                        "quality": 1,
                    }},
                }),
            )
            .await,
    );
    let event = expect_ok(
        harness
            .call(
                "get_object",
                json!({"object_type": "event", "handle": handle, "profile": ["self"]}),
            )
            .await,
    );
    assert_eq!(
        event["profile"]["date"],
        json!("estimated between 1848 and 1852")
    );
}

#[tokio::test]
async fn event_date_calendars_round_trip() {
    let fixture = TestFixture::new().await;
    let harness =
        McpHarness::connect(&fixture.base_url, &fixture.username, common::TEST_PASS).await;

    // 18 Brumaire of year VIII, i.e. 9 November 1799: stored as written, in its own
    // calendar. `sortval` is the Julian day number Gramps derives from it, which shows the
    // server understood the same day (2378444 = 9 November 1799).
    let event = create_and_read_event(
        &harness,
        json!({
            "event_type": "Marriage",
            "date": {"day": 18, "month": 2, "year": 8, "calendar": "french_republican"},
        }),
    )
    .await;
    assert_eq!(event["date"]["dateval"], json!([18, 2, 8, false]));
    assert_eq!(event["date"]["calendar"], json!(3));
    assert_eq!(event["date"]["modifier"], json!(0));
    assert_eq!(event["date"]["sortval"], json!(2378444));
    assert_eq!(
        event["profile"]["date"],
        json!("8-02-18 (French Republican)")
    );

    // A complementary day (month 13) inside a range, still in the Republican calendar.
    let event = create_and_read_event(
        &harness,
        json!({
            "event_type": "Residence",
            "date": {
                "day": 1, "month": 1, "year": 2, "modifier": "range",
                "end_day": 5, "end_month": 13, "end_year": 3,
                "calendar": "french_republican",
            },
        }),
    )
    .await;
    assert_eq!(
        event["date"]["dateval"],
        json!([1, 1, 2, false, 5, 13, 3, false])
    );
    assert_eq!(event["date"]["calendar"], json!(3));
    assert_eq!(
        event["profile"]["date"],
        json!("between 2-01-01 and 3-13-05 (French Republican)")
    );

    // 1 February 1700 in the Julian calendar is 12 February 1700 in the Gregorian one.
    let event = create_and_read_event(
        &harness,
        json!({
            "event_type": "Baptism",
            "date": {"day": 1, "month": 2, "year": 1700, "calendar": "julian"},
        }),
    )
    .await;
    assert_eq!(event["date"]["dateval"], json!([1, 2, 1700, false]));
    assert_eq!(event["date"]["calendar"], json!(1));
    assert_eq!(event["date"]["sortval"], json!(2342014));
    assert_eq!(event["profile"]["date"], json!("1700-02-01 (Julian)"));
}

#[tokio::test]
async fn event_date_triple_and_text_still_work() {
    let fixture = TestFixture::new().await;
    let harness =
        McpHarness::connect(&fixture.base_url, &fixture.username, common::TEST_PASS).await;

    let event = create_and_read_event(
        &harness,
        json!({"event_type": "Birth", "date": [7, 11, 1867]}),
    )
    .await;
    assert_eq!(event["date"]["dateval"], json!([7, 11, 1867, false]));
    assert_eq!(event["date"]["modifier"], json!(0));
    assert_eq!(event["profile"]["date"], json!("1867-11-07"));

    // `date_text` and the object's `text` both make a text-only date, which Gramps displays
    // as written. A `null` date is no date, as it always was.
    for args in [
        json!({"event_type": "Birth", "date_text": "circa 1850"}),
        json!({"event_type": "Birth", "date": null, "date_text": "circa 1850"}),
        json!({"event_type": "Birth", "date": {"text": "circa 1850"}}),
    ] {
        let event = create_and_read_event(&harness, args).await;
        assert_eq!(event["date"]["text"], json!("circa 1850"));
        assert_eq!(event["date"]["modifier"], json!(6));
        assert_eq!(event["profile"]["date"], json!("circa 1850"));
    }
}

#[tokio::test]
async fn event_with_an_invalid_date_is_not_created() {
    let fixture = TestFixture::new().await;
    let harness =
        McpHarness::connect(&fixture.base_url, &fixture.username, common::TEST_PASS).await;

    let error = expect_error_text(
        harness
            .call(
                "create_event",
                json!({"event_type": "Birth", "date": {"year": 1848, "modifier": "range"}}),
            )
            .await,
    );
    assert!(error.contains("end_year"), "got: {error}");
    assert!(error.contains("Nothing was created"), "got: {error}");

    let events = expect_ok(
        harness
            .call("list_objects", json!({"object_type": "event"}))
            .await,
    );
    assert_eq!(events, json!([]), "no event should have been written");
}

#[tokio::test]
async fn event_citations_and_notes_round_trip() {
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
            .call(
                "create_note",
                json!({"text": "Margin: legitimated in 1852"}),
            )
            .await,
    );

    let event = create_and_read_event(
        &harness,
        json!({
            "event_type": "Baptism",
            "citation_handles": [citation],
            "note_handles": [note],
        }),
    )
    .await;
    assert_eq!(event["citation_list"], json!([citation]));
    assert_eq!(event["note_list"], json!([note]));
}

#[tokio::test]
async fn place_optional_fields_round_trip() {
    let fixture = TestFixture::new().await;
    let harness =
        McpHarness::connect(&fixture.base_url, &fixture.username, common::TEST_PASS).await;

    let region = expect_created_handle(
        harness
            .call(
                "create_place",
                // Whole degrees: written without a decimal point, still read as numbers.
                json!({"title": "Normandy", "place_type": "Region", "latitude": 49, "longitude": -1}),
            )
            .await,
    );
    let town = expect_created_handle(
        harness
            .call(
                "create_place",
                json!({
                    "title": "Rouen",
                    "place_type": "City",
                    "latitude": 49.4431,
                    "longitude": 1.0993,
                    "enclosed_by": region,
                    "code": "76000",
                }),
            )
            .await,
    );

    let read = |handle: String| {
        let harness = &harness;
        async move {
            expect_ok(
                harness
                    .call(
                        "get_object",
                        json!({
                            "object_type": "place",
                            "handle": handle,
                            "strip": false,
                            "profile": ["self"],
                        }),
                    )
                    .await,
            )
        }
    };

    let town = read(town).await;
    assert_eq!(town["lat"], json!("49.4431"));
    assert_eq!(town["long"], json!("1.0993"));
    assert_eq!(town["code"], json!("76000"));
    assert_eq!(
        town["placeref_list"][0]["ref"].as_str(),
        Some(region.as_str())
    );
    // The profile holds what Gramps itself made of them.
    assert_eq!(town["profile"]["lat"], json!(49.4431));
    assert_eq!(town["profile"]["long"], json!(1.0993));
    assert_eq!(
        town["profile"]["parent_places"][0]["name"],
        json!("Normandy")
    );

    let region = read(region).await;
    assert_eq!(region["lat"], json!("49"));
    assert_eq!(region["long"], json!("-1"));
    assert_eq!(region["profile"]["lat"], json!(49.0));
    assert_eq!(region["profile"]["long"], json!(-1.0));
    assert_eq!(region["placeref_list"], json!([]));
}

/// Gramps Web stores any text as a coordinate; the tool checks the range first.
#[tokio::test]
async fn place_with_invalid_coordinates_is_not_created() {
    let fixture = TestFixture::new().await;
    let harness =
        McpHarness::connect(&fixture.base_url, &fixture.username, common::TEST_PASS).await;

    for (args, needle) in [
        (
            json!({"title": "Rouen", "latitude": 1.0993, "longitude": 494.431}),
            "longitude 494.431",
        ),
        (
            json!({"title": "Rouen", "latitude": 94.431, "longitude": 1.0993}),
            "latitude 94.431",
        ),
        (
            json!({"title": "Rouen", "latitude": 49.4431}),
            "go together",
        ),
    ] {
        let error = expect_error_text(harness.call("create_place", args).await);
        assert!(error.contains(needle), "got: {error}");
        assert!(error.contains("Nothing was created"), "got: {error}");
    }

    let places = expect_ok(
        harness
            .call("list_objects", json!({"object_type": "place"}))
            .await,
    );
    assert_eq!(places, json!([]), "no place should have been written");
}
