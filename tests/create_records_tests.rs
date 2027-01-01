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

//! `create_records` against a real Gramps Web: one transaction for a whole register entry,
//! the same call made again, and what the tool reports when the server fails around the
//! write.
//!
//! The failures are injected by `support/proxy.rs` in front of the real server, so that
//! "the objects were created, then the answer was a 500" is exactly that: Gramps Web
//! committed, and the tool was told otherwise.
//!
//! The first test checks the behaviour of `POST /api/objects/` the tool is built on, on
//! whichever Gramps Web the suite runs against.

#[path = "support/helpers.rs"]
mod common;
#[path = "support/mcp.rs"]
mod mcp;
#[allow(dead_code)]
#[path = "support/proxy.rs"]
mod proxy;

use std::sync::{
    atomic::{AtomicUsize, Ordering},
    Arc, Mutex,
};

use common::TestFixture;
use gramps_web_mcp_rs::{
    client::Error,
    tools::{
        get,
        records::{derive_handle, Kind},
    },
};
use http::{Method, StatusCode};
use mcp::{expect_created_handle, expect_error_text, expect_ok, McpHarness};
use proxy::Fault;
use serde_json::{json, Value};

const KEY: &str = "register-12/image-45/marriage-3";

async fn connect(fixture: &TestFixture) -> McpHarness {
    McpHarness::connect(&fixture.base_url, &fixture.username, common::TEST_PASS).await
}

/// A session that reaches Gramps Web through a proxy injecting `fault`.
async fn connect_faulty<F>(fixture: &TestFixture, fault: F) -> McpHarness
where
    F: Fn(&Method, &str) -> Option<Fault> + Send + Sync + 'static,
{
    let proxy = proxy::faulty(&fixture.base_url, fault).await;
    McpHarness::connect(&proxy, &fixture.username, common::TEST_PASS).await
}

/// A session through a proxy that breaks nothing and records what the tool sends, as
/// "METHOD path" (logging in left out).
async fn connect_logged(fixture: &TestFixture) -> (McpHarness, Arc<Mutex<Vec<String>>>) {
    let requests = Arc::new(Mutex::new(Vec::new()));
    let log = requests.clone();
    let harness = connect_faulty(fixture, move |method, path| {
        if !path.starts_with("/api/token") {
            log.lock().unwrap().push(format!("{method} {path}"));
        }
        None
    })
    .await;
    (harness, requests)
}

/// A `fault` for [`connect_faulty`]: breaks the first request with this method and path,
/// and only that one.
fn once(
    method: Method,
    path: String,
    fault: fn() -> Fault,
) -> impl Fn(&Method, &str) -> Option<Fault> + Send + Sync + 'static {
    let seen = AtomicUsize::new(0);
    move |request_method, request_path| {
        (*request_method == method
            && request_path == path
            && seen.fetch_add(1, Ordering::SeqCst) == 0)
            .then(fault)
    }
}

/// The report of a call that succeeded.
async fn create_records(harness: &McpHarness, input: &Value) -> Value {
    expect_ok(harness.call("create_records", input.clone()).await)
}

/// The report of a call the tool returned as an error.
async fn create_records_error(harness: &McpHarness, input: &Value) -> Value {
    let text = expect_error_text(harness.call("create_records", input.clone()).await);
    serde_json::from_str(&text).expect("an error report should still be JSON")
}

/// How many objects of each type the tree holds.
async fn object_counts(fixture: &TestFixture) -> Value {
    let metadata = get::get_tree_info(&fixture.client)
        .await
        .expect("failed to read the tree's metadata");
    metadata["object_counts"].clone()
}

/// Whether this Gramps Web refuses a write made on a stale read: gramps-web-api 3.26 and
/// later (see `update_concurrency_tests.rs`).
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

async fn read(fixture: &TestFixture, kind: Kind, handle: &str) -> Value {
    get::get_object_by_handle(
        &fixture.client,
        kind.endpoint(),
        handle,
        get::ReadOptions::full_object(),
    )
    .await
    .expect("failed to read the object")
}

fn handle(kind: Kind, reference: &str) -> String {
    derive_handle(KEY, kind, reference)
}

fn statuses(report: &Value) -> Vec<&str> {
    report["records"]
        .as_array()
        .expect("the report should list its records")
        .iter()
        .map(|record| record["status"].as_str().expect("a record status"))
        .collect()
}

fn attach_statuses(report: &Value) -> Vec<&str> {
    report["attach"]
        .as_array()
        .expect("the report should list its attach entries")
        .iter()
        .map(|entry| entry["status"].as_str().expect("an attach status"))
        .collect()
}

/// A marriage as a register gives it: the source, the act, the church, the wedding and
/// both births, the couple, their four parents, and the three families.
fn marriage() -> Value {
    json!({
        "idempotency_key": KEY,
        "records": [
            {"ref": "register", "type": "source", "title": "Marriages 1840-1850",
             "author": "Parish of Saint-Aubin"},
            {"ref": "act", "type": "citation", "source": "@register", "page": "f. 12"},
            {"ref": "church", "type": "place", "title": "Saint-Aubin", "place_type": "Parish"},
            {"ref": "wedding", "type": "event", "event_type": "Marriage",
             "date": [14, 2, 1845], "place": "@church", "citations": ["@act"]},
            {"ref": "groom-birth", "type": "event", "event_type": "Birth",
             "date": [3, 5, 1820], "citations": ["@act"]},
            {"ref": "bride-birth", "type": "event", "event_type": "Birth",
             "date_text": "about 1823", "citations": ["@act"]},
            {"ref": "groom", "type": "person", "first_name": "Anselme", "surname": "Verdier",
             "gender": 1, "events": ["@groom-birth"], "citations": ["@act"]},
            {"ref": "bride", "type": "person", "first_name": "Odile", "surname": "Marchetti",
             "gender": 0, "events": ["@bride-birth"]},
            {"ref": "groom-father", "type": "person", "first_name": "Basile",
             "surname": "Verdier", "gender": 1,
             "events": [{"event": "@wedding", "role": "Witness"}]},
            {"ref": "groom-mother", "type": "person", "first_name": "Lucie",
             "surname": "Fontanel", "gender": 0},
            {"ref": "bride-father", "type": "person", "first_name": "Ignace",
             "surname": "Marchetti", "gender": 1},
            {"ref": "bride-mother", "type": "person", "first_name": "Colombe",
             "surname": "Rastoin", "gender": 0},
            {"ref": "couple", "type": "family", "father": "@groom", "mother": "@bride",
             "events": ["@wedding"]},
            {"ref": "groom-parents", "type": "family", "father": "@groom-father",
             "mother": "@groom-mother", "children": ["@groom"]},
            {"ref": "bride-parents", "type": "family", "father": "@bride-father",
             "mother": "@bride-mother", "children": ["@bride"]},
        ],
    })
}

const MARRIAGE_COUNTS: [(&str, u64); 6] = [
    ("sources", 1),
    ("citations", 1),
    ("places", 1),
    ("events", 3),
    ("people", 6),
    ("families", 3),
];

fn assert_marriage_counts(counts: &Value) {
    for (kind, expected) in MARRIAGE_COUNTS {
        assert_eq!(counts[kind], expected, "{kind} in {counts}");
    }
}

fn assert_empty_tree(counts: &Value) {
    for (kind, count) in counts.as_object().expect("object counts") {
        assert_eq!(count, 0, "{kind} in {counts}");
    }
}

/// What the tool relies on in `POST /api/objects/` and `GET /api/{type}/?handles=`.
#[tokio::test]
async fn post_objects_behaves_as_the_tool_assumes() {
    let fixture = TestFixture::new().await;
    let client = &fixture.client;
    let post =
        |objects: Value| async move { client.post::<_, Value>("/api/objects/", &objects).await };
    let person = |handle: &str| json!({"_class": "Person", "handle": handle});

    // One object refused: none is written, whether the refusal comes before the
    // transaction (an invalid object) or inside it (a family before its people).
    let err = post(json!([
        person("first"),
        {"_class": "Person", "handle": "bad", "gender": "male"},
    ]))
    .await
    .expect_err("an invalid object should be refused");
    assert!(
        matches!(err, Error::Api { status: 400, .. }),
        "got: {err:?}"
    );
    let err = post(json!([
        person("first"),
        {"_class": "Family", "handle": "family", "father_handle": "second"},
        person("second"),
    ]))
    .await
    .expect_err("a family sent before its father should be refused");
    assert!(
        matches!(err, Error::Api { status: 422, .. }),
        "got: {err:?}"
    );
    assert_empty_tree(&object_counts(&fixture).await);

    // Handles chosen by the client are kept, up to 50 characters, and a Gramps ID is
    // assigned when none is given. Nested objects need no `_class`.
    let longest = "h".repeat(50);
    let transaction = post(json!([
        {"_class": "Event", "handle": "birth", "type": "Birth",
         "date": {"dateval": [3, 5, 1820, false]}},
        {"_class": "Person", "handle": "first",
         "event_ref_list": [{"ref": "birth", "role": "Primary"}]},
        {"_class": "Person", "handle": longest,
         "primary_name": {"first_name": "Odile", "surname_list": [{"surname": "Marchetti"}]}},
    ]))
    .await
    .expect("objects with their own handles should be created");
    let added = transaction
        .as_array()
        .expect("the answer should be the list of changes")
        .iter()
        .find(|change| change["_class"] == "Person" && change["handle"] == "first")
        .expect("the answer should list the person");
    assert_eq!(added["type"], "add");
    assert!(added["new"]["gramps_id"].is_string(), "got: {added}");
    let err = post(json!([person(&"h".repeat(51))]))
        .await
        .expect_err("a handle of 51 characters should be refused");
    assert!(
        matches!(err, Error::Api { status: 400, .. }),
        "got: {err:?}"
    );

    // The trap: the birth is linked, yet it is not the person's birth until
    // `birth_ref_index` says so. Gramps Web does not compute it on creation.
    let first = read(&fixture, Kind::Person, "first").await;
    assert_eq!(first["birth_ref_index"], -1);

    // An existing handle refuses the whole request, new objects included.
    let err = post(json!([person("third"), person("first")]))
        .await
        .expect_err("an existing handle should be refused");
    assert!(
        matches!(err, Error::Api { status: 400, .. }),
        "got: {err:?}"
    );

    // The lookup skips unknown handles and answers in the order asked.
    let found: Value = client
        .get(&format!(
            "/api/people/?handles={longest},third,first&keys=handle"
        ))
        .await
        .expect("the lookup should succeed");
    assert_eq!(found, json!([{"handle": longest}, {"handle": "first"}]));

    // A family rewrites its members, people already in the tree included.
    post(json!([
        {"_class": "Family", "handle": "family", "father_handle": "first",
         "child_ref_list": [{"ref": longest}]},
    ]))
    .await
    .expect("a family of existing people should be created");
    let father = read(&fixture, Kind::Person, "first").await;
    assert_eq!(father["family_list"], json!(["family"]));
    let child = read(&fixture, Kind::Person, &longest).await;
    assert_eq!(child["parent_family_list"], json!(["family"]));

    // Accepted as sent: what the tool has to refuse itself.
    post(json!([
        {"_class": "Person", "handle": "dangling",
         "event_ref_list": [{"ref": "no-such-event", "role": "Primary"}]},
        {"_class": "Family", "handle": "twice", "father_handle": "first",
         "mother_handle": "first"},
        {"_class": "Event", "handle": "february", "type": "Birth",
         "date": {"dateval": [31, 2, 1820, false]}},
    ]))
    .await
    .expect("Gramps Web accepts these");
}

#[tokio::test]
async fn a_marriage_is_created_in_one_request_with_links_on_both_sides() {
    let fixture = TestFixture::new().await;
    let (harness, requests) = connect_logged(&fixture).await;

    let report = create_records(&harness, &marriage()).await;

    assert_eq!(report["status"], "ok", "got: {report}");
    assert_eq!(report["message"], "Created 15 objects in one transaction.");
    assert_eq!(statuses(&report), ["created"; 15]);
    assert_eq!(
        *requests.lock().unwrap(),
        ["POST /api/objects/"],
        "everything is new: one request, and nothing to look up"
    );
    assert_marriage_counts(&object_counts(&fixture).await);

    // Each record comes back with its derived handle and the Gramps ID it was given.
    let groom_report = &report["records"][6];
    assert_eq!(groom_report["ref"], "groom");
    assert_eq!(groom_report["type"], "person");
    assert_eq!(groom_report["handle"], handle(Kind::Person, "groom"));
    let groom = read(&fixture, Kind::Person, &handle(Kind::Person, "groom")).await;
    assert!(groom["gramps_id"].is_string(), "got: {groom}");
    assert_eq!(groom_report["gramps_id"], groom["gramps_id"]);

    // Person and family point at each other, in both directions.
    let couple = handle(Kind::Family, "couple");
    let groom_parents = handle(Kind::Family, "groom-parents");
    assert_eq!(groom["family_list"], json!([couple]));
    assert_eq!(groom["parent_family_list"], json!([groom_parents]));
    let family = read(&fixture, Kind::Family, &couple).await;
    assert_eq!(family["father_handle"], handle(Kind::Person, "groom"));
    assert_eq!(family["mother_handle"], handle(Kind::Person, "bride"));
    assert_eq!(
        family["event_ref_list"][0]["ref"],
        handle(Kind::Event, "wedding")
    );
    assert_eq!(family["event_ref_list"][0]["role"], "Family");
    let parents = read(&fixture, Kind::Family, &groom_parents).await;
    assert_eq!(
        parents["child_ref_list"][0]["ref"],
        handle(Kind::Person, "groom")
    );
    let father = read(
        &fixture,
        Kind::Person,
        &handle(Kind::Person, "groom-father"),
    )
    .await;
    assert_eq!(father["family_list"], json!([groom_parents]));
    assert_eq!(father["event_ref_list"][0]["role"], "Witness");

    // The births are the people's births: in the index, and so in the profile.
    assert_eq!(groom["birth_ref_index"], 0);
    assert_eq!(groom["death_ref_index"], -1);
    assert_eq!(father["birth_ref_index"], -1, "a witness is not born there");
    for (reference, birth) in [("groom", "1820-05-03"), ("bride", "about 1823")] {
        let person = expect_ok(
            harness
                .call(
                    "get_object",
                    json!({
                        "object_type": "person",
                        "handle": handle(Kind::Person, reference),
                        "profile": ["self"],
                    }),
                )
                .await,
        );
        assert_eq!(
            person["profile"]["birth"]["date"], birth,
            "profile of the {reference}: {}",
            person["profile"]
        );
    }

    // The rest of the chain: event, place, citation, source.
    let wedding = read(&fixture, Kind::Event, &handle(Kind::Event, "wedding")).await;
    assert_eq!(wedding["type"], "Marriage");
    assert_eq!(wedding["date"]["dateval"], json!([14, 2, 1845, false]));
    assert_eq!(wedding["place"], handle(Kind::Place, "church"));
    assert_eq!(
        wedding["citation_list"],
        json!([handle(Kind::Citation, "act")])
    );
    let act = read(&fixture, Kind::Citation, &handle(Kind::Citation, "act")).await;
    assert_eq!(act["source_handle"], handle(Kind::Source, "register"));
    assert_eq!(act["page"], "f. 12");
    let church = read(&fixture, Kind::Place, &handle(Kind::Place, "church")).await;
    assert_eq!(church["name"]["value"], "Saint-Aubin");
    assert_eq!(church["place_type"], "Parish");
}

#[tokio::test]
async fn the_same_call_twice_changes_no_object_count() {
    let fixture = TestFixture::new().await;
    let harness = connect(&fixture).await;

    let first = create_records(&harness, &marriage()).await;
    let counts = object_counts(&fixture).await;
    assert_marriage_counts(&counts);

    let second = create_records(&harness, &marriage()).await;

    assert_eq!(second["status"], "ok", "got: {second}");
    assert_eq!(
        second["message"],
        "Already recorded: all 15 objects exist as described, nothing was created again."
    );
    assert_eq!(statuses(&second), ["already_recorded"; 15]);
    assert_eq!(object_counts(&fixture).await, counts);
    for (again, before) in second["records"]
        .as_array()
        .unwrap()
        .iter()
        .zip(first["records"].as_array().unwrap())
    {
        assert_eq!(again["ref"], before["ref"]);
        assert_eq!(again["handle"], before["handle"]);
        assert_eq!(again["gramps_id"], before["gramps_id"]);
        assert!(again["gramps_id"].is_string(), "got: {again}");
    }
}

/// Ten records, the fifth invalid, in the two ways the tool can find out: on reading the
/// input, and on looking a handle up in the tree.
#[tokio::test]
async fn one_invalid_record_among_ten_creates_nothing() {
    let fixture = TestFixture::new().await;
    let harness = connect(&fixture).await;

    let ten = |fifth: Value| {
        let mut records: Vec<Value> = (0..10)
            .map(|n| {
                json!({"ref": format!("person-{n}"), "type": "person",
                       "first_name": "Odile", "surname": format!("Marchetti {n}")})
            })
            .collect();
        records[4] = fifth;
        json!({"idempotency_key": KEY, "records": records})
    };

    let impossible_date = ten(json!({
        "ref": "birth", "type": "event", "event_type": "Birth", "date": [31, 2, 1820],
    }));
    let report = create_records_error(&harness, &impossible_date).await;
    assert_eq!(report["status"], "invalid", "got: {report}");
    assert_eq!(
        report["message"],
        "The input has 1 problem. Nothing was written. Fix it and call again."
    );
    assert_eq!(
        report["problems"],
        json!([
            "records[4] (\"birth\"): `date` [31, 2, 1820]: month 2 of 1820 has no day 31 (0 \
             if unknown)"
        ])
    );
    assert_empty_tree(&object_counts(&fixture).await);

    let unknown_handle = ten(json!({
        "ref": "family", "type": "family", "father": "@person-0", "mother": "NOSUCHPERSON",
    }));
    let report = create_records_error(&harness, &unknown_handle).await;
    assert_eq!(report["status"], "invalid", "got: {report}");
    assert_eq!(
        report["problems"],
        json!([
            "records[4] (\"family\"): mother: no person with handle \"NOSUCHPERSON\" in the \
             tree"
        ])
    );
    assert_empty_tree(&object_counts(&fixture).await);
}

/// Gramps Web commits, then fails (its search index, in the case this tool was asked
/// for): the 500 is not the end of the story.
#[tokio::test]
async fn objects_created_then_a_500_is_reported_as_success() {
    let fixture = TestFixture::new().await;
    let harness = connect_faulty(
        &fixture,
        once(Method::POST, "/api/objects/".to_string(), || {
            Fault::AnswerAfter(StatusCode::INTERNAL_SERVER_ERROR)
        }),
    )
    .await;

    let report = create_records(&harness, &marriage()).await;

    assert_eq!(report["status"], "ok", "got: {report}");
    let message = report["message"].as_str().unwrap();
    assert!(
        message.starts_with("Recorded: Gramps Web answered the creation with an error ("),
        "got: {message}"
    );
    assert!(message.contains("500"), "got: {message}");
    assert!(
        message.ends_with("Nothing was created twice."),
        "got: {message}"
    );
    assert_eq!(statuses(&report), ["already_recorded"; 15]);
    assert!(report["records"][6]["gramps_id"].is_string());
    assert_marriage_counts(&object_counts(&fixture).await);

    // Calling again, as one does after an error, changes nothing.
    let again = create_records(&harness, &marriage()).await;
    assert_eq!(again["status"], "ok", "got: {again}");
    assert_marriage_counts(&object_counts(&fixture).await);
}

/// What a timeout looks like from here: the HTTP client sets none of its own, so it is
/// either the reverse proxy giving up (504) or the connection closing with no answer. In
/// both cases Gramps Web went on and committed.
#[tokio::test]
async fn objects_created_then_a_timeout_is_reported_as_success() {
    let faults: [fn() -> Fault; 2] = [
        || Fault::AnswerAfter(StatusCode::GATEWAY_TIMEOUT),
        || Fault::HangUpAfter,
    ];
    for fault in faults {
        let fixture = TestFixture::new().await;
        let harness = connect_faulty(
            &fixture,
            once(Method::POST, "/api/objects/".to_string(), fault),
        )
        .await;

        let report = create_records(&harness, &marriage()).await;

        assert_eq!(report["status"], "ok", "got: {report}");
        assert_eq!(statuses(&report), ["already_recorded"; 15]);
        assert_marriage_counts(&object_counts(&fixture).await);
    }
}

#[tokio::test]
async fn a_500_with_nothing_written_is_safe_to_retry() {
    let fixture = TestFixture::new().await;
    let harness = connect_faulty(
        &fixture,
        once(Method::POST, "/api/objects/".to_string(), || {
            Fault::AnswerInstead(StatusCode::INTERNAL_SERVER_ERROR)
        }),
    )
    .await;

    let report = create_records_error(&harness, &marriage()).await;

    assert_eq!(report["status"], "not_created", "got: {report}");
    assert_eq!(
        report["message"],
        "The creation failed and none of the 15 objects exists: nothing was written, \
         unless Gramps Web is still working on the request. Either way it is safe to call \
         again with the same idempotency_key: nothing is created twice."
    );
    assert!(
        report["error"].as_str().unwrap().contains("500"),
        "got: {report}"
    );
    assert_eq!(statuses(&report), ["missing"; 15]);
    assert_empty_tree(&object_counts(&fixture).await);

    let retry = create_records(&harness, &marriage()).await;
    assert_eq!(retry["status"], "ok", "got: {retry}");
    assert_eq!(statuses(&retry), ["created"; 15]);
    assert_marriage_counts(&object_counts(&fixture).await);
}

/// The key of an earlier call, with records that call did not have.
#[tokio::test]
async fn a_key_reused_with_other_records_is_a_conflict() {
    let fixture = TestFixture::new().await;
    let harness = connect(&fixture).await;
    let existing = expect_created_handle(
        harness
            .call("create_person", json!({"first_name": "Basile"}))
            .await,
    );

    let first = json!({
        "idempotency_key": KEY,
        "records": [
            {"ref": "groom", "type": "person", "first_name": "Anselme", "surname": "Verdier"},
            {"ref": "bride", "type": "person", "first_name": "Odile", "surname": "Marchetti"},
        ],
    });
    create_records(&harness, &first).await;
    let counts = object_counts(&fixture).await;

    let more = json!({
        "idempotency_key": KEY,
        "records": [
            {"ref": "groom", "type": "person", "first_name": "Anselme", "surname": "Verdier"},
            {"ref": "bride", "type": "person", "first_name": "Odile", "surname": "Marchetti"},
            {"ref": "couple", "type": "family", "father": "@groom", "mother": "@bride"},
            {"ref": "note", "type": "note", "text": "Married in the morning."},
        ],
        "attach": [{"to": existing, "type": "person", "notes": ["@note"]}],
    });
    let report = create_records_error(&harness, &more).await;

    assert_eq!(report["status"], "conflict", "got: {report}");
    let message = report["message"].as_str().unwrap();
    assert!(
        message.starts_with(
            "2 of the 4 objects this call creates already exist and the others do not"
        ),
        "got: {message}"
    );
    assert!(
        message.contains("Nothing was written by this call and `attach` was not applied"),
        "got: {message}"
    );
    assert_eq!(
        statuses(&report),
        ["present", "present", "missing", "missing"]
    );
    assert_eq!(
        report["records"][0]["handle"],
        handle(Kind::Person, "groom")
    );
    assert!(report["records"][0]["gramps_id"].is_string());
    assert!(report["records"][2].get("gramps_id").is_none());
    assert_eq!(object_counts(&fixture).await, counts);
    let untouched = read(&fixture, Kind::Person, &existing).await;
    assert_eq!(untouched["note_list"], json!([]));
}

/// The key of an earlier call, with the same records described differently.
#[tokio::test]
async fn a_key_reused_with_other_content_reports_the_differences() {
    let fixture = TestFixture::new().await;
    let harness = connect(&fixture).await;
    let input = |first_name: &str, year: i32| {
        json!({
            "idempotency_key": KEY,
            "records": [
                {"ref": "birth", "type": "event", "event_type": "Birth", "date": [3, 5, year]},
                {"ref": "child", "type": "person", "first_name": first_name,
                 "surname": "Verdier", "gender": 1, "events": ["@birth"]},
            ],
        })
    };
    create_records(&harness, &input("Anselme", 1820)).await;

    let report = create_records_error(&harness, &input("Anselm", 1821)).await;

    assert_eq!(report["status"], "different", "got: {report}");
    assert!(
        report["message"]
            .as_str()
            .unwrap()
            .contains("Nothing was overwritten"),
        "got: {report}"
    );
    assert_eq!(statuses(&report), ["present"; 2]);
    assert_eq!(
        report["differences"],
        json!([
            {"ref": "birth", "type": "event", "handle": handle(Kind::Event, "birth"),
             "field": "date.dateval[2]", "expected": 1821, "found": 1820},
            {"ref": "child", "type": "person", "handle": handle(Kind::Person, "child"),
             "field": "primary_name.first_name", "expected": "Anselm", "found": "Anselme"},
        ])
    );
    let child = read(&fixture, Kind::Person, &handle(Kind::Person, "child")).await;
    assert_eq!(child["primary_name"]["first_name"], "Anselme");

    // The first call, made again after all that, is still what the tree holds.
    let report = create_records(&harness, &input("Anselme", 1820)).await;
    assert_eq!(statuses(&report), ["already_recorded"; 2]);
}

/// One record of each type with nothing optional, and an event type Gramps stores under
/// another name than the one it shows: the same call again must recognise its objects.
#[tokio::test]
async fn records_with_nothing_optional_are_recognised_when_repeated() {
    let fixture = TestFixture::new().await;
    let harness = connect(&fixture).await;
    let input = json!({
        "idempotency_key": KEY,
        "records": [
            {"ref": "source", "type": "source", "title": "Registers"},
            {"ref": "citation", "type": "citation", "source": "@source"},
            {"ref": "place", "type": "place", "title": "Saint-Aubin"},
            {"ref": "event", "type": "event", "event_type": "Birth"},
            {"ref": "ceremony", "type": "event", "event_type": "Bat Mitzvah"},
            {"ref": "custom", "type": "event", "event_type": "Confirmation at school"},
            {"ref": "person", "type": "person"},
            {"ref": "family", "type": "family"},
            {"ref": "note", "type": "note", "text": "Blacksmith."},
        ],
    });

    let first = create_records(&harness, &input).await;
    assert_eq!(statuses(&first), ["created"; 9]);
    let ceremony = read(&fixture, Kind::Event, &handle(Kind::Event, "ceremony")).await;
    assert_eq!(ceremony["type"], "Bas Mitzvah", "the name Gramps stores");

    let second = create_records(&harness, &input).await;
    assert_eq!(second["status"], "ok", "got: {second}");
    assert_eq!(statuses(&second), ["already_recorded"; 9]);
}

/// The key of an earlier call, with less than that call said: each field left out is
/// reported, and so is a link between two records that the call no longer gives.
#[tokio::test]
async fn a_key_reused_with_less_content_reports_what_is_left_out() {
    let fixture = TestFixture::new().await;
    let harness = connect(&fixture).await;
    let full = json!({
        "idempotency_key": KEY,
        "records": [
            {"ref": "register", "type": "source", "title": "Baptisms 1820-1830",
             "author": "Parish of Saint-Aubin", "pubinfo": "Manuscript"},
            {"ref": "church", "type": "place", "title": "Saint-Aubin", "place_type": "Parish"},
            {"ref": "birth", "type": "event", "event_type": "Birth", "date": [3, 5, 1820],
             "description": "Born at home", "place": "@church"},
            {"ref": "child", "type": "person", "first_name": "Anselme", "surname": "Verdier",
             "gender": 1, "events": ["@birth"]},
            {"ref": "parents", "type": "family", "children": ["@child"]},
        ],
    });
    create_records(&harness, &full).await;
    let counts = object_counts(&fixture).await;

    let less = json!({
        "idempotency_key": KEY,
        "records": [
            {"ref": "register", "type": "source", "title": "Baptisms 1820-1830"},
            {"ref": "church", "type": "place", "title": "Saint-Aubin"},
            {"ref": "birth", "type": "event", "event_type": "Birth"},
            {"ref": "child", "type": "person", "surname": "Verdier"},
            {"ref": "parents", "type": "family"},
        ],
    });
    let report = create_records_error(&harness, &less).await;

    assert_eq!(report["status"], "different", "got: {report}");
    let left_out: Vec<(&str, &str)> = report["differences"]
        .as_array()
        .unwrap()
        .iter()
        .map(|difference| {
            assert!(difference["expected"].is_null(), "got: {difference}");
            assert!(!difference["found"].is_null(), "got: {difference}");
            (
                difference["ref"].as_str().unwrap(),
                difference["field"].as_str().unwrap(),
            )
        })
        .collect();
    assert_eq!(
        left_out,
        [
            ("register", "author"),
            ("register", "pubinfo"),
            ("church", "place_type"),
            ("birth", "date"),
            ("birth", "description"),
            ("birth", "place"),
            ("child", "event_ref_list"),
            ("child", "gender"),
            ("child", "primary_name.first_name"),
            ("parents", "child_ref_list"),
        ]
    );
    assert_eq!(object_counts(&fixture).await, counts);

    // The full call is still the one the tree holds.
    let report = create_records(&harness, &full).await;
    assert_eq!(statuses(&report), ["already_recorded"; 5]);
}

/// Two people, their family, a source and a place already in the tree, and the burial
/// found for them: a death for him, witnessed by her, and a child for the family.
struct Existing {
    deceased: String,
    widow: String,
    family: String,
    source: String,
    place: String,
}

impl Existing {
    async fn create(harness: &McpHarness) -> Self {
        let create = |tool: &'static str, arguments: Value| async move {
            expect_created_handle(harness.call(tool, arguments).await)
        };
        let deceased = create(
            "create_person",
            json!({"first_name": "Basile", "surname": "Verdier", "gender": 1}),
        )
        .await;
        let widow = create(
            "create_person",
            json!({"first_name": "Lucie", "surname": "Fontanel", "gender": 0}),
        )
        .await;
        let family = create(
            "create_family",
            json!({"father_handle": deceased, "mother_handle": widow}),
        )
        .await;
        let source = create("create_source", json!({"title": "Burials 1850-1860"})).await;
        let place = create("create_place", json!({"title": "Saint-Aubin"})).await;
        Self {
            deceased,
            widow,
            family,
            source,
            place,
        }
    }

    fn burial(&self) -> Value {
        json!({
            "idempotency_key": KEY,
            "records": [
                {"ref": "act", "type": "citation", "source": self.source, "page": "f. 3"},
                {"ref": "death", "type": "event", "event_type": "Death",
                 "date": [9, 11, 1852], "place": self.place, "citations": ["@act"]},
                {"ref": "transcript", "type": "note", "text": "Buried the next day.",
                 "note_type": "Transcript"},
                {"ref": "posthumous", "type": "person", "first_name": "Colombe",
                 "surname": "Verdier", "gender": 0},
            ],
            "attach": [
                {"to": self.deceased, "type": "person", "events": ["@death"],
                 "citations": ["@act"], "notes": ["@transcript"]},
                {"to": self.widow, "type": "person",
                 "events": [{"event": "@death", "role": "Witness"}]},
                {"to": self.family, "type": "family", "children": ["@posthumous"]},
            ],
        })
    }

    /// Checks that the burial is attached, each link once.
    async fn assert_attached(&self, fixture: &TestFixture) {
        let death = handle(Kind::Event, "death");
        let deceased = read(fixture, Kind::Person, &self.deceased).await;
        assert_eq!(deceased["event_ref_list"].as_array().unwrap().len(), 1);
        assert_eq!(deceased["event_ref_list"][0]["ref"], death);
        assert_eq!(deceased["event_ref_list"][0]["role"], "Primary");
        assert_eq!(deceased["death_ref_index"], 0, "the death is his death");
        assert_eq!(
            deceased["citation_list"],
            json!([handle(Kind::Citation, "act")])
        );
        assert_eq!(
            deceased["note_list"],
            json!([handle(Kind::Note, "transcript")])
        );
        assert_eq!(deceased["primary_name"]["first_name"], "Basile");
        assert_eq!(deceased["family_list"], json!([self.family]));

        let widow = read(fixture, Kind::Person, &self.widow).await;
        assert_eq!(widow["event_ref_list"].as_array().unwrap().len(), 1);
        assert_eq!(widow["event_ref_list"][0]["ref"], death);
        assert_eq!(widow["event_ref_list"][0]["role"], "Witness");
        assert_eq!(widow["death_ref_index"], -1, "a witness did not die there");

        let posthumous = handle(Kind::Person, "posthumous");
        let family = read(fixture, Kind::Family, &self.family).await;
        assert_eq!(family["child_ref_list"].as_array().unwrap().len(), 1);
        assert_eq!(family["child_ref_list"][0]["ref"], posthumous);
        assert_eq!(family["father_handle"], self.deceased);
        let child = read(fixture, Kind::Person, &posthumous).await;
        assert_eq!(child["parent_family_list"], json!([self.family]));
    }
}

#[tokio::test]
async fn attach_adds_links_to_existing_objects_once() {
    let fixture = TestFixture::new().await;
    let existing = Existing::create(&connect(&fixture).await).await;
    let (harness, requests) = connect_logged(&fixture).await;

    let report = create_records(&harness, &existing.burial()).await;

    assert_eq!(report["status"], "ok", "got: {report}");
    assert_eq!(
        report["message"],
        "Created 4 objects in one transaction. Attach: links added to 3 of 3 objects, 0 \
         already held theirs, 0 failed."
    );
    let death = handle(Kind::Event, "death");
    assert_eq!(
        report["attach"],
        json!([
            {"to": existing.deceased, "type": "person", "status": "added", "added": [
                {"event": death, "role": "Primary"},
                {"citation": handle(Kind::Citation, "act")},
                {"note": handle(Kind::Note, "transcript")},
            ]},
            {"to": existing.widow, "type": "person", "status": "added", "added": [
                {"event": death, "role": "Witness"},
            ]},
            {"to": existing.family, "type": "family", "status": "added", "added": [
                {"child": handle(Kind::Person, "posthumous")},
            ]},
        ])
    );
    // The handles referred to are looked up in one request per type, the objects are
    // created in one request, and each attach is one read and one write.
    assert_eq!(
        *requests.lock().unwrap(),
        [
            "GET /api/sources/".to_string(),
            "GET /api/places/".to_string(),
            "GET /api/people/".to_string(),
            "GET /api/families/".to_string(),
            "POST /api/objects/".to_string(),
            format!("GET /api/people/{}", existing.deceased),
            format!("PUT /api/people/{}", existing.deceased),
            format!("GET /api/people/{}", existing.widow),
            format!("PUT /api/people/{}", existing.widow),
            format!("GET /api/families/{}", existing.family),
            format!("PUT /api/families/{}", existing.family),
        ]
    );
    existing.assert_attached(&fixture).await;
    let counts = object_counts(&fixture).await;

    // The same call again: nothing to create, nothing to attach, and no PUT at all.
    requests.lock().unwrap().clear();
    let again = create_records(&harness, &existing.burial()).await;

    assert_eq!(again["status"], "ok", "got: {again}");
    assert_eq!(statuses(&again), ["already_recorded"; 4]);
    assert_eq!(attach_statuses(&again), ["already_present"; 3]);
    assert_eq!(
        again["attach"][0]["already_present"]
            .as_array()
            .unwrap()
            .len(),
        3
    );
    assert!(
        !requests
            .lock()
            .unwrap()
            .iter()
            .any(|request| request.starts_with("PUT")),
        "got: {requests:?}"
    );
    existing.assert_attached(&fixture).await;
    assert_eq!(object_counts(&fixture).await, counts);
}

/// Nothing to create: a note already in the tree for a person already in the tree.
#[tokio::test]
async fn attach_alone_links_two_existing_objects() {
    let fixture = TestFixture::new().await;
    let (harness, requests) = connect_logged(&fixture).await;
    let person = expect_created_handle(
        harness
            .call("create_person", json!({"first_name": "Basile"}))
            .await,
    );
    let note = expect_created_handle(
        harness
            .call("create_note", json!({"text": "Blacksmith."}))
            .await,
    );
    let mut input = json!({
        "idempotency_key": KEY,
        "attach": [{"to": person, "type": "person", "notes": [note]}],
        "dry_run": true,
    });

    let report = create_records(&harness, &input).await;
    assert_eq!(report["status"], "dry_run", "got: {report}");
    assert_eq!(
        report["message"],
        "Dry run: the input is valid and nothing was written. The same call without \
         dry_run would only attach its links."
    );
    assert_eq!(
        report["plan"]["attach"],
        json!([{"to": person, "type": "person", "links": [{"note": note}]}])
    );

    input["dry_run"] = json!(false);
    requests.lock().unwrap().clear();
    let report = create_records(&harness, &input).await;

    assert_eq!(report["status"], "ok", "got: {report}");
    assert_eq!(
        report["message"],
        "Attach: links added to 1 of 1 object, 0 already held theirs, 0 failed."
    );
    assert!(report.get("records").is_none(), "got: {report}");
    assert_eq!(
        *requests.lock().unwrap(),
        [
            "GET /api/people/".to_string(),
            "GET /api/notes/".to_string(),
            format!("GET /api/people/{person}"),
            format!("PUT /api/people/{person}"),
        ]
    );
    let stored = read(&fixture, Kind::Person, &person).await;
    assert_eq!(stored["note_list"], json!([note]));

    // A note that is not in the tree is a problem of the input, found before any write.
    input["attach"][0]["notes"] = json!([note, "NOSUCHNOTE"]);
    let report = create_records_error(&harness, &input).await;
    assert_eq!(
        report["problems"],
        json!(["attach[0]: notes: no note with handle \"NOSUCHNOTE\" in the tree"])
    );
}

/// The write of the second of three attach entries is refused before it reaches Gramps
/// Web: the entry is read again, found without its link, and reported as not written. The
/// same call made again finishes the work, and no link is there twice.
#[tokio::test]
async fn a_failure_during_attach_is_finished_by_the_same_call() {
    let fixture = TestFixture::new().await;
    let existing = Existing::create(&connect(&fixture).await).await;
    let harness = connect_faulty(
        &fixture,
        once(
            Method::PUT,
            format!("/api/people/{}", existing.widow),
            || Fault::AnswerInstead(StatusCode::INTERNAL_SERVER_ERROR),
        ),
    )
    .await;

    let report = create_records_error(&harness, &existing.burial()).await;

    assert_eq!(report["status"], "attach_incomplete", "got: {report}");
    assert_eq!(
        report["message"],
        "Created 4 objects in one transaction. Attach: links added to 2 of 3 objects, 0 \
         already held theirs, 1 failed. The failed entries were read again and do not hold \
         their links: they were not written. The records are in the tree. Call again with \
         the same idempotency_key to finish: it adds the links that are missing, nothing \
         is created or attached twice."
    );
    assert_eq!(statuses(&report), ["created"; 4]);
    assert_eq!(
        attach_statuses(&report),
        ["added", "failed", "added"],
        "a failed entry does not stop the next"
    );
    assert!(
        report["attach"][1]["error"]
            .as_str()
            .unwrap()
            .contains("500"),
        "got: {report}"
    );
    let counts = object_counts(&fixture).await;
    let widow = read(&fixture, Kind::Person, &existing.widow).await;
    assert_eq!(widow["event_ref_list"], json!([]), "what the report says");

    let again = create_records(&harness, &existing.burial()).await;

    assert_eq!(again["status"], "ok", "got: {again}");
    assert_eq!(statuses(&again), ["already_recorded"; 4]);
    assert_eq!(
        attach_statuses(&again),
        ["already_present", "added", "already_present"]
    );
    assert_eq!(object_counts(&fixture).await, counts, "no duplicate object");
    existing.assert_attached(&fixture).await;
}

/// Gramps Web writes the attach, then answers 500: as for the creation, the tree decides.
/// The entry is read again, found with its link, and reported as added.
#[tokio::test]
async fn an_attach_written_then_answered_500_is_reported_as_added() {
    let fixture = TestFixture::new().await;
    let existing = Existing::create(&connect(&fixture).await).await;
    let harness = connect_faulty(
        &fixture,
        once(
            Method::PUT,
            format!("/api/people/{}", existing.widow),
            || Fault::AnswerAfter(StatusCode::INTERNAL_SERVER_ERROR),
        ),
    )
    .await;

    let report = create_records(&harness, &existing.burial()).await;

    assert_eq!(report["status"], "ok", "got: {report}");
    assert_eq!(
        report["message"],
        "Created 4 objects in one transaction. Attach: links added to 3 of 3 objects, 0 \
         already held theirs, 0 failed. Gramps Web answered 1 of these writes with an \
         error, but the links are there."
    );
    assert_eq!(attach_statuses(&report), ["added"; 3]);
    assert_eq!(
        report["attach"][1]["added"],
        json!([{"event": handle(Kind::Event, "death"), "role": "Witness"}])
    );
    assert!(
        report["attach"][1]["error"]
            .as_str()
            .unwrap()
            .contains("500"),
        "got: {report}"
    );
    existing.assert_attached(&fixture).await;
    let counts = object_counts(&fixture).await;

    let again = create_records(&harness, &existing.burial()).await;
    assert_eq!(attach_statuses(&again), ["already_present"; 3]);
    assert_eq!(object_counts(&fixture).await, counts);
    existing.assert_attached(&fixture).await;
}

/// The write fails and so does the read that would tell what happened: the entry is
/// reported as unknown, not as "not written", whichever it was.
#[tokio::test]
async fn an_attach_that_cannot_be_checked_is_reported_as_unknown() {
    let faults: [fn() -> Fault; 2] = [
        || Fault::AnswerInstead(StatusCode::INTERNAL_SERVER_ERROR),
        || Fault::AnswerAfter(StatusCode::INTERNAL_SERVER_ERROR),
    ];
    for fault in faults {
        let fixture = TestFixture::new().await;
        let existing = Existing::create(&connect(&fixture).await).await;
        let written = matches!(fault(), Fault::AnswerAfter(_));
        let path = format!("/api/people/{}", existing.widow);
        // The first read of the widow passes, her write fails, and so does the read after.
        let reads = AtomicUsize::new(0);
        let writes = AtomicUsize::new(0);
        let harness = connect_faulty(&fixture, move |method, request_path| {
            if request_path != path {
                None
            } else if *method == Method::PUT {
                (writes.fetch_add(1, Ordering::SeqCst) == 0).then(fault)
            } else {
                (reads.fetch_add(1, Ordering::SeqCst) == 1)
                    .then_some(Fault::AnswerInstead(StatusCode::BAD_GATEWAY))
            }
        })
        .await;

        let report = create_records_error(&harness, &existing.burial()).await;

        assert_eq!(report["status"], "attach_incomplete", "got: {report}");
        assert_eq!(
            report["message"],
            "Created 4 objects in one transaction. Attach: links added to 2 of 3 objects, \
             0 already held theirs, 0 failed. 1 object could not be read again after the \
             error: whether its links were written is not known. The records are in the \
             tree. Call again with the same idempotency_key to finish: it adds the links \
             that are missing, nothing is created or attached twice."
        );
        assert_eq!(attach_statuses(&report), ["added", "unknown", "added"]);
        let error = report["attach"][1]["error"].as_str().unwrap();
        assert!(
            error.contains("500") && error.contains("502"),
            "got: {error}"
        );
        let widow = read(&fixture, Kind::Person, &existing.widow).await;
        assert_eq!(
            widow["event_ref_list"].as_array().unwrap().len(),
            usize::from(written)
        );

        let again = create_records(&harness, &existing.burial()).await;

        assert_eq!(again["status"], "ok", "got: {again}");
        assert_eq!(
            attach_statuses(&again),
            [
                "already_present",
                if written { "already_present" } else { "added" },
                "already_present"
            ]
        );
        existing.assert_attached(&fixture).await;
    }
}

/// What `records` refuses in a family, `attach` refuses too, once it has read the family:
/// a parent as a child. A child the family already has is left alone.
#[tokio::test]
async fn attach_refuses_a_parent_as_a_child_and_adds_no_child_twice() {
    let fixture = TestFixture::new().await;
    let (harness, requests) = connect_logged(&fixture).await;
    let existing = Existing::create(&harness).await;
    let attach = |children: Value| {
        json!({
            "idempotency_key": KEY,
            "attach": [{"to": existing.family, "type": "family", "children": children}],
        })
    };

    requests.lock().unwrap().clear();
    let report = create_records_error(
        &harness,
        &attach(json!([existing.deceased, existing.widow])),
    )
    .await;

    assert_eq!(report["status"], "invalid", "got: {report}");
    assert_eq!(
        report["problems"],
        json!([
            format!(
                "attach[0]: children: \"{}\" is the father of this family",
                existing.deceased
            ),
            format!(
                "attach[0]: children: \"{}\" is the mother of this family",
                existing.widow
            ),
        ])
    );
    assert_eq!(
        *requests.lock().unwrap(),
        ["GET /api/people/", "GET /api/families/"],
        "found with the lookups of the handles, and nothing written"
    );
    let family = read(&fixture, Kind::Family, &existing.family).await;
    assert_eq!(family["child_ref_list"], json!([]));

    let child = expect_created_handle(
        harness
            .call("create_person", json!({"first_name": "Colombe"}))
            .await,
    );
    let first = create_records(&harness, &attach(json!([child]))).await;
    assert_eq!(attach_statuses(&first), ["added"]);
    let second = create_records(&harness, &attach(json!([child]))).await;
    assert_eq!(attach_statuses(&second), ["already_present"]);
    let family = read(&fixture, Kind::Family, &existing.family).await;
    assert_eq!(family["child_ref_list"].as_array().unwrap().len(), 1);
    assert_eq!(family["child_ref_list"][0]["ref"], child);
}

/// Another session edits the person between the read and the write of an attach.
#[tokio::test]
async fn attach_keeps_a_concurrent_change_to_the_same_object() {
    let fixture = TestFixture::new().await;
    let other = Arc::new(connect(&fixture).await);
    let existing = Existing::create(&other).await;

    let (writer, target) = (other.clone(), existing.deceased.clone());
    let proxy = proxy::interleave(
        &fixture.base_url,
        format!("/api/people/{}", existing.deceased),
        move |n| {
            let (writer, target) = (writer.clone(), target.clone());
            async move {
                if n == 1 {
                    expect_ok(
                        writer
                            .call(
                                "update_person",
                                json!({"handle": target, "data": {"gender": 2}}),
                            )
                            .await,
                    );
                }
            }
        },
    )
    .await;
    let harness = McpHarness::connect(&proxy, &fixture.username, common::TEST_PASS).await;

    let report = create_records(&harness, &existing.burial()).await;

    assert_eq!(report["status"], "ok", "got: {report}");
    assert_eq!(attach_statuses(&report), ["added"; 3]);
    let deceased = read(&fixture, Kind::Person, &existing.deceased).await;
    assert_eq!(deceased["event_ref_list"].as_array().unwrap().len(), 1);
    if guards_writes(&fixture).await {
        assert_eq!(deceased["gender"], 2, "the other session's change was lost");
    } else {
        // Before gramps-web-api 3.26 nothing can guard the write: the attach wins, as
        // every update does there.
        assert_eq!(deceased["gender"], 1);
    }
}

#[tokio::test]
async fn dry_run_returns_the_plan_and_writes_nothing() {
    let fixture = TestFixture::new().await;
    let harness = connect(&fixture).await;
    let mut input = marriage();
    input["dry_run"] = json!(true);

    let report = create_records(&harness, &input).await;

    assert_eq!(report["status"], "dry_run", "got: {report}");
    assert_eq!(
        report["message"],
        "Dry run: the input is valid and nothing was written. The same call without \
         dry_run would create 15 objects."
    );
    assert_eq!(statuses(&report), ["would_create"; 15]);
    assert_empty_tree(&object_counts(&fixture).await);

    // The plan is what the real call sends, in that order.
    let planned = report["plan"]["records"].as_array().unwrap();
    assert_eq!(planned.len(), 15);
    assert_eq!(planned[6]["ref"], "groom");
    assert_eq!(planned[6]["handle"], handle(Kind::Person, "groom"));
    assert_eq!(planned[6]["object"]["_class"], "Person");
    assert_eq!(planned[6]["object"]["birth_ref_index"], 0);
    assert_eq!(
        planned[12]["object"]["father_handle"],
        handle(Kind::Person, "groom")
    );
    let created = create_records(&harness, &marriage()).await;
    for (planned, created) in planned.iter().zip(created["records"].as_array().unwrap()) {
        assert_eq!(planned["ref"], created["ref"]);
        assert_eq!(planned["handle"], created["handle"]);
    }

    // Asked again once the records exist, it says so.
    let counts = object_counts(&fixture).await;
    let report = create_records(&harness, &input).await;
    assert_eq!(report["status"], "dry_run", "got: {report}");
    assert!(
        report["message"]
            .as_str()
            .unwrap()
            .ends_with("would create nothing: its objects are already recorded as described."),
        "got: {report}"
    );
    assert_eq!(statuses(&report), ["already_recorded"; 15]);
    assert_eq!(object_counts(&fixture).await, counts);
}

/// Two sessions send the same call at the same time, as two conversations working on the
/// same register page would.
#[tokio::test]
async fn the_same_call_from_two_sessions_at_once_creates_one_set_of_objects() {
    let fixture = TestFixture::new().await;
    let (one, two) = (connect(&fixture).await, connect(&fixture).await);
    let input = marriage();

    let (first, second) = tokio::join!(
        one.call("create_records", input.clone()),
        two.call("create_records", input.clone()),
    );

    // SQLite may refuse one of two simultaneous writes ("database is locked") before the
    // other has committed: that call reports that nothing was written, or that it could
    // not tell, and is made again, which is what its message asks for.
    let mut created = 0;
    for (harness, result) in [(&one, first), (&two, second)] {
        let result = result.expect("call_tool should succeed at the protocol level");
        let text = &result.content[0]
            .as_text()
            .expect("expected a text content block")
            .text;
        let mut report: Value = serde_json::from_str(text).expect("the report should be JSON");
        if report["status"] == "not_created" || report["status"] == "unknown" {
            report = create_records(harness, &input).await;
        }
        assert_eq!(report["status"], "ok", "got: {report}");
        created += usize::from(statuses(&report) == ["created"; 15]);
    }
    assert!(created <= 1, "the objects were created by {created} calls");
    assert_marriage_counts(&object_counts(&fixture).await);
}

/// The most records a call takes, which is more handles of one type than one lookup
/// request carries.
#[tokio::test]
async fn a_hundred_records_are_looked_up_in_two_requests() {
    let fixture = TestFixture::new().await;
    let (harness, requests) = connect_logged(&fixture).await;
    let records: Vec<Value> = (0..100)
        .map(|n| json!({"ref": format!("note-{n}"), "type": "note", "text": format!("Line {n}")}))
        .collect();
    let input = json!({"idempotency_key": KEY, "records": records});

    let report = create_records(&harness, &input).await;
    assert_eq!(statuses(&report), ["created"; 100]);
    assert_eq!(*requests.lock().unwrap(), ["POST /api/objects/"]);

    requests.lock().unwrap().clear();
    let again = create_records(&harness, &input).await;
    assert_eq!(statuses(&again), ["already_recorded"; 100]);
    assert_eq!(
        *requests.lock().unwrap(),
        ["POST /api/objects/", "GET /api/notes/", "GET /api/notes/"],
        "100 handles, 60 a request"
    );
    assert_eq!(object_counts(&fixture).await["notes"], 100);

    let mut one_more = input.clone();
    one_more["records"]
        .as_array_mut()
        .unwrap()
        .push(json!({"ref": "note-100", "type": "note", "text": "Line 100"}));
    let report = create_records_error(&harness, &one_more).await;
    assert_eq!(report["status"], "invalid", "got: {report}");
    assert_eq!(object_counts(&fixture).await["notes"], 100);
}
